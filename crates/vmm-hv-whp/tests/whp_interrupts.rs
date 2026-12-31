#![cfg(all(windows, target_arch = "x86_64"))]

mod common;

mod whp_interrupts {
    mod cancel;
    mod interrupts;
}
