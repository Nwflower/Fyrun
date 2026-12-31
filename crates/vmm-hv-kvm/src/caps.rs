//! Capabilities are probed on the VM fd so sizes and limits apply to this VM.
use crate::ioctl as k;
use std::fs::{File, OpenOptions};
use vmm_contracts::{HypervisorCaps, VmmError};

pub(crate) struct Host {
    pub system: File,
    pub vm: File,
    pub caps: HypervisorCaps,
    pub run_size: usize,
    pub xsave2: usize,
    pub slots: u32,
    pub gsis: u32,
    pub irqfd: bool,
    pub resample: bool,
    pub userspace_msr: bool,
    pub doorbells: bool,
    pub any_length: bool,
    pub msi: bool,
    pub readonly: bool,
    pub x2apic_active: bool,
}

impl Host {
    pub fn open() -> Result<Self, VmmError> {
        // std opens Unix files with O_CLOEXEC.
        let system = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(|e| VmmError::HypervisorUnavailable(format!("/dev/kvm: {e}")))?;
        let version = k::api_version(&system, 0)?;
        if version != 12 {
            return Err(VmmError::HypervisorUnavailable(format!(
                "KVM API {version}, expected 12"
            )));
        }
        let run_size = k::run_size(&system, 0)? as usize;
        let vm = k::create_vm(&system)?;
        let cap = |id| k::extension(&vm, id);
        for (id, name) in [
            (7, "EXT_CPUID"),
            (14, "MP_STATE"),
            (41, "VCPU_EVENTS"),
            (55, "XSAVE"),
            (56, "XCRS"),
            (136, "IMMEDIATE_EXIT"),
        ] {
            if cap(id)? == 0 {
                return Err(VmmError::HypervisorUnavailable(format!(
                    "missing KVM_CAP_{name}"
                )));
            }
        }
        let split = cap(121)? != 0;
        let caps = HypervisorCaps {
            local_apic_emulation: split,
            split_irqchip: split,
            x2apic_emulation: cap(129)? & 3 == 3 && split,
            async_gpa_prefault: cap(236)? != 0,
            tsc_deadline_supported: cap(72)? != 0,
            max_vcpus: match cap(66)? {
                0 => cap(9)?.max(1) as u32,
                n => n as u32,
            },
            ..crate::baseline_kvm_caps()
        };
        Ok(Self {
            caps,
            run_size,
            slots: cap(10)? as u32,
            gsis: cap(25)? as u32,
            irqfd: cap(32)? != 0,
            resample: cap(82)? != 0,
            userspace_msr: cap(188)? != 0,
            doorbells: cap(36)? != 0,
            any_length: cap(100)? != 0,
            msi: cap(77)? != 0,
            readonly: cap(81)? != 0,
            x2apic_active: false,
            xsave2: cap(208)? as usize,
            system,
            vm,
        })
    }
}

/// Checks API version 12, required vCPU extensions and VM-specific limits.
pub fn probe_host_caps() -> Result<HypervisorCaps, VmmError> {
    Ok(Host::open()?.caps)
}
