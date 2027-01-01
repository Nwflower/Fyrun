//! Shared-section host RAM backing for ARM64 machines so native GPU imports
//! (`SURFACE_PAGES` and VideoToolbox `VT_MESSAGE`) can map guest pages via OS handles.
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{MemoryLayout, VmmError};
use std::sync::Arc;

#[cfg(any(all(windows, target_arch = "x86_64"), target_os = "linux"))]
struct SectionBacking(fyrun_host::SharedRegion);

// SAFETY: `SharedRegion` owns a stable page-aligned mapping until drop. Guest memory
// accesses route through opaque `guest_mem_ops` loads/stores without Rust aliasing refs.
#[cfg(any(all(windows, target_arch = "x86_64"), target_os = "linux"))]
unsafe impl fyrun_memory::MemoryBacking for SectionBacking {
    fn as_ptr(&self) -> *mut u8 {
        self.0.as_ptr()
    }
    fn len(&self) -> usize {
        self.0.len()
    }
    fn host_region_kind(&self) -> fyrun_types::HostRegionKind {
        self.0.region_kind()
    }
}

/// Allocates ARM64 guest RAM backed by a shareable OS section (`WindowsSection` / `LinuxMemfd`)
/// where supported, falling back to anonymous page-aligned host RAM on other targets.
pub(super) fn allocate_guest_ram(
    layout: MemoryLayout,
    ram_size: u64,
) -> Result<Arc<GuestMemoryManager>, VmmError> {
    #[cfg(any(all(windows, target_arch = "x86_64"), target_os = "linux"))]
    {
        let size = usize::try_from(ram_size)
            .map_err(|_| VmmError::InvalidConfig("ram_size exceeds host usize".into()))?;
        let backing: Arc<dyn fyrun_memory::MemoryBacking> =
            Arc::new(SectionBacking(fyrun_host::SharedRegion::new(size)?));
        Ok(Arc::new(GuestMemoryManager::from_layout_and_backing(
            layout, backing,
        )?))
    }
    #[cfg(not(any(all(windows, target_arch = "x86_64"), target_os = "linux")))]
    {
        Ok(Arc::new(GuestMemoryManager::new_ram(layout, ram_size)?))
    }
}
