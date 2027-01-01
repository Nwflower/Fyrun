use super::super::engine::AudioDevice;
use super::super::recovery::{Endpoint, Fault};
use super::super::ring::CaptureRing;
use super::super::{HostAudioDirection as Direction, HostAudioFormat as Format, HostAudioStats};
use super::com::{Capture, Client, ComApartment, ComPtr, IID_CAPTURE, IID_RENDER, Render, check};
use fyrun_types::VmmError;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};
use windows_sys::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_S_BUFFER_EMPTY, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eCapture, eRender,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::core::GUID;

enum Service {
    Output(ComPtr<Render>),
    Input(ComPtr<Capture>),
}

// Field order releases the service before its client and both before CoUninitialize.
pub(in crate::audio) struct WasapiDevice {
    endpoint: Endpoint<Session>,
    apartment: ComApartment,
    direction: Direction,
    format: Format,
    last_silence: Instant,
}

struct Session {
    id: Vec<u16>,
    next_check: Instant,
    service: Service,
    client: ComPtr<Client>,
    frame: usize,
    capacity: u32,
    running: bool,
}

fn wave(format: Format) -> WAVEFORMATEXTENSIBLE {
    let align = format.frame_bytes() as u16;
    let bits = u16::from(format.bits_per_sample);
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: 0xfffe, // WAVE_FORMAT_EXTENSIBLE (mmreg.h)
            nChannels: format.channels.into(),
            nSamplesPerSec: format.sample_rate_hz,
            nAvgBytesPerSec: format.sample_rate_hz * u32::from(align),
            nBlockAlign: align,
            wBitsPerSample: bits,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: bits,
        },
        dwChannelMask: if format.channels == 1 { 4 } else { 3 }, // center or front L/R
        SubFormat: if format.bits_per_sample == 32 {
            // VirtIO-Sound 32-bit PCM is IEEE binary32 float (KSDATAFORMAT_SUBTYPE_IEEE_FLOAT).
            GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71)
        } else {
            // 16-bit PCM is signed integer little-endian (KSDATAFORMAT_SUBTYPE_PCM).
            GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71)
        },
    }
}

fn initialize_shared<T>(
    support: i32,
    mut client: T,
    activate: impl FnOnce() -> Result<T, Fault>,
    mut init: impl FnMut(&T, u32) -> i32,
) -> Result<T, Fault> {
    if support == S_OK {
        match check("IAudioClient::Initialize", init(&client, 0)) {
            Ok(()) => return Ok(client),
            Err(e @ Fault::Lost(_)) => return Err(e),
            // Some virtual endpoints advertise direct support but reject Initialize.
            // A failed Initialize can leave the original client unusable.
            Err(Fault::Fatal(_)) => {
                drop(client);
                client = activate()?;
            }
        }
    }
    let conversion = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    check(
        "IAudioClient::Initialize (conversion)",
        init(&client, conversion),
    )?;
    Ok(client)
}

fn initialize(
    endpoint: &ComPtr<super::com::Endpoint>,
    format: Format,
) -> Result<(ComPtr<Client>, u32), Fault> {
    let client = endpoint.activate()?;
    let wave = wave(format);
    let pcm = (&raw const wave).cast::<WAVEFORMATEX>();
    let mode = AUDCLNT_SHAREMODE_SHARED;
    let mut closest = null_mut();
    // SAFETY: pcm points to the full packed descriptor. Free any COM-allocated suggestion.
    let support = unsafe {
        let hr = (client.vt().supported)(client.raw(), mode, pcm, &mut closest);
        CoTaskMemFree(closest.cast());
        hr
    };
    if !matches!(support, S_OK | S_FALSE | AUDCLNT_E_UNSUPPORTED_FORMAT) {
        check("IsFormatSupported", support)?;
    }
    let init = |c: &ComPtr<Client>, flags| {
        // SAFETY: Fresh client, live descriptor, 50 ms shared buffer and default session.
        unsafe { (c.vt().initialize)(c.raw(), mode, flags, 500_000, 0, pcm, null()) }
    };
    let client = initialize_shared(support, client, || endpoint.activate(), init)?;
    let mut capacity = 0;
    // SAFETY: Client initialized successfully, capacity is a writable frame count.
    unsafe {
        check(
            "GetBufferSize",
            (client.vt().buffer_size)(client.raw(), &mut capacity),
        )?;
    }
    if capacity == 0 {
        return Err(VmmError::Device("empty WASAPI endpoint buffer".into()).into());
    }
    Ok((client, capacity))
}

impl WasapiDevice {
    pub(in crate::audio) fn open(direction: Direction, format: Format) -> Result<Self, VmmError> {
        let apartment = ComApartment::init()?;
        let endpoint = match Session::open(&apartment, direction, format) {
            Ok(session) => Endpoint::new(session),
            Err(Fault::Lost(e)) => {
                eprintln!("audio endpoint unavailable on open: {e}");
                Endpoint::lost()
            }
            Err(Fault::Fatal(e)) => return Err(e),
        };
        Ok(Self {
            endpoint,
            apartment,
            direction,
            format,
            last_silence: Instant::now(),
        })
    }

    fn run<R>(
        &mut self,
        transfer: impl FnOnce(&mut Session) -> Result<R, Fault>,
    ) -> Result<Option<R>, VmmError> {
        let now = Instant::now();
        let (apartment, direction, format) = (&self.apartment, self.direction, self.format);
        self.endpoint.run(
            now,
            || Session::open(apartment, direction, format),
            |session| {
                if now >= session.next_check {
                    session.next_check = now + Duration::from_secs(2);
                    let id = apartment
                        .enumerator()?
                        .default_device(flow(direction))?
                        .id()?;
                    if id != session.id {
                        return Err(Fault::Lost(VmmError::Device(
                            "WASAPI default device changed".into(),
                        )));
                    }
                }
                transfer(session)
            },
        )
    }
}

fn flow(direction: Direction) -> i32 {
    match direction {
        Direction::Output => eRender,
        Direction::Input => eCapture,
    }
}

impl Session {
    fn open(apartment: &ComApartment, direction: Direction, format: Format) -> Result<Self, Fault> {
        let iid = match direction {
            Direction::Output => IID_RENDER,
            Direction::Input => IID_CAPTURE,
        };
        let endpoint = apartment.enumerator()?.default_device(flow(direction))?;
        let id = endpoint.id()?;
        let (client, capacity) = initialize(&endpoint, format)?;
        let mut out = null_mut();
        // SAFETY: Initialized endpoint and service IID match the direction and vtable type.
        let service = unsafe {
            check(
                "GetService",
                (client.vt().service)(client.raw(), &iid, &mut out),
            )?;
            match direction {
                Direction::Output => Service::Output(ComPtr::owned(out)?),
                Direction::Input => Service::Input(ComPtr::owned(out)?),
            }
        };
        // SAFETY: Client is initialized, stopped and owned by this thread.
        check("IAudioClient::Start", unsafe {
            (client.vt().start)(client.raw())
        })?;
        Ok(Self {
            service,
            client,
            id,
            next_check: Instant::now() + Duration::from_secs(2),
            frame: format.frame_bytes(),
            capacity,
            running: true,
        })
    }
}

impl CaptureRing {
    /// For non-silent packets the caller must hold a WASAPI borrow of `bytes` readable bytes.
    pub(crate) unsafe fn append_wasapi(
        &mut self,
        ptr: *const u8,
        bytes: usize,
        flags: u32,
        stats: &mut HostAudioStats,
    ) -> bool {
        if flags & AUDCLNT_BUFFERFLAGS_SILENT as u32 != 0 {
            self.silence(bytes, stats);
        } else if ptr.is_null() {
            return false;
        } else {
            // SAFETY: The caller keeps the non-silent packet alive through this copy.
            self.push(unsafe { std::slice::from_raw_parts(ptr, bytes) }, stats);
        }
        if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY as u32 != 0 {
            stats.capture_discontinuities = stats.capture_discontinuities.saturating_add(1);
        }
        true
    }
}

impl Session {
    fn write(&mut self, pcm: &[u8]) -> Result<usize, Fault> {
        let Service::Output(render) = &self.service else {
            return Err(VmmError::Device("missing render service".into()).into());
        };
        let mut padding = 0;
        // SAFETY: The started client owns the endpoint, padding is writable.
        check("GetCurrentPadding", unsafe {
            (self.client.vt().padding)(self.client.raw(), &mut padding)
        })?;
        let space = self
            .capacity
            .checked_sub(padding)
            .ok_or_else(|| VmmError::Device("invalid WASAPI padding".into()))?;
        let frames = (pcm.len() / self.frame).min(space as usize) as u32;
        if frames == 0 {
            return Ok(0);
        }
        let mut ptr = null_mut();
        // SAFETY: Request fits available frames. Exactly one release follows a successful get.
        unsafe {
            check(
                "render GetBuffer",
                (render.vt().get)(render.raw(), frames, &mut ptr),
            )?;
            if ptr.is_null() {
                check(
                    "discard render buffer",
                    (render.vt().release)(render.raw(), 0, 0),
                )?;
                return Err(VmmError::Device("null WASAPI render buffer".into()).into());
            }
            // The private PCM copy cannot overlap the writable endpoint buffer.
            copy_nonoverlapping(pcm.as_ptr(), ptr, frames as usize * self.frame);
            check(
                "render ReleaseBuffer",
                (render.vt().release)(render.raw(), frames, 0),
            )?;
        }
        Ok(frames as usize)
    }

    fn capture(
        &mut self,
        ring: &mut CaptureRing,
        stats: &mut HostAudioStats,
    ) -> Result<bool, Fault> {
        let Service::Input(capture) = &self.service else {
            return Err(VmmError::Device("missing capture service".into()).into());
        };
        let raw = capture.raw();
        let vt = capture.vt();
        let mut next = 0;
        // SAFETY: Shared-mode capture service, writable packet size.
        check("GetNextPacketSize", unsafe { (vt.next)(raw, &mut next) })?;
        if next == 0 {
            return Ok(false);
        }
        let (mut ptr, mut frames, mut flags) = (null_mut(), 0, 0);
        // SAFETY: Valid output slots, no outstanding packet, optional timestamps omitted.
        let hr = unsafe {
            (vt.get)(
                raw,
                &mut ptr,
                &mut frames,
                &mut flags,
                null_mut(),
                null_mut(),
            )
        };
        if hr == AUDCLNT_S_BUFFER_EMPTY {
            return Ok(false);
        }
        check("capture GetBuffer", hr)?;
        let valid = frames > 0 && frames <= self.capacity
            // SAFETY: GetBuffer lends this packet until the following ReleaseBuffer.
            && unsafe { ring.append_wasapi(ptr, frames as usize * self.frame, flags, stats) };
        // SAFETY: Consume this packet in full on the acquiring thread, or discard the borrow.
        check("capture ReleaseBuffer", unsafe {
            (vt.release)(raw, if valid { frames } else { 0 })
        })?;
        if !valid {
            return Err(VmmError::Device("invalid WASAPI capture packet".into()).into());
        }
        Ok(true)
    }

    fn close(&mut self) -> Result<(), VmmError> {
        if std::mem::take(&mut self.running) {
            // SAFETY: Stop once while the client, service and apartment are still alive.
            if let Err(Fault::Fatal(e)) = check("IAudioClient::Stop", unsafe {
                (self.client.vt().stop)(self.client.raw())
            }) {
                return Err(e);
            }
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            eprintln!("WASAPI cleanup: {e}");
        }
    }
}

impl AudioDevice for WasapiDevice {
    fn write(&mut self, pcm: &[u8]) -> Result<usize, VmmError> {
        Ok(self
            .run(|s| s.write(pcm))?
            .unwrap_or(pcm.len() / self.format.frame_bytes()))
    }
    fn capture(
        &mut self,
        ring: &mut CaptureRing,
        stats: &mut HostAudioStats,
    ) -> Result<bool, VmmError> {
        if let Some(got) = self.run(|s| s.capture(ring, stats))? {
            self.last_silence = Instant::now();
            return Ok(got);
        }
        let now = Instant::now();
        let elapsed_ns = now.saturating_duration_since(self.last_silence).as_nanos();
        let rate = u128::from(self.format.sample_rate_hz);
        let max_frames = (self.format.sample_rate_hz / 10).max(1) as usize;
        let frames = ((elapsed_ns * rate) / 1_000_000_000).min(max_frames as u128) as usize;
        if frames == 0 {
            return Ok(false);
        }
        self.last_silence = now;
        ring.silence(frames * self.format.frame_bytes(), stats);
        Ok(true)
    }
    fn close(&mut self) -> Result<(), VmmError> {
        if let Some(mut session) = self.endpoint.current.take() {
            session.close()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Media::Audio::AUDCLNT_E_DEVICE_INVALIDATED;

    #[test]
    fn false_positive_pcm_support_reactivates_before_conversion() {
        let mut attempts = Vec::new();
        let result = initialize_shared(
            S_OK,
            1,
            || Ok(2),
            |client, flags| {
                attempts.push((*client, flags));
                if *client == 1 {
                    AUDCLNT_E_UNSUPPORTED_FORMAT
                } else {
                    S_OK
                }
            },
        )
        .unwrap();
        assert_eq!(result, 2);
        assert_eq!(
            attempts,
            [
                (1, 0),
                (
                    2,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                )
            ]
        );
        assert!(matches!(
            initialize_shared(S_OK, 1, || Ok(2), |_, _| AUDCLNT_E_DEVICE_INVALIDATED),
            Err(Fault::Lost(_))
        ));
    }

    #[test]
    fn wave_subformat_selects_pcm_for_s16_and_ieee_float_for_f32() {
        let s16 = wave(Format {
            sample_rate_hz: 48000,
            channels: 2,
            bits_per_sample: 16,
        });
        let f32_fmt = wave(Format {
            sample_rate_hz: 48000,
            channels: 2,
            bits_per_sample: 32,
        });
        let s16_sub = s16.SubFormat;
        let f32_sub = f32_fmt.SubFormat;
        let pcm_guid = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
        let float_guid = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
        assert_eq!(s16_sub.data1, pcm_guid.data1);
        assert_eq!(f32_sub.data1, float_guid.data1);
    }
}
