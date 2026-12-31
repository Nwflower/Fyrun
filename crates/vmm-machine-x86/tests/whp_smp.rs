#![cfg(all(windows, target_arch = "x86_64"))]

mod common;

mod whp_smp {
    mod smp;
    mod smp_soak;
}
