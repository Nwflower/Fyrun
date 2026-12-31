//! Shared opaque guest-RAM access primitives (`contracts-v1.2`, Layer 0).
//!
//! Guest physical memory is concurrently mutated by host vCPUs (outside the Rust abstract
//! machine) and multi-threaded DMA/VirtIO workers using mixed access widths (byte/word/qword
//! bulk copies alongside 16-bit VirtIO ring indices). Standard `std::sync::atomic` explicitly
//! forbids mixed-size concurrent atomic accesses on overlapping bytes.
//!
//! Routing ALL guest-RAM accesses (including `PinnedGuestSlice`, `RegionLease`, and
//! `GuestMemoryManager`) through this single module isolates the boundary via opaque `asm!`
//! memory instructions on x86-64 hosts (preventing LLVM alias/race miscompilations while
//! preserving x86-64 TSO single-copy atomicity for naturally aligned 16-bit loads/stores).

#[cfg(target_arch = "x86_64")]
use core::arch::asm;
use core::sync::atomic::{Ordering, compiler_fence};

/// Reads `dst.len()` bytes from pinned guest RAM `src` using opaque machine loads.
///
/// # Safety
/// `src` must point to valid, readable pinned guest memory for at least `dst.len()` bytes.
pub unsafe fn guest_read_bytes(src: *const u8, dst: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        let mut i = 0usize;
        let len = dst.len();
        while i < len && !((src as usize).wrapping_add(i)).is_multiple_of(8) {
            let byte: u8;
            // SAFETY: `i < len`, `src` is valid for `len` bytes; opaque byte load avoids Rust
            // mixed-size atomic UB while reading concurrently mutated guest RAM.
            unsafe {
                asm!(
                    "mov {val}, byte ptr [{ptr}]",
                    ptr = in(reg) src.add(i),
                    val = out(reg_byte) byte,
                    options(nostack, preserves_flags),
                );
            }
            dst[i] = byte;
            i += 1;
        }
        while len - i >= 8 {
            let word: u64;
            // SAFETY: `src.add(i)` is 8-byte aligned and valid for at least 8 bytes.
            unsafe {
                asm!(
                    "mov {val}, qword ptr [{ptr}]",
                    ptr = in(reg) src.add(i),
                    val = out(reg) word,
                    options(nostack, preserves_flags),
                );
            }
            dst[i..i + 8].copy_from_slice(&word.to_ne_bytes());
            i += 8;
        }
        while i < len {
            let byte: u8;
            // SAFETY: `i < len` and `src` is valid for `len` bytes.
            unsafe {
                asm!(
                    "mov {val}, byte ptr [{ptr}]",
                    ptr = in(reg) src.add(i),
                    val = out(reg_byte) byte,
                    options(nostack, preserves_flags),
                );
            }
            dst[i] = byte;
            i += 1;
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        for (i, slot) in dst.iter_mut().enumerate() {
            // SAFETY: `i < dst.len()` and `src` is valid for `dst.len()` bytes.
            *slot = unsafe { core::ptr::read_volatile(src.add(i)) };
        }
    }
}

/// Writes `src.len()` bytes into pinned guest RAM `dst` using opaque machine stores.
///
/// # Safety
/// `dst` must point to valid, writable pinned guest memory for at least `src.len()` bytes.
pub unsafe fn guest_write_bytes(dst: *mut u8, src: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    {
        let mut i = 0usize;
        let len = src.len();
        while i < len && !((dst as usize).wrapping_add(i)).is_multiple_of(8) {
            let byte = src[i];
            // SAFETY: `i < len` and `dst` is valid for `len` bytes.
            unsafe {
                asm!(
                    "mov byte ptr [{ptr}], {val}",
                    ptr = in(reg) dst.add(i),
                    val = in(reg_byte) byte,
                    options(nostack, preserves_flags),
                );
            }
            i += 1;
        }
        while len - i >= 8 {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(&src[i..i + 8]);
            let word = u64::from_ne_bytes(buf);
            // SAFETY: `dst.add(i)` is 8-byte aligned and valid for at least 8 bytes.
            unsafe {
                asm!(
                    "mov qword ptr [{ptr}], {val}",
                    ptr = in(reg) dst.add(i),
                    val = in(reg) word,
                    options(nostack, preserves_flags),
                );
            }
            i += 8;
        }
        while i < len {
            let byte = src[i];
            // SAFETY: `i < len` and `dst` is valid for `len` bytes.
            unsafe {
                asm!(
                    "mov byte ptr [{ptr}], {val}",
                    ptr = in(reg) dst.add(i),
                    val = in(reg_byte) byte,
                    options(nostack, preserves_flags),
                );
            }
            i += 1;
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        for (i, &byte) in src.iter().enumerate() {
            // SAFETY: `i < src.len()` and `dst` is valid for `src.len()` bytes.
            unsafe { core::ptr::write_volatile(dst.add(i), byte) };
        }
    }
}

/// Loads a little-endian `u16` from pinned guest RAM with Acquire ordering.
///
/// On x86-64, a 2-byte-aligned `mov r16, [ptr]` is hardware-atomic and carries TSO Acquire
/// semantics when paired with `compiler_fence(Ordering::Acquire)`.
///
/// # Safety
/// `ptr` must point to valid, readable pinned guest memory for at least 2 bytes.
pub unsafe fn guest_load_u16_acquire(ptr: *const u8) -> u16 {
    #[cfg(target_arch = "x86_64")]
    {
        if (ptr as usize).is_multiple_of(2) {
            let raw: u16;
            // SAFETY: `ptr` is 2-byte aligned and valid for 2 readable bytes.
            unsafe {
                asm!(
                    "mov {val:x}, word ptr [{ptr}]",
                    ptr = in(reg) ptr,
                    val = out(reg) raw,
                    options(nostack, preserves_flags),
                );
            }
            compiler_fence(Ordering::Acquire);
            return u16::from_le(raw);
        }
    }
    let mut buf = [0u8; 2];
    // SAFETY: `ptr` is valid for 2 readable bytes.
    unsafe { guest_read_bytes(ptr, &mut buf) };
    compiler_fence(Ordering::Acquire);
    u16::from_le_bytes(buf)
}

/// Stores a little-endian `u16` into pinned guest RAM with Release ordering.
///
/// On x86-64, a 2-byte-aligned `mov [ptr], r16` is hardware-atomic and carries TSO Release
/// semantics when preceded by `compiler_fence(Ordering::Release)`.
///
/// # Safety
/// `ptr` must point to valid, writable pinned guest memory for at least 2 bytes.
pub unsafe fn guest_store_u16_release(ptr: *mut u8, val: u16) {
    compiler_fence(Ordering::Release);
    #[cfg(target_arch = "x86_64")]
    {
        if (ptr as usize).is_multiple_of(2) {
            let raw = val.to_le();
            // SAFETY: `ptr` is 2-byte aligned and valid for 2 writable bytes.
            unsafe {
                asm!(
                    "mov word ptr [{ptr}], {val:x}",
                    ptr = in(reg) ptr,
                    val = in(reg) raw,
                    options(nostack, preserves_flags),
                );
            }
            return;
        }
    }
    // SAFETY: `ptr` is valid for 2 writable bytes.
    unsafe { guest_write_bytes(ptr, &val.to_le_bytes()) };
}

/// Loads a little-endian `u32` from pinned guest RAM with Acquire ordering.
///
/// On x86-64, a 4-byte-aligned `mov r32, [ptr]` is hardware-atomic and carries TSO Acquire
/// semantics when paired with `compiler_fence(Ordering::Acquire)`.
///
/// # Safety
/// `ptr` must point to valid, readable pinned guest memory for at least 4 bytes.
pub unsafe fn guest_load_u32_acquire(ptr: *const u8) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if (ptr as usize).is_multiple_of(4) {
            let raw: u32;
            // SAFETY: `ptr` is 4-byte aligned and valid for 4 readable bytes.
            unsafe {
                asm!(
                    "mov {val:e}, dword ptr [{ptr}]",
                    ptr = in(reg) ptr,
                    val = out(reg) raw,
                    options(nostack, preserves_flags),
                );
            }
            compiler_fence(Ordering::Acquire);
            return u32::from_le(raw);
        }
    }
    let mut buf = [0u8; 4];
    // SAFETY: `ptr` is valid for 4 readable bytes.
    unsafe { guest_read_bytes(ptr, &mut buf) };
    compiler_fence(Ordering::Acquire);
    u32::from_le_bytes(buf)
}

/// Stores a little-endian `u32` into pinned guest RAM with Release ordering.
///
/// On x86-64, a 4-byte-aligned `mov [ptr], r32` is hardware-atomic and carries TSO Release
/// semantics when preceded by `compiler_fence(Ordering::Release)`.
///
/// # Safety
/// `ptr` must point to valid, writable pinned guest memory for at least 4 bytes.
pub unsafe fn guest_store_u32_release(ptr: *mut u8, val: u32) {
    compiler_fence(Ordering::Release);
    #[cfg(target_arch = "x86_64")]
    {
        if (ptr as usize).is_multiple_of(4) {
            let raw = val.to_le();
            // SAFETY: `ptr` is 4-byte aligned and valid for 4 writable bytes.
            unsafe {
                asm!(
                    "mov dword ptr [{ptr}], {val:e}",
                    ptr = in(reg) ptr,
                    val = in(reg) raw,
                    options(nostack, preserves_flags),
                );
            }
            return;
        }
    }
    // SAFETY: `ptr` is valid for 4 writable bytes.
    unsafe { guest_write_bytes(ptr, &val.to_le_bytes()) };
}

/// Full sequentially consistent hardware memory barrier between guest-RAM index stores and
/// wake-threshold loads (e.g., RWLN v1 `producer`/`consumer` vs `wake_at`/`space_at`).
#[inline]
pub fn guest_seq_cst_fence() {
    core::sync::atomic::fence(Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u32_acquire_release_and_seq_cst_roundtrip() {
        let mut buf = [0u32; 4];
        let ptr = buf.as_mut_ptr().cast::<u8>();
        // SAFETY: `buf` is 4-byte aligned and owns 16 writable bytes.
        unsafe {
            guest_store_u32_release(ptr.add(4), 0x1234_5678);
            guest_seq_cst_fence();
            assert_eq!(guest_load_u32_acquire(ptr.add(4)), 0x1234_5678);
        }
    }
}
