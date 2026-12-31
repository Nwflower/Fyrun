mod common;

mod platform {
    mod boot;
    mod clock;
    mod cpu_migration;
    mod cpu_snapshot;
    mod endpoints;
    mod fiq;
    mod gic;
    mod its_rollback;
    mod pending_interrupts;
    mod psci;
    mod rtc_pci_restore;
    mod snapshot_rollback;
    mod topology;
    mod uart_rtc;
    mod vmstate;
}

// A hosted VM may deschedule the interrupt injector for an entire native
// loop. Use the budget only as a watchdog and bound guest progress relative
// to injection, not to when the host created the worker thread.
fn with_interrupt<T>(
    memory: std::sync::Arc<fyrun_memory::GuestMemoryManager>,
    counter: u64,
    inject: impl FnOnce() + Send,
    run: impl FnOnce() -> T,
) -> T {
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::{Duration, Instant};

    let ready = Barrier::new(2);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            ready.wait();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done.load(Ordering::Acquire) && Instant::now() < deadline {
                let progress = common::read_u64(&memory, counter);
                if progress >= 1000 {
                    inject();
                    return Some(progress);
                }
                std::thread::yield_now();
            }
            None
        });
        ready.wait();
        let result = run();
        done.store(true, Ordering::Release);
        let at = worker
            .join()
            .unwrap()
            .expect("guest did not reach interrupt injection");
        let end = common::read_u64(&memory, counter);
        assert!(
            end - at < 1_000_000,
            "interrupt delayed from loop {at} to {end}"
        );
        result
    })
}
