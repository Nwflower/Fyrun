//! Lock-free guest RAM contracts and lease-backed pinned slices (Layer 0).

use std::any::Any;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::{Gpa, MemoryProt, VmmError, guest_mem_ops};

/// Pinned slice of guest physical memory keeping its host backing alive until dropped.
///
/// Returned by [`GuestMemory::pin_range`] so DMA, VirtIO, NVMe, and `reims-graphics-pci`
/// Shared Pool consumers hold a real lifetime pin rather than an unowned raw address.
pub struct PinnedGuestSlice {
    host_ptr: NonNull<u8>,
    len: usize,
    prot: MemoryProt,
    _pin: Arc<dyn Any + Send + Sync>,
}

// SAFETY: `PinnedGuestSlice` pins immutable backing metadata and routes all guest-RAM access
// through `guest_mem_ops` opaque machine loads/stores (never creating aliasing `&mut [u8]`).
unsafe impl Send for PinnedGuestSlice {}
unsafe impl Sync for PinnedGuestSlice {}

impl PinnedGuestSlice {
    /// Constructs a pinned guest memory slice backed by an owning pin guard.
    ///
    /// # Safety
    /// Caller must guarantee `host_ptr` remains valid and mapped for `len` bytes for at least
    /// as long as `pin` is alive, and tolerates concurrent opaque guest-RAM loads/stores.
    pub unsafe fn new(
        host_ptr: NonNull<u8>,
        len: usize,
        prot: MemoryProt,
        pin: Arc<dyn Any + Send + Sync>,
    ) -> Self {
        Self {
            host_ptr,
            len,
            prot,
            _pin: pin,
        }
    }

    pub fn host_ptr(&self) -> *mut u8 {
        self.host_ptr.as_ptr()
    }

    pub fn host_va(&self) -> usize {
        self.host_ptr.as_ptr() as usize
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn prot(&self) -> MemoryProt {
        self.prot
    }

    /// Reads bytes via `guest_mem_ops` opaque loads (no Rust mixed-size atomic UB).
    pub fn read_atomic(&self, offset: usize, dst: &mut [u8]) -> Result<(), VmmError> {
        if !self.prot.read {
            return Err(VmmError::MemoryMap("pinned slice is not readable".into()));
        }
        let end = offset
            .checked_add(dst.len())
            .ok_or_else(|| VmmError::MemoryMap("pinned read offset overflow".into()))?;
        if end > self.len {
            return Err(VmmError::MemoryMap("pinned read out of bounds".into()));
        }
        if !dst.is_empty() {
            // SAFETY: `[offset..end)` is within `self.len` and pinned by `self._pin`.
            unsafe { guest_mem_ops::guest_read_bytes(self.host_ptr.as_ptr().add(offset), dst) };
        }
        Ok(())
    }

    /// Writes bytes via `guest_mem_ops` opaque stores (no Rust mixed-size atomic UB).
    pub fn write_atomic(&self, offset: usize, src: &[u8]) -> Result<(), VmmError> {
        if !self.prot.write {
            return Err(VmmError::MemoryMap("pinned slice is not writable".into()));
        }
        let end = offset
            .checked_add(src.len())
            .ok_or_else(|| VmmError::MemoryMap("pinned write offset overflow".into()))?;
        if end > self.len {
            return Err(VmmError::MemoryMap("pinned write out of bounds".into()));
        }
        if !src.is_empty() {
            // SAFETY: `[offset..end)` is within `self.len` and pinned by `self._pin`.
            unsafe { guest_mem_ops::guest_write_bytes(self.host_ptr.as_ptr().add(offset), src) };
        }
        Ok(())
    }

    /// Loads an aligned little-endian `u32` at `offset` with Acquire ordering.
    pub fn load_u32_acquire(&self, offset: usize) -> Result<u32, VmmError> {
        if !self.prot.read {
            return Err(VmmError::MemoryMap("pinned slice is not readable".into()));
        }
        let end = offset
            .checked_add(4)
            .ok_or_else(|| VmmError::MemoryMap("pinned u32 load offset overflow".into()))?;
        if end > self.len {
            return Err(VmmError::MemoryMap("pinned u32 load out of bounds".into()));
        }
        // SAFETY: `[offset..offset+4)` is within `self.len` and pinned by `self._pin`.
        Ok(unsafe { guest_mem_ops::guest_load_u32_acquire(self.host_ptr.as_ptr().add(offset)) })
    }

    /// Stores an aligned little-endian `u32` at `offset` with Release ordering.
    pub fn store_u32_release(&self, offset: usize, val: u32) -> Result<(), VmmError> {
        if !self.prot.write {
            return Err(VmmError::MemoryMap("pinned slice is not writable".into()));
        }
        let end = offset
            .checked_add(4)
            .ok_or_else(|| VmmError::MemoryMap("pinned u32 store offset overflow".into()))?;
        if end > self.len {
            return Err(VmmError::MemoryMap("pinned u32 store out of bounds".into()));
        }
        // SAFETY: `[offset..offset+4)` is within `self.len` and pinned by `self._pin`.
        unsafe { guest_mem_ops::guest_store_u32_release(self.host_ptr.as_ptr().add(offset), val) };
        Ok(())
    }
}

/// Lock-free guest RAM contract shared by DMA devices, VirtIO rings, and ARM64 JIT SoftTLB.
///
/// Implementations use atomic memory ops and pinned leases; they never form long-lived
/// `&mut [u8]` references over live guest RAM.
pub trait GuestMemory: Send + Sync {
    fn ram_size(&self) -> u64;
    fn read_gpa(&self, gpa: Gpa, dst: &mut [u8]) -> Result<(), VmmError>;
    fn write_gpa(&self, gpa: Gpa, src: &[u8]) -> Result<(), VmmError>;
    fn load_u16_atomic(&self, gpa: Gpa) -> Result<u16, VmmError>;
    fn store_u16_atomic(&self, gpa: Gpa, val: u16) -> Result<(), VmmError>;
    /// Pins `[gpa..gpa+len)` inside a single mapped region, returning a lease-backed slice that
    /// prevents unmap/free UAF until dropped (replaces unowned raw host pointers).
    fn pin_range(&self, gpa: Gpa, len: usize) -> Result<PinnedGuestSlice, VmmError>;
}
