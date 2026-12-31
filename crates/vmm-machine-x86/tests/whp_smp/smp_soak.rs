use crate::common::{process_sample::sample, smp_guest};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Instant,
};

// Count live Rust allocations independently of Windows heap page retention.
// This binary contains a single serial test. Never allocate in the counters.
#[global_allocator]
static ALLOC: Meter = Meter;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
struct Meter;

// SAFETY: All memory operations use System with the original pointer and
// layout. Atomic accounting never intercepts or changes an allocation.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies a valid nonzero allocation layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size(), Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr came from System and layout matches its allocation.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(1, Relaxed);
        BYTES.fetch_sub(layout.size(), Relaxed);
    }
}

fn heap() -> (usize, usize) {
    (LIVE.load(Relaxed), BYTES.load(Relaxed))
}

#[test]
#[ignore = "extended 100-cycle live WHP soak; run explicitly with --ignored --test-threads=1"]
fn whp_smp_soak() {
    // Warm both topologies and the sampling APIs before measuring post-drop baselines.
    let expected = [smp_guest::cycle(2), smp_guest::cycle(4)];
    for i in 0..8 {
        assert_eq!(smp_guest::cycle([2, 4][i % 2]), expected[i % 2]);
    }
    eprintln!("warmup=10 {:?}", sample());
    let initial = sample();
    let baseline = heap();
    eprintln!("cycle=0 {initial:?} rust={baseline:?}");
    let start = Instant::now();
    for cycle in 1..=100 {
        let index = (cycle - 1) % 2;
        assert_eq!(smp_guest::cycle([2, 4][index]), expected[index]);
        if cycle % 10 == 0 {
            let now = sample();
            eprintln!("cycle={cycle} {now:?} rust={:?}", heap());
            assert_eq!(heap(), baseline);
            assert_eq!(now.handles, initial.handles);
            assert_eq!(now.threads, initial.threads);
            // Allow for allocator/working-set noise smaller than one guest mapping.
            assert!(now.private_bytes <= initial.private_bytes + 1024 * 1024);
            assert!(now.private_working_set <= initial.private_working_set + 1024 * 1024);
        }
    }
    eprintln!("100/100 in {:?}", start.elapsed());
}
