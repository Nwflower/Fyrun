//! NVMe 1.4 搂4.3. Snapshot descriptors before issuing any data DMA.

use super::Status;
use vmm_contracts::{Gpa, GuestMemory};

pub(super) const PAGE: usize = 4096;
const MAX_PAGES: usize = 4096;
const ENTRIES: usize = PAGE / 8;
// First list can have only a link. Subsequent lists supply at least 511 entries.
const MAX_LISTS: usize = 1 + MAX_PAGES.div_ceil(ENTRIES - 1);

fn page_offset(address: u64) -> usize {
    address as usize & (PAGE - 1)
}

fn page(address: u64) -> Result<Gpa, Status> {
    if page_offset(address) != 0 {
        return Err(Status::PrpOffset);
    }
    Ok(Gpa(address))
}

fn resolve(
    mem: &dyn GuestMemory,
    prp1: u64,
    prp2: u64,
    len: usize,
) -> Result<Vec<(Gpa, usize)>, Status> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let first = len.min(PAGE - page_offset(prp1));
    let mut remaining = len - first;
    let pages = remaining.div_ceil(PAGE);
    if pages >= MAX_PAGES {
        return Err(Status::InvalidField);
    }
    let mut segments = Vec::with_capacity(1 + pages);
    segments.push((Gpa(prp1), first));
    if remaining <= PAGE {
        if remaining != 0 {
            segments.push((page(prp2)?, remaining));
        }
        return Ok(segments);
    }
    if !prp2.is_multiple_of(8) {
        return Err(Status::PrpOffset);
    }

    let mut list = Gpa(prp2);
    let mut visited = [0; MAX_LISTS];
    for hop in 0..MAX_LISTS {
        let base = list.0 / PAGE as u64;
        if visited[..hop].contains(&base) {
            return Err(Status::InvalidField);
        }
        visited[hop] = base;
        let slots = (PAGE - page_offset(list.0)) / 8;
        let count = slots.min(remaining.div_ceil(PAGE));
        let mut raw = [0; PAGE];
        mem.read_gpa(list, &mut raw[..count * 8])
            .map_err(|_| Status::DataTransfer)?;
        for (i, &bytes) in raw.as_chunks::<8>().0[..count].iter().enumerate() {
            let ptr = page(u64::from_le_bytes(bytes))?;
            if i + 1 == slots && remaining > PAGE {
                list = ptr;
                break;
            }
            let size = remaining.min(PAGE);
            segments.push((ptr, size));
            remaining -= size;
            if remaining == 0 {
                return Ok(segments);
            }
        }
    }
    Err(Status::InvalidField)
}

/// Scatter a device payload to guest RAM. Command-level MDTS is checked separately.
pub fn write_to_prp(
    mem: &dyn GuestMemory,
    prp1: u64,
    prp2: u64,
    data: &[u8],
) -> Result<(), Status> {
    scatter(mem, prp1, prp2, data, || Ok(()))
}

pub(super) fn scatter(
    mem: &dyn GuestMemory,
    prp1: u64,
    prp2: u64,
    mut data: &[u8],
    check: impl Fn() -> Result<(), Status>,
) -> Result<(), Status> {
    for (gpa, len) in resolve(mem, prp1, prp2, data.len())? {
        let (part, rest) = data.split_at(len);
        check()?;
        mem.write_gpa(gpa, part).map_err(|_| Status::DataTransfer)?;
        data = rest;
    }
    Ok(())
}

/// Gather a guest payload for a device write.
pub fn read_from_prp(
    mem: &dyn GuestMemory,
    prp1: u64,
    prp2: u64,
    mut dst: &mut [u8],
) -> Result<(), Status> {
    for (gpa, len) in resolve(mem, prp1, prp2, dst.len())? {
        let (part, rest) = dst.split_at_mut(len);
        mem.read_gpa(gpa, part).map_err(|_| Status::DataTransfer)?;
        dst = rest;
    }
    Ok(())
}
