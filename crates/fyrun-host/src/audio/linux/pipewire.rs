//! PipeWire thread loop and RT callback. Never block, allocate or log on the data thread.
use super::super::recovery::{Endpoint, Fault};
use super::pcm_queue::PcmQueue;
use super::pipewire_abi::{Api, Buffer, Events, Handle};
use super::spa_pod::{FormatPod, raw_audio};
use super::stream_format;
use super::{
    AudioDevice, CaptureRing, HostAudioDirection as Direction, HostAudioFormat as Format,
    HostAudioStats,
};
use crate::audio::ring::CAPTURE_FRAMES;
use fyrun_types::VmmError;
use std::ffi::{c_char, c_void};
use std::ptr::null_mut;
use std::sync::{
    Arc,
    atomic::{
        AtomicBool, AtomicI32, AtomicPtr, AtomicU64,
        Ordering::{AcqRel, Acquire, Release},
    },
};
use std::time::{Duration, Instant};

struct Context {
    api: &'static Api,
    stream: AtomicPtr<c_void>,
    state: AtomicI32,
    offered: FormatPod,
    negotiated: AtomicBool,
    fault: AtomicI32,
    overruns: AtomicU64,
    queue: PcmQueue,
    direction: Direction,
}

static EVENTS: Events = Events {
    version: 0,
    destroy: 0,
    state_changed,
    control_io: [0; 2],
    param_changed,
    buffers: [0; 2],
    process,
    reserved: [0; 4],
};

// SAFETY: Registration supplies a shared Arc allocation retained until stream destruction.
unsafe extern "C" fn state_changed(data: Handle, old: i32, state: i32, _error: *const c_char) {
    // SAFETY: The worker owns this Arc through loop shutdown.
    let ctx = unsafe { &*data.cast::<Context>() };
    if stream_format::disconnected(old, state) {
        ctx.fault.store(-107, Release); // disconnected
    }
    ctx.state.store(state, Release);
}

// SAFETY: PipeWire owns this complete SPA pod through callback return.
unsafe extern "C" fn param_changed(data: Handle, id: u32, param: *const u32) {
    if id != 4 {
        return;
    } // SPA_PARAM_Format
    // SAFETY: Listener data is retained until the loop has stopped.
    let ctx = unsafe { &*data.cast::<Context>() };
    ctx.negotiated.store(false, Release);
    if param.is_null() {
        return;
    }
    // SAFETY: The first word is the pod body length, excluding its 8-byte header.
    let size = unsafe { param.read() } as usize;
    if size <= 65536 && size.is_multiple_of(4) {
        // SAFETY: A SPA pod is 8-byte aligned, with the declared number of body bytes.
        let words = unsafe { std::slice::from_raw_parts(param, 2 + size / 4) };
        if stream_format::matches(words, &ctx.offered.0) {
            ctx.negotiated.store(true, Release);
            return;
        }
    }
    ctx.fault.store(-22, Release);
}

// SAFETY: Only registered on our stream, with the same lifetime as state_changed.
unsafe extern "C" fn process(data: Handle) {
    // SAFETY: Context is stable and shared. The only mutable state is atomic.
    let ctx = unsafe { &*data.cast::<Context>() };
    let stream = ctx.stream.load(Acquire);
    if stream.is_null() {
        return;
    }
    // SAFETY: pw_stream_dequeue_buffer transfers temporary exclusive use, until queue_buffer.
    unsafe {
        let raw = (ctx.api.dequeue)(stream);
        let Some(buffer) = raw.as_mut() else { return };
        if !ctx.negotiated.load(Acquire) || !transfer(ctx, buffer) {
            if ctx.direction == Direction::Output {
                buffer.size = 0;
                if let Some(spa) = buffer.spa.as_ref()
                    && spa.n_datas > 0
                    && let Some(plane) = spa.datas.as_ref()
                    && let Some(chunk) = plane.chunk.as_mut()
                {
                    chunk.size = 0;
                }
            } else {
                ctx.overruns.fetch_add(1, Release);
            }
        }
        let rc = (ctx.api.queue)(stream, raw);
        if rc < 0 {
            ctx.fault.store(rc, Release);
        }
    }
}

// SAFETY: Called only on a dequeued MAP_BUFFERS packet before returning it to PipeWire.
unsafe fn transfer(ctx: &Context, buffer: &mut Buffer) -> bool {
    // SAFETY: A negotiated interleaved packet has exactly one mapped plane and chunk.
    let (plane, chunk) = unsafe {
        let Some(spa) = buffer.spa.as_ref() else {
            return false;
        };
        if spa.n_datas != 1 {
            return false;
        }
        let Some(plane) = spa.datas.as_ref() else {
            return false;
        };
        let Some(chunk) = plane.chunk.as_mut() else {
            return false;
        };
        (plane, chunk)
    };
    let frame = ctx.queue.frame;
    let cap = plane.maxsize as usize;
    if plane.data.is_null() || cap < frame {
        return false;
    }
    match ctx.direction {
        Direction::Output => {
            let frames = if buffer.requested == 0 {
                cap / frame
            } else {
                (buffer.requested as usize).min(cap / frame)
            };
            let len = frames * frame;
            // SAFETY: Exclusive mapped plane of at least len bytes. Playback writes
            // each byte once, including any underrun tail, before handing it back.
            let pcm = unsafe { std::slice::from_raw_parts_mut(plane.data.cast(), len) };
            ctx.queue.playback(pcm);
            buffer.size = frames as u64;
            chunk.offset = 0;
            chunk.size = len as u32;
            chunk.stride = frame as i32;
            chunk.flags = 0;
        }
        Direction::Input => {
            let offset = chunk.offset as usize % cap;
            let len = chunk.size as usize;
            if len > cap
                || !len.is_multiple_of(frame)
                || (chunk.stride != 0 && chunk.stride != frame as i32)
            {
                return false;
            }
            let first = len.min(cap - offset);
            // SAFETY: Both initialized byte ranges lie in this mapped plane.
            // A wrap can split a single PCM frame at an arbitrary byte boundary.
            let accepted = unsafe {
                ctx.queue.push_wrapped(
                    std::slice::from_raw_parts(plane.data.add(offset), first),
                    std::slice::from_raw_parts(plane.data, len - first),
                )
            };
            if accepted * frame < len {
                ctx.overruns.fetch_add(1, Release);
            }
        }
    }
    true
}

pub(in crate::audio) struct Device {
    ctx: Arc<Context>,
    thread_loop: Handle,
    started: bool,
    connected: bool,
    deadline: Instant,
    packet: Vec<u8>,
}

fn check(op: &str, rc: i32) -> Result<(), VmmError> {
    if rc < 0 {
        return Err(VmmError::Device(format!("PipeWire {op}: {rc}")));
    }
    Ok(())
}

impl Device {
    fn start(direction: Direction, format: Format) -> Result<Self, VmmError> {
        let api = Api::get()?;
        let pod = raw_audio(
            format.sample_rate_hz,
            format.channels,
            format.bits_per_sample,
        )
        .ok_or_else(|| VmmError::InvalidConfig("PipeWire sample width".into()))?;
        let ctx = Arc::new(Context {
            api,
            stream: AtomicPtr::new(null_mut()),
            state: AtomicI32::new(0),
            offered: pod,
            negotiated: AtomicBool::new(false),
            fault: AtomicI32::new(0),
            overruns: AtomicU64::new(0),
            queue: PcmQueue::new(format.frame_bytes(), CAPTURE_FRAMES),
            direction,
        });
        // SAFETY: Name has static lifetime. Null properties request defaults.
        let thread_loop = unsafe { (api.new_loop)(c"reims-audio".as_ptr(), null_mut()) };
        if thread_loop.is_null() {
            return Err(VmmError::Device("pw_thread_loop_new failed".into()));
        }
        let mut device = Self {
            ctx,
            thread_loop,
            started: false,
            connected: false,
            deadline: Instant::now() + Duration::from_secs(2),
            packet: vec![0; 1024 * format.frame_bytes()],
        };
        // SAFETY: The loop is owned by device. Its lock excludes dispatch while we install
        // the static callbacks and publish the Arc-backed data pointer and stream.
        let rc = unsafe {
            check("loop start", (api.start)(thread_loop))?;
            device.started = true;
            let [k1, v1, k2, v2, k3, v3] =
                stream_format::properties(direction == Direction::Output);
            let props = (api.properties)(
                k1.as_ptr(),
                v1.as_ptr(),
                k2.as_ptr(),
                v2.as_ptr(),
                k3.as_ptr(),
                v3.as_ptr(),
                std::ptr::null::<c_char>(),
            );
            if props.is_null() {
                return Err(VmmError::Device("pw_properties_new failed".into()));
            }
            (api.lock)(thread_loop);
            // pw_stream_new_simple consumes the properties, even on failure.
            let stream = (api.new_stream)(
                (api.get_loop)(thread_loop),
                c"FyRun".as_ptr(),
                props,
                &EVENTS,
                Arc::as_ptr(&device.ctx).cast_mut().cast(),
            );
            device.ctx.stream.store(stream, Release);
            let rc = if stream.is_null() {
                -12
            } else {
                let param = std::ptr::from_ref(&device.ctx.offered).cast();
                let dir = if direction == Direction::Output { 1 } else { 0 };
                // AUTOCONNECT | MAP_BUFFERS | RT_PROCESS, any compatible target.
                (api.connect)(stream, dir, u32::MAX, 1 | 4 | 16, &param, 1)
            };
            (api.unlock)(thread_loop);
            rc
        };
        check("stream connect", rc)?;
        device.connected = true;
        Ok(device)
    }

    fn ready(&self) -> Result<bool, VmmError> {
        self.healthy()?;
        if self.ctx.state.load(Acquire) >= 2 {
            return Ok(true);
        }
        if Instant::now() >= self.deadline {
            return Err(VmmError::Device("PipeWire negotiation timeout".into()));
        }
        Ok(false)
    }

    fn healthy(&self) -> Result<(), VmmError> {
        check("stream callback", self.ctx.fault.load(Acquire))
    }
}

impl AudioDevice for Device {
    fn write(&mut self, pcm: &[u8]) -> Result<usize, VmmError> {
        self.healthy()?;
        Ok(self.ctx.queue.push(pcm))
    }

    fn capture(
        &mut self,
        ring: &mut CaptureRing,
        stats: &mut HostAudioStats,
    ) -> Result<bool, VmmError> {
        self.healthy()?;
        stats.capture_overruns = stats
            .capture_overruns
            .saturating_add(self.ctx.overruns.swap(0, AcqRel));
        let n = self.ctx.queue.pop(&mut self.packet) * self.ctx.queue.frame;
        if n != 0 {
            ring.push(&self.packet[..n], stats);
        }
        Ok(n != 0)
    }

    fn close(&mut self) -> Result<(), VmmError> {
        let thread_loop = std::mem::replace(&mut self.thread_loop, null_mut());
        if thread_loop.is_null() {
            return Ok(());
        }
        let api = self.ctx.api;
        let mut rc = 0;
        // SAFETY: Disconnect/destroy under the live loop lock, then stop outside it.
        // The Arc and function table remain valid until all callbacks have ceased.
        unsafe {
            if self.started {
                (api.lock)(thread_loop);
                let stream = self.ctx.stream.load(Acquire);
                if !stream.is_null() {
                    if self.connected && self.ctx.state.load(Acquire) > 0 {
                        rc = (api.disconnect)(stream);
                    }
                    (api.destroy_stream)(stream);
                    self.ctx.stream.store(null_mut(), Release);
                }
                (api.unlock)(thread_loop);
                (api.stop)(thread_loop);
            }
            (api.destroy_loop)(thread_loop);
        }
        check("stream disconnect", rc)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if let Err(err) = self.close() {
            eprintln!("PipeWire cleanup: {err}");
        }
    }
}

pub(in crate::audio) struct Stream {
    endpoint: Endpoint<Device>,
    direction: Direction,
    format: Format,
}

impl Stream {
    pub(super) fn open(direction: Direction, format: Format) -> Result<Self, VmmError> {
        let device = Device::start(direction, format)?;
        // Only initial open waits for negotiation so Linux can select ALSA.
        while !device.ready()? {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(Self {
            endpoint: Endpoint::new(direction, device),
            direction,
            format,
        })
    }
    fn run<R>(
        &mut self,
        op: impl FnOnce(&mut Device) -> Result<R, VmmError>,
    ) -> Result<Option<R>, VmmError> {
        self.endpoint
            .run(
                Instant::now(),
                || Device::start(self.direction, self.format).map_err(Fault::Lost),
                |device| {
                    if !device.ready().map_err(Fault::Lost)? {
                        return Ok(None);
                    }
                    op(device).map(Some).map_err(Fault::Lost)
                },
            )
            .map(Option::flatten)
    }
}

impl AudioDevice for Stream {
    fn write(&mut self, pcm: &[u8]) -> Result<usize, VmmError> {
        Ok(self
            .run(|d| d.write(pcm))?
            .unwrap_or(pcm.len() / self.format.frame_bytes()))
    }
    fn capture(
        &mut self,
        ring: &mut CaptureRing,
        stats: &mut HostAudioStats,
    ) -> Result<bool, VmmError> {
        Ok(self.run(|d| d.capture(ring, stats))?.unwrap_or(false))
    }
    fn close(&mut self) -> Result<(), VmmError> {
        if let Some(mut device) = self.endpoint.current.take() {
            device.close()?;
        }
        Ok(())
    }
}
