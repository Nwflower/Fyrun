mod common;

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
}
