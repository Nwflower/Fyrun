//! Borrow the file payloads and validate all load commands before touching guest RAM.
use crate::platform::xnu_boot::{BLOCK, PAGE, XnuImage, invalid};
use vmm_contracts::VmmError;

pub(in crate::platform) struct Segment<'a> {
    pub base: u64,
    pub size: u64,
    pub data: &'a [u8],
    fileoff: u64,
    executable: bool,
}

enum Entry {
    Virtual(u64),
    FileOffset(u64),
}

impl Entry {
    fn address(self, segments: &[Segment<'_>]) -> Result<u64, VmmError> {
        match self {
            Self::Virtual(pc) => Ok(pc),
            Self::FileOffset(off) => {
                // LC_MAIN uses a file offset, even when __TEXT does not start at zero.
                for seg in segments {
                    if let Some(delta) = off.checked_sub(seg.fileoff)
                        && delta < seg.data.len() as u64
                    {
                        return seg
                            .base
                            .checked_add(delta)
                            .ok_or_else(|| invalid("entry overflow"));
                    }
                }
                Err(invalid("LC_MAIN outside file-backed segments"))
            }
        }
    }
}

fn bytes<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N], VmmError> {
    data.get(offset..)
        .and_then(|s| s.first_chunk())
        .copied()
        .ok_or_else(|| invalid("truncated Mach-O"))
}
fn word(data: &[u8], offset: usize) -> Result<u32, VmmError> {
    Ok(u32::from_le_bytes(bytes(data, offset)?))
}
fn long(data: &[u8], offset: usize) -> Result<u64, VmmError> {
    Ok(u64::from_le_bytes(bytes(data, offset)?))
}

fn macho(file: &[u8]) -> Result<(Vec<Segment<'_>>, u64), VmmError> {
    if word(file, 0)? != 0xfeed_facf
        || word(file, 4)? != 0x0100_000c
        || !matches!(word(file, 12)?, 2 | 0xc)
    {
        return Err(invalid("expected thin ARM64 MH_EXECUTE or MH_FILESET"));
    }
    let count = word(file, 16)?;
    let size = word(file, 20)? as usize;
    let commands_end = 32usize
        .checked_add(size)
        .ok_or_else(|| invalid("Mach-O command range overflow"))?;
    let mut commands = file
        .get(32..commands_end)
        .ok_or_else(|| invalid("invalid sizeofcmds"))?;
    if count > 65536 || count as usize > size / 8 {
        return Err(invalid("invalid ncmds"));
    }
    let mut segments = Vec::new();
    let mut entry = None;
    for _ in 0..count {
        let kind = word(commands, 0)?;
        let n = word(commands, 4)? as usize;
        if n < 8 || !n.is_multiple_of(8) || n > commands.len() {
            return Err(invalid("bad Mach-O command size"));
        }
        let (cmd, rest) = commands.split_at(n);
        commands = rest;
        match kind {
            0x19 => {
                let sections = word(cmd, 64)? as usize;
                if sections
                    .checked_mul(80)
                    .and_then(|bytes| bytes.checked_add(72))
                    != Some(n)
                {
                    return Err(invalid("invalid LC_SEGMENT_64 sections"));
                }
                let va = long(cmd, 24)?;
                let size = long(cmd, 32)?;
                let offset = long(cmd, 40)?;
                let len = long(cmd, 48)?;
                let prot = word(cmd, 60)?;
                if len > size
                    || va.checked_add(size).is_none()
                    || offset
                        .checked_add(len)
                        .is_none_or(|end| end > file.len() as u64)
                {
                    return Err(invalid("bad Mach-O segment span"));
                }
                if size == 0 || (len == 0 && prot == 0 && cmd[8..24].starts_with(b"__PAGEZERO\0")) {
                    continue;
                }
                segments.push(Segment {
                    base: va,
                    size,
                    data: &file[offset as usize..(offset + len) as usize],
                    fileoff: offset,
                    executable: prot & 4 != 0,
                });
            }
            5 => {
                // arm_thread_state64 has 68 u32s. PC follows x0..28, FP, LR and SP.
                if entry.is_some() || n != 16 + 68 * 4 || word(cmd, 8)? != 6 || word(cmd, 12)? != 68
                {
                    return Err(invalid("invalid or duplicate ARM_THREAD_STATE64"));
                }
                entry = Some(Entry::Virtual(long(cmd, 16 + 32 * 8)?));
            }
            0x8000_0028 => {
                if entry.is_some() || n != 24 {
                    return Err(invalid("invalid or duplicate LC_MAIN"));
                }
                entry = Some(Entry::FileOffset(long(cmd, 8)?));
            }
            _ => {}
        }
    }
    if !commands.is_empty() {
        return Err(invalid("trailing Mach-O command bytes"));
    }
    // Reject aliases before resolving LC_MAIN, independent of load command order.
    segments.sort_unstable_by_key(|s| s.fileoff);
    let mut file_end = 0;
    for seg in segments.iter().filter(|s| !s.data.is_empty()) {
        if seg.fileoff < file_end {
            return Err(invalid("overlapping segment file ranges"));
        }
        file_end = seg.fileoff + seg.data.len() as u64; // bounded by file.len() above
    }
    let pc = entry
        .ok_or_else(|| invalid("missing Mach-O entry"))?
        .address(&segments)?;
    Ok((segments, pc))
}

pub(in crate::platform) struct Kernel<'a> {
    pub segments: Vec<Segment<'a>>,
    pub virt_base: u64,
    pub block_map: bool,
    pub entry: u64,
    pub base: u64,
    pub end: u64,
}

pub(in crate::platform) fn parse(
    image: XnuImage<'_>,
    mut virt: u64,
    ram: u64,
    end: u64,
    apple: bool,
) -> Result<Kernel<'_>, VmmError> {
    let mut block_map = false;
    let (mut segments, entry) = match image {
        XnuImage::Raw {
            data,
            load_gpa,
            entry_gpa,
        } => (
            vec![Segment {
                base: load_gpa,
                size: data.len() as u64,
                data,
                fileoff: 0,
                executable: true,
            }],
            entry_gpa,
        ),
        XnuImage::MachO(file) => {
            let (mut segments, pc) = macho(file)?;
            // macho() already skipped __PAGEZERO. A mapped __TEXT may start at VA 0.
            let lowest = segments
                .iter()
                .map(|s| s.base)
                .min()
                .ok_or_else(|| invalid("no Mach-O mapping"))?;
            // The bootstrap tables use 32 MiB blocks. Preserve the low VA bits
            // in the PA even if the caller supplied a different legacy base.
            block_map = apple && lowest >= BLOCK;
            virt = if block_map {
                lowest & !(BLOCK - 1)
            } else {
                virt.min(lowest & !(PAGE - 1))
            };
            let physical = |va: u64| {
                va.checked_sub(virt)
                    .and_then(|off| ram.checked_add(off))
                    .ok_or_else(|| invalid("Mach-O address outside linear map"))
            };
            for seg in &mut segments {
                seg.base = physical(seg.base)?;
            }
            (segments, physical(pc)?)
        }
    };
    segments.sort_unstable_by_key(|s| s.base);
    let base = segments
        .first()
        .ok_or_else(|| invalid("no kernel segments"))?
        .base;
    let mut next = ram;
    let mut mapped = false;
    for seg in &segments {
        if seg.base < next || !seg.base.is_multiple_of(PAGE) || seg.size == 0 {
            return Err(invalid("invalid, misaligned or overlapping kernel segment"));
        }
        next = seg
            .base
            .checked_add(seg.size)
            .filter(|&v| v <= end)
            .ok_or_else(|| invalid("kernel outside RAM"))?;
        mapped |= seg.executable
            && entry >= seg.base
            && entry
                .checked_add(4)
                .is_some_and(|v| v <= seg.base + seg.data.len() as u64);
    }
    if !mapped || !entry.is_multiple_of(4) {
        return Err(invalid("entry outside executable file bytes or misaligned"));
    }
    Ok(Kernel {
        segments,
        virt_base: virt,
        block_map,
        entry,
        base,
        end: next,
    })
}
