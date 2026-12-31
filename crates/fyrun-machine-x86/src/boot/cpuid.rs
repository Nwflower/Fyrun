//! FyRun guest CPUID policy and one-time WHP partition default probe.

use fyrun_types::CpuidEntry;

pub(crate) fn build_cpuid_policy(defaults: &[CpuidEntry], vcpu_count: u16) -> Vec<CpuidEntry> {
    let mut policy: Vec<CpuidEntry> = defaults
        .iter()
        .copied()
        .map(|e| match (e.leaf, e.subleaf) {
            (1, _) => feature_leaf(e, vcpu_count),
            (7, 0) => CpuidEntry {
                // Clear SGX(2), HLE(4), RTM(11), PQM(12), MPX(14), PQE(15), INTEL_PT(25).
                ebx: e.ebx & !(1 << 2 | 1 << 4 | 1 << 11 | 1 << 12 | 1 << 14 | 1 << 15 | 1 << 25),
                // Clear Hybrid(15), ARCH_CAPABILITIES(29), CORE_CAPABILITIES(30).
                edx: e.edx & !(1 << 15 | 1 << 29 | 1 << 30),
                ..e
            },
            _ => e,
        })
        .collect();
    // Always Running APIC Timer (ARAT, EAX bit 2) without thermal or HWP MSRs.
    policy.push(CpuidEntry {
        leaf: 6,
        eax: 1 << 2,
        ..CpuidEntry::default()
    });
    // No PMU counters; SMP topology comes from leaf 1 and the ACPI MADT.
    policy.extend([0xA, 0xB, 0x1F, 0x4000_0001].map(|leaf| CpuidEntry {
        leaf,
        ..CpuidEntry::default()
    }));
    // Own hypervisor signature, so Linux does not probe Hyper-V VMBus/SynIC or KVM MSRs.
    policy.push(CpuidEntry {
        leaf: 0x4000_0000,
        eax: 0x4000_0000,
        ebx: u32::from_le_bytes(*b"FyRu"),
        ecx: u32::from_le_bytes(*b"nVMM"),
        ..CpuidEntry::default()
    });
    policy
}

fn feature_leaf(e: CpuidEntry, vcpu_count: u16) -> CpuidEntry {
    // Clear VMX(5), SMX(6), EST(7), TM2(8), PDCM(15), DCA(18), x2APIC(21), TSC-Deadline(24).
    let clear_ecx: u32 = 1 << 5 | 1 << 6 | 1 << 7 | 1 << 8 | 1 << 15 | 1 << 18 | 1 << 21 | 1 << 24;
    // Clear ACPI(22), HTT(28), TM(29), PBE(31).
    let clear_edx: u32 = 1 << 22 | 1 << 28 | 1 << 29 | 1 << 31;
    let count = u32::from(vcpu_count.min(255));
    let htt = u32::from(vcpu_count > 1) << 28;
    CpuidEntry {
        ebx: (e.ebx & 0xFFFF) | (count << 16),
        // Hypervisor present.
        ecx: (e.ecx & !clear_ecx) | (1 << 31),
        // On-chip APIC.
        edx: (e.edx & !clear_edx) | (1 << 9) | htt,
        ..e
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub fn default_whp_cpuid_policy(vcpu_count: u16) -> crate::Result<Vec<CpuidEntry>> {
    use std::sync::OnceLock;
    static DEFAULTS: OnceLock<Vec<CpuidEntry>> = OnceLock::new();
    if let Some(cached) = DEFAULTS.get() {
        return Ok(build_cpuid_policy(cached, vcpu_count));
    }
    let probed = probe_default_cpuid()?;
    let cached = DEFAULTS.get_or_init(|| probed);
    Ok(build_cpuid_policy(cached, vcpu_count))
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn probe_default_cpuid() -> crate::Result<Vec<CpuidEntry>> {
    use crate::device;
    use fyrun_host::SharedRegion;
    use fyrun_hypervisor::HypervisorFactory;
    use fyrun_hypervisor_whp::WhpFactory;
    use fyrun_types::{
        ExitCompletion, Gpa, GuestArch, HostMapping, MemoryProt, VcpuExitHandler, VcpuExitReason,
        VcpuRunControl, VmConfig, VmmError, guest_mem_ops,
    };

    const CPUID_THEN_OUT: [u8; 4] = [0x0F, 0xA2, 0xE6, 0x80];
    const MAX_SUBLEAF: u32 = 16;

    struct StopOnOut;
    impl VcpuExitHandler for StopOnOut {
        fn on_exit(&self, _: u32, exit: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
            match exit {
                VcpuExitReason::Cpuid(_) => Ok(ExitCompletion::Continue),
                VcpuExitReason::IoPort(_) => Ok(ExitCompletion::Control(VcpuRunControl::Stop)),
                other => Err(VmmError::Device(format!("CPUID probe exit: {other:?}"))),
            }
        }
    }

    let region = SharedRegion::new(4096)?;
    // SAFETY: Fresh, unpublished 4 KiB writable mapping covering CPUID_THEN_OUT.
    unsafe { guest_mem_ops::guest_write_bytes(region.as_ptr(), &CPUID_THEN_OUT) };
    let hv = WhpFactory.create_vm(VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 1,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: Vec::new(),
    })?;
    let mapping = HostMapping {
        host_ptr: region.as_ptr() as usize,
        byte_len: 4096,
        backing: region.region_kind(),
        backing_offset: 0,
        prot: MemoryProt::RWX,
        track_dirty: false,
    };
    // SAFETY: region lives until after hv.unmap_region completes below.
    let token = unsafe { hv.map_region(Gpa(0), mapping)? };
    let result = (|| -> crate::Result<Vec<CpuidEntry>> {
        let mut vcpu = hv.create_vcpu(0)?.vcpu;
        let mut sregs = vcpu.get_x86_sregs()?;
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        vcpu.set_x86_sregs(&sregs)?;

        let mut query = |leaf: u32, subleaf: u32| -> crate::Result<CpuidEntry> {
            let mut regs = vcpu.get_x86_regs()?;
            regs.rip = 0;
            regs.rax = u64::from(leaf);
            regs.rcx = u64::from(subleaf);
            vcpu.set_x86_regs(&regs)?;
            vcpu.run(&StopOnOut)?;
            let out = vcpu.get_x86_regs()?;
            Ok(CpuidEntry {
                leaf,
                subleaf,
                eax: out.rax as u32,
                ebx: out.rbx as u32,
                ecx: out.rcx as u32,
                edx: out.rdx as u32,
            })
        };
        let mut entries = vec![query(1, 0)?, query(7, 0)?];
        for subleaf in 1..=entries[1].eax.min(MAX_SUBLEAF) {
            entries.push(query(7, subleaf)?);
        }
        drop(vcpu);
        Ok(entries)
    })();
    let unmap = hv.unmap_region(token);
    drop(hv);
    drop(region);
    unmap.map_err(|e| device(format!("CPUID probe unmap: {e}")))?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_sets_fyrun_arat_and_clears_unsupported_bits() {
        let defaults = [
            CpuidEntry {
                leaf: 1,
                subleaf: 0,
                eax: 0x0009_0672,
                ebx: 0x0000_0800,
                ecx: u32::MAX,
                edx: u32::MAX,
            },
            CpuidEntry {
                leaf: 7,
                subleaf: 0,
                eax: 0,
                ebx: u32::MAX,
                ecx: u32::MAX,
                edx: u32::MAX,
            },
        ];
        let policy = build_cpuid_policy(&defaults, 4);
        let find = |leaf, subleaf| {
            policy
                .iter()
                .find(|e| e.leaf == leaf && e.subleaf == subleaf)
                .copied()
                .unwrap_or_else(|| panic!("missing CPUID leaf {leaf:#x}:{subleaf:#x}"))
        };
        let l1 = find(1, 0);
        assert_eq!((l1.ebx >> 16) & 0xff, 4);
        assert_ne!(l1.ecx & (1 << 31), 0);
        assert_eq!(l1.ecx & (1 << 21 | 1 << 24 | 1 << 5), 0);
        assert_ne!(l1.edx & (1 << 9 | 1 << 28), 0);
        assert_eq!(l1.edx & (1 << 22 | 1 << 29 | 1 << 31), 0);
        let l1_single = build_cpuid_policy(&defaults, 1)[0];
        assert_eq!(l1_single.edx & (1 << 28), 0);
        assert_eq!((l1_single.ebx >> 16) & 0xff, 1);

        let l7 = find(7, 0);
        assert_eq!(l7.ebx & (1 << 2 | 1 << 4 | 1 << 11 | 1 << 25), 0);
        assert_eq!(l7.edx & (1 << 15 | 1 << 29 | 1 << 30), 0);
        assert_eq!(find(6, 0).eax, 1 << 2);
        let hv = find(0x4000_0000, 0);
        assert_eq!(hv.eax, 0x4000_0000);
        assert_eq!(&hv.ebx.to_le_bytes(), b"FyRu");
        assert_eq!(&hv.ecx.to_le_bytes(), b"nVMM");
        for leaf in [0xA, 0xB, 0x1F, 0x4000_0001] {
            let z = find(leaf, 0);
            assert_eq!((z.eax, z.ebx, z.ecx, z.edx), (0, 0, 0, 0));
        }
    }
}
