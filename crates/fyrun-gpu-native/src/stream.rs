//! Synchronous C snapshot callbacks borrow the stream only for the native call.
use crate::{Result, abi::*, device, guarded};
use std::{
    ffi::c_char,
    io::{Read, Write},
};

pub fn status(code: Status, why: &[u8]) -> Result<()> {
    let label = match code {
        RVG_OK => return Ok(()),
        RVG_ERR_INVALID_ARGUMENT => "invalid argument",
        RVG_ERR_METAL => "Metal",
        RVG_ERR_GPU => "GPU work failed",
        RVG_ERR_HOST_RESOURCES => "host resources",
        _ => "unknown status",
    };
    let reason = why.split(|b| *b == 0).next().unwrap_or_default();
    Err(device(format!(
        "reims_vgpu {label} ({code}) {}",
        String::from_utf8_lossy(reason)
    )))
}
pub(super) fn explain(call: impl FnOnce(*mut c_char, usize) -> Status) -> Result<()> {
    let mut why = [0u8; RVG_WHY_LENGTH];
    status(call(why.as_mut_ptr().cast(), why.len()), &why)
}
struct Stream<T> {
    io: T,
    error: Option<String>,
}
impl<T> Stream<T> {
    fn run(io: T, call: impl FnOnce(Handle, *mut c_char, usize) -> Status) -> Result<()> {
        let mut stream = Self { io, error: None };
        let result = explain(|why, n| call((&raw mut stream).cast(), why, n));
        match stream.error {
            Some(err) => Err(device(format!("GPU snapshot I/O: {err}"))),
            None => result,
        }
    }
    fn transfer(&mut self, f: impl FnOnce(&mut T) -> std::io::Result<()>) -> bool {
        if self.error.is_some() {
            return false;
        }
        match guarded(None, || Some(f(&mut self.io).map_err(|e| e.to_string()))) {
            Some(Ok(())) => return true,
            Some(Err(e)) => self.error = Some(e),
            None => self.error = Some("stream panicked".into()),
        }
        false
    }
}
unsafe extern "C" fn write(ctx: Handle, p: *const u8, n: usize) -> bool {
    guarded(false, || {
        if ctx.is_null() || n > isize::MAX as usize || (n != 0 && p.is_null()) {
            return false;
        }
        // SAFETY: save passes this aligned Stream exclusively on the calling thread.
        let s = unsafe { &mut *ctx.cast::<Stream<&mut dyn Write>>() };
        let data = if n == 0 {
            &[]
        } else {
            // SAFETY: The library lends n initialized bytes through this call only.
            unsafe { std::slice::from_raw_parts(p, n) }
        };
        s.transfer(|w| w.write_all(data))
    })
}
unsafe extern "C" fn read(ctx: Handle, p: *mut u8, n: usize) -> bool {
    guarded(false, || {
        if ctx.is_null() || n > isize::MAX as usize || (n != 0 && p.is_null()) {
            return false;
        }
        // SAFETY: load passes this aligned Stream exclusively on the calling thread.
        let s = unsafe { &mut *ctx.cast::<Stream<&mut dyn Read>>() };
        s.transfer(|r| {
            // A safe Read implementation must never see uninitialized native bytes.
            let mut buf = [0; 16384];
            let mut pos = 0;
            while pos < n {
                let len = (n - pos).min(buf.len());
                r.read_exact(&mut buf[..len])?;
                // SAFETY: C supplies n writable bytes disjoint from this stack buffer.
                unsafe { p.add(pos).copy_from_nonoverlapping(buf.as_ptr(), len) };
                pos += len;
            }
            Ok(())
        })
    })
}
pub(super) fn save<C>(api: &GraphicsApi<C>, h: Handle, w: &mut dyn Write) -> Result<()> {
    // SAFETY: Backend owns h. Stream and reason buffer live through this
    // synchronous call and the C library does not retain either.
    Stream::run(w, |ctx, why, n| unsafe {
        (api.snapshot_save)(h, write, ctx, why, n)
    })
}
pub(super) fn load<C>(api: &GraphicsApi<C>, h: Handle, r: &mut dyn Read) -> Result<()> {
    // SAFETY: Same lifetime and exclusive synchronous borrowing as save.
    Stream::run(r, |ctx, why, n| unsafe {
        (api.snapshot_load)(h, read, ctx, why, n)
    })
}
