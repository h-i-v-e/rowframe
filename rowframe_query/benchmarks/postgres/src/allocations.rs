//! Count requests to Rust's allocator on the single-threaded runtime.
//! Build separately so instrumentation does not bias the timing comparison.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    static TOTAL: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

pub fn reset() {
    TOTAL.set((0, 0));
}
pub fn read() -> (u64, u64) {
    TOTAL.get()
}

fn record(size: usize) {
    let _ = TOTAL.try_with(|total| {
        let (calls, bytes) = total.get();
        total.set((calls.wrapping_add(1), bytes.wrapping_add(size as u64)));
    });
}

struct Counter;
#[global_allocator]
static ALLOCATOR: Counter = Counter;

// SAFETY: Every operation delegates to System using the original pointer, size and
// layout. The counter is thread-local and uses no heap storage.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
