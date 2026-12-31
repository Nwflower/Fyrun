//! Linux x86_64 alsa-lib PCM ABI (alsa/pcm.h). The loader outlives every function pointer.
use super::super::{HostAudioDirection as Direction, HostAudioFormat as Format};
use crate::dylib::HostLibrary;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::ptr::{NonNull, null_mut};
use vmm_contracts::VmmError;

type Handle = *mut c_void;
const SND_PCM_NONBLOCK: c_int = 1;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
const SND_PCM_FORMAT_S16_LE: c_int = 2;
const SND_PCM_FORMAT_S32_LE: c_int = 10;
const EAGAIN: c_long = -11;
const EPIPE: c_long = -32;
const ESTRPIPE: c_long = -86;

struct Api {
    open: unsafe extern "C" fn(*mut Handle, *const c_char, c_int, c_int) -> c_int,
    set_params: unsafe extern "C" fn(Handle, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int,
    writei: unsafe extern "C" fn(Handle, *const c_void, c_ulong) -> c_long,
    readi: unsafe extern "C" fn(Handle, *mut c_void, c_ulong) -> c_long,
    recover: unsafe extern "C" fn(Handle, c_int, c_int) -> c_int,
    close: unsafe extern "C" fn(Handle) -> c_int,
    _library: HostLibrary,
}

impl Api {
    fn load() -> Result<Self, VmmError> {
        let library = HostLibrary::open("libasound.so.2")?;
        // SAFETY: Signatures match pcm.h, including signed/unsigned long frame counts.
        // The retained module prevents unloading while any of these symbols are used.
        unsafe {
            Ok(Self {
                open: library.symbol("snd_pcm_open")?,
                set_params: library.symbol("snd_pcm_set_params")?,
                writei: library.symbol("snd_pcm_writei")?,
                readi: library.symbol("snd_pcm_readi")?,
                recover: library.symbol("snd_pcm_recover")?,
                close: library.symbol("snd_pcm_close")?,
                _library: library,
            })
        }
    }
}

fn check(name: &str, code: c_long) -> Result<(), VmmError> {
    if code < 0 {
        return Err(VmmError::Device(format!("{name}: ALSA error {code}")));
    }
    Ok(())
}

pub(super) struct Pcm {
    api: Api,
    handle: Option<NonNull<c_void>>,
    frame: usize,
}

impl Pcm {
    pub(super) fn open(direction: Direction, format: Format) -> Result<Self, VmmError> {
        let api = Api::load()?;
        let stream = match direction {
            Direction::Output => 0,
            Direction::Input => 1,
        };
        let sample = match format.bits_per_sample {
            16 => SND_PCM_FORMAT_S16_LE,
            32 => SND_PCM_FORMAT_S32_LE,
            _ => return Err(VmmError::InvalidConfig("invalid ALSA sample width".into())),
        };
        let mut raw = null_mut();
        // SAFETY: Writable handle slot and static terminated default device name.
        let rc = unsafe { (api.open)(&mut raw, c"default".as_ptr(), stream, SND_PCM_NONBLOCK) };
        check("snd_pcm_open", rc.into())?;
        let handle =
            NonNull::new(raw).ok_or_else(|| VmmError::Device("null ALSA handle".into()))?;
        let pcm = Self {
            api,
            handle: Some(handle),
            frame: format.frame_bytes(),
        };
        // SAFETY: Live, newly opened PCM. The RAII owner closes it even on setup failure.
        let rc = unsafe {
            (pcm.api.set_params)(
                raw,
                sample,
                SND_PCM_ACCESS_RW_INTERLEAVED,
                format.channels.into(),
                format.sample_rate_hz,
                1,
                50_000,
            )
        };
        check("snd_pcm_set_params", rc.into())?;
        Ok(pcm)
    }

    fn transfer(
        &mut self,
        op: &str,
        mut call: impl FnMut(&Api, Handle) -> c_long,
    ) -> Result<(usize, bool), VmmError> {
        let raw = self
            .handle
            .ok_or_else(|| VmmError::Device("ALSA PCM closed".into()))?
            .as_ptr();
        let mut rc = call(&self.api, raw);
        let recovered = matches!(rc, EPIPE | ESTRPIPE);
        if recovered {
            // SAFETY: Recover the same live handle with its exact PCM error. Retry only once.
            let recovery = unsafe { (self.api.recover)(raw, rc as c_int, 1) };
            check("snd_pcm_recover", recovery.into())?;
            rc = call(&self.api, raw);
        }
        if rc == EAGAIN {
            return Ok((0, recovered));
        }
        check(op, rc)?;
        Ok((rc as usize, recovered))
    }

    pub(super) fn write(&mut self, pcm: &[u8]) -> Result<usize, VmmError> {
        let frames = (pcm.len() / self.frame) as c_ulong;
        self.transfer("snd_pcm_writei", |api, raw| {
            // SAFETY: The validated interleaved format fits this many full frames in pcm.
            unsafe { (api.writei)(raw, pcm.as_ptr().cast(), frames) }
        })
        .map(|(count, _)| count)
    }

    pub(super) fn read(&mut self, pcm: &mut [u8]) -> Result<(usize, bool), VmmError> {
        let frames = (pcm.len() / self.frame) as c_ulong;
        let (count, recovered) = self.transfer("snd_pcm_readi", |api, raw| {
            // SAFETY: The mutable slice exclusively holds at least frames complete PCM frames.
            unsafe { (api.readi)(raw, pcm.as_mut_ptr().cast(), frames) }
        })?;
        Ok((count * self.frame, recovered))
    }

    pub(super) fn close(&mut self) -> Result<(), VmmError> {
        if let Some(handle) = self.handle.take() {
            // SAFETY: Unique handle removed before close, with its originating library still live.
            let rc = unsafe { (self.api.close)(handle.as_ptr()) };
            check("snd_pcm_close", rc.into())?;
        }
        Ok(())
    }
}

impl Drop for Pcm {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            eprintln!("ALSA cleanup: {e}");
        }
    }
}
