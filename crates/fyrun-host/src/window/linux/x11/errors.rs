//! Xlib invokes handlers synchronously on the thread operating the display.
//! Each window owns its display on one thread. Pin the process-wide callback ABI.
use super::{Api, Handle};
use std::cell::Cell;
use std::io;
use std::sync::OnceLock;

pub(super) type ErrorHandler = extern "C" fn(Handle, Handle) -> i32;
pub(super) type IoHandler = extern "C" fn(Handle) -> i32;
pub(super) type ExitHandler = extern "C" fn(Handle, Handle);

thread_local! {
    static FAILED: Cell<bool> = const { Cell::new(false) };
}

extern "C" fn protocol(_: Handle, _: Handle) -> i32 {
    FAILED.set(true);
    0
}

extern "C" fn io_error(_: Handle) -> i32 {
    FAILED.set(true);
    0
}

pub(super) extern "C" fn io_exit(_: Handle, _: Handle) {
    FAILED.set(true);
}

pub(super) fn failed() -> bool {
    FAILED.get()
}

// Xlib handler slots are global. Keep them installed through the final
// XCloseDisplay, then restore the embedding process's previous callbacks.
struct Handlers {
    users: usize,
    error: Option<ErrorHandler>,
    io: Option<IoHandler>,
}

static HANDLERS: std::sync::Mutex<Handlers> = std::sync::Mutex::new(Handlers {
    users: 0,
    error: None,
    io: None,
});
pub(super) struct Guard(pub &'static Api);

pub(super) fn install() -> io::Result<Guard> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    FAILED.set(false);
    let api = API
        .get_or_init(|| {
            let api = Api::load().map_err(|e| e.to_string())?;
            // SAFETY: Once, before any display operation.
            if unsafe { (api.init)() } == 0 {
                return Err("XInitThreads failed".into());
            }
            Ok(api)
        })
        .as_ref()
        .map_err(|e| io::Error::other(e.clone()))?;
    let mut handlers = HANDLERS.lock().unwrap_or_else(|e| e.into_inner());
    if handlers.users == 0 {
        // SAFETY: Static ABI-compatible callbacks never call Xlib or take this lock.
        unsafe {
            handlers.error = (api.set_error)(Some(protocol));
            handlers.io = (api.set_io)(Some(io_error));
        }
    }
    handlers.users += 1;
    Ok(Guard(api))
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut handlers = HANDLERS.lock().unwrap_or_else(|e| e.into_inner());
        handlers.users -= 1;
        if handlers.users == 0 {
            // SAFETY: Restore the functions returned by these exact setters.
            unsafe {
                (self.0.set_error)(handlers.error.take());
                (self.0.set_io)(handlers.io.take());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null_mut;

    #[test]
    fn protocol_and_io_callbacks_return_and_only_mark_the_owning_thread() {
        for event in 0..3 {
            FAILED.set(false);
            match event {
                0 => assert_eq!(protocol(null_mut(), null_mut()), 0),
                1 => assert_eq!(io_error(null_mut()), 0),
                _ => io_exit(null_mut(), null_mut()),
            }
            assert!(failed());
            assert!(!std::thread::spawn(failed).join().unwrap());
        }
        FAILED.set(false);
    }
}
