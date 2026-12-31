//! Process Ctrl-C delivery and interactive Windows console input.
use std::{
    io,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
};

struct CtrlC {
    flag: AtomicPtr<AtomicBool>,
    installed: Mutex<bool>,
}

impl CtrlC {
    const fn new() -> Self {
        Self {
            flag: AtomicPtr::new(std::ptr::null_mut()),
            installed: Mutex::new(false),
        }
    }

    fn register(
        &self,
        flag: &'static AtomicBool,
        install: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut installed = self
            .installed
            .lock()
            .map_err(|_| io::Error::other("Ctrl-C setup poisoned"))?;
        self.flag
            .store(std::ptr::from_ref(flag).cast_mut(), Ordering::Release);
        if !*installed {
            if let Err(err) = install() {
                self.flag.store(std::ptr::null_mut(), Ordering::Release);
                return Err(err);
            }
            *installed = true;
        }
        Ok(())
    }

    #[cfg(any(windows, target_os = "linux", test))]
    fn interrupt(&self) {
        // SAFETY: Only static atomic flags are published. No lock or allocation
        // is allowed here, even if the signal interrupts registration itself.
        if let Some(flag) = unsafe { self.flag.load(Ordering::Acquire).as_ref() } {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

static CTRL_C: CtrlC = CtrlC::new();

/// Install one process-wide handler. Later calls replace the destination.
/// An interrupt racing replacement can still signal the previous static flag.
pub fn install_ctrl_c_flag(flag: &'static AtomicBool) -> io::Result<()> {
    CTRL_C.register(flag, install_handler)
}

#[cfg(test)]
#[test]
fn ctrl_c_retries_failed_setup_and_redirects_without_reinstalling() {
    static FIRST: AtomicBool = AtomicBool::new(false);
    static SECOND: AtomicBool = AtomicBool::new(false);
    let state = CtrlC::new();
    assert!(
        state
            .register(&FIRST, || Err(io::Error::other("injected failure")))
            .is_err()
    );
    state.interrupt();
    assert!(!FIRST.load(Ordering::Relaxed));
    state
        .register(&FIRST, || {
            state.interrupt();
            Ok(())
        })
        .unwrap();
    assert!(FIRST.swap(false, Ordering::Relaxed));
    state
        .register(&SECOND, || panic!("duplicate handler"))
        .unwrap();
    state.interrupt();
    assert!(!FIRST.load(Ordering::Relaxed));
    assert!(SECOND.load(Ordering::Relaxed));
}

#[cfg(not(any(windows, target_os = "linux")))]
fn install_handler() -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Ctrl-C handler"))
}

#[cfg(windows)]
fn install_handler() -> io::Result<()> {
    use windows_sys::Win32::System::Console::{CTRL_C_EVENT, SetConsoleCtrlHandler};
    unsafe extern "system" fn interrupt(event: u32) -> i32 {
        if event != CTRL_C_EVENT {
            return 0;
        }
        CTRL_C.interrupt();
        1
    }
    // SAFETY: The callback lives until process exit and only sets a static atomic.
    if unsafe { SetConsoleCtrlHandler(Some(interrupt), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_handler() -> io::Result<()> {
    // SAFETY: Linux LP64 signal handlers and SIG_* sentinels are pointer-sized.
    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }
    extern "C" fn interrupt(_: i32) {
        CTRL_C.interrupt();
    }
    // SAFETY: Linux SIGINT is 2. The static handler only performs a lock-free
    // atomic store. SIG_ERR is all ones, and the old handler is never called.
    if unsafe { signal(2, interrupt as *const () as usize) } == usize::MAX {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub use raw::RawConsole;

#[cfg(all(windows, target_arch = "x86_64"))]
mod raw {
    use super::{AtomicBool, Ordering, io};
    use std::{
        sync::Arc,
        thread::{self, JoinHandle},
        time::Duration,
    };
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
        GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputA,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };

    /// Resolves `(saved_in_mode, saved_out_mode)` only after stdin is confirmed to be a console and
    /// mutated; stdout is never touched if stdin is redirected or fails to enter raw mode.
    fn enter_modes(
        get_in: impl FnOnce() -> Option<u32>,
        set_in: impl FnOnce(u32) -> bool,
        get_out: impl FnOnce() -> Option<u32>,
        set_out: impl FnOnce(u32) -> bool,
    ) -> Option<(u32, Option<u32>)> {
        let in_mode = get_in()?;
        let raw = (in_mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
            | ENABLE_VIRTUAL_TERMINAL_INPUT;
        if !set_in(raw) {
            return None;
        }
        let saved_out =
            get_out().filter(|&out_mode| set_out(out_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING));
        Some((in_mode, saved_out))
    }

    /// Restores original Windows console input/output modes on drop.
    pub struct RawConsole {
        in_handle: HANDLE,
        out_handle: HANDLE,
        saved_in_mode: u32,
        saved_out_mode: Option<u32>,
    }

    impl RawConsole {
        /// Enters raw interactive console mode when stdin is a console handle.
        ///
        /// Guarantees stdout mode is never mutated unless stdin is already in raw mode and owned by
        /// the returned RAII guard.
        pub fn try_enter() -> Option<Self> {
            // SAFETY: `GetStdHandle` returns process standard handles without transferring ownership.
            let in_handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
            // SAFETY: `GetStdHandle` returns process standard handles without transferring ownership.
            let out_handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
            if in_handle.is_null() || in_handle == INVALID_HANDLE_VALUE {
                return None;
            }
            let get_mode = |h: HANDLE| {
                if h.is_null() || h == INVALID_HANDLE_VALUE {
                    return None;
                }
                let mut mode = 0u32;
                // SAFETY: `h` is validated non-null/non-invalid and `mode` is valid stack storage.
                (unsafe { GetConsoleMode(h, &mut mode) } != 0).then_some(mode)
            };
            let set_mode = |h: HANDLE, mode: u32| {
                // SAFETY: `h` was returned by `GetStdHandle` and verified via `GetConsoleMode`.
                unsafe { SetConsoleMode(h, mode) != 0 }
            };
            let (saved_in, saved_out) = enter_modes(
                || get_mode(in_handle),
                |raw| set_mode(in_handle, raw),
                || get_mode(out_handle),
                |vt| set_mode(out_handle, vt),
            )?;
            Some(Self {
                in_handle,
                out_handle,
                saved_in_mode: saved_in,
                saved_out_mode: saved_out,
            })
        }

        /// Delivers nonzero key-down bytes, including repeats, until stopped or
        /// the callback returns false. Join the pump before dropping the guard.
        pub fn spawn_key_pump(
            &self,
            stop: Arc<AtomicBool>,
            mut on_byte: impl FnMut(u8) -> bool + Send + 'static,
        ) -> io::Result<JoinHandle<()>> {
            let handle_addr = self.in_handle as usize;
            thread::Builder::new()
                .name("boot-console".into())
                .spawn(move || {
                    let handle = handle_addr as HANDLE;
                    while !stop.load(Ordering::Acquire) {
                        let mut count = 0u32;
                        // SAFETY: `handle` is the process stdin console handle alive for the guard scope.
                        if unsafe { GetNumberOfConsoleInputEvents(handle, &mut count) } == 0 {
                            eprintln!("console input query failed: {}", io::Error::last_os_error());
                            break;
                        }
                        if count == 0 {
                            thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        let mut rec = INPUT_RECORD::default();
                        let mut read = 0u32;
                        // SAFETY: `rec` and `read` are valid writable stack locations for 1 record.
                        if unsafe { ReadConsoleInputA(handle, &mut rec, 1, &mut read) } == 0 {
                            eprintln!("console input read failed: {}", io::Error::last_os_error());
                            break;
                        }
                        if read == 0 {
                            break;
                        }
                        if rec.EventType == KEY_EVENT as u16 {
                            // SAFETY: `EventType == KEY_EVENT` selects the `KeyEvent` union field.
                            let key = unsafe { rec.Event.KeyEvent };
                            if key.bKeyDown != 0 {
                                // SAFETY: `ReadConsoleInputA` populates `AsciiChar` in `uChar`.
                                let ch = unsafe { key.uChar.AsciiChar } as u8;
                                if ch != 0 {
                                    let repeat = key.wRepeatCount.max(1);
                                    for _ in 0..repeat {
                                        if !on_byte(ch) {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                })
        }
    }

    impl Drop for RawConsole {
        fn drop(&mut self) {
            // SAFETY: Restore only modes successfully changed by this guard.
            if unsafe { SetConsoleMode(self.in_handle, self.saved_in_mode) } == 0 {
                eprintln!("restore stdin mode failed: {}", io::Error::last_os_error());
            }
            if let Some(mode) = self.saved_out_mode {
                // SAFETY: The borrowed stdout handle belongs to the same console.
                if unsafe { SetConsoleMode(self.out_handle, mode) } == 0 {
                    eprintln!("restore stdout mode failed: {}", io::Error::last_os_error());
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::Cell;

        #[test]
        fn enter_modes_leaves_stdout_untouched_when_stdin_fails() {
            let out_touched = Cell::new(false);
            let touch_get = || {
                out_touched.set(true);
                Some(7)
            };
            let touch_set = |_| {
                out_touched.set(true);
                true
            };
            let res = enter_modes(
                || None,
                |_| panic!("set_in must not run"),
                touch_get,
                touch_set,
            );
            assert!(res.is_none());
            assert!(!out_touched.get());

            let res = enter_modes(|| Some(3), |_| false, touch_get, touch_set);
            assert!(res.is_none());
            assert!(!out_touched.get());

            let res = enter_modes(|| Some(3), |_| true, || Some(7), |_| false);
            assert_eq!(res, Some((3, None)));

            let res = enter_modes(|| Some(3), |_| true, || Some(7), |_| true);
            assert_eq!(res, Some((3, Some(7))));
        }
    }
}
