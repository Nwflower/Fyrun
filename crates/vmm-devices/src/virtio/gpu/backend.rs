use super::*;
use proto::*;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default)]
pub struct GpuBackendCaps {
    pub features: u64,
    pub num_capsets: u32,
}

#[derive(Debug)]
pub enum GpuBackendError {
    Guest(u32),
    Fatal(VmmError),
}
impl From<VmmError> for GpuBackendError {
    fn from(e: VmmError) -> Self {
        Self::Fatal(e)
    }
}
pub type GpuResult<T> = std::result::Result<T, GpuBackendError>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuCursor {
    pub x: u32,
    pub y: u32,
    pub resource: u32,
    pub hot_x: u32,
    pub hot_y: u32,
}
#[derive(Debug)]
pub enum GpuCommand<'a> {
    Create2d {
        id: u32,
        format: u32,
        width: u32,
        height: u32,
    },
    Unref(u32),
    SetScanout {
        index: u32,
        id: u32,
        rect: GpuRect,
    },
    Flush {
        id: u32,
        rect: GpuRect,
    },
    Transfer2d {
        id: u32,
        rect: GpuRect,
        offset: u64,
    },
    Attach {
        id: u32,
        entries: Vec<(u64, u32)>,
    },
    Detach(u32),
    Cursor {
        index: u32,
        cursor: GpuCursor,
        move_only: bool,
    },
    Virgl(VirglCommand<'a>),
}
pub struct GpuResponse {
    pub code: u32,
    pub payload: Vec<u8>,
}
impl GpuResponse {
    pub fn ok() -> Self {
        Self {
            code: OK_NODATA,
            payload: Vec::new(),
        }
    }
}

/// All calls including creation, migration and destruction run on the GPU thread.
/// A reset must synchronously drain/cancel rendering and release backing leases.
/// A failed restore must leave the old backend state intact.
pub trait VirtioGpuBackend: Send {
    fn name(&self) -> &'static str;
    fn caps(&self) -> GpuBackendCaps;
    fn capset_info(&self, _index: u32) -> GpuResult<GpuCapsetInfo> {
        Err(GpuBackendError::Guest(INVALID_PARAMETER))
    }
    fn capset(&self, _id: u32, _version: u32) -> GpuResult<Vec<u8>> {
        Err(GpuBackendError::Guest(INVALID_PARAMETER))
    }
    fn edid(&self, _index: u32) -> GpuResult<Vec<u8>> {
        Err(GpuBackendError::Guest(INVALID_PARAMETER))
    }
    fn execute(
        &mut self,
        ctx: u32,
        cmd: GpuCommand<'_>,
        mem: &dyn GuestMemory,
    ) -> GpuResult<GpuResponse>;
    fn assign_uuid(&mut self, _id: u32) -> GpuResult<[u8; 16]> {
        Err(GpuBackendError::Guest(INVALID_PARAMETER))
    }
    /// True means already complete. For an asynchronous fence retain its submission
    /// generation even if the renderer ABI accepts only the 32-bit token.
    fn create_fence(&mut self, _fence: FenceToken) -> Result<bool> {
        Ok(true)
    }
    /// Report cumulative retirements with their original generation. Never infer
    /// the generation of a delayed callback from the current token counter.
    fn poll(&mut self, _retired: &mut Vec<FenceToken>) -> Result<()> {
        Ok(())
    }
    fn idle_poll(&self) -> Option<Duration> {
        None
    }
    fn check_save_ready(&self) -> Result<()>;
    fn snapshot_2d(&self) -> Result<Vec<u8>>;
    fn restore_2d(&mut self, bytes: &[u8], mem: &dyn GuestMemory) -> Result<()>;
    /// Discard previous-generation fences and callbacks before token reuse.
    fn reset(&mut self) -> Result<()>;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuDisplay {
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub frame_count: u64,
    pub rgba: Arc<Vec<u8>>,
    pub cursor: GpuCursor,
}
impl GpuDisplay {
    pub fn encode_png(&self) -> Result<Vec<u8>> {
        encode_rgba_png(self.width, self.height, &self.rgba)
    }
}
#[derive(Clone)]
pub struct FramePublisher(Arc<Mutex<Vec<GpuDisplay>>>);
impl FramePublisher {
    pub(super) fn new(config: GpuDisplayConfig) -> Self {
        Self(Arc::new(Mutex::new(vec![
            GpuDisplay::default();
            config.scanouts as usize
        ])))
    }
    fn lock(&self) -> Result<MutexGuard<'_, Vec<GpuDisplay>>> {
        self.0.lock().map_err(|_| fault("GPU display poisoned"))
    }
    pub fn snapshot(&self, index: u32) -> Result<GpuDisplay> {
        self.lock()?
            .get(index as usize)
            .cloned()
            .ok_or_else(|| fault("unknown scanout"))
    }
    pub fn publish(&self, index: u32, width: u32, height: u32, rgba: Vec<u8>) -> Result<()> {
        validate_frame(width, height, rgba.len())?;
        let mut frames = self.lock()?;
        let frame = frames
            .get_mut(index as usize)
            .ok_or_else(|| fault("unknown scanout"))?;
        *frame = GpuDisplay {
            width,
            height,
            active: true,
            rgba: Arc::new(rgba),
            frame_count: frame.frame_count.wrapping_add(1),
            cursor: frame.cursor,
        };
        Ok(())
    }
    pub fn disable(&self, index: u32) -> Result<()> {
        let mut frames = self.lock()?;
        let f = frames
            .get_mut(index as usize)
            .ok_or_else(|| fault("unknown scanout"))?;
        *f = GpuDisplay {
            frame_count: f.frame_count,
            cursor: f.cursor,
            ..GpuDisplay::default()
        };
        Ok(())
    }
    pub fn set_cursor(&self, index: u32, cursor: GpuCursor) -> Result<()> {
        self.lock()?
            .get_mut(index as usize)
            .ok_or_else(|| fault("unknown scanout"))?
            .cursor = cursor;
        Ok(())
    }
    pub(super) fn replace(&self, frames: Vec<GpuDisplay>) -> Result<()> {
        let mut current = self.lock()?;
        if frames.len() != current.len() {
            return Err(fault("scanout count mismatch"));
        }
        *current = frames;
        Ok(())
    }
}
fn validate_frame(width: u32, height: u32, len: usize) -> Result<()> {
    if !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || len != (width * height * 4) as usize
    {
        return Err(fault("invalid RGBA frame"));
    }
    Ok(())
}
fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let crc = crc32_ieee(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    validate_frame(width, height, rgba.len())?;
    let mut out = Vec::with_capacity(rgba.len() + 1024);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth = 8
    ihdr[9] = 6; // color type = RGBA
    push_png_chunk(&mut out, b"IHDR", &ihdr);

    // Filtered scanlines: filter type 0 (None) + RGBA row bytes
    let row_len = (width as usize) * 4;
    let mut raw = Vec::with_capacity((height as usize) * (row_len + 1));
    for y in 0..height as usize {
        raw.push(0u8);
        let start = y * row_len;
        raw.extend_from_slice(&rgba[start..start + row_len]);
    }
    // Wrap raw scanlines in valid zlib stream using uncompressed DEFLATE blocks (max 65535 B each)
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: no dict, check bits valid (0x7801 % 31 == 0)
    let mut pos = 0usize;
    while pos < raw.len() || pos == 0 {
        let end = (pos + 65535).min(raw.len());
        let is_final = end >= raw.len();
        let len = (end - pos) as u16;
        zlib.push(u8::from(is_final)); // BFINAL | BTYPE=00 (stored)
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..end]);
        pos = end;
        if is_final {
            break;
        }
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    push_png_chunk(&mut out, b"IDAT", &zlib);
    push_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}
