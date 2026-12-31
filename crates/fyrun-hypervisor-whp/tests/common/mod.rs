//! Long-mode guest harness shared by the live WHP tests.
//!
//! Guest memory map: page tables 0x2000-0x4FFF and 0xB000, IDT 0x5000, GDT 0x6000, stacks below
//! 0x8000, code 0x8000, vector stubs 0x10000, data 0x1E000. The first GiB and the GiB holding the
//! local APIC are identity mapped, so `MMIO` is a linear address whose GPA has no mapping.
#![allow(dead_code)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fyrun_hypervisor::{HypervisorFactory, HypervisorVm, VcpuHandle};
use fyrun_hypervisor_whp::WhpFactory;
use fyrun_types::guest_mem_ops::{guest_read_bytes, guest_write_bytes};
use fyrun_types::{
    ExitCompletion, Gpa, GuestArch, HostMapping, HostRegionKind, IoDirection, MappingToken,
    MemoryProt, VcpuExitHandler, VcpuExitReason, VcpuRunControl, VmConfig, VmmError, X86CoreRegs,
    X86SegmentReg, X86SpecialRegs, X86TableReg,
};

pub const RAM_LEN: usize = 0x40000;
pub const CODE: u64 = 0x8000;
pub const DATA: u64 = 0x1E000;
pub const MMIO: u64 = 0x20_0000;
pub const STUBS: u64 = 0x10000;
const STUB_LEN: u64 = 32;

/// Port the vector stubs report their vector to.
pub const PORT_VECTOR: u16 = 0xF0;
/// Port the exception stubs report their error code to.
pub const PORT_ERROR: u16 = 0xF1;
/// `out 0xFE, al` ends a test program.
pub const PORT_DONE: u16 = 0xFE;
pub const DONE: [u8; 2] = [0xE6, 0xFE];

const WATCHDOG: Duration = Duration::from_secs(20);

/// Win10 lets one partition per process hold mapped memory, so live tests take turns.
static ONE_VM: Mutex<()> = Mutex::new(());

pub fn serialize_vms() -> MutexGuard<'static, ()> {
    ONE_VM.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn config(vcpu_count: u16) -> VmConfig {
    VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: Vec::new(),
    }
}

/// Page-aligned host memory reached only through the opaque guest accessors.
pub struct HostRam {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: every access goes through `guest_mem_ops`, which tolerates concurrent guest writes.
unsafe impl Send for HostRam {}
// SAFETY: as above.
unsafe impl Sync for HostRam {}

impl HostRam {
    pub fn new(len: usize) -> Self {
        let layout = Layout::from_size_align(len, 4096).expect("layout");
        // SAFETY: `layout` has a non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null());
        Self { ptr, len }
    }

    pub fn write(&self, offset: u64, bytes: &[u8]) {
        assert!(offset as usize + bytes.len() <= self.len);
        // SAFETY: the range was just checked against the allocation.
        unsafe { guest_write_bytes(self.ptr.add(offset as usize), bytes) };
    }

    pub fn read(&self, offset: u64, len: usize) -> Vec<u8> {
        assert!(offset as usize + len <= self.len);
        let mut out = vec![0; len];
        // SAFETY: the range was just checked against the allocation.
        unsafe { guest_read_bytes(self.ptr.add(offset as usize), &mut out) };
        out
    }

    pub fn write_u64(&self, offset: u64, value: u64) {
        self.write(offset, &value.to_le_bytes());
    }

    pub fn read_u32(&self, offset: u64) -> u32 {
        u32::from_le_bytes(self.read(offset, 4).try_into().expect("4 bytes"))
    }

    pub fn read_u64(&self, offset: u64) -> u64 {
        u64::from_le_bytes(self.read(offset, 8).try_into().expect("8 bytes"))
    }

    pub fn mapping(&self, prot: MemoryProt, track_dirty: bool) -> HostMapping {
        HostMapping {
            host_ptr: self.ptr as usize,
            byte_len: self.len as u64,
            backing: HostRegionKind::Anonymous,
            backing_offset: 0,
            prot,
            track_dirty,
        }
    }
}

impl Drop for HostRam {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.len, 4096).expect("layout");
        // SAFETY: `ptr` was allocated with this layout and is freed once.
        unsafe { dealloc(self.ptr, layout) };
    }
}

/// A VM with dirty-tracked RAM at GPA 0. Fields drop in order: VM, memory, then the VM slot.
pub struct Guest {
    pub vm: Arc<dyn HypervisorVm>,
    pub ram: HostRam,
    pub ram_token: MappingToken,
    pub slot: MutexGuard<'static, ()>,
}

pub fn map(vm: &dyn HypervisorVm, gpa: u64, mapping: HostMapping) -> MappingToken {
    // SAFETY: callers keep the `HostRam` behind `mapping` alive longer than the VM or the token.
    unsafe { vm.map_region(Gpa(gpa), mapping) }.expect("map region")
}

impl Guest {
    pub fn new(config: VmConfig) -> Self {
        let slot = serialize_vms();
        let vm = WhpFactory.create_vm(config).expect("create VM");
        Self::with_vm(slot, vm)
    }

    pub fn with_vm(slot: MutexGuard<'static, ()>, vm: Arc<dyn HypervisorVm>) -> Self {
        let ram = HostRam::new(RAM_LEN);
        let ram_token = map(&*vm, 0, ram.mapping(MemoryProt::RWX, true));
        let guest = Self {
            vm,
            ram,
            ram_token,
            slot,
        };
        guest.write_tables();
        guest
    }

    fn write_tables(&self) {
        self.ram.write_u64(0x2000, 0x3007);
        self.ram.write_u64(0x3000, 0x4007);
        self.ram.write_u64(0x3018, 0xB007);
        for i in 0..512u64 {
            self.ram.write_u64(0x4000 + i * 8, i << 21 | 0x87);
            self.ram
                .write_u64(0xB000 + i * 8, 0xC000_0000 | i << 21 | 0x87);
        }
        self.ram.write_u64(0x6008, 0x00AF_9B00_0000_FFFF);
        self.ram.write_u64(0x6010, 0x00CF_9300_0000_FFFF);
        for vector in 0..=255u8 {
            let stub = STUBS + u64::from(vector) * STUB_LEN;
            self.set_stub(vector, &default_stub(vector));
            let gate = (stub & 0xFFFF) | 8 << 16 | 0x8E00 << 32 | (stub >> 16) << 48;
            self.ram.write_u64(0x5000 + u64::from(vector) * 16, gate);
        }
    }

    pub fn set_stub(&self, vector: u8, code: &[u8]) {
        assert!(code.len() as u64 <= STUB_LEN);
        self.ram.write(STUBS + u64::from(vector) * STUB_LEN, code);
    }

    /// Writes `code` and `DONE` at `CODE`, returning the address of the `DONE` instruction.
    pub fn program(&self, code: &[u8]) -> u64 {
        self.ram.write(CODE, code);
        let end = CODE + code.len() as u64;
        self.ram.write(end, &DONE);
        end
    }

    /// Creates a vCPU in 64-bit mode at `CODE` with interrupts off.
    pub fn vcpu(&self, id: u32) -> VcpuHandle {
        let mut handle = self.vm.create_vcpu(id).expect("create vCPU");
        let sregs = handle.vcpu.get_x86_sregs().expect("get sregs");
        handle
            .vcpu
            .set_x86_sregs(&long_mode(&sregs))
            .expect("set sregs");
        handle.vcpu.set_x86_regs(&start_regs(id)).expect("set regs");
        handle
    }
}

/// Entry registers: RAX all ones, RBX at `MMIO`, RSI and R15 at the vCPU's `DATA` slot.
pub fn start_regs(id: u32) -> X86CoreRegs {
    let data = DATA + u64::from(id) * 0x100;
    X86CoreRegs {
        rax: u64::MAX,
        rbx: MMIO,
        rsi: data,
        r15: data,
        rsp: 0x7FF0 - u64::from(id) * 0x800,
        rip: CODE,
        rflags: 2,
        ..X86CoreRegs::default()
    }
}

pub fn long_mode(base: &X86SpecialRegs) -> X86SpecialRegs {
    let segment = |selector, attributes| X86SegmentReg {
        base: 0,
        limit: 0xFFFF_FFFF,
        selector,
        attributes,
    };
    let data = segment(0x10, 0xC093);
    X86SpecialRegs {
        cs: segment(8, 0xA09B),
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        tr: X86SegmentReg {
            base: 0,
            limit: 0xFFFF,
            selector: 0,
            attributes: 0x8B,
        },
        gdtr: X86TableReg {
            base: 0x6000,
            limit: 0x17,
        },
        idtr: X86TableReg {
            base: 0x5000,
            limit: 0xFFF,
        },
        cr0: 0x8005_0033,
        cr3: 0x2000,
        cr4: 0x620,
        efer: 0x500,
        ..*base
    }
}

/// Exceptions report their error code when they push one, then every stub reports its vector.
/// Vectors from 32 up also send an EOI to the xAPIC.
fn default_stub(vector: u8) -> Vec<u8> {
    let report = [0xB0, vector, 0xE6, PORT_VECTOR as u8];
    if vector >= 32 {
        // push rax; push rbx; mov ebx, 0xFEE000B0; mov dword [rbx], 0; report; pops; iretq
        let mut code = vec![0x50, 0x53, 0xBB, 0xB0, 0x00, 0xE0, 0xFE];
        code.extend([0xC7, 0x03, 0, 0, 0, 0]);
        code.extend(report);
        code.extend([0x5B, 0x58, 0x48, 0xCF]);
        code
    } else if matches!(vector, 8 | 10..=14 | 17) {
        // push rax; mov eax, [rsp+8]; out PORT_ERROR, eax; report; pop rax; add rsp, 8; iretq
        let mut code = vec![0x50, 0x8B, 0x44, 0x24, 0x08, 0xE7, PORT_ERROR as u8];
        code.extend(report);
        code.extend([0x58, 0x48, 0x83, 0xC4, 0x08, 0x48, 0xCF]);
        code
    } else {
        let mut code = vec![0x50];
        code.extend(report);
        code.extend([0x58, 0x48, 0xCF]);
        code
    }
}

/// Enables the local APIC: `mov ebx, 0xFEE000F0; mov dword [rbx], 0x1FF`.
pub const ENABLE_APIC: [u8; 11] = [
    0xBB, 0xF0, 0x00, 0xE0, 0xFE, 0xC7, 0x03, 0xFF, 0x01, 0x00, 0x00,
];

/// Adapts a closure to the exit-handler trait.
pub struct OnExit<F>(pub F);

impl<F> VcpuExitHandler for OnExit<F>
where
    F: Fn(u32, VcpuExitReason) -> Result<ExitCompletion, VmmError> + Send + Sync,
{
    fn on_exit(&self, vcpu_id: u32, exit: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
        self.0(vcpu_id, exit)
    }
}

/// Runs until the handler ends the loop. A 20 s watchdog cancels a hung guest and fails the test.
pub fn run<F>(handle: &mut VcpuHandle, on_exit: F) -> Result<VcpuRunControl, VmmError>
where
    F: Fn(VcpuExitReason) -> Result<ExitCompletion, VmmError> + Send + Sync,
{
    let canceller = Arc::clone(&handle.canceller);
    let (done, wait) = channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            if wait.recv_timeout(WATCHDOG) == Err(RecvTimeoutError::Timeout) {
                canceller.cancel().expect("watchdog cancel");
            }
        });
        let result = handle.vcpu.run(&OnExit(|_, exit| match exit {
            VcpuExitReason::Canceled => Err(VmmError::Device("guest hung: watchdog fired".into())),
            VcpuExitReason::IoPort(io)
                if io.port == PORT_DONE && io.direction == IoDirection::Write =>
            {
                Ok(ExitCompletion::Control(VcpuRunControl::Stop))
            }
            other => on_exit(other),
        }));
        drop(done);
        result
    })
}

/// Runs to `DONE` and panics on any other end.
pub fn run_ok<F>(handle: &mut VcpuHandle, on_exit: F)
where
    F: Fn(VcpuExitReason) -> Result<ExitCompletion, VmmError> + Send + Sync,
{
    assert_eq!(run(handle, on_exit), Ok(VcpuRunControl::Stop));
}

pub fn unexpected(exit: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
    Err(VmmError::Device(format!("unexpected exit: {exit:?}")))
}
