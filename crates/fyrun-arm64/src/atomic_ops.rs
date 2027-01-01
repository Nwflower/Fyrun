//! Width-exact opaque host-atomic guest-RAM primitives (1/2/4/8 bytes).
//!
//! Matches the mixed-size opaque guest-RAM contract of `fyrun_types::guest_mem_ops`:
//! naturally aligned loads/stores use single machine instructions on x86-64 (zero tearing),
//! and RMW atomics use `LOCK`-prefixed instructions.

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
mod x64 {
    use core::arch::asm;

    /// # Safety
    /// `ptr` must be naturally aligned to `dst.len()` (1/2/4/8) and valid for readable guest RAM.
    pub unsafe fn load_aligned(ptr: *const u8, dst: &mut [u8]) {
        // SAFETY: Caller guarantees natural alignment and readable pinned guest RAM.
        unsafe {
            match dst.len() {
                1 => {
                    let v: u8;
                    asm!("mov {v}, byte ptr [{p}]", p = in(reg) ptr, v = out(reg_byte) v, options(nostack, preserves_flags));
                    dst[0] = v;
                }
                2 => {
                    let v: u16;
                    asm!("mov {v:x}, word ptr [{p}]", p = in(reg) ptr, v = out(reg) v, options(nostack, preserves_flags));
                    dst.copy_from_slice(&v.to_ne_bytes());
                }
                4 => {
                    let v: u32;
                    asm!("mov {v:e}, dword ptr [{p}]", p = in(reg) ptr, v = out(reg) v, options(nostack, preserves_flags));
                    dst.copy_from_slice(&v.to_ne_bytes());
                }
                8 => {
                    let v: u64;
                    asm!("mov {v}, qword ptr [{p}]", p = in(reg) ptr, v = out(reg) v, options(nostack, preserves_flags));
                    dst.copy_from_slice(&v.to_ne_bytes());
                }
                _ => fyrun_types::guest_mem_ops::guest_read_bytes(ptr, dst),
            }
        }
    }

    /// # Safety
    /// `ptr` must be naturally aligned to `src.len()` (1/2/4/8) and valid for writable guest RAM.
    pub unsafe fn store_aligned(ptr: *mut u8, src: &[u8]) {
        // SAFETY: Caller guarantees natural alignment and writable pinned guest RAM.
        unsafe {
            match src.len() {
                1 => {
                    let v = src[0];
                    asm!("mov byte ptr [{p}], {v}", p = in(reg) ptr, v = in(reg_byte) v, options(nostack, preserves_flags));
                }
                2 => {
                    let v = u16::from_ne_bytes([src[0], src[1]]);
                    asm!("mov word ptr [{p}], {v:x}", p = in(reg) ptr, v = in(reg) v, options(nostack, preserves_flags));
                }
                4 => {
                    let v = u32::from_ne_bytes([src[0], src[1], src[2], src[3]]);
                    asm!("mov dword ptr [{p}], {v:e}", p = in(reg) ptr, v = in(reg) v, options(nostack, preserves_flags));
                }
                8 => {
                    let v = u64::from_ne_bytes([
                        src[0], src[1], src[2], src[3], src[4], src[5], src[6], src[7],
                    ]);
                    asm!("mov qword ptr [{p}], {v}", p = in(reg) ptr, v = in(reg) v, options(nostack, preserves_flags));
                }
                _ => fyrun_types::guest_mem_ops::guest_write_bytes(ptr, src),
            }
        }
    }

    /// # Safety
    /// `ptr` must be naturally aligned to `bytes` (1/2/4/8) and valid for writable guest RAM.
    pub unsafe fn cas(ptr: *mut u8, expected: u64, desired: u64, bytes: u8) -> u64 {
        // SAFETY: Caller guarantees alignment and writable pinned guest RAM.
        unsafe {
            match bytes {
                1 => {
                    let mut old = expected as u8;
                    let d = desired as u8;
                    asm!("lock cmpxchg byte ptr [{p}], {d}", p = in(reg) ptr, d = in(reg_byte) d, inout("al") old, options(nostack));
                    u64::from(old)
                }
                2 => {
                    let mut old = expected as u16;
                    let d = desired as u16;
                    asm!("lock cmpxchg word ptr [{p}], {d:x}", p = in(reg) ptr, d = in(reg) d, inout("ax") old, options(nostack));
                    u64::from(old)
                }
                4 => {
                    let mut old = expected as u32;
                    let d = desired as u32;
                    asm!("lock cmpxchg dword ptr [{p}], {d:e}", p = in(reg) ptr, d = in(reg) d, inout("eax") old, options(nostack));
                    u64::from(old)
                }
                _ => {
                    let mut old = expected;
                    asm!("lock cmpxchg qword ptr [{p}], {d}", p = in(reg) ptr, d = in(reg) desired, inout("rax") old, options(nostack));
                    old
                }
            }
        }
    }

    /// # Safety
    /// `ptr` must be naturally aligned to `bytes` (1/2/4/8) and valid for writable guest RAM.
    pub unsafe fn fetch_add(ptr: *mut u8, delta: u64, bytes: u8) -> u64 {
        // SAFETY: Caller guarantees alignment and writable pinned guest RAM.
        unsafe {
            match bytes {
                1 => {
                    let mut v = delta as u8;
                    asm!("lock xadd byte ptr [{p}], {v}", p = in(reg) ptr, v = inout(reg_byte) v, options(nostack));
                    u64::from(v)
                }
                2 => {
                    let mut v = delta as u16;
                    asm!("lock xadd word ptr [{p}], {v:x}", p = in(reg) ptr, v = inout(reg) v, options(nostack));
                    u64::from(v)
                }
                4 => {
                    let mut v = delta as u32;
                    asm!("lock xadd dword ptr [{p}], {v:e}", p = in(reg) ptr, v = inout(reg) v, options(nostack));
                    u64::from(v)
                }
                _ => {
                    let mut v = delta;
                    asm!("lock xadd qword ptr [{p}], {v}", p = in(reg) ptr, v = inout(reg) v, options(nostack));
                    v
                }
            }
        }
    }

    /// # Safety
    /// `ptr` must be naturally aligned to `bytes` (1/2/4/8) and valid for writable guest RAM.
    pub unsafe fn swap(ptr: *mut u8, desired: u64, bytes: u8) -> u64 {
        // SAFETY: Caller guarantees alignment and writable pinned guest RAM.
        unsafe {
            match bytes {
                1 => {
                    let mut v = desired as u8;
                    asm!("xchg byte ptr [{p}], {v}", p = in(reg) ptr, v = inout(reg_byte) v, options(nostack));
                    u64::from(v)
                }
                2 => {
                    let mut v = desired as u16;
                    asm!("xchg word ptr [{p}], {v:x}", p = in(reg) ptr, v = inout(reg) v, options(nostack));
                    u64::from(v)
                }
                4 => {
                    let mut v = desired as u32;
                    asm!("xchg dword ptr [{p}], {v:e}", p = in(reg) ptr, v = inout(reg) v, options(nostack));
                    u64::from(v)
                }
                _ => {
                    let mut v = desired;
                    asm!("xchg qword ptr [{p}], {v}", p = in(reg) ptr, v = inout(reg) v, options(nostack));
                    v
                }
            }
        }
    }

    /// # Safety
    /// `ptr` must be 16-byte aligned and valid for read/write pinned guest RAM, and the host CPU
    /// must support `CMPXCHG16B` (`std::arch::is_x86_feature_detected!("cmpxchg16b")`).
    pub unsafe fn cas16(ptr: *mut u8, expected: u128, desired: u128) -> u128 {
        let mut exp_lo = expected as u64;
        let mut exp_hi = (expected >> 64) as u64;
        let des_lo = desired as u64;
        let des_hi = (desired >> 64) as u64;
        // SAFETY: Caller guarantees 16-byte alignment, writable pinned guest RAM, and
        // `cmpxchg16b` support. Pin `ptr` to `r8` and `des_lo` to `r9` explicitly so LLVM
        // cannot allocate `ptr` to `rbx` under `-O3` before swapping `rbx` around
        // `lock cmpxchg16b`; both `rbx` and `r9` are restored by the second `xchg`.
        unsafe {
            asm!(
                "xchg rbx, r9",
                "lock cmpxchg16b [r8]",
                "xchg rbx, r9",
                in("r8") ptr,
                in("r9") des_lo,
                inout("rax") exp_lo,
                inout("rdx") exp_hi,
                in("rcx") des_hi,
                options(nostack),
            );
        }
        u128::from(exp_lo) | (u128::from(exp_hi) << 64)
    }
}

#[cfg(target_arch = "x86_64")]
pub use x64::{cas, cas16, fetch_add, load_aligned, store_aligned, swap};

/// Reads a naturally aligned 1/2/4/8-byte scalar directly from a [`fyrun_types::PinnedGuestSlice`].
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub(crate) fn pinned_read_scalar(
    slice: &fyrun_types::PinnedGuestSlice,
    offset: usize,
    bytes: &mut [u8],
) -> Result<bool, fyrun_types::VmmError> {
    if !slice.prot().read {
        return Err(fyrun_types::VmmError::MemoryMap(
            "guest RAM region is not readable".into(),
        ));
    }
    let len = bytes.len();
    if !matches!(len, 1 | 2 | 4 | 8) {
        return Ok(false);
    }
    if offset.checked_add(len).is_none_or(|end| end > slice.len()) {
        return Ok(false);
    }
    let ptr = slice.host_ptr().wrapping_add(offset);
    if !(ptr as usize).is_multiple_of(len) {
        return Err(fyrun_types::VmmError::MemoryMap(
            "guest RAM backing is not naturally aligned for atomic access".into(),
        ));
    }
    // SAFETY: `offset + len <= slice.len()`, naturally aligned, readable pinned guest RAM.
    unsafe { load_aligned(ptr, bytes) };
    Ok(true)
}

/// Writes a naturally aligned 1/2/4/8-byte scalar directly to a [`fyrun_types::PinnedGuestSlice`].
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub(crate) fn pinned_write_scalar(
    slice: &fyrun_types::PinnedGuestSlice,
    offset: usize,
    bytes: &[u8],
) -> Result<bool, fyrun_types::VmmError> {
    if !slice.prot().write {
        return Err(fyrun_types::VmmError::MemoryMap(
            "guest RAM region is not writable".into(),
        ));
    }
    let len = bytes.len();
    if !matches!(len, 1 | 2 | 4 | 8) {
        return Ok(false);
    }
    if offset.checked_add(len).is_none_or(|end| end > slice.len()) {
        return Ok(false);
    }
    let ptr = slice.host_ptr().wrapping_add(offset);
    if !(ptr as usize).is_multiple_of(len) {
        return Err(fyrun_types::VmmError::MemoryMap(
            "guest RAM backing is not naturally aligned for atomic access".into(),
        ));
    }
    // SAFETY: `offset + len <= slice.len()`, naturally aligned, writable pinned guest RAM.
    unsafe { store_aligned(ptr, bytes) };
    Ok(true)
}

/// Executes a naturally aligned 1/2/4/8-byte LSE atomic directly on a [`fyrun_types::PinnedGuestSlice`].
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub(crate) fn pinned_atomic_rmw(
    slice: &fyrun_types::PinnedGuestSlice,
    offset: usize,
    op: crate::atomic::AtomicOp,
    operand: u64,
    compare: u64,
    bytes: u8,
) -> Result<Option<u64>, fyrun_types::VmmError> {
    if !slice.prot().read || !slice.prot().write {
        return Err(fyrun_types::VmmError::MemoryMap(
            "guest RAM region requires read/write permissions for atomic op".into(),
        ));
    }
    if !matches!(bytes, 1 | 2 | 4 | 8) {
        return Ok(None);
    }
    if offset
        .checked_add(usize::from(bytes))
        .is_none_or(|end| end > slice.len())
    {
        return Ok(None);
    }
    let ptr = slice.host_ptr().wrapping_add(offset);
    if !(ptr as usize).is_multiple_of(usize::from(bytes)) {
        return Err(fyrun_types::VmmError::MemoryMap(
            "guest RAM backing is not naturally aligned for atomic access".into(),
        ));
    }
    // SAFETY: `offset + bytes <= slice.len()`, naturally aligned, writable pinned guest RAM.
    Ok(Some(unsafe {
        atomic_ram_op(ptr, op, operand, compare, bytes)
    }))
}

/// Return the zero-extended old value of a width-exact hardware RMW.
///
/// # Safety
/// `ptr` must be naturally aligned and pin read/write RAM for `bytes` (1/2/4/8).
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[inline]
pub(crate) unsafe fn atomic_ram_op(
    ptr: *mut u8,
    op: crate::atomic::AtomicOp,
    operand: u64,
    compare: u64,
    bytes: u8,
) -> u64 {
    use crate::atomic::{self, AtomicOp};
    // SAFETY: The caller checked alignment, width and read/write access.
    unsafe {
        match op {
            AtomicOp::Cas => cas(ptr, compare, operand, bytes),
            AtomicOp::Swp => swap(ptr, operand, bytes),
            AtomicOp::LdAdd => fetch_add(ptr, operand, bytes),
            AtomicOp::LdClr | AtomicOp::LdEor | AtomicOp::LdSet => update(ptr, bytes, |cur| {
                atomic::compute_lse(op, cur, operand, bytes).1
            }),
        }
    }
}

/// # Safety
/// `ptr` must pin naturally aligned read/write RAM for `bytes` (1/2/4/8).
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub(crate) unsafe fn update(ptr: *mut u8, bytes: u8, next: impl Fn(u64) -> u64) -> u64 {
    let mut buf = [0u8; 8];
    // SAFETY: The caller checked alignment, width and read/write access.
    unsafe {
        load_aligned(ptr, &mut buf[..usize::from(bytes)]);
        let mut cur = u64::from_le_bytes(buf);
        loop {
            let prev = cas(ptr, cur, next(cur), bytes);
            if prev == cur {
                return cur;
            }
            cur = prev;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
unsafe fn raw_cas_pair(
    base: *mut u8,
    region_len: usize,
    prot: fyrun_types::MemoryProt,
    offset: usize,
    expected: u128,
    desired: u128,
    bytes: u8,
) -> Result<Option<u128>, fyrun_types::VmmError> {
    if !prot.read || !prot.write {
        return Err(fyrun_types::VmmError::MemoryMap(
            "guest RAM region requires read/write permissions for atomic op".into(),
        ));
    }
    if !matches!(bytes, 8 | 16)
        || offset
            .checked_add(usize::from(bytes))
            .is_none_or(|end| end > region_len)
    {
        return Ok(None);
    }
    let ptr = base.wrapping_add(offset);
    if !(ptr as usize).is_multiple_of(usize::from(bytes)) {
        return Err(fyrun_types::VmmError::MemoryMap(
            "guest RAM backing is not naturally aligned for atomic access".into(),
        ));
    }
    if bytes == 8 {
        // SAFETY: Caller pins `[base, base + region_len)` RW; bounds & 8-byte alignment verified.
        return Ok(Some(u128::from(unsafe {
            cas(ptr, expected as u64, desired as u64, 8)
        })));
    }
    if !std::arch::is_x86_feature_detected!("cmpxchg16b") {
        return Ok(None);
    }
    // SAFETY: Caller pins `[base, base + region_len)` RW; bounds, 16-byte alignment, and
    // `cmpxchg16b` CPU feature are all verified above.
    Ok(Some(unsafe { cas16(ptr, expected, desired) }))
}

/// Executes a single-copy 8-byte (`LOCK CMPXCHG`) or 16-byte (`LOCK CMPXCHG16B`) pair CAS on
/// a [`fyrun_types::PinnedGuestSlice`].
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub(crate) fn pinned_cas_pair(
    slice: &fyrun_types::PinnedGuestSlice,
    offset: usize,
    expected: u128,
    desired: u128,
    bytes: u8,
) -> Result<Option<u128>, fyrun_types::VmmError> {
    // SAFETY: `slice` pins `[slice.host_ptr(), +slice.len())` for the duration of this call.
    unsafe {
        raw_cas_pair(
            slice.host_ptr(),
            slice.len(),
            slice.prot(),
            offset,
            expected,
            desired,
            bytes,
        )
    }
}

/// Executes a single-copy 8-byte or 16-byte pair CAS directly on a [`fyrun_memory::RegionLease`].
#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
pub fn lease_cas_pair(
    lease: &fyrun_memory::RegionLease,
    pa: fyrun_types::Gpa,
    expected: u128,
    desired: u128,
    bytes: u8,
) -> Result<Option<u128>, fyrun_types::VmmError> {
    if !matches!(bytes, 8 | 16) || !pa.0.is_multiple_of(u64::from(bytes)) {
        return Ok(None);
    }
    let Some(offset) = pa.0.checked_sub(lease.gpa().0) else {
        return Ok(None);
    };
    let Ok(offset) = usize::try_from(offset) else {
        return Ok(None);
    };
    // SAFETY: `lease` pins `[lease.host_ptr(), +lease.len())` for the duration of this call.
    unsafe {
        raw_cas_pair(
            lease.host_ptr(),
            lease.len(),
            lease.prot(),
            offset,
            expected,
            desired,
            bytes,
        )
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub fn lease_cas_pair(
    _: &fyrun_memory::RegionLease,
    _: fyrun_types::Gpa,
    _: u128,
    _: u128,
    _: u8,
) -> Result<Option<u128>, fyrun_types::VmmError> {
    Ok(None)
}

#[cfg(all(test, target_arch = "x86_64"))]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use fyrun_memory::GuestMemoryManager;
    use fyrun_types::{Gpa, GuestMemory};

    #[repr(align(16))]
    struct Aligned16([u8; 16]);

    #[test]
    fn cas16_and_pinned_lease_pair_match_and_mismatch() -> Result<(), fyrun_types::VmmError> {
        if !std::arch::is_x86_feature_detected!("cmpxchg16b") {
            return Ok(());
        }
        let init: u128 = 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff01;
        let next: u128 = 0xfeed_face_cafe_babe_0123_4567_89ab_cdef;
        let mut cell = Aligned16(init.to_le_bytes());
        // SAFETY: `cell` is 16-byte aligned and uniquely owned; `cmpxchg16b` checked above.
        unsafe {
            assert_eq!(cas16(cell.0.as_mut_ptr(), init ^ 1, next), init);
            assert_eq!(u128::from_le_bytes(cell.0), init);
            assert_eq!(cas16(cell.0.as_mut_ptr(), init, next), init);
            assert_eq!(u128::from_le_bytes(cell.0), next);
        }
        let mem = GuestMemoryManager::new_ram(fyrun_types::MemoryLayout::linux_default(), 4 << 20)?;
        let base = 0x1000;
        mem.write_gpa(Gpa(base + 0x10), &init.to_le_bytes())?;
        let slice = mem.pin_range(Gpa(base), 64)?;
        assert_eq!(
            pinned_cas_pair(&slice, 0x10, init ^ 2, next, 16)?,
            Some(init)
        );
        assert_eq!(pinned_cas_pair(&slice, 0x10, init, next, 16)?, Some(init));
        let lease = mem.acquire_lease(Gpa(base), 64)?;
        assert_eq!(
            lease_cas_pair(&lease, Gpa(base + 0x10), next, init, 16)?,
            Some(next)
        );
        let v8 = 0xdead_beef_1234_5678u128;
        mem.write_gpa(Gpa(base + 0x28), &(v8 as u64).to_le_bytes())?;
        assert_eq!(
            lease_cas_pair(&lease, Gpa(base + 0x28), v8 ^ 1, 0x55aa, 8)?,
            Some(v8)
        );
        assert_eq!(
            lease_cas_pair(&lease, Gpa(base + 0x28), v8, 0x55aa, 8)?,
            Some(v8)
        );
        assert_eq!(
            lease_cas_pair(&lease, Gpa(base + 0x18), init, next, 16)?,
            None
        );
        Ok(())
    }
}
