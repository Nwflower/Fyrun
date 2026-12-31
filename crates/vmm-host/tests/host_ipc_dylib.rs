#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

mod host_ipc_dylib {
    mod dylib;
    mod ipc;
    mod ipc_stdio;
    mod process;
    mod rdbp;
}
