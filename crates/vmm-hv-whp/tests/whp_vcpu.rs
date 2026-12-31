#![cfg(all(windows, target_arch = "x86_64"))]

mod common;

mod whp_vcpu {
    mod exceptions;
    mod exits;
    mod strings;
}
