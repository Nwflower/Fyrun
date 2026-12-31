//! Minimal `fyrun_hypervisor::HypervisorVm` adapter routing ARM64 PCIe MSI-X to ITS or GICv2m.
use super::irq::route_msi;
use crate::gic::GicV3;
use fyrun_hypervisor::{HypervisorVm, VcpuHandle};
use fyrun_types::{
    DoorbellMatch, DoorbellToken, Gpa, GsiRoute, HostMapping, HypervisorCaps, IrqFdToken,
    MappingToken, MsiMessage, NotifierHandle, VmmError,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Hypervisor VM facade for the userspace ARM64 execution engine.
///
/// Memory apertures are backed directly by `GuestMemoryManager`; hardware doorbells return
/// `Ok(None)` so `fyrun-gpu-reims` dispatches inline via `DeviceBus` MMIO; MSI-X routes into
/// the MSI frame selected by the board.
pub struct Arm64HypervisorVm {
    gic: Arc<GicV3>,
    device_id: u32,
    next_token: AtomicU64,
    mappings: Mutex<HashMap<MappingToken, Gpa>>,
}

impl Arm64HypervisorVm {
    pub fn new(gic: Arc<GicV3>, device_id: u32) -> Arc<Self> {
        Arc::new(Self {
            gic,
            device_id,
            next_token: AtomicU64::new(1),
            mappings: Mutex::new(HashMap::new()),
        })
    }
}

impl HypervisorVm for Arm64HypervisorVm {
    fn caps(&self) -> HypervisorCaps {
        HypervisorCaps::default()
    }

    fn create_vcpu(&self, _vcpu_id: u32) -> Result<VcpuHandle, VmmError> {
        Err(VmmError::Unsupported(
            "ARM64 uses userspace Interpreter/JIT vCPU execution",
        ))
    }

    #[allow(unsafe_code)]
    unsafe fn map_region(&self, gpa: Gpa, _mapping: HostMapping) -> Result<MappingToken, VmmError> {
        let token = MappingToken(self.next_token.fetch_add(1, Ordering::AcqRel));
        self.mappings
            .lock()
            .map_err(|_| VmmError::Device("ARM64 HV mapping lock poisoned".into()))?
            .insert(token, gpa);
        Ok(token)
    }

    fn unmap_region(&self, token: MappingToken) -> Result<(), VmmError> {
        let removed = self
            .mappings
            .lock()
            .map_err(|_| VmmError::Device("ARM64 HV mapping lock poisoned".into()))?
            .remove(&token);
        if removed.is_none() {
            return Err(VmmError::MemoryMap(format!(
                "unknown ARM64 HV mapping token {}",
                token.0
            )));
        }
        Ok(())
    }

    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError> {
        route_msi(&self.gic, self.device_id, msg).map(|_| ())
    }

    fn set_gsi_routes(&self, _routes: &[GsiRoute]) -> Result<(), VmmError> {
        Ok(())
    }

    fn register_irqfd(
        &self,
        _gsi: u32,
        _notifier: NotifierHandle,
    ) -> Result<Option<IrqFdToken>, VmmError> {
        Ok(None)
    }

    fn unregister_irqfd(&self, _token: IrqFdToken) -> Result<(), VmmError> {
        Ok(())
    }

    fn register_doorbell(
        &self,
        _match_desc: DoorbellMatch,
        _notifier: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError> {
        Ok(None)
    }

    fn unregister_doorbell(&self, _token: DoorbellToken) -> Result<(), VmmError> {
        Ok(())
    }

    fn query_dirty_bitmap(
        &self,
        _token: MappingToken,
        _offset: u64,
        _byte_len: u64,
        bitmap: &mut [u64],
    ) -> Result<(), VmmError> {
        bitmap.fill(0);
        Ok(())
    }

    fn prefault_region(
        &self,
        _token: MappingToken,
        _offset: u64,
        _byte_len: u64,
    ) -> Result<(), VmmError> {
        Ok(())
    }

    fn reset(&self) -> Result<(), VmmError> {
        Ok(())
    }
}
