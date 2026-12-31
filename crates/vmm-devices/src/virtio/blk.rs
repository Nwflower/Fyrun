use super::*;
const SEG_MAX: u64 = 1 << 2;
const APPLE_BARRIER: u32 = 0x10000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BlockProfile {
    #[default]
    Standard,
    /// Four request queues plus a configuration vector in the existing MSI-X table.
    MultiQueue,
    /// Role 1 selects the root disk and 2 selects the auxiliary disk.
    AppleVmapple { role: u32, plaintext: bool },
}

#[derive(Clone, Copy)]
pub(super) struct Config {
    pub caps: BlockCaps,
    pub profile: BlockProfile,
}
pub(super) const MQ: u64 = 1 << 12;
impl BlockProfile {
    pub(super) fn queues(self) -> u16 {
        if self == Self::MultiQueue { 4 } else { 1 }
    }
}
const RO: u64 = 1 << 5;
const BLK_SIZE: u64 = 1 << 6;
const FLUSH: u64 = 1 << 9;
const DISCARD: u64 = 1 << 13;
const OK: u8 = 0;
const IOERR: u8 = 1;
const UNSUPP: u8 = 2;

pub(super) fn features(c: BlockCaps) -> u64 {
    let mut f = BLK_SIZE | SEG_MAX;
    if c.read_only {
        f |= RO
    }
    if c.supports_flush {
        f |= FLUSH
    }
    if c.supports_trim && !c.read_only {
        f |= DISCARD
    }
    f
}
pub(super) fn config(Config { caps: c, profile }: Config) -> Vec<u8> {
    let mut b = vec![0; 48];
    b[..8].copy_from_slice(&(c.capacity_bytes / 512).to_le_bytes());
    b[12..16].copy_from_slice(&126u32.to_le_bytes());
    b[20..24].copy_from_slice(&c.sector_size.to_le_bytes());
    b[34..36].copy_from_slice(&profile.queues().to_le_bytes());
    if features(c) & DISCARD != 0 {
        b[36..40].copy_from_slice(&u32::MAX.to_le_bytes());
        b[40] = 1;
        b[44..48].copy_from_slice(&(c.sector_size / 512).to_le_bytes());
    }
    if let BlockProfile::AppleVmapple { role, .. } = profile {
        b.resize(60, 0);
        b.extend(role.to_le_bytes());
    }
    b
}
fn range(c: BlockCaps, sector: u64, len: u64) -> Option<u64> {
    let off = sector.checked_mul(512)?;
    let unit = u64::from(c.sector_size);
    (len != 0
        && off.is_multiple_of(unit)
        && len.is_multiple_of(unit)
        && off.checked_add(len)? <= c.capacity_bytes)
        .then_some(off)
}
pub(super) fn process(
    b: &dyn BlockBackend,
    Config { caps: c, profile }: Config,
    id: &[u8; 20],
    f: u64,
    chain: Chain,
) -> Result<Batch> {
    let Some(n) = chain.capacity.checked_sub(1) else {
        return Err(fault("missing block status"));
    };
    let input = &chain.input;
    let mut out = vec![0; n];
    let status = if input.len() < 16 {
        IOERR
    } else {
        let sector = le64(&input[8..]);
        let data = &input[16..];
        let op = match le32(input) {
            0 if data.is_empty() => range(c, sector, n as u64).map(|off| b.read_at(off, &mut out)),
            1 if n == 0 && !c.read_only => {
                range(c, sector, data.len() as u64).map(|off| {
                    b.write_at(off, data)?;
                    // Without negotiated FLUSH, the guest expects write-through.
                    if c.supports_flush && f & FLUSH == 0 {
                        b.flush()?;
                    }
                    Ok(())
                })
            }
            4 if n == 0 && data.is_empty() && f & FLUSH != 0 => Some(b.flush()),
            APPLE_BARRIER if matches!(profile, BlockProfile::AppleVmapple { .. }) => {
                // The only queue completes each synchronous operation before the next.
                (n == 0 && data.is_empty()).then(|| b.flush())
            }
            8 if n >= 20 && data.is_empty() => {
                out[..20].copy_from_slice(id);
                Some(Ok(()))
            }
            11 if n == 0
                && data.len() == 16
                && f & DISCARD != 0
                && !c.read_only
                && le32(&data[12..]) == 0 =>
            {
                let len = u64::from(le32(&data[8..])) * 512;
                range(c, le64(data), len).map(|off| b.discard(off, len))
            }
            0 | 1 | 8 => None,
            _ => {
                out.push(UNSUPP);
                return Ok(vec![(chain, out)]);
            }
        };
        match op {
            Some(Ok(())) => OK,
            Some(Err(_)) | None => IOERR,
        }
    };
    out.push(status);
    Ok(vec![(chain, out)])
}
