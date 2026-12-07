use std::mem;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use super::PostgresFormats;
use crate::{Error, Response, RowSource, Rows};

/// Receive-buffer cache settings and limits shared by pooled PostgreSQL connections.
///
/// A physical connection has one reusable buffer slot. Clones share its
/// cache group's limits. The buffers themselves stay with their connections.
#[derive(Clone)]
pub struct BufferPool {
    inner: Arc<BufferPoolInner>,
}

struct BufferPoolInner {
    budget: Mutex<IdleBudget>,
    max_idle: usize,
    initial_capacity: usize,
    max_idle_capacity: usize,
}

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

    /// Bound the number of cached slots and their combined capacity in bytes.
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
        Self {
            inner: Arc::new(BufferPoolInner {
                budget: Mutex::new(IdleBudget::default()),
                max_idle,
                initial_capacity,
                max_idle_capacity,
            }),
        }
    }

    pub(super) fn for_connection(self) -> ConnectionBufferCache {
        let initial_capacity = self.inner.initial_capacity;
        let cacheable = self.inner.max_idle != 0
            && self.inner.max_idle_capacity != 0
            && initial_capacity <= self.inner.max_idle_capacity;
        let cache = cacheable.then(|| {
            Arc::new(ConnectionBufferSlot {
                pool: self.inner,
                idle: Mutex::new(IdleBuffer::default()),
            })
        });
        ConnectionBufferCache {
            initial_capacity,
            cache,
        }
    }
}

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
    cache: Option<Arc<ConnectionBufferSlot>>,
}

impl ConnectionBufferCache {
    pub(super) fn acquire(&self) -> Result<BufferLease, Error> {
        let available = self.cache.as_ref().and_then(|cache| {
            cache
                .idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .buffer
                .take()
        });
        let buffer = match available {
            Some(buffer) => buffer,
            None => {
                let mut buffer = Vec::new();
                buffer.try_reserve_exact(self.initial_capacity)?;
                buffer
            }
        };
        Ok(BufferLease {
            return_to: self.cache.clone(),
            buffer,
        })
    }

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

impl Drop for ConnectionBufferCache {
    fn drop(&mut self) {
        self.close();
    }
}

struct ConnectionBufferSlot {
    pool: Arc<BufferPoolInner>,
    idle: Mutex<IdleBuffer>,
}

#[derive(Default)]
struct IdleBuffer {
    closed: bool,
    buffer: Option<Vec<u8>>,
    reserved_capacity: Option<usize>,
}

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
    return_to: Option<Arc<ConnectionBufferSlot>>,
    pub(super) buffer: Vec<u8>,
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(pool: &BufferPool) -> (usize, usize) {
        let budget = pool.inner.budget.lock().unwrap();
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
        let cache = pool.clone().for_connection();
        assert!(cache.cache.is_none());
        assert!(cache.acquire().unwrap().return_to.is_none());
        assert_eq!(budget(&pool), (0, 0));
    }
}
