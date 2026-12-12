//! Global and thread-scoped heap allocation tracker for hot-path zero-alloc verification
//! and steady-state memory footprint measurement.
//!
//! Binaries and integration test targets opt in by installing [`TrackingAllocator`] as their
//! `#[global_allocator]`. Library crates never install a global allocator directly.

use serde::{Deserialize, Serialize};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

static ALLOCATOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static GLOBAL_LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);
static GLOBAL_PEAK_BYTES: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static TL_TRACKING: Cell<bool> = const { Cell::new(false) };
    static TL_ALLOC_COUNT: Cell<u64> = const { Cell::new(0) };
    static TL_DEALLOC_COUNT: Cell<u64> = const { Cell::new(0) };
    static TL_REALLOC_COUNT: Cell<u64> = const { Cell::new(0) };
    static TL_ALLOC_BYTES: Cell<u64> = const { Cell::new(0) };
    static TL_DEALLOC_BYTES: Cell<u64> = const { Cell::new(0) };
    static TL_NET_BYTES: Cell<i64> = const { Cell::new(0) };
    static TL_PEAK_NET_BYTES: Cell<i64> = const { Cell::new(0) };
}

/// Counting wrapper around [`System`] that records both process-wide live heap usage
/// and thread-scoped hot-path allocation activity without allocating on its own.
pub struct TrackingAllocator;

fn update_global_peak(live: isize) {
    let mut peak = GLOBAL_PEAK_BYTES.load(Ordering::Relaxed);
    while live > peak {
        match GLOBAL_PEAK_BYTES.compare_exchange_weak(
            peak,
            live,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(observed) => peak = observed,
        }
    }
}

fn record_alloc(bytes: usize) {
    ALLOCATOR_ACTIVE.store(true, Ordering::Relaxed);
    let live = GLOBAL_LIVE_BYTES.fetch_add(bytes as isize, Ordering::Relaxed) + bytes as isize;
    update_global_peak(live);
    TL_TRACKING.with(|active| {
        if active.get() {
            TL_ALLOC_COUNT.with(|c| c.set(c.get().saturating_add(1)));
            TL_ALLOC_BYTES.with(|b| b.set(b.get().saturating_add(bytes as u64)));
            let net = TL_NET_BYTES.with(|n| {
                let next = n.get().saturating_add(bytes as i64);
                n.set(next);
                next
            });
            TL_PEAK_NET_BYTES.with(|p| {
                if net > p.get() {
                    p.set(net);
                }
            });
        }
    });
}

fn record_dealloc(bytes: usize) {
    GLOBAL_LIVE_BYTES.fetch_sub(bytes as isize, Ordering::Relaxed);
    TL_TRACKING.with(|active| {
        if active.get() {
            TL_DEALLOC_COUNT.with(|c| c.set(c.get().saturating_add(1)));
            TL_DEALLOC_BYTES.with(|b| b.set(b.get().saturating_add(bytes as u64)));
            TL_NET_BYTES.with(|n| n.set(n.get().saturating_sub(bytes as i64)));
        }
    });
}

fn record_realloc(old_bytes: usize, new_bytes: usize) {
    ALLOCATOR_ACTIVE.store(true, Ordering::Relaxed);
    let delta = new_bytes as isize - old_bytes as isize;
    let live = GLOBAL_LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
    update_global_peak(live);
    TL_TRACKING.with(|active| {
        if active.get() {
            TL_REALLOC_COUNT.with(|c| c.set(c.get().saturating_add(1)));
            TL_ALLOC_BYTES.with(|b| b.set(b.get().saturating_add(new_bytes as u64)));
            TL_DEALLOC_BYTES.with(|b| b.set(b.get().saturating_add(old_bytes as u64)));
            let net = TL_NET_BYTES.with(|n| {
                let next = n.get().saturating_add(delta as i64);
                n.set(next);
                next
            });
            TL_PEAK_NET_BYTES.with(|p| {
                if net > p.get() {
                    p.set(net);
                }
            });
        }
    });
}

// SAFETY: Every allocator method delegates directly to `std::alloc::System` with identical
// pointer and layout contracts, while touching only lock-free atomics and static TLS cells.
unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_dealloc(layout.size());
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() {
            record_realloc(layout.size(), new_size);
        }
        next
    }
}

/// Allocation counters captured over a single thread-local execution scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocStats {
    /// Number of `alloc` / `alloc_zeroed` calls observed.
    pub alloc_count: u64,
    /// Number of `dealloc` calls observed.
    pub dealloc_count: u64,
    /// Number of `realloc` calls observed.
    pub realloc_count: u64,
    /// Cumulative bytes requested via `alloc` and `realloc`.
    pub alloc_bytes: u64,
    /// Cumulative bytes released via `dealloc` and `realloc`.
    pub dealloc_bytes: u64,
    /// Net retained heap bytes at the end of the measured scope (`alloc_bytes - dealloc_bytes`).
    pub net_bytes: i64,
    /// Peak net retained heap bytes reached during the measured scope.
    pub peak_net_bytes: i64,
}

impl AllocStats {
    /// Returns the total count of heap allocator invocations (`alloc + dealloc + realloc`).
    pub const fn total_ops(self) -> u64 {
        self.alloc_count + self.dealloc_count + self.realloc_count
    }

    /// Accumulates another scope's allocation statistics into `self`.
    pub fn add_assign(&mut self, other: Self) {
        self.alloc_count = self.alloc_count.saturating_add(other.alloc_count);
        self.dealloc_count = self.dealloc_count.saturating_add(other.dealloc_count);
        self.realloc_count = self.realloc_count.saturating_add(other.realloc_count);
        self.alloc_bytes = self.alloc_bytes.saturating_add(other.alloc_bytes);
        self.dealloc_bytes = self.dealloc_bytes.saturating_add(other.dealloc_bytes);
        self.net_bytes = self.net_bytes.saturating_add(other.net_bytes);
        self.peak_net_bytes = self.peak_net_bytes.max(other.peak_net_bytes);
    }
}

/// Returns `true` if [`TrackingAllocator`] has been installed as the process global allocator.
pub fn is_tracking_allocator_active() -> bool {
    if !ALLOCATOR_ACTIVE.load(Ordering::Relaxed) {
        // Trigger a tiny probe allocation in case no heap allocations occurred yet.
        let probe = Box::new(42_u8);
        std::hint::black_box(&*probe);
    }
    ALLOCATOR_ACTIVE.load(Ordering::Relaxed)
}

/// Returns the current process-wide net live heap bytes tracked since process startup.
pub fn global_live_bytes() -> isize {
    GLOBAL_LIVE_BYTES.load(Ordering::Relaxed)
}

/// Resets the global peak heap watermark to the current live bytes and returns that baseline.
pub fn reset_global_peak_bytes() -> isize {
    let live = GLOBAL_LIVE_BYTES.load(Ordering::Relaxed);
    GLOBAL_PEAK_BYTES.store(live, Ordering::Relaxed);
    live
}

/// Returns the highest process-wide live heap watermark observed since the last reset.
pub fn global_peak_bytes() -> isize {
    GLOBAL_PEAK_BYTES.load(Ordering::Relaxed)
}

/// Measures all heap allocations performed on the current thread while executing `f`.
///
/// Nested calls safely preserve and restore any outer scope's counters without losing counts.
pub fn measure_thread_allocs<T>(f: impl FnOnce() -> T) -> (T, AllocStats) {
    let outer_active = TL_TRACKING.with(|v| v.replace(false));
    let outer_alloc = TL_ALLOC_COUNT.with(|v| v.replace(0));
    let outer_dealloc = TL_DEALLOC_COUNT.with(|v| v.replace(0));
    let outer_realloc = TL_REALLOC_COUNT.with(|v| v.replace(0));
    let outer_alloc_bytes = TL_ALLOC_BYTES.with(|v| v.replace(0));
    let outer_dealloc_bytes = TL_DEALLOC_BYTES.with(|v| v.replace(0));
    let outer_net = TL_NET_BYTES.with(|v| v.replace(0));
    let outer_peak = TL_PEAK_NET_BYTES.with(|v| v.replace(0));

    struct RestoreGuard {
        outer_active: bool,
        outer_alloc: u64,
        outer_dealloc: u64,
        outer_realloc: u64,
        outer_alloc_bytes: u64,
        outer_dealloc_bytes: u64,
        outer_net: i64,
        outer_peak: i64,
        captured: Option<AllocStats>,
    }

    impl RestoreGuard {
        fn finish(&mut self) -> AllocStats {
            TL_TRACKING.with(|v| v.set(false));
            let stats = AllocStats {
                alloc_count: TL_ALLOC_COUNT.with(Cell::get),
                dealloc_count: TL_DEALLOC_COUNT.with(Cell::get),
                realloc_count: TL_REALLOC_COUNT.with(Cell::get),
                alloc_bytes: TL_ALLOC_BYTES.with(Cell::get),
                dealloc_bytes: TL_DEALLOC_BYTES.with(Cell::get),
                net_bytes: TL_NET_BYTES.with(Cell::get),
                peak_net_bytes: TL_PEAK_NET_BYTES.with(Cell::get),
            };
            self.captured = Some(stats);
            self.restore(stats);
            stats
        }

        fn restore(&self, inner: AllocStats) {
            if self.outer_active {
                TL_ALLOC_COUNT.with(|v| v.set(self.outer_alloc.saturating_add(inner.alloc_count)));
                TL_DEALLOC_COUNT
                    .with(|v| v.set(self.outer_dealloc.saturating_add(inner.dealloc_count)));
                TL_REALLOC_COUNT
                    .with(|v| v.set(self.outer_realloc.saturating_add(inner.realloc_count)));
                TL_ALLOC_BYTES
                    .with(|v| v.set(self.outer_alloc_bytes.saturating_add(inner.alloc_bytes)));
                TL_DEALLOC_BYTES
                    .with(|v| v.set(self.outer_dealloc_bytes.saturating_add(inner.dealloc_bytes)));
                let combined_net = self.outer_net.saturating_add(inner.net_bytes);
                let combined_peak = self
                    .outer_peak
                    .max(self.outer_net.saturating_add(inner.peak_net_bytes));
                TL_NET_BYTES.with(|v| v.set(combined_net));
                TL_PEAK_NET_BYTES.with(|v| v.set(combined_peak));
                TL_TRACKING.with(|v| v.set(true));
            } else {
                TL_ALLOC_COUNT.with(|v| v.set(self.outer_alloc));
                TL_DEALLOC_COUNT.with(|v| v.set(self.outer_dealloc));
                TL_REALLOC_COUNT.with(|v| v.set(self.outer_realloc));
                TL_ALLOC_BYTES.with(|v| v.set(self.outer_alloc_bytes));
                TL_DEALLOC_BYTES.with(|v| v.set(self.outer_dealloc_bytes));
                TL_NET_BYTES.with(|v| v.set(self.outer_net));
                TL_PEAK_NET_BYTES.with(|v| v.set(self.outer_peak));
                TL_TRACKING.with(|v| v.set(false));
            }
        }
    }

    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            if self.captured.is_none() {
                let inner = AllocStats {
                    alloc_count: TL_ALLOC_COUNT.with(Cell::get),
                    dealloc_count: TL_DEALLOC_COUNT.with(Cell::get),
                    realloc_count: TL_REALLOC_COUNT.with(Cell::get),
                    alloc_bytes: TL_ALLOC_BYTES.with(Cell::get),
                    dealloc_bytes: TL_DEALLOC_BYTES.with(Cell::get),
                    net_bytes: TL_NET_BYTES.with(Cell::get),
                    peak_net_bytes: TL_PEAK_NET_BYTES.with(Cell::get),
                };
                self.restore(inner);
            }
        }
    }

    let mut guard = RestoreGuard {
        outer_active,
        outer_alloc,
        outer_dealloc,
        outer_realloc,
        outer_alloc_bytes,
        outer_dealloc_bytes,
        outer_net,
        outer_peak,
        captured: None,
    };

    TL_TRACKING.with(|v| v.set(true));
    let output = f();
    let stats = guard.finish();
    (output, stats)
}

/// Measures the retained heap byte delta and peak byte delta produced by executing `f`
/// on the current thread.
pub fn measure_retained_bytes<T>(f: impl FnOnce() -> T) -> (T, i64, i64) {
    let (value, stats) = measure_thread_allocs(f);
    (value, stats.net_bytes, stats.peak_net_bytes)
}
