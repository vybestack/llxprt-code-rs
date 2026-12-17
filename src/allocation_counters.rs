//! Process-wide heap allocation counters for phase memory profiles.
//!
//! Values count bytes requested from the system allocator, not RSS or Rust object
//! sizes. Snapshots are process-wide and include profiling/telemetry work.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

static ALLOCATED: AtomicU64 = AtomicU64::new(0);
static FREED: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK_LIVE: AtomicU64 = AtomicU64::new(0);
/// Peak live bytes since the last [`restart_interval_peak`], so one model call's
/// peak can be read without losing the process-wide peak.
static INTERVAL_PEAK_LIVE: AtomicU64 = AtomicU64::new(0);

pub(crate) struct CountingAllocator;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Snapshot {
    pub allocated: u64,
    pub freed: u64,
    pub live: u64,
    pub peak_live: u64,
    pub interval_peak_live: u64,
}

pub(crate) fn snapshot() -> Snapshot {
    Snapshot {
        allocated: ALLOCATED.load(Ordering::Relaxed),
        freed: FREED.load(Ordering::Relaxed),
        live: LIVE.load(Ordering::Relaxed),
        peak_live: PEAK_LIVE.load(Ordering::Relaxed),
        interval_peak_live: INTERVAL_PEAK_LIVE.load(Ordering::Relaxed),
    }
}

/// Start a new interval at the current live size.
pub(crate) fn restart_interval_peak() {
    INTERVAL_PEAK_LIVE.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
}

#[cfg(test)]
thread_local! {
    static TEST_LIVE: std::cell::Cell<Option<(isize, isize)>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn test_peak(f: impl FnOnce()) -> usize {
    TEST_LIVE.set(Some((0, 0)));
    f();
    TEST_LIVE.replace(None).unwrap().1 as usize
}

#[cfg(test)]
fn test_delta(delta: isize) {
    let _ = TEST_LIVE.try_with(|cell| {
        if let Some((live, peak)) = cell.get() {
            let live = live + delta;
            cell.set(Some((live, peak.max(live))));
        }
    });
}

fn note_alloc(size: usize) {
    #[cfg(test)]
    test_delta(size as isize);
    let size = size as u64;
    ALLOCATED.fetch_add(size, Ordering::Relaxed);
    let live = LIVE.fetch_add(size, Ordering::Relaxed).saturating_add(size);
    PEAK_LIVE.fetch_max(live, Ordering::Relaxed);
    INTERVAL_PEAK_LIVE.fetch_max(live, Ordering::Relaxed);
}

fn note_free(size: usize) {
    #[cfg(test)]
    test_delta(-(size as isize));
    let size = size as u64;
    FREED.fetch_add(size, Ordering::Relaxed);
    LIVE.fetch_sub(size, Ordering::Relaxed);
}

fn note_realloc(old_size: usize, new_size: usize) {
    #[cfg(test)]
    test_delta(new_size as isize - old_size as isize);
    let old_size = old_size as u64;
    let new_size = new_size as u64;
    ALLOCATED.fetch_add(new_size, Ordering::Relaxed);
    FREED.fetch_add(old_size, Ordering::Relaxed);
    let live = if new_size >= old_size {
        LIVE.fetch_add(new_size - old_size, Ordering::Relaxed)
            .saturating_add(new_size - old_size)
    } else {
        LIVE.fetch_sub(old_size - new_size, Ordering::Relaxed)
            .saturating_sub(old_size - new_size)
    };
    PEAK_LIVE.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: each operation delegates the allocation itself to `System` and only updates
// independent atomic statistics using the exact `Layout` sizes supplied by the caller.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller provides a valid layout as required by `GlobalAlloc`.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            note_alloc(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller provides a valid layout as required by `GlobalAlloc`.
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            note_alloc(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the pointer and layout are forwarded unchanged to the system allocator.
        unsafe { System.dealloc(pointer, layout) };
        note_free(layout.size());
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the pointer/layout pair and new size are forwarded unchanged.
        let result = unsafe { System.realloc(pointer, layout, new_size) };
        if !result.is_null() {
            note_realloc(layout.size(), new_size);
        }
        result
    }
}
