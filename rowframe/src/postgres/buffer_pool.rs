#[cfg(feature = "postgres-buffer-pool")]
use std::mem;
use std::ops::Range;
#[cfg(feature = "postgres-buffer-pool")]
use std::sync::{Arc, Mutex, PoisonError};

use super::PostgresFormats;
use crate::{Error, Response, RowSource, Rows};

/// Receive-buffer cache settings and limits shared by pooled PostgreSQL connections.
///
/// With `postgres-buffer-pool`, a physical connection can cache one detached
/// buffer. Clones share the cache group's limits. The buffers themselves stay
/// with their connections. Without the feature, this handle only sets the
/// initial capacity of new buffers.
///
/// The limits apply to idle buffer reuse. They do not cap the bytes needed
/// by active queries or results held by the application. Use batch queries
/// to limit the number of rows received at once.
///
/// ```
/// use rowframe::postgres::BufferPool;
///
/// // Share up to eight cache slots and a 4 MiB budget across connections.
/// let buffers = BufferPool::with_capacity_limit(8, 64 * 1024, 4 * 1024 * 1024);
/// let for_another_connection = buffers.clone();
/// ```
#[derive(Clone)]
pub struct BufferPool {
    initial_capacity: usize,
    #[cfg(feature = "postgres-buffer-pool")]
    inner: Option<Arc<BufferPoolInner>>,
}

#[cfg(feature = "postgres-buffer-pool")]
struct BufferPoolInner {
    budget: Mutex<IdleBudget>,
    max_idle: usize,
    max_idle_capacity: usize,
}

#[cfg(feature = "postgres-buffer-pool")]
#[derive(Default)]
struct IdleBudget {
    slots: usize,
    capacity: usize,
}

impl BufferPool {
    /// Allow up to `max_idle` cached slots across connections that share this
    /// handle. New buffers start at `initial_capacity` bytes. A zero slot
    /// limit disables detached buffer caching.
    pub fn new(max_idle: usize, initial_capacity: usize) -> Self {
        Self::with_capacity_limit(max_idle, initial_capacity, usize::MAX)
    }

    /// Bound the number of cached slots and their combined capacity in bytes
    /// when `postgres-buffer-pool` is enabled.
    ///
    /// A slot keeps its budget reservation while its buffer is checked out.
    /// The reservation is released when the connection drops. A response can
    /// grow to fit its query. If the enlarged buffer cannot fit the cache's
    /// budget on return, it is freed.
    pub fn with_capacity_limit(
        max_idle: usize,
        initial_capacity: usize,
        max_idle_capacity: usize,
    ) -> Self {
        #[cfg(feature = "postgres-buffer-pool")]
        let inner =
            (max_idle != 0 && max_idle_capacity != 0 && initial_capacity <= max_idle_capacity)
                .then(|| {
                    Arc::new(BufferPoolInner {
                        budget: Mutex::new(IdleBudget::default()),
                        max_idle,
                        max_idle_capacity,
                    })
                });
        #[cfg(not(feature = "postgres-buffer-pool"))]
        let _ = (max_idle, max_idle_capacity);
        Self {
            initial_capacity,
            #[cfg(feature = "postgres-buffer-pool")]
            inner,
        }
    }

    pub(super) fn for_connection(self) -> ConnectionBufferCache {
        ConnectionBufferCache {
            initial_capacity: self.initial_capacity,
            #[cfg(feature = "postgres-buffer-pool")]
            cache: self.inner.map(|pool| {
                Arc::new(ConnectionBufferSlot {
                    pool,
                    idle: Mutex::new(IdleBuffer::default()),
                })
            }),
        }
    }
}

#[cfg(feature = "postgres-buffer-pool")]
impl BufferPoolInner {
    fn reserve(&self, previous: Option<usize>, capacity: usize) -> bool {
        let mut budget = self.budget.lock().unwrap_or_else(PoisonError::into_inner);
        let other_capacity = budget.capacity - previous.unwrap_or_default();
        if (previous.is_none() && budget.slots == self.max_idle)
            || capacity > self.max_idle_capacity - other_capacity
        {
            // The slot has no reusable buffer, so it no longer needs its old reservation.
            budget.slots -= usize::from(previous.is_some());
            budget.capacity = other_capacity;
            return false;
        }
        budget.slots += usize::from(previous.is_none());
        budget.capacity = other_capacity + capacity;
        true
    }

    fn release(&self, capacity: usize) {
        let mut budget = self.budget.lock().unwrap_or_else(PoisonError::into_inner);
        budget.slots -= 1;
        budget.capacity -= capacity;
    }
}

pub(super) struct ConnectionBufferCache {
    initial_capacity: usize,
    #[cfg(feature = "postgres-buffer-pool")]
    cache: Option<Arc<ConnectionBufferSlot>>,
}

impl ConnectionBufferCache {
    pub(super) fn acquire(&self) -> Result<BufferLease, Error> {
        #[cfg(feature = "postgres-buffer-pool")]
        if let Some(cache) = &self.cache {
            let available = cache
                .idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .buffer
                .take();
            if let Some(buffer) = available {
                return Ok(BufferLease {
                    return_to: Some(Arc::clone(cache)),
                    buffer,
                });
            }
        }
        self.allocate()
    }

    /// Create a buffer without checking the cache. A new connection has an
    /// empty slot and can use this directly.
    pub(super) fn allocate(&self) -> Result<BufferLease, Error> {
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(self.initial_capacity)?;
        Ok(BufferLease {
            #[cfg(feature = "postgres-buffer-pool")]
            return_to: self.cache.clone(),
            buffer,
        })
    }

    #[cfg(feature = "postgres-buffer-pool")]
    pub(super) fn close(&mut self) {
        if let Some(cache) = self.cache.take() {
            let mut idle = cache.idle.lock().unwrap_or_else(PoisonError::into_inner);
            idle.closed = true;
            idle.buffer = None;
            if let Some(capacity) = idle.reserved_capacity.take() {
                cache.pool.release(capacity);
            }
        }
    }
}

#[cfg(feature = "postgres-buffer-pool")]
impl Drop for ConnectionBufferCache {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(feature = "postgres-buffer-pool")]
struct ConnectionBufferSlot {
    pool: Arc<BufferPoolInner>,
    idle: Mutex<IdleBuffer>,
}

#[cfg(feature = "postgres-buffer-pool")]
#[derive(Default)]
struct IdleBuffer {
    closed: bool,
    buffer: Option<Vec<u8>>,
    reserved_capacity: Option<usize>,
}

#[cfg(feature = "postgres-buffer-pool")]
impl ConnectionBufferSlot {
    fn put(&self, buffer: &mut Vec<u8>) {
        let capacity = buffer.capacity();
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.closed || idle.buffer.is_some() {
            return;
        }
        // Returning a buffer of the reserved size only takes the connection's lock.
        if idle.reserved_capacity != Some(capacity) {
            idle.reserved_capacity = self
                .pool
                .reserve(idle.reserved_capacity, capacity)
                .then_some(capacity);
        }
        if idle.reserved_capacity.is_some() {
            idle.buffer = Some(mem::take(buffer));
        }
    }
}

pub(super) struct BufferLease {
    #[cfg(feature = "postgres-buffer-pool")]
    return_to: Option<Arc<ConnectionBufferSlot>>,
    pub(super) buffer: Vec<u8>,
}

#[cfg(feature = "postgres-buffer-pool")]
impl Drop for BufferLease {
    fn drop(&mut self) {
        if let Some(cache) = &self.return_to {
            cache.put(&mut self.buffer);
        }
    }
}

/// A query result that releases its receive buffer when dropped.
///
/// Its rows and fields borrow this response. The connection can run another
/// query or be dropped while this response is still in use. A per-column
/// format slice supplied to a raw query is still borrowed.
///
/// ```compile_fail,E0505
/// use rowframe::postgres::PooledResponse;
///
/// fn recycle_too_early(response: PooledResponse<'_>) {
///     let row = response.rows().next().unwrap();
///     drop(response);
///     assert_eq!(row.fields().count(), 1);
/// }
/// ```
#[must_use]
pub struct PooledResponse<'schema> {
    lease: BufferLease,
    range: Range<usize>,
    formats: PostgresFormats<'schema>,
}

impl<'schema> PooledResponse<'schema> {
    pub(super) fn empty(formats: PostgresFormats<'schema>) -> Self {
        let lease = BufferLease {
            #[cfg(feature = "postgres-buffer-pool")]
            return_to: None,
            buffer: Vec::new(),
        };
        Self::new(lease, 0..0, formats)
    }

    pub(super) fn new(
        lease: BufferLease,
        range: Range<usize>,
        formats: PostgresFormats<'schema>,
    ) -> Self {
        Self {
            lease,
            range,
            formats,
        }
    }

    /// Iterates over the rows in response order.
    pub fn rows(&self) -> Rows<'_> {
        Response::new(&self.lease.buffer[self.range.clone()], self.formats).rows()
    }

    /// Count the rows on demand without reading their fields.
    pub fn row_count(&self) -> usize {
        self.rows().count()
    }
}

impl RowSource for PooledResponse<'_> {
    fn rows(&self) -> Rows<'_> {
        PooledResponse::rows(self)
    }
}

#[cfg(all(test, feature = "postgres-buffer-pool"))]
mod tests {
    use super::*;

    fn budget(pool: &BufferPool) -> (usize, usize) {
        let Some(inner) = &pool.inner else {
            return (0, 0);
        };
        let budget = inner.budget.lock().unwrap();
        (budget.slots, budget.capacity)
    }

    #[test]
    fn each_connection_reuses_only_its_own_buffer() {
        let pool = BufferPool::new(2, 64);
        let first = pool.clone().for_connection();
        let second = pool.for_connection();
        let mut lease = first.acquire().unwrap();
        lease.buffer.extend_from_slice(b"first connection");
        let storage = lease.buffer.as_ptr();
        drop(lease);

        let other = second.acquire().unwrap();
        assert_ne!(other.buffer.as_ptr(), storage);
        assert_eq!(first.acquire().unwrap().buffer.as_ptr(), storage);
    }

    #[test]
    fn returned_buffers_share_one_slot_per_connection() {
        let cache = BufferPool::new(3, 64).for_connection();
        let first = cache.acquire().unwrap();
        let second = cache.acquire().unwrap();
        let storage = first.buffer.as_ptr();
        assert_ne!(second.buffer.as_ptr(), storage);
        drop(first);
        drop(second);
        assert_eq!(cache.acquire().unwrap().buffer.as_ptr(), storage);
    }

    #[test]
    fn an_oversized_return_does_not_consume_the_budget() {
        let pool = BufferPool::with_capacity_limit(2, 32, 128);
        let cache = pool.clone().for_connection();
        drop(cache.acquire().unwrap());
        assert_eq!(budget(&pool), (1, 32));
        let mut lease = cache.acquire().unwrap();
        lease.buffer.resize(1024, 0);
        drop(lease);

        assert_eq!(budget(&pool), (0, 0));
        assert_eq!(cache.acquire().unwrap().buffer.capacity(), 32);
    }

    #[test]
    fn connection_and_byte_limits_apply_across_clones() {
        for pool in [
            BufferPool::new(1, 64),
            BufferPool::with_capacity_limit(2, 64, 64),
        ] {
            let first = pool.clone().for_connection();
            let second = pool.clone().for_connection();

            drop(first.acquire().unwrap());
            let detached = first.acquire().unwrap();
            drop(second.acquire().unwrap());
            assert_eq!(budget(&pool), (1, 64));
            assert!(
                second
                    .cache
                    .as_ref()
                    .unwrap()
                    .idle
                    .lock()
                    .unwrap()
                    .buffer
                    .is_none()
            );

            drop(first);
            assert_eq!(budget(&pool), (0, 0));
            drop(second.acquire().unwrap());
            drop(detached);
            assert_eq!(budget(&pool), (1, 64));
        }
    }

    #[test]
    fn a_slot_adjusts_its_reservation_when_the_returned_buffer_changes_size() {
        let pool = BufferPool::with_capacity_limit(2, 64, 256);
        let cache = pool.clone().for_connection();
        drop(cache.acquire().unwrap());
        let mut grown = cache.acquire().unwrap();
        let small = cache.acquire().unwrap();
        grown.buffer.resize(128, 0);
        let capacity = grown.buffer.capacity();
        drop(grown);
        assert_eq!(budget(&pool), (1, capacity));

        let grown = cache.acquire().unwrap();
        drop(small);
        assert_eq!(budget(&pool), (1, 64));
        drop(grown);
        assert_eq!(budget(&pool), (1, 64));
    }

    #[test]
    fn disabling_reuse_skips_allocating_a_slot() {
        let pool = BufferPool::new(0, 64);
        assert!(pool.inner.is_none());
        let cache = pool.clone().for_connection();
        assert!(cache.cache.is_none());
        assert!(cache.acquire().unwrap().return_to.is_none());
        assert_eq!(budget(&pool), (0, 0));
    }
}

#[cfg(all(test, not(feature = "postgres-buffer-pool")))]
mod unpooled_tests {
    use super::*;

    #[test]
    fn detached_buffers_are_freed_and_the_storage_has_no_cache_state() {
        assert_eq!(size_of::<BufferPool>(), size_of::<usize>());
        assert_eq!(size_of::<ConnectionBufferCache>(), size_of::<usize>());
        assert_eq!(size_of::<BufferLease>(), size_of::<Vec<u8>>());
        assert!(!std::mem::needs_drop::<ConnectionBufferCache>());

        let cache = BufferPool::with_capacity_limit(4, 64, 4096).for_connection();
        let mut lease = cache.acquire().unwrap();
        lease.buffer.resize(1024, 1);
        drop(lease);
        let replacement = cache.acquire().unwrap();
        assert!(replacement.buffer.is_empty());
        assert_eq!(replacement.buffer.capacity(), 64);
    }
}
