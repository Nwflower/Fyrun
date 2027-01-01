// SPDX-License-Identifier: GPL-3.0-only
// Derived from Rootstock 0.1.0-beta.7 `include/monitor_abi.h` (ABI v8,
// commit 5078370405c78cb8b994d14d507a5378e6e9f34a,
// Copyright (C) 2026 Anees Iqbal, original SPDX: GPL-2.0-or-later OR LGPL-3.0-or-later),
// adapted via project-owned lab commit be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc.

//! Shared ABI between the Rootstock monitor binary and its host (version 8 with `apic_hz`).

use fyrun_types::VmmError;
use std::mem::{offset_of, size_of};

pub(crate) const MAGIC: u64 = 0x0072_6f74_696e_6f6d;
pub(crate) const VERSION: u32 = 8;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const VECTOR: u32 = 0xe0;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const PORT: u16 = 0x5e00;
pub(crate) const STATE_LEN: u64 = 0x40000;
/// In `ImageHeader::own_cpus`: monitor supports `Boot::apic_hz` without TSC deadline timer.
pub(crate) const COUNTS: u32 = 0x2000;
/// Guest ARM kernel uses 48-bit virtual addresses in each half.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const WIDE: u32 = 1;
/// Initial boot mode when the host supports `call::WIDER`.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const MAY_WIDEN: u32 = 2;

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const AT_TABLES: u64 = 0x1000;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const AT_BOOT: u64 = 0x8000;
pub(crate) const AT_SHARED: u64 = 0xc000;
pub(crate) const AT_IMAGE: u64 = 0x10_0000;
pub(crate) const AT_HEAP: u64 = 0x100_0000;
pub(crate) const MAX_IMAGE_BYTES: u64 = AT_HEAP - AT_IMAGE;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const MIN_LOW_MEMORY: u64 = 1 << 30;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) const MAX_LOW_MEMORY: u64 = 0xfe00_0000;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImageHeader {
    pub(crate) jump: [u8; 8],
    pub(crate) magic: u64,
    pub(crate) version: u32,
    pub(crate) own_cpus: u32,
    pub(crate) memory: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) at: u64,
    pub(crate) len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Boot {
    pub(crate) magic: u64,
    pub(crate) version: u32,
    pub(crate) cpus: u32,
    pub(crate) image: Span,
    pub(crate) heap: Span,
    pub(crate) cache: Span,
    pub(crate) shared: Span,
    pub(crate) ram: Span,
    pub(crate) low_base: u64,
    pub(crate) arm_entry: u64,
    pub(crate) arm_x0: u64,
    pub(crate) counter_hz: u64,
    pub(crate) tsc_hz: u64,
    pub(crate) pa_bits: u32,
    pub(crate) spis: u32,
    pub(crate) gicd: u64,
    pub(crate) gicr: u64,
    pub(crate) store_len: u64,
    pub(crate) looks_only: u32,
    pub(crate) cpu_numbers: u32,
    pub(crate) firmware: Span,
    /// Optional Mac crypto engine descriptor; unused (zeroed) by FyRun.
    pub(crate) engine: [u64; 22],
    pub(crate) state: Span,
    pub(crate) own_cpus: u32,
    pub(crate) mwait_leaves: u32,
    pub(crate) wide: u32,
    pub(crate) midr: u32,
    pub(crate) apic_hz: u64,
}

const _: () = {
    assert!(size_of::<ImageHeader>() == 32);
    assert!(size_of::<Boot>() == 408);
    assert!(offset_of!(Boot, image) == 16);
    assert!(offset_of!(Boot, shared) == 64);
    assert!(offset_of!(Boot, low_base) == 96);
    assert!(offset_of!(Boot, tsc_hz) == 128);
    assert!(offset_of!(Boot, gicr) == 152);
    assert!(offset_of!(Boot, engine) == 192);
    assert!(offset_of!(Boot, state) == 368);
    assert!(offset_of!(Boot, own_cpus) == 384);
    assert!(offset_of!(Boot, wide) == 392);
    assert!(offset_of!(Boot, midr) == 396);
    assert!(offset_of!(Boot, apic_hz) == 400);
    assert!(AT_SHARED + shared::SIZE + STATE_LEN <= AT_IMAGE);
};

/// Shared-memory offsets written by both host and monitor while running.
pub(crate) mod shared {
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) const LEVEL: u64 = 0;
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) const RAISED: u64 = 128;
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) const LINES: u64 = 16 * 64;
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) const IRQ_CPU: u64 = 256;
    pub(crate) const PLAIN: u64 = 304;
    pub(crate) const PLAIN_COUNT: usize = 8;
    pub(crate) const PLAIN_CHANGES: u64 = 432;
    pub(crate) const LOG_END: u64 = 440;
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) const LOG: u64 = 448;
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) const LOG_LEN: u64 = 16384 - 496;
    pub(crate) const SIZE: u64 = 16384;
}

const _: () = {
    assert!(shared::PLAIN + (shared::PLAIN_COUNT as u64) * 16 == shared::PLAIN_CHANGES);
    assert!(shared::PLAIN_CHANGES + 8 == shared::LOG_END);
};

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) mod call {
    pub(crate) const OFF: u32 = 1;
    pub(crate) const RESET: u32 = 2;
    pub(crate) const CRASH: u32 = 3;
    pub(crate) const LOG: u32 = 4;
    pub(crate) const READY: u32 = 6;
    pub(crate) const SAVE: u32 = 7;
    pub(crate) const REFUSED: u32 = 9;
    pub(crate) const WIDER: u32 = 12;
}

/// Validates monitor binary length, magic, ABI version 8, timing capability bit, and memory span.
pub(crate) fn validate_image(image: &[u8]) -> Result<ImageHeader, VmmError> {
    if image.len() < size_of::<ImageHeader>() {
        return Err(VmmError::InvalidConfig(
            "monitor image is truncated before ImageHeader".into(),
        ));
    }
    if image.len() as u64 > MAX_IMAGE_BYTES {
        return Err(VmmError::InvalidConfig(format!(
            "monitor image length {} exceeds maximum {} bytes",
            image.len(),
            MAX_IMAGE_BYTES
        )));
    }
    // SAFETY: `image` has at least `size_of::<ImageHeader>()` bytes and `ImageHeader`
    // is a plain `#[repr(C)]` POD struct valid for any byte pattern.
    let header = unsafe { image.as_ptr().cast::<ImageHeader>().read_unaligned() };
    if header.magic != MAGIC {
        return Err(VmmError::InvalidConfig(format!(
            "invalid monitor magic {:#018x} (expected {MAGIC:#018x})",
            header.magic
        )));
    }
    if header.version != VERSION {
        return Err(VmmError::InvalidConfig(format!(
            "unsupported monitor ABI version {} (expected {VERSION})",
            header.version
        )));
    }
    if header.own_cpus & COUNTS == 0 {
        return Err(VmmError::InvalidConfig(
            "monitor image lacks apic_hz timing capability bit (COUNTS)".into(),
        ));
    }
    if header.memory < image.len() as u64 || header.memory > MAX_IMAGE_BYTES {
        return Err(VmmError::InvalidConfig(format!(
            "monitor header memory {} is out of range ({}..={MAX_IMAGE_BYTES})",
            header.memory,
            image.len()
        )));
    }
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_header(magic: u64, version: u32, own_cpus: u32, memory: u64) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        buf[8..16].copy_from_slice(&magic.to_le_bytes());
        buf[16..20].copy_from_slice(&version.to_le_bytes());
        buf[20..24].copy_from_slice(&own_cpus.to_le_bytes());
        buf[24..32].copy_from_slice(&memory.to_le_bytes());
        buf
    }

    #[test]
    fn accepts_valid_v8_image_header() {
        let img = make_header(MAGIC, VERSION, COUNTS, 4096);
        let hdr = validate_image(&img).unwrap();
        assert_eq!(hdr.magic, MAGIC);
        assert_eq!(hdr.version, VERSION);
        assert_eq!(hdr.memory, 4096);
    }

    #[test]
    fn rejects_invalid_images() {
        assert!(validate_image(&[0u8; 31]).is_err());
        assert!(validate_image(&make_header(0, VERSION, COUNTS, 4096)).is_err());
        assert!(validate_image(&make_header(MAGIC, VERSION - 1, COUNTS, 4096)).is_err());
        assert!(validate_image(&make_header(MAGIC, VERSION + 1, COUNTS, 4096)).is_err());
        assert!(validate_image(&make_header(MAGIC, VERSION, 0, 4096)).is_err());
        assert!(validate_image(&make_header(MAGIC, VERSION, COUNTS, 32)).is_err());
        assert!(validate_image(&make_header(MAGIC, VERSION, COUNTS, MAX_IMAGE_BYTES + 1)).is_err());
    }
}
