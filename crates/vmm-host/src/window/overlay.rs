//! RGBA->BGRA presentation conversion, generation deduplication and agent cursor overlay drawing.

use super::TABLET_ABS_MAX;
use super::cursor::AgentCursorOverlay;

/// Tracks the last converted frame generation and dimensions so the presenter skips
/// redundant RGBA->BGRA conversions while the guest frame is unchanged.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameDedup {
    last_generation: Option<u64>,
    width: u32,
    height: u32,
}

impl FrameDedup {
    /// Creates an empty deduplication state that converts the first frame it sees.
    pub const fn new() -> Self {
        Self {
            last_generation: None,
            width: 0,
            height: 0,
        }
    }

    /// Returns `true` when `(generation, width, height)` differs from the last converted frame.
    pub const fn should_convert(&self, generation: u64, width: u32, height: u32) -> bool {
        match self.last_generation {
            Some(last) => last != generation || self.width != width || self.height != height,
            None => true,
        }
    }

    /// Records the frame identity that was just converted into the presentation buffer.
    pub fn mark_converted(&mut self, generation: u64, width: u32, height: u32) {
        self.last_generation = Some(generation);
        self.width = width;
        self.height = height;
    }
}

/// Converts a tightly packed RGBA buffer into opaque 32-bit BGRA for `StretchDIBits`.
///
/// Returns `false` (leaving `out` untouched) when either dimension is zero, the expected
/// byte length overflows, or `rgba` is shorter than `width * height * 4`.
pub fn rgba_to_bgra(rgba: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let Some(expected) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return false;
    };
    if rgba.len() < expected {
        return false;
    }
    out.resize(expected, 0);
    for (src, dst) in rgba[..expected]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[2]; // B
        dst[1] = src[1]; // G
        dst[2] = src[0]; // R
        dst[3] = 0xFF;
    }
    true
}

/// Alpha-blends one BGRA pixel into `buf` with clamped bounds; out-of-range pixels are ignored.
pub fn blend_pixel_bgra(buf: &mut [u8], w: u32, h: u32, x: i32, y: i32, bgr: [u8; 3], a: f32) {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 || a <= 0.0 {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    if idx + 3 >= buf.len() {
        return;
    }
    let inv = 1.0 - a;
    buf[idx] = (f32::from(bgr[0]) * a + f32::from(buf[idx]) * inv).round() as u8;
    buf[idx + 1] = (f32::from(bgr[1]) * a + f32::from(buf[idx + 1]) * inv).round() as u8;
    buf[idx + 2] = (f32::from(bgr[2]) * a + f32::from(buf[idx + 2]) * inv).round() as u8;
    buf[idx + 3] = 0xFF;
}

/// Renders a crisp, semi-transparent AI virtual pointer + optional click ripple onto
/// the presentation BGRA buffer without modifying the guest framebuffer.
pub fn draw_agent_cursor_bgra(buf: &mut [u8], w: u32, h: u32, ov: AgentCursorOverlay) {
    if w == 0 || h == 0 {
        return;
    }
    let cx = ((u64::from(ov.x) * u64::from(w)) / u64::from(TABLET_ABS_MAX.max(1)))
        .min(u64::from(w - 1)) as i32;
    let cy = ((u64::from(ov.y) * u64::from(h)) / u64::from(TABLET_ABS_MAX.max(1)))
        .min(u64::from(h - 1)) as i32;

    // 1. Expanding click ripple ring (cyan-violet glow).
    if let Some(p) = ov.ripple {
        let radius = 6.0 + p * 22.0;
        let ring_alpha = (1.0 - p) * 0.75 * ov.alpha;
        let r_bound = radius.ceil() as i32 + 2;
        for dy in -r_bound..=r_bound {
            for dx in -r_bound..=r_bound {
                let dist = ((dx * dx + dy * dy) as f32).sqrt();
                let delta = (dist - radius).abs();
                if delta <= 1.8 {
                    let edge = (1.0 - delta / 1.8) * ring_alpha;
                    blend_pixel_bgra(buf, w, h, cx + dx, cy + dy, [255, 180, 56], edge);
                }
            }
        }
    }

    // 2. Virtual AI pointer arrow (16x18 crisp bitmap: 1 = white outline, 2 = cyan/violet fill).
    #[rustfmt::skip]
    const ARROW: [&[u8]; 18] = [
        b"1               ",
        b"11              ",
        b"121             ",
        b"1221            ",
        b"12221           ",
        b"122221          ",
        b"1222221         ",
        b"12222221        ",
        b"122222221       ",
        b"1222222221      ",
        b"12222222221     ",
        b"122222111111    ",
        b"1221221         ",
        b"121 1221        ",
        b"11  1221        ",
        b"     1221       ",
        b"     1221       ",
        b"      11        ",
    ];
    let fill_bgr = if ov.pressed {
        [235u8, 92u8, 168u8] // vibrant magenta-violet while clicking/dragging
    } else {
        [248u8, 189u8, 56u8] // bright sky-cyan while moving
    };
    for (row_idx, row) in ARROW.iter().enumerate() {
        for (col_idx, &cell) in row.iter().enumerate() {
            match cell {
                b'1' => blend_pixel_bgra(
                    buf,
                    w,
                    h,
                    cx + col_idx as i32,
                    cy + row_idx as i32,
                    [255, 255, 255],
                    0.95 * ov.alpha,
                ),
                b'2' => blend_pixel_bgra(
                    buf,
                    w,
                    h,
                    cx + col_idx as i32,
                    cy + row_idx as i32,
                    fill_bgr,
                    0.92 * ov.alpha,
                ),
                _ => {}
            }
        }
    }
}
