//! Scalar and atomic accesses to leased ARM64 guest RAM, shared by both execution engines.
use crate::atomic::{self, AtomicOp};
use crate::atomic_ops;
pub use crate::atomic_ops::lease_cas_pair;
use fyrun_memory::RegionLease;
use fyrun_types::{Gpa, VmmError};

#[cfg(target_arch = "x86_64")]
fn scalar_ptr(lease: &RegionLease, pa: Gpa, len: usize) -> Result<Option<*mut u8>, VmmError> {
    if !matches!(len, 1 | 2 | 4 | 8) || !pa.0.is_multiple_of(len as u64) {
        return Ok(None);
    }
    let Some(offset) = pa.0.checked_sub(lease.gpa().0) else {
        return Ok(None);
    };
    if offset.saturating_add(len as u64) > lease.len() as u64 {
        return Ok(None);
    }
    let ptr = lease.host_ptr().wrapping_add(offset as usize);
    if !(ptr as usize).is_multiple_of(len) {
        return Err(VmmError::MemoryMap(
            "guest RAM backing is not naturally aligned for atomic access".into(),
        ));
    }
    Ok(Some(ptr))
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub fn ram_read_scalar(lease: &RegionLease, pa: Gpa, bytes: &mut [u8]) -> Result<bool, VmmError> {
    let Some(ptr) = scalar_ptr(lease, pa, bytes.len())? else {
        return Ok(false);
    };
    if !lease.prot().read {
        return Err(VmmError::MemoryMap(
            "guest RAM region is not readable".into(),
        ));
    }
    // SAFETY: scalar_ptr checked bounds and alignment; the readable lease pins the backing.
    unsafe { atomic_ops::load_aligned(ptr, bytes) };
    Ok(true)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn ram_read_scalar(_: &RegionLease, _: Gpa, _: &mut [u8]) -> Result<bool, VmmError> {
    Ok(false)
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub fn ram_write_scalar(lease: &RegionLease, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
    let Some(ptr) = scalar_ptr(lease, pa, bytes.len())? else {
        return Ok(false);
    };
    if !lease.prot().write {
        return Err(VmmError::MemoryMap(
            "guest RAM region is not writable".into(),
        ));
    }
    // SAFETY: scalar_ptr checked bounds and alignment; the writable lease pins the backing.
    unsafe { atomic_ops::store_aligned(ptr, bytes) };
    Ok(true)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn ram_write_scalar(_: &RegionLease, _: Gpa, _: &[u8]) -> Result<bool, VmmError> {
    Ok(false)
}

/// Executes a naturally aligned 1/2/4/8-byte LSE atomic directly on pinned guest RAM.
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub fn ram_atomic_rmw(
    lease: &RegionLease,
    pa: Gpa,
    op: AtomicOp,
    operand: u64,
    compare: u64,
    bytes: u8,
) -> Result<Option<u64>, VmmError> {
    let Some(ptr) = scalar_ptr(lease, pa, usize::from(bytes))? else {
        return Ok(None);
    };
    if !lease.prot().read || !lease.prot().write {
        return Err(VmmError::MemoryMap(
            "guest RAM region requires read/write permissions for atomic op".into(),
        ));
    }
    // SAFETY: scalar_ptr checked bounds and alignment; the read/write lease pins the backing.
    let old = unsafe {
        match op {
            AtomicOp::Cas => atomic_ops::cas(ptr, compare, operand, bytes),
            AtomicOp::Swp => atomic_ops::swap(ptr, operand, bytes),
            AtomicOp::LdAdd => atomic_ops::fetch_add(ptr, operand, bytes),
            AtomicOp::LdClr | AtomicOp::LdEor | AtomicOp::LdSet => {
                let mut buf = [0u8; 8];
                atomic_ops::load_aligned(ptr, &mut buf[..usize::from(bytes)]);
                let mut cur = u64::from_le_bytes(buf);
                loop {
                    let next = atomic::compute_lse(op, cur, operand, bytes).1;
                    let prev = atomic_ops::cas(ptr, cur, next, bytes);
                    if prev == cur {
                        break cur;
                    }
                    cur = prev;
                }
            }
        }
    };
    Ok(Some(old))
}

#[cfg(not(target_arch = "x86_64"))]
pub fn ram_atomic_rmw(
    _: &RegionLease,
    _: Gpa,
    _: AtomicOp,
    _: u64,
    _: u64,
    _: u8,
) -> Result<Option<u64>, VmmError> {
    Ok(None)
}
