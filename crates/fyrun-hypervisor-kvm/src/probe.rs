//! Disposable userspace-irqchip VM so HLT exits instead of sleeping in KVM.
use crate::{KvmVm, caps, ioctl as k};
use fyrun_hypervisor::HypervisorVm;
use fyrun_types::{
    ExitCompletion, Gpa, GuestArch, HostMapping, HostRegionKind, HypervisorCaps, IoDirection,
    MemoryProt, VcpuExitHandler, VcpuExitReason, VcpuRunControl, VmConfig, VmmError, X86CoreRegs,
};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, PartialEq, Eq)]
pub enum ProbeExit {
    Halt,
}
#[derive(Debug)]
pub struct ProbeReport {
    pub caps: HypervisorCaps,
    pub basic: ProbeExit,
    pub outputs: [u8; 2],
}
struct Check(AtomicUsize);
impl VcpuExitHandler for Check {
    fn on_exit(&self, _: u32, e: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
        match (self.0.fetch_add(1, Ordering::Relaxed), e) {
            (i @ 0..=1, VcpuExitReason::IoPort(a))
                if a.port == 0xe9
                    && a.size == 1
                    && a.direction == IoDirection::Write
                    && a.data == 42 + i as u32 =>
            {
                Ok(ExitCompletion::Continue)
            }
            (2, VcpuExitReason::Halt) => Ok(ExitCompletion::Control(VcpuRunControl::Stop)),
            (i, other) => Err(k::error(
                "KVM probe",
                format!("unexpected exit {i}: {other:?}"),
            )),
        }
    }
}

#[repr(align(4096))]
struct Page([u8; 4096]);

pub fn probe() -> Result<ProbeReport, VmmError> {
    let caps = caps::probe_host_caps()?;
    let mut page = Box::new(Page([0; 4096]));
    page.0[..8].copy_from_slice(&[0xb0, 42, 0xe6, 0xe9, 0x40, 0xe6, 0xe9, 0xf4]);
    let vm = KvmVm::create(
        VmConfig {
            arch: GuestArch::X86_64,
            vcpu_count: 1,
            enable_x2apic: false,
            intercept_msr_gp: false,
            cpuid_policy: Vec::new(),
        },
        false,
    )?;
    let mapping = HostMapping {
        host_ptr: page.0.as_mut_ptr() as usize,
        byte_len: 4096,
        backing: HostRegionKind::Anonymous,
        backing_offset: 0,
        prot: MemoryProt::RWX,
        track_dirty: false,
    };
    // SAFETY: The aligned page outlives both the VM and vCPU on every exit path.
    let token = unsafe { vm.map_region(Gpa(0x1000), mapping) }?;
    let mut cpu = vm.create_vcpu(0)?.vcpu;
    let mut s = cpu.get_x86_sregs()?;
    s.cs.base = 0;
    s.cs.selector = 0;
    cpu.set_x86_sregs(&s)?;
    cpu.set_x86_regs(&X86CoreRegs {
        rip: 0x1000,
        rflags: 2,
        ..Default::default()
    })?;
    cpu.run(&Check(AtomicUsize::new(0)))?;
    vm.unmap_region(token)?;
    Ok(ProbeReport {
        caps,
        basic: ProbeExit::Halt,
        outputs: [42, 43],
    })
}
