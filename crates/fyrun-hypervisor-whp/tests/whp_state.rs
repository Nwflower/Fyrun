#![cfg(all(windows, target_arch = "x86_64"))]

mod common;

mod whp_state {
    mod halted_restore;
    mod q35_regression;
    mod state;
}
