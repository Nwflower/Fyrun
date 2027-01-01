//! RAM-backed XNU console. The host window timer is the scan clock.
use crate::platform::{Arm64Machine, BootVideo, gpu_window::NativeWindow, xnu_boot::invalid};
use fyrun_host::window::{
    FrameSnapshot, WindowConfig, WindowFrameSource, WindowInputSink, WindowOutcome, WindowThread,
};
use fyrun_types::{Gpa, GuestMemory, VmmError};
use std::io::Write;
use std::sync::{Arc, Mutex};

type Result<T> = std::result::Result<T, VmmError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootVideoDescriptor {
    pub gpa: u64,
    pub width: u32,
    pub height: u32,
    pub row_bytes: u64,
    pub scale: u32,
}

impl TryFrom<BootVideo> for BootVideoDescriptor {
    type Error = VmmError;

    fn try_from(video: BootVideo) -> Result<Self> {
        let scale = match video.depth {
            32 => 1,
            0x10020 => 2,
            _ => return Err(invalid("unsupported boot video depth or rotation")),
        };
        let desc = Self {
            gpa: video.base,
            width: video.width.try_into().map_err(|_| invalid("video width"))?,
            height: video
                .height
                .try_into()
                .map_err(|_| invalid("video height"))?,
            row_bytes: video.stride,
            scale,
        };
        desc.layout()?;
        Ok(desc)
    }
}

impl BootVideoDescriptor {
    fn layout(self) -> Result<(usize, usize, usize)> {
        let row = u64::from(self.width) * 4;
        if row == 0 || self.height == 0 || row > self.row_bytes || self.scale == 0 {
            return Err(invalid("invalid video dimensions or stride"));
        }
        let span = self
            .row_bytes
            .checked_mul(self.height.into())
            .filter(|&n| self.gpa.checked_add(n).is_some() && n <= isize::MAX as u64)
            .ok_or_else(|| invalid("video address overflow"))?;
        // Visible bytes and stride are both bounded by the checked span.
        Ok((row as usize, self.row_bytes as usize, span as usize))
    }

    /// Pack visible pixels only. The pin validates the entire mapping before allocation.
    pub fn read_bgra(self, memory: &dyn GuestMemory, out: &mut Vec<u8>) -> Result<()> {
        let (row, stride, span) = self.layout()?;
        let ram = memory.pin_range(Gpa(self.gpa), span)?;
        let len = row * self.height as usize;
        out.try_reserve_exact(len.saturating_sub(out.len()))
            .map_err(|e| VmmError::Device(e.to_string()))?;
        out.resize(len, 0);
        if row == stride {
            ram.read_atomic(0, out)?;
        } else {
            for (y, line) in out.chunks_exact_mut(row).enumerate() {
                ram.read_atomic(y * stride, line)?;
            }
        }
        for pixel in out.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        Ok(())
    }
}

pub fn snapshot_boot_video_rgb(
    memory: &dyn GuestMemory,
    desc: BootVideoDescriptor,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    desc.read_bgra(memory, &mut bytes)?;
    for i in 0..bytes.len() / 4 {
        let p = i * 4;
        let rgb = [bytes[p + 2], bytes[p + 1], bytes[p]];
        bytes[i * 3..i * 3 + 3].copy_from_slice(&rgb);
    }
    bytes.truncate(bytes.len() / 4 * 3);
    Ok(bytes)
}

pub fn capture_boot_video_ppm(
    memory: &dyn GuestMemory,
    desc: BootVideoDescriptor,
    mut out: impl Write,
) -> Result<()> {
    let bytes = snapshot_boot_video_rgb(memory, desc)?;
    write!(out, "P6\n{} {}\n255\n", desc.width, desc.height)
        .and_then(|()| out.write_all(&bytes))
        .map_err(|e| VmmError::Device(format!("boot video PPM: {e}")))
}

pub struct BootVideoScanout {
    desc: BootVideoDescriptor,
    previous: Vec<u8>,
    scratch: Vec<u8>,
    generation: u64,
}

impl BootVideoScanout {
    pub fn new(desc: BootVideoDescriptor) -> Self {
        Self {
            desc,
            previous: Vec::new(),
            scratch: Vec::new(),
            generation: 0,
        }
    }

    /// None leaves the host's last surface intact, including on expose/resize.
    pub fn scan(&mut self, memory: &dyn GuestMemory) -> Result<Option<FrameSnapshot>> {
        self.desc.read_bgra(memory, &mut self.scratch)?;
        if self.previous == self.scratch {
            return Ok(None);
        }
        std::mem::swap(&mut self.previous, &mut self.scratch);
        let mut rgba = self.previous.clone();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        self.generation = self.generation.wrapping_add(1);
        Ok(Some(FrameSnapshot {
            width: self.desc.width,
            height: self.desc.height,
            generation: self.generation,
            rgba: Arc::new(rgba),
        }))
    }
}

struct Source {
    machine: Arc<Arm64Machine>,
    scanout: Mutex<BootVideoScanout>,
    error: Mutex<Option<VmmError>>,
}

impl WindowFrameSource for Source {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        let mut scanout = self.scanout.lock().unwrap_or_else(|p| p.into_inner());
        match scanout.scan(self.machine.memory().as_ref()) {
            Ok(frame) => frame,
            Err(e) => {
                self.error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get_or_insert(e);
                self.machine.wake().request_stop();
                None
            }
        }
    }
}

impl Source {
    fn input(&self, result: Result<()>) {
        match result {
            Ok(()) => self.machine.wake().notify_all(),
            Err(e) => eprintln!("ARM64 boot window input: {e}"),
        }
    }
}

impl WindowInputSink for Source {
    fn pointer(&self, x: u32, y: u32, buttons: u8) {
        self.input(self.machine.tablet().send_pointer(x, y, buttons));
    }
    fn scroll(&self, delta: i32) {
        self.input(self.machine.tablet().send_scroll(delta));
    }
    fn key(&self, code: u16, pressed: bool) {
        self.input(self.machine.keyboard().send_key(code, pressed));
    }
}

/// WindowThread also stops and joins on early return or unwind.
pub struct BootWindow {
    thread: WindowThread,
    source: Arc<Source>,
}

impl BootWindow {
    pub(crate) const DEFAULT_TITLE: &str = "FyRun ARM64 · BootArgs.Video";

    pub fn open(machine: Arc<Arm64Machine>, window: Arc<NativeWindow>) -> Result<Self> {
        Self::open_with_title(machine, window, Self::DEFAULT_TITLE.into())
    }

    pub(crate) fn open_with_title(
        machine: Arc<Arm64Machine>,
        window: Arc<NativeWindow>,
        title: String,
    ) -> Result<Self> {
        let desc = machine.boot_video()?;
        let source = Arc::new(Source {
            machine,
            scanout: Mutex::new(BootVideoScanout::new(desc)),
            error: Mutex::new(None),
        });
        let thread = WindowThread::spawn(WindowConfig {
            title,
            initial_width: desc.width,
            initial_height: desc.height,
            frame_source: source.clone(),
            input_sink: source.clone(),
            agent_cursor: Default::default(),
            stop: Default::default(),
            on_close: Box::new(move || window.boot_closed()),
        })?;
        Ok(Self { thread, source })
    }

    pub fn finish(self) -> Result<()> {
        self.thread.stop();
        if let WindowOutcome::HeadlessUnavailable { reason } = self.thread.join()? {
            eprintln!("ARM64 boot window unavailable: {reason}");
        }
        match self
            .source
            .error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}
