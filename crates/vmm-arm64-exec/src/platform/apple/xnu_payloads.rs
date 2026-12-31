//! Restore payloads for the direct XNU handoff. No signature verification.
use crate::platform::xnu_boot::{PAGE, invalid};
use vmm_contracts::{Gpa, GuestMemory, VmmError};

#[derive(Default)]
pub struct XnuPayloads {
    pub ramdisk: Option<Vec<u8>>,
    pub trustcaches: Vec<Vec<u8>>,
}

/// Physical address and exact byte length, excluding page padding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XnuBootInfo {
    pub trustcache: Option<(u64, u64)>,
    pub ramdisk: Option<(u64, u64)>,
    pub top_of_kernel_data: u64,
}

fn field<'a>(input: &mut &'a [u8], tag: u8) -> Result<&'a [u8], VmmError> {
    let bad = || invalid("malformed IM4P field");
    let [kind, first, rest @ ..] = *input else {
        return Err(bad());
    };
    if *kind != tag {
        return Err(bad());
    }
    let (len, rest) = match first {
        0..=127 => (usize::from(*first), rest),
        0x81..=0x84 => {
            let (bytes, rest) = rest
                .split_at_checked(usize::from(first & 127))
                .ok_or_else(bad)?;
            let n = bytes.iter().fold(0u32, |n, &b| (n << 8) | u32::from(b));
            if bytes[0] == 0 || n < 128 {
                return Err(bad());
            }
            (n as usize, rest)
        }
        _ => return Err(bad()),
    };
    let (value, tail) = rest.split_at_checked(len).ok_or_else(bad)?;
    *input = tail;
    Ok(value)
}

/// Recognize only a complete IA5String marker at the declared boundary.
/// Include indefinite lengths so the strict parser rejects them.
fn is_im4p_envelope(bytes: &[u8]) -> bool {
    let [0x30, length, rest @ ..] = bytes else {
        return false;
    };
    let width = match length {
        0..=0x80 => 0,
        0x81..=0x84 => usize::from(length & 0x7f),
        _ => return false,
    };
    rest.get(width..)
        .is_some_and(|tail| tail.starts_with(b"\x16\x04IM4P"))
}

/// Accept the four-field restore IM4P sequence or an unwrapped image.
pub fn unwrap_im4p_or_raw<'a>(
    bytes: &'a [u8],
    allowed_4ccs: &[[u8; 4]],
) -> Result<&'a [u8], VmmError> {
    if is_im4p_envelope(bytes) {
        parse_im4p(bytes, allowed_4ccs)
    } else {
        Ok(bytes)
    }
}

fn parse_im4p<'a>(mut bytes: &'a [u8], allowed_4ccs: &[[u8; 4]]) -> Result<&'a [u8], VmmError> {
    let mut seq = field(&mut bytes, 0x30)?;
    if !bytes.is_empty() || field(&mut seq, 0x16)? != b"IM4P" {
        return Err(invalid("invalid IM4P envelope"));
    }
    let kind = field(&mut seq, 0x16)?;
    if !allowed_4ccs.iter().any(|cc| cc == kind) || !field(&mut seq, 0x16)?.is_ascii() {
        return Err(invalid("unexpected IM4P type or description"));
    }
    let raw = field(&mut seq, 4)?;
    if !seq.is_empty() || raw.is_empty() {
        return Err(invalid("unexpected IM4P trailer or empty payload"));
    }
    Ok(raw)
}

fn validate_module(bytes: &[u8]) -> Result<(), VmmError> {
    let Some((header, _)) = bytes.split_first_chunk::<24>() else {
        return Err(invalid("truncated TrustCache header"));
    };
    let stride = match header {
        [1, 0, 0, 0, ..] => 22,
        [2, 0, 0, 0, ..] => 24,
        _ => return Err(invalid("expected TrustCache version 1 or 2")),
    };
    let count = u32::from_le_bytes([header[20], header[21], header[22], header[23]]);
    let expected = (count as usize)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(24));
    if expected != Some(bytes.len()) {
        return Err(invalid(
            "TrustCache entry count does not match module length",
        ));
    }
    Ok(())
}

pub fn build_trustcache_container(modules: &[&[u8]]) -> Result<Vec<u8>, VmmError> {
    let large = || invalid("TrustCache container too large");
    let count = u32::try_from(modules.len()).map_err(|_| large())?;
    if count == 0 {
        return Err(invalid("empty TrustCache list"));
    }
    let header = count
        .checked_add(1)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(large)?;
    let mut total = header;
    let mut raw = Vec::new();
    raw.try_reserve_exact(modules.len()).map_err(|_| large())?;
    for module in modules {
        let bytes = unwrap_im4p_or_raw(module, &[*b"rtsc", *b"trst"])?;
        validate_module(bytes)?;
        raw.push((total, bytes));
        total = total
            .checked_add(u32::try_from(bytes.len()).map_err(|_| large())?)
            .ok_or_else(large)?;
    }
    let mut out = Vec::new();
    out.try_reserve_exact(total as usize).map_err(|_| large())?;
    out.extend(count.to_le_bytes());
    for (offset, _) in &raw {
        out.extend(offset.to_le_bytes());
    }
    for (_, bytes) in raw {
        out.extend_from_slice(bytes);
    }
    Ok(out)
}

pub(in crate::platform) struct PayloadData {
    pub info: XnuBootInfo,
    cache: Vec<u8>,
    disk: Vec<u8>,
    skip: usize,
}

impl XnuPayloads {
    pub(in crate::platform) fn prepare(
        self,
        ram: u64,
        kernel: u64,
    ) -> Result<PayloadData, VmmError> {
        let mut info = XnuBootInfo::default();
        let mut cache = Vec::new();
        if !self.trustcaches.is_empty() {
            let modules: Vec<_> = self.trustcaches.iter().map(Vec::as_slice).collect();
            cache = build_trustcache_container(&modules)?;
            let len = cache.len() as u64;
            let pa = kernel
                .checked_sub(len.next_multiple_of(PAGE))
                .filter(|&pa| pa >= ram)
                .ok_or_else(|| invalid("insufficient pre-kernel space for TrustCache"))?;
            info.trustcache = Some((pa, len));
        }
        let mut skip = 0;
        let disk = if let Some(disk) = self.ramdisk {
            let raw = unwrap_im4p_or_raw(&disk, &[*b"rdsk"])?;
            let len = raw.len() as u64;
            if len == 0 || !len.is_multiple_of(4096) || len > 0x0fff_ffff_f000 {
                return Err(invalid("RAMDisk requires 1..=u32::MAX whole 4 KiB blocks"));
            }
            skip = disk.len() - raw.len();
            // Fixed-width placeholder until the encoded ADT size is known.
            info.ramdisk = Some((0, len));
            disk
        } else {
            Vec::new()
        };
        Ok(PayloadData {
            info,
            cache,
            disk,
            skip,
        })
    }
}

impl PayloadData {
    pub fn install(&self, memory: &dyn GuestMemory) -> Result<(), VmmError> {
        if let Some((pa, _)) = self.info.trustcache {
            memory.write_gpa(Gpa(pa), &self.cache)?;
        }
        if let Some((pa, _)) = self.info.ramdisk {
            memory.write_gpa(Gpa(pa), &self.disk[self.skip..])?;
        }
        Ok(())
    }
}
