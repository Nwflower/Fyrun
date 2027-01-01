// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from local lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc; lab prototype referenced
// qemu-reims-vgpu accel/rootstock commit c1e550be190bddbf69fcaed5217f54ed2223f513,
// original SPDX: GPL-2.0-or-later; no QEMU source copied).

//! Decoder for plain x86-64 `mov` instructions (1, 2, 4 or 8 bytes) used by the monitor for MMIO.

use fyrun_types::VmmError;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Mov {
    pub(crate) write: bool,
    pub(crate) bytes: usize,
    /// x86 register number (matches WHP's `WHvX64RegisterRax + reg`).
    pub(crate) reg: i32,
    pub(crate) len: u64,
}

pub(crate) fn decode(code: &[u8]) -> Option<Mov> {
    let mut at = 0;
    let mut next = || {
        at += 1;
        code.get(at - 1).copied()
    };
    let mut byte = next()?;
    let short = byte == 0x66;
    if short {
        byte = next()?;
    }
    let mut rex = 0;
    if byte & 0xf0 == 0x40 {
        rex = byte;
        byte = next()?;
    }
    let (opcode, form) = (byte, next()?);
    let mode = form >> 6;
    if !(0x88..=0x8b).contains(&opcode) || mode == 3 {
        return None;
    }
    let mut base = form & 7;
    if base == 4 {
        base = next()? & 7;
    }
    let bytes = match opcode & 1 {
        0 => 1,
        _ if rex & 8 != 0 => 8,
        _ if short => 2,
        _ => 4,
    };
    let reg = i32::from(form >> 3 & 7) | if rex & 4 != 0 { 8 } else { 0 };
    if bytes == 1 && rex == 0 && reg >= 4 {
        return None; // ah, ch, dh or bh
    }
    let displacement = match mode {
        1 => 1,
        2 => 4,
        _ if base == 5 => 4,
        _ => 0,
    };
    let len = at + displacement;
    (len <= code.len()).then_some(Mov {
        write: opcode & 2 == 0,
        bytes,
        reg,
        len: len as u64,
    })
}

/// Decodes a plain `mov` and rejects any direction disagreement with the hypervisor exit.
pub(crate) fn decode_checked(code: &[u8], expected_write: bool, gpa: u64) -> Result<Mov, VmmError> {
    let mov = decode(code)
        .ok_or_else(|| VmmError::Device(format!("no plain mov to {gpa:#x}: {code:02x?}")))?;
    if mov.write != expected_write {
        return Err(VmmError::Device(format!(
            "WHP access direction disagrees with decoded mov at {gpa:#x}"
        )));
    }
    Ok(mov)
}

/// Merges a load result into a 64-bit x86 register (32-bit zero-extends, 8/16-bit preserve upper bits).
pub(crate) fn merge(old: u64, data: u64, bytes: usize) -> u64 {
    match bytes {
        1 => old & !0xff | data & 0xff,
        2 => old & !0xffff | data & 0xffff,
        4 => data & 0xffff_ffff,
        _ => data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mov(write: bool, bytes: usize, reg: i32, len: u64) -> Option<Mov> {
        Some(Mov {
            write,
            bytes,
            reg,
            len,
        })
    }

    #[test]
    fn plain_forms() {
        assert_eq!(decode(&[0x89, 0x08]), mov(true, 4, 1, 2)); // mov [rax], ecx
        assert_eq!(decode(&[0x48, 0x8b, 0x03, 0x90]), mov(false, 8, 0, 3)); // mov rax, [rbx]
        assert_eq!(decode(&[0x66, 0x89, 0x0e]), mov(true, 2, 1, 3)); // mov [rsi], cx
        assert_eq!(decode(&[0x44, 0x88, 0x40, 0x10]), mov(true, 1, 8, 4)); // mov [rax+16], r8b
        assert_eq!(decode(&[0x8b, 0x84, 0x0b, 1, 2, 3, 4]), mov(false, 4, 0, 7)); // [rbx+rcx+d32]
        assert_eq!(decode(&[0x8b, 0x04, 0x25, 1, 2, 3, 4]), mov(false, 4, 0, 7)); // [d32]
        assert_eq!(decode(&[0x8b, 0x05, 1, 2, 3, 4]), mov(false, 4, 0, 6)); // [rip+d32]
    }

    #[test]
    fn all_else_is_refused() {
        assert_eq!(decode(&[0x88, 0x20]), None); // mov [rax], ah
        assert_eq!(decode(&[0x89, 0xc8]), None); // register to register
        assert_eq!(decode(&[0x0f, 0xb6, 0x00]), None); // movzx
        assert_eq!(decode(&[0x8b, 0x80, 1]), None); // cut off
        assert_eq!(decode(&[]), None);
    }

    #[test]
    fn direction_mismatch_is_rejected() {
        assert!(decode_checked(&[0x89, 0x08], true, 0x900_0000).is_ok());
        assert!(decode_checked(&[0x89, 0x08], false, 0x900_0000).is_err());
        assert!(decode_checked(&[0x48, 0x8b, 0x03], false, 0x900_0000).is_ok());
        assert!(decode_checked(&[0x48, 0x8b, 0x03], true, 0x900_0000).is_err());
    }

    #[test]
    fn loads_merge() {
        assert_eq!(merge(!0, 0x12, 1), 0xffff_ffff_ffff_ff12);
        assert_eq!(merge(!0, 0x1234, 2), 0xffff_ffff_ffff_1234);
        assert_eq!(merge(!0, 0x1234, 4), 0x1234);
        assert_eq!(merge(0, 0xdead_beef_cafe_babe, 8), 0xdead_beef_cafe_babe);
    }
}
