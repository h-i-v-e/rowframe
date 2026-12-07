use std::mem;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use super::PostgresFormats;
use crate::{Error, Response, RowSource, Rows};

/// A shared cache of receive buffers for pooled PostgreSQL connections.
///
/// Connections reuse their buffer until a response takes it. The response
/// holds that buffer until drop, and the connection acquires another on its
/// next exchange. When no idle buffer is available, the pool creates one on
/// demand. Limits apply to idle buffers.
#[derive(Clone)]
pub struct BufferPool {
    inner: Arc<BufferPoolInner>,
}

struct BufferPoolInner {
    idle: Mutex<IdleBuffers>,
    max_idle: usize,
    initial_capacity: usize,
    max_idle_capacity: usize,
}

struct IdleBuffers {
    buffers: Vec<Vec<u8>>,
    total_capacity: usize,
}

impl BufferPool {
    /// Cache up to `max_idle` idle buffers, with `initial_capacity` bytes for
    /// each newly acquired buffer. A zero cache limit discards returned buffers.
    pub fn new(max_idle: usize, initial_capacity: usize) -> Self {
        Self::with_capacity_limit(max_idle, initial_capacity, usize::MAX)
    }

    /// Bound the number of idle buffers and their combined capacity in bytes.
    ///
    /// A returned buffer is freed if keeping it would exceed either limit.
    /// Checked-out buffers can grow to fit their responses.
    pub fn with_capacity_limit(
        max_idle: usize,
        initial_capacity: usize,
        max_idle_capacity: usize,
    ) -> Self {
        Self {
            inner: Arc::new(BufferPoolInner {
                idle: Mutex::new(IdleBuffers {
                    buffers: Vec::with_capacity(max_idle),
                    total_capacity: 0,
                }),
                max_idle,
                initial_capacity,
                max_idle_capacity,
            }),
        }
    }

    pub(crate) fn acquire(&self) -> Result<BufferLease, Error> {
        let available = {
            let mut idle = self
                .inner
                .idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let buffer = idle.buffers.pop();
            if let Some(buffer) = &buffer {
                idle.total_capacity -= buffer.capacity();
            }
            buffer
        };
        let buffer = match available {
            Some(buffer) => buffer,
            None => {
                let mut buffer = Vec::new();
                buffer.try_reserve_exact(self.inner.initial_capacity)?;
                buffer
            }
        };
        Ok(BufferLease {
            pool: self.clone(),
            buffer,
        })
    }
}

pub(crate) struct BufferLease {
    pool: BufferPool,
    pub(crate) buffer: Vec<u8>,
}

impl Drop for BufferLease {
    fn drop(&mut self) {
        let pool = &self.pool.inner;
        let capacity = self.buffer.capacity();
        if pool.max_idle == 0 || capacity > pool.max_idle_capacity {
            return;
        }
        let mut idle = pool.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.buffers.len() < pool.max_idle
            && capacity <= pool.max_idle_capacity - idle.total_capacity
        {
            idle.total_capacity += capacity;
            idle.buffers.push(mem::take(&mut self.buffer));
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
    pub(crate) fn new(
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

    #[test]
    fn returns_storage_to_the_bounded_pool() {
        let pool = BufferPool::new(1, 64);
        let mut first = pool.acquire().unwrap();
        first.buffer.extend_from_slice(b"retained storage");
        let storage = first.buffer.as_ptr();
        let second = pool.acquire().unwrap();
        assert_ne!(second.buffer.as_ptr(), storage);
        drop(first);
        drop(second);
        assert_eq!(pool.inner.idle.lock().unwrap().buffers.len(), 1);
        assert_eq!(pool.acquire().unwrap().buffer.as_ptr(), storage);
    }

    #[test]
    fn discards_a_result_buffer_that_grew_past_the_capacity_limit() {
        let pool = BufferPool::with_capacity_limit(2, 32, 128);
        let mut lease = pool.acquire().unwrap();
        lease.buffer.resize(1024, 0);
        let response =
            PooledResponse::new(lease, 0..0, super::super::PostgresFormat::Binary.into());
        drop(response);

        let idle = pool.inner.idle.lock().unwrap();
        assert!(idle.buffers.is_empty());
        assert_eq!(idle.total_capacity, 0);
    }

    #[test]
    fn tracks_combined_idle_capacity_across_checkouts() {
        let pool = BufferPool::with_capacity_limit(3, 64, 128);
        let first = pool.acquire().unwrap();
        let second = pool.acquire().unwrap();
        let third = pool.acquire().unwrap();
        drop(first);
        drop(second);
        drop(third);

        {
            let idle = pool.inner.idle.lock().unwrap();
            assert_eq!(idle.buffers.len(), 2);
            assert_eq!(idle.total_capacity, 128);
        }
        let lease = pool.acquire().unwrap();
        assert_eq!(pool.inner.idle.lock().unwrap().total_capacity, 64);
        drop(lease);
        assert_eq!(pool.inner.idle.lock().unwrap().total_capacity, 128);
    }
}
