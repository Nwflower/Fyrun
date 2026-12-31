//! OS-shareable host memory regions (`SharedRegion`, `SharedView`) and W^X dual-mapped JIT arenas.

use std::ptr;
use std::sync::atomic::{Ordering, fence};

use vmm_contracts::{HostMapping, HostRegionKind, HostRegionSlice, MemoryProt, VmmError};

use crate::shm_os::{Backing, unmap_view};

/// Host virtual memory page alignment required by all shareable memory allocations.
pub const HOST_PAGE_SIZE: usize = 4096;

fn validate_region_len(len: usize) -> Result<(), VmmError> {
    if len == 0 || !len.is_multiple_of(HOST_PAGE_SIZE) {
        return Err(VmmError::InvalidConfig(format!(
            "shared region length {len} must be non-zero and {HOST_PAGE_SIZE}-byte aligned"
        )));
    }
    Ok(())
}

fn validate_view_range(region_len: usize, offset: u64, len: usize) -> Result<(), VmmError> {
    if len == 0 || !len.is_multiple_of(HOST_PAGE_SIZE) {
        return Err(VmmError::InvalidConfig(format!(
            "secondary view length {len} must be non-zero and {HOST_PAGE_SIZE}-byte aligned"
        )));
    }
    if !offset.is_multiple_of(HOST_PAGE_SIZE as u64) {
        return Err(VmmError::InvalidConfig(format!(
            "secondary view offset {offset:#x} must be {HOST_PAGE_SIZE}-byte aligned"
        )));
    }
    let end = offset
        .checked_add(len as u64)
        .ok_or_else(|| VmmError::InvalidConfig("secondary view range overflow".into()))?;
    if end > region_len as u64 {
        return Err(VmmError::InvalidConfig(format!(
            "secondary view [{offset:#x}..{end:#x}) exceeds region size {region_len:#x}"
        )));
    }
    Ok(())
}

/// Secondary virtual mapping aliasing physical pages inside a [`SharedRegion`].
pub struct SharedView {
    map_base: *mut u8,
    ptr: *mut u8,
    len: usize,
    map_len: usize,
}

// SAFETY: OS virtual mappings are process-wide and safe to transfer or reference across threads;
// callers synchronize concurrent interior reads/writes to the mapped bytes.
unsafe impl Send for SharedView {}
// SAFETY: Sharing `&SharedView` exposes only raw pointers/length; synchronization of interior
// memory accesses is governed by the caller (e.g. `GuestMemory` atomic/volatile accessors).
unsafe impl Sync for SharedView {}

impl SharedView {
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for SharedView {
    fn drop(&mut self) {
        unmap_view(self.map_base, self.map_len);
        self.map_base = ptr::null_mut();
        self.ptr = ptr::null_mut();
    }
}

/// RAII owner of an OS-shareable memory object (Windows Section or Linux `memfd`) and primary view.
pub struct SharedRegion {
    backing: Backing,
    map_base: *mut u8,
    ptr: *mut u8,
    len: usize,
    map_len: usize,
}

// SAFETY: Section handles / memfds and their mapped views are process-wide kernel objects safe to
// send across threads; drop occurs only once when the unique `SharedRegion` owner is destroyed.
unsafe impl Send for SharedRegion {}
// SAFETY: Concurrent callers may query raw pointers, handles, or map secondary views safely
// because OS section/memfd mapping calls are kernel-synchronized.
unsafe impl Sync for SharedRegion {}

impl SharedRegion {
    /// Transfer one restricted mapping to the authenticated local child.
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub fn export_to(
        &self,
        child: &crate::ContainedProcess,
        stream: &mut crate::IpcStream,
        writable: bool,
    ) -> std::io::Result<()> {
        self.backing.export(child, stream, writable)
    }

    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    pub(crate) fn import(resource: crate::ipc::Resource, len: usize) -> Result<Self, VmmError> {
        validate_region_len(len)?;
        let backing = Backing::import(resource);
        let (map_base, ptr, map_len) = backing.map_rw_view(0, len)?;
        Ok(Self {
            backing,
            map_base,
            ptr,
            len,
            map_len,
        })
    }

    /// Allocates a new OS-shareable memory region of `len` bytes (must be non-zero, 4 KiB aligned).
    pub fn new(len: usize) -> Result<Self, VmmError> {
        validate_region_len(len)?;
        let backing = Backing::create(len, false)?;
        let (map_base, ptr, map_len) = backing.map_rw_primary(len)?;
        Ok(Self {
            backing,
            map_base,
            ptr,
            len,
            map_len,
        })
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn region_kind(&self) -> HostRegionKind {
        self.backing.region_kind()
    }

    /// Converts this region into a hypervisor-ready [`HostMapping`] anchored at offset 0.
    pub fn as_host_mapping(&self, prot: MemoryProt, track_dirty: bool) -> HostMapping {
        HostMapping {
            host_ptr: self.ptr as usize,
            byte_len: self.len as u64,
            backing: self.region_kind(),
            backing_offset: 0,
            prot,
            track_dirty,
        }
    }

    /// Describes a validated page-aligned sub-range for zero-copy GPU/DMA sharing.
    pub fn region_slice(&self, offset: u64, len: usize) -> Result<HostRegionSlice, VmmError> {
        validate_view_range(self.len, offset, len)?;
        Ok(HostRegionSlice {
            kind: self.region_kind(),
            byte_offset: offset,
            byte_len: len as u64,
        })
    }

    /// Maps an independent virtual view over `[offset..offset + len)` aliasing the same physical pages.
    pub fn map_secondary_view(&self, offset: u64, len: usize) -> Result<SharedView, VmmError> {
        validate_view_range(self.len, offset, len)?;
        let (map_base, ptr, map_len) = self.backing.map_rw_view(offset, len)?;
        Ok(SharedView {
            map_base,
            ptr,
            len,
            map_len,
        })
    }
}

impl Drop for SharedRegion {
    fn drop(&mut self) {
        // Unmap the primary view before `self.backing` closes its OS handle/fd.
        unmap_view(self.map_base, self.map_len);
        self.map_base = ptr::null_mut();
        self.ptr = ptr::null_mut();
    }
}

/// W^X dual-mapped code arena backed by one Section / `memfd`: one RW writer view + one RX view.
///
/// Eliminates long-lived RWX virtual pages and avoids expensive `VirtualProtect`/`mprotect` TLB
/// shootdowns during JIT code emission.
pub struct DualMappedCodeRegion {
    backing: Backing,
    rw_base: *mut u8,
    rw_len: usize,
    rx_base: *mut u8,
    rx_len: usize,
    len: usize,
}

// SAFETY: Both RW and RX views belong to a single process-wide OS backing; unique ownership ensures
// deterministic unmap-before-close teardown on drop.
unsafe impl Send for DualMappedCodeRegion {}
// SAFETY: Shared references only expose raw addresses and length; mutation goes through `&mut self`
// (`write_code`) or explicit caller synchronization.
unsafe impl Sync for DualMappedCodeRegion {}

impl DualMappedCodeRegion {
    /// Creates a W^X dual-mapped arena of `len` bytes (must be non-zero, 4 KiB aligned).
    pub fn new(len: usize) -> Result<Self, VmmError> {
        validate_region_len(len)?;
        let backing = Backing::create(len, true)?;
        let (rw_base, _rw_ptr, rw_len) = backing.map_rw_view(0, len)?;
        let (rx_base, _rx_ptr, rx_len) = match backing.map_rx_view(len) {
            Ok(mapped) => mapped,
            Err(err) => {
                unmap_view(rw_base, rw_len);
                return Err(err);
            }
        };
        Ok(Self {
            backing,
            rw_base,
            rw_len,
            rx_base,
            rx_len,
            len,
        })
    }

    pub fn rw_ptr(&self) -> *mut u8 {
        self.rw_base
    }

    pub fn rx_ptr(&self) -> *const u8 {
        self.rx_base.cast_const()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn region_kind(&self) -> HostRegionKind {
        self.backing.region_kind()
    }

    /// Writes machine code into the RW view at `offset` and returns the corresponding RX entry pointer.
    pub fn write_code(&mut self, offset: usize, code: &[u8]) -> Result<*const u8, VmmError> {
        let end = offset
            .checked_add(code.len())
            .ok_or_else(|| VmmError::InvalidConfig("code write range overflow".into()))?;
        if end > self.len {
            return Err(VmmError::InvalidConfig(format!(
                "code write [{offset:#x}..{end:#x}) exceeds arena size {:#x}",
                self.len
            )));
        }
        // SAFETY: `offset + code.len() <= self.len`, `self.rw_base` is a writable mapped view of
        // `self.len` bytes, and `&mut self` prevents overlapping Rust borrows with `code`.
        unsafe {
            ptr::copy_nonoverlapping(code.as_ptr(), self.rw_base.add(offset), code.len());
        }
        // Ensure emitted bytes are globally visible before branching through the RX alias.
        fence(Ordering::SeqCst);
        self.flush_instruction_cache(offset, code.len())?;
        Ok(self.rx_ptr().wrapping_add(offset))
    }

    /// Publish a modified range through its executable alias. The caller must
    /// exclude concurrent execution while modifying and publishing instructions.
    pub fn flush_instruction_cache(&self, offset: usize, len: usize) -> Result<(), VmmError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(VmmError::InvalidConfig("code flush outside arena".into()));
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        if len != 0 {
            use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let rx = self.rx_ptr().wrapping_add(offset);
            // SAFETY: self pins the checked RX byte range in the current process.
            // The pseudo-handle needs no release and the API retains no pointers.
            if unsafe { FlushInstructionCache(GetCurrentProcess(), rx.cast(), len) } == 0 {
                return Err(VmmError::MemoryMap(format!(
                    "FlushInstructionCache failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
        }
        Ok(())
    }
}

impl Drop for DualMappedCodeRegion {
    fn drop(&mut self) {
        unmap_view(self.rx_base, self.rx_len);
        unmap_view(self.rw_base, self.rw_len);
        self.rx_base = ptr::null_mut();
        self.rw_base = ptr::null_mut();
    }
}
