use fyrun_hypervisor_kvm::{HypervisorFactory, HypervisorVm, KvmFactory, VcpuHandle};
use fyrun_types::*;
use std::{
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

pub const STOP: ExitCompletion = ExitCompletion::Control(VcpuRunControl::Stop);
pub fn config() -> VmConfig {
    VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 1,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: vec![],
    }
}
#[repr(align(4096))]
struct Ram([u8; 0x7000]);

pub struct Machine {
    pub cpu: VcpuHandle,
    pub vm: Arc<dyn HypervisorVm>,
    pub mapping: HostMapping,
    pub token: MappingToken,
    _ram: Box<Ram>,
}
impl Machine {
    pub fn new(code: &[u8]) -> Self {
        Self::configured(code, config())
    }
    pub fn configured(code: &[u8], cfg: VmConfig) -> Self {
        let mut ram = Box::new(Ram([0; 0x7000]));
        ram.0[0x1000..0x1000 + code.len()].copy_from_slice(code);
        // Real-mode vector 0x41 outputs a sentinel at port 0xe9.
        ram.0[0x104..0x108].copy_from_slice(&0x1800_u32.to_le_bytes());
        ram.0[0x1800..0x1813].copy_from_slice(&[
            0xb0, 0x41, 0xe6, 0xe9,
            // xor eax,eax; xor edx,edx; mov ecx,0x80b; wrmsr (x2APIC EOI); iret
            0x66, 0x31, 0xc0, 0x66, 0x31, 0xd2, 0x66, 0xb9, 0x0b, 8, 0, 0, 0x0f, 0x30, 0xcf,
        ]);
        ram.0[14 * 4..15 * 4].copy_from_slice(&0x1900_u32.to_le_bytes());
        ram.0[0x1900..0x1904].copy_from_slice(&[0xb0, 14, 0xe6, 0xe9]);
        // Identity map the first 2 MiB for long-mode MMIO tests.
        for (at, entry) in [(0x4000, 0x5003u64), (0x5000, 0x6003), (0x6000, 0x83)] {
            ram.0[at..at + 8].copy_from_slice(&entry.to_le_bytes());
        }
        let vm = KvmFactory.create_vm(cfg).unwrap();
        let mapping = HostMapping {
            host_ptr: ram.0.as_mut_ptr() as usize,
            byte_len: 0x7000,
            backing: HostRegionKind::Anonymous,
            backing_offset: 0,
            prot: MemoryProt::RWX,
            track_dirty: true,
        };
        // SAFETY: Machine drops the vCPU and VM before its aligned guest RAM.
        let token = unsafe { vm.map_region(Gpa(0), mapping) }.unwrap();
        let cpu = Self::cpu(&*vm, 0);
        Self {
            cpu,
            vm,
            mapping,
            token,
            _ram: ram,
        }
    }
    pub fn cpu(vm: &dyn HypervisorVm, id: u32) -> VcpuHandle {
        let mut handle = vm.create_vcpu(id).unwrap();
        let v = &mut handle.vcpu;
        let mut s = v.get_x86_sregs().unwrap();
        s.cs.base = 0;
        s.cs.selector = 0;
        v.set_x86_sregs(&s).unwrap();
        v.set_x86_regs(&X86CoreRegs {
            rip: 0x1000,
            rsp: 0x3ff0,
            ..Default::default()
        })
        .unwrap();
        v.set_run_state(X86VcpuRunState::Runnable).unwrap();
        handle
    }
}
impl Drop for Machine {
    fn drop(&mut self) {
        if self.mapping.byte_len != 0 {
            self.vm.unmap_region(self.token).unwrap();
        }
    }
}
pub struct Handler<F>(pub F);
impl<F: Fn(VcpuExitReason) -> ExitCompletion + Send + Sync> VcpuExitHandler for Handler<F> {
    fn on_exit(&self, _: u32, exit: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
        Ok(self.0(exit))
    }
}

pub fn run(cpu: &mut VcpuHandle, f: impl Fn(VcpuExitReason) -> ExitCompletion + Send + Sync) {
    let (done, rx) = mpsc::channel::<()>();
    let cancel = cpu.canceller.clone();
    thread::scope(|scope| {
        scope.spawn(move || {
            if rx.recv_timeout(Duration::from_secs(5)) == Err(mpsc::RecvTimeoutError::Timeout) {
                cancel.cancel().unwrap();
                panic!("guest timed out");
            }
        });
        let _guard = done;
        assert_eq!(cpu.vcpu.run(&Handler(f)).unwrap(), VcpuRunControl::Stop);
    });
}
