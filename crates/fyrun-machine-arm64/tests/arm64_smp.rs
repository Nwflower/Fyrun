use fyrun_testkit::arm64::fixtures as common;

mod smp {
    mod atomic_fetch;
    mod broadcast;
    mod coherence;
    mod multicore;
    mod progress;
    mod resume;
    mod scaling;
    mod tlbi_ic;
    mod vmstate;
    #[cfg(all(windows, target_arch = "x86_64"))]
    mod whp;
}
