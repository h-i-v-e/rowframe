//! Count requests to Rust's allocator on the single-threaded runtime.
//! Build separately so instrumentation does not bias the timing comparison.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub calls: u64,
    pub bytes: u64,
    pub peak: i64,
    // A sample can free storage allocated before the counters were reset.
    live: i64,
}

impl Stats {
    fn record(&mut self, old: usize, new: usize) {
        if new != 0 {
            self.calls = self.calls.wrapping_add(1);
            self.bytes = self.bytes.wrapping_add(new as u64);
        }
        self.live = self.live.wrapping_sub(old as i64).wrapping_add(new as i64);
        self.peak = self.peak.max(self.live);
    }
}

thread_local! {
    static TOTAL: Cell<Stats> = const { Cell::new(Stats { calls: 0, bytes: 0, peak: 0, live: 0 }) };
}

pub fn reset() {
    TOTAL.set(Stats::default());
}

pub fn read() -> Stats {
    TOTAL.get()
}

fn record(old: usize, new: usize) {
    let _ = TOTAL.try_with(|total| {
        let mut stats = total.get();
        stats.record(old, new);
        total.set(stats);
    });
}

struct Counter;
#[global_allocator]
static ALLOCATOR: Counter = Counter;

// SAFETY: Every operation delegates to System using the original pointer, size and
// layout. The counter is thread-local and uses no heap storage.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record(0, layout.size());
        }
        ptr
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record(0, layout.size());
        }
        ptr
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            record(layout.size(), size);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
        record(layout.size(), 0);
    }
}

#[test]
fn counts_reallocations_and_frees_across_sample_boundaries() {
    let mut stats = Stats::default();
    stats.record(10, 0);
    stats.record(0, 12);
    stats.record(12, 32);
    stats.record(32, 4);
    stats.record(4, 0);
    assert_eq!(
        (stats.calls, stats.bytes, stats.peak, stats.live),
        (3, 48, 22, -10)
    );
}

#[test]
fn observes_real_allocator_calls() {
    reset();
    let bytes = std::hint::black_box(vec![0_u8; 1024]);
    let stats = read();
    assert!(stats.calls > 0 && stats.peak >= 1024);
    drop(bytes);
}
