use crate::{
    caps::Host,
    ffi::EnableCap,
    ioctl as k,
    irq::{self, Registrations},
    memory::{IDENTITY, MemoryTable, TSS},
    vcpu::KvmVcpu,
};
use fyrun_hypervisor::{HypervisorFactory, HypervisorVm, VcpuHandle};
use fyrun_types::{
    DoorbellMatch, DoorbellToken, Gpa, GsiRoute, GuestArch, HostMapping, HypervisorCaps,
    IrqFdToken, MappingToken, MsiMessage, NotifierHandle, VmConfig, VmmError,
};
use std::{
    fs::File,
    sync::{Arc, Mutex, MutexGuard, Weak},
};

#[derive(Clone, Copy, Debug, Default)]
pub struct KvmFactory;

impl HypervisorFactory for KvmFactory {
    fn create_vm(&self, config: VmConfig) -> Result<Arc<dyn HypervisorVm>, VmmError> {
        Ok(Arc::new(KvmVm::create(config, true)?))
    }
}

pub struct KvmVm {
    shared: Arc<VmShared>,
    config: VmConfig,
    prefault_fds: Mutex<Vec<Weak<File>>>,
}

pub(crate) struct VmShared {
    pub(crate) host: Host,
    memory: Mutex<MemoryTable>,
    registrations: Mutex<Registrations>,
}

fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, VmmError> {
    m.lock()
        .map_err(|_| k::error("KVM VM", "poisoned control lock"))
}

impl KvmVm {
    /// Creates a split-irqchip VM with access to KVM-specific registration methods.
    pub fn new(config: VmConfig) -> Result<Self, VmmError> {
        Self::create(config, true)
    }

    /// Split irqchips return `Ok(None)`. Handle IoapicEoi in userspace
    /// and reassert the line if the device still requests service.
    pub fn register_resampling_irqfd(
        &self,
        gsi: u32,
        trigger: NotifierHandle,
        resample: NotifierHandle,
    ) -> Result<Option<IrqFdToken>, VmmError> {
        lock(&self.shared.registrations)?.irq(&self.shared.host, gsi, trigger, Some(resample))
    }

    pub(crate) fn create(config: VmConfig, split: bool) -> Result<Self, VmmError> {
        if config.arch != GuestArch::X86_64 || config.vcpu_count == 0 {
            return Err(VmmError::InvalidConfig(
                "KVM requires x86-64 and at least one CPU".into(),
            ));
        }
        let mut h = Host::open()?;
        if u32::from(config.vcpu_count) > h.caps.max_vcpus {
            return Err(VmmError::InvalidConfig("too many vCPUs".into()));
        }
        let enable = |cap, arg| {
            k::enable(
                &h.vm,
                &mut EnableCap {
                    cap,
                    args: [arg, 0, 0, 0],
                    ..Default::default()
                },
            )
        };
        k::set_tss(&h.vm, TSS)?;
        let mut identity = IDENTITY;
        k::identity_map(&h.vm, &mut identity)?;
        if split && h.caps.split_irqchip {
            enable(121, 24)?;
        } else {
            h.caps.split_irqchip = false;
            h.caps.local_apic_emulation = false;
            h.caps.x2apic_emulation = false;
        }
        if config.enable_x2apic {
            if !h.caps.x2apic_emulation {
                return Err(VmmError::Unsupported("KVM x2APIC"));
            }
            enable(129, 3)?;
            h.x2apic_active = true;
        }
        if config.intercept_msr_gp {
            // Report invalid and unknown MSR accesses instead of injecting #GP directly.
            require_msr_exit(h.userspace_msr)?;
            enable(188, 3)?;
        }
        Ok(Self {
            config,
            shared: Arc::new(VmShared {
                host: h,
                memory: Mutex::default(),
                registrations: Mutex::default(),
            }),
            prefault_fds: Mutex::default(),
        })
    }
}

impl HypervisorVm for KvmVm {
    fn caps(&self) -> HypervisorCaps {
        self.shared.host.caps
    }
    fn create_vcpu(&self, id: u32) -> Result<VcpuHandle, VmmError> {
        if id >= u32::from(self.config.vcpu_count) {
            return Err(VmmError::InvalidConfig("invalid vCPU id".into()));
        }
        let fd = Arc::new(k::create_vcpu(&self.shared.host.vm, id)?);
        let handle = KvmVcpu::create(self.shared.clone(), &self.config, id, fd.clone())?;
        if self.caps().async_gpa_prefault {
            lock(&self.prefault_fds)?.push(Arc::downgrade(&fd));
        }
        Ok(handle)
    }
    unsafe fn map_region(&self, gpa: Gpa, m: HostMapping) -> Result<MappingToken, VmmError> {
        lock(&self.shared.memory)?.map(&self.shared.host, gpa.0, m)
    }
    fn unmap_region(&self, t: MappingToken) -> Result<(), VmmError> {
        lock(&self.shared.memory)?.unmap(&self.shared.host.vm, t)
    }
    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError> {
        irq::signal(&self.shared.host, msg)
    }
    fn set_gsi_routes(&self, routes: &[GsiRoute]) -> Result<(), VmmError> {
        irq::routes(&self.shared.host, routes)
    }
    fn register_irqfd(&self, gsi: u32, n: NotifierHandle) -> Result<Option<IrqFdToken>, VmmError> {
        lock(&self.shared.registrations)?.irq(&self.shared.host, gsi, n, None)
    }
    fn unregister_irqfd(&self, t: IrqFdToken) -> Result<(), VmmError> {
        lock(&self.shared.registrations)?.remove_irq(&self.shared.host.vm, t)
    }
    fn register_doorbell(
        &self,
        m: DoorbellMatch,
        n: NotifierHandle,
    ) -> Result<Option<DoorbellToken>, VmmError> {
        lock(&self.shared.registrations)?.bell(&self.shared.host, m, n)
    }
    fn unregister_doorbell(&self, t: DoorbellToken) -> Result<(), VmmError> {
        lock(&self.shared.registrations)?.remove_bell(&self.shared.host.vm, t)
    }
    fn query_dirty_bitmap(
        &self,
        t: MappingToken,
        offset: u64,
        len: u64,
        out: &mut [u64],
    ) -> Result<(), VmmError> {
        lock(&self.shared.memory)?.query(&self.shared.host.vm, t, offset, len, out)
    }
    fn prefault_region(&self, t: MappingToken, offset: u64, len: u64) -> Result<(), VmmError> {
        let fd = if self.caps().async_gpa_prefault {
            Some(
                lock(&self.prefault_fds)?
                    .iter()
                    .find_map(Weak::upgrade)
                    .ok_or_else(|| k::error("KVM_PRE_FAULT_MEMORY", "requires a live vCPU"))?,
            )
        } else {
            None
        };
        lock(&self.shared.memory)?.prefault(t, offset, len, fd.as_deref())
    }
    fn reset(&self) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("KVM partition reset"))
    }
}

impl Drop for VmShared {
    fn drop(&mut self) {
        self.registrations
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear(&self.host.vm);
        // The last vCPU is gone. Closing the VM fd releases all remaining slots.
    }
}

fn require_msr_exit(available: bool) -> Result<(), VmmError> {
    if !available {
        return Err(VmmError::Unsupported("KVM_CAP_X86_USER_SPACE_MSR"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msr_interception_requires_cap_188() {
        assert!(matches!(
            require_msr_exit(false),
            Err(VmmError::Unsupported("KVM_CAP_X86_USER_SPACE_MSR"))
        ));
        assert!(require_msr_exit(true).is_ok());
    }
}
