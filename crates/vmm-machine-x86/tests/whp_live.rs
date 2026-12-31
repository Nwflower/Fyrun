#![cfg(all(windows, target_arch = "x86_64"))]

mod common;

use std::sync::Mutex;

// Only one mapped WHP partition is allowed per process (P013).
pub(crate) static WHP_SERIAL: Mutex<()> = Mutex::new(());

mod whp_live {
    mod devices;
    mod halted;
    mod linux;
    mod live;
    mod virgl;
}
