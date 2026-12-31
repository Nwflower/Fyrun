#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
use fyrun_host::{HostLibrary, current_host_pid};

#[cfg(windows)]
const SYSTEM: &str = "kernel32.dll";
#[cfg(windows)]
const PID: &str = "GetCurrentProcessId";
#[cfg(target_os = "linux")]
const SYSTEM: &str = "libc.so.6";
#[cfg(target_os = "linux")]
const PID: &str = "getpid";

#[test]
fn resolve_and_invoke_host_pid() {
    let lib = HostLibrary::open(SYSTEM).unwrap();
    #[cfg(windows)]
    type Pid = unsafe extern "system" fn() -> u32;
    #[cfg(target_os = "linux")]
    type Pid = unsafe extern "C" fn() -> i32;
    // SAFETY: Matching system PID ABI, no arguments, live library through invocation.
    let pid = unsafe { lib.symbol::<Pid>(PID).unwrap()() };
    assert_eq!(u32::try_from(i64::from(pid)).unwrap(), current_host_pid());
}

#[test]
fn missing_library_bad_paths_and_symbols() {
    assert!(HostLibrary::open("missing-fyrun-module-395631.dll").is_err());
    assert!(HostLibrary::open(format!("{SYSTEM}\0ignored")).is_err());
    assert!(HostLibrary::open("").is_err());
    let lib = HostLibrary::open(SYSTEM).unwrap();
    assert!(lib.symbol_ptr(&format!("{PID}\0ignored")).is_err());
    // SAFETY: u8 fails the size check before lookup or conversion.
    assert!(unsafe { lib.symbol::<u8>(PID) }.is_err());
    std::thread::scope(|scope| {
        for index in 0..4 {
            let lib = &lib;
            scope.spawn(move || {
                let missing = format!("missing_reims_export_{index}");
                assert!(lib.symbol_ptr(&missing).is_err());
                assert!(lib.symbol_ptr(PID).is_ok());
            });
        }
    });
}

#[cfg(windows)]
#[test]
fn windows_loads_absolute_path_and_rejects_relative_search() {
    let dll = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32")
        .join(SYSTEM);
    assert!(HostLibrary::open(dll).unwrap().symbol_ptr(PID).is_ok());
    assert!(HostLibrary::open(r".\kernel32.dll").is_err());
}
