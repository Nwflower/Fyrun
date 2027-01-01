//! Host RAM backing selection for ARM64 machines:
//! shared OS sections (`WindowsSection` / `LinuxMemfd`) are allocated only when a
//! native GPU is attached with guest RAM import enabled; all other machines use
//! ordinary anonymous page-aligned host memory.
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{MemoryLayout, VmmError};
use std::sync::Arc;

pub(super) const RAM_IMPORT_FALLBACK_HINT: &str = "retry with --reims-gpu-ram-import off (disables hardware video decode and increases display/surface copies)";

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

/// Allocates ARM64 guest RAM. When `shared` is true on a supported host, uses a
/// shareable OS section (`WindowsSection` / `LinuxMemfd`); otherwise uses anonymous RAM.
pub(super) fn allocate_guest_ram(
    layout: MemoryLayout,
    ram_size: u64,
    shared: bool,
) -> Result<Arc<GuestMemoryManager>, VmmError> {
    if !shared {
        return Ok(Arc::new(GuestMemoryManager::new_ram(layout, ram_size)?));
    }
    #[cfg(any(all(windows, target_arch = "x86_64"), target_os = "linux"))]
    {
        allocate_shared_guest_ram_with(layout, ram_size, fyrun_host::SharedRegion::new)
    }
    #[cfg(not(any(all(windows, target_arch = "x86_64"), target_os = "linux")))]
    {
        Ok(Arc::new(GuestMemoryManager::new_ram(layout, ram_size)?))
    }
}

#[cfg(any(all(windows, target_arch = "x86_64"), target_os = "linux"))]
fn allocate_shared_guest_ram_with(
    layout: MemoryLayout,
    ram_size: u64,
    alloc: impl FnOnce(usize) -> Result<fyrun_host::SharedRegion, VmmError>,
) -> Result<Arc<GuestMemoryManager>, VmmError> {
    let size = usize::try_from(ram_size)
        .map_err(|_| VmmError::InvalidConfig("ram_size exceeds host usize".into()))?;
    let region = alloc(size).map_err(|err| {
        VmmError::MemoryMap(format!(
            "ARM64 shared guest RAM allocation failed: {err}; {RAM_IMPORT_FALLBACK_HINT}"
        ))
    })?;
    let backing: Arc<dyn fyrun_memory::MemoryBacking> = Arc::new(SectionBacking(region));
    Ok(Arc::new(GuestMemoryManager::from_layout_and_backing(
        layout, backing,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Arm64MachineConfig, RAM_BASE};
    use fyrun_types::{Gpa, HostRegionKind};

    #[test]
    fn anonymous_and_shared_backing_follow_flag() {
        let layout = Arm64MachineConfig::vmapple(16 << 20)
            .memory_layout()
            .unwrap();
        let anon = allocate_guest_ram(layout, 16 << 20, false).unwrap();
        let anon_lease = anon.acquire_lease(Gpa(RAM_BASE), 0x4000).unwrap();
        assert_eq!(anon_lease.host_region_kind(), HostRegionKind::Anonymous);

        #[cfg(any(all(windows, target_arch = "x86_64"), target_os = "linux"))]
        {
            let shared = allocate_guest_ram(layout, 16 << 20, true).unwrap();
            let shared_lease = shared.acquire_lease(Gpa(RAM_BASE), 0x4000).unwrap();
            assert_ne!(shared_lease.host_region_kind(), HostRegionKind::Anonymous);
        }
    }

    #[cfg(any(all(windows, target_arch = "x86_64"), target_os = "linux"))]
    #[test]
    fn shared_allocation_failure_includes_off_fallback_hint() {
        let layout = Arm64MachineConfig::vmapple(16 << 20)
            .memory_layout()
            .unwrap();
        let err = allocate_shared_guest_ram_with(layout, 16 << 20, |_| {
            Err(VmmError::MemoryMap("commit limit exhausted".into()))
        })
        .err()
        .expect("injected failure must propagate");
        let msg = err.to_string();
        assert!(msg.contains("commit limit exhausted"), "{msg}");
        assert!(msg.contains("--reims-gpu-ram-import off"), "{msg}");
        assert!(msg.contains("hardware video decode"), "{msg}");
        assert!(msg.contains("copies"), "{msg}");
    }
}
