//! E008: guest-local shadow PTE refill on WHP. No ARM translation is timed here.
use fyrun_types::VmmError;

mod tests;

#[derive(Debug)]
pub struct RefillProof {
    pub pf_count: u64,
    pub checksum: u64,
    pub host_vm_exits: u64,
}

/// Guest cycles are virtual TSC ticks. Host time includes entry and the completion OUT.
#[derive(Debug)]
pub struct Timing {
    pub operations: u64,
    pub host_ns: u128,
    pub guest_cycles: u64,
    pub host_vm_exits: u64,
}

impl Timing {
    pub fn ns_per_op(&self) -> f64 {
        self.host_ns as f64 / self.operations as f64
    }

    pub fn cycles_per_op(&self) -> f64 {
        self.guest_cycles as f64 / self.operations as f64
    }
}

#[derive(Debug)]
pub struct ProbeReport {
    pub mov: Timing,
    pub refill: Timing,
    pub vmexit: Timing,
    pub cr3: Timing,
    pub vmexit_over_pf_ratio: f64,
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub use platform::translated::{
    verify_mixed, verify_monitor_image, verify_rejections, verify_translated_memory,
};
pub use platform::{measure_hw_mmu_probe, verify_zero_vmexit_pf_refill};

#[cfg(not(all(windows, target_arch = "x86_64")))]
mod platform {
    use super::*;

    pub fn verify_zero_vmexit_pf_refill() -> Result<RefillProof, VmmError> {
        Err(VmmError::Unsupported("E008 requires x64 WHP"))
    }

    pub fn measure_hw_mmu_probe() -> Result<ProbeReport, VmmError> {
        Err(VmmError::Unsupported("E008 requires x64 WHP"))
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod platform {
    use super::*;
    use fyrun_hypervisor::{HypervisorFactory, VcpuHandle};
    pub mod translated;
    use fyrun_hypervisor_whp::WhpFactory;
    use fyrun_types::guest_mem_ops::{guest_read_bytes, guest_write_bytes};
    use fyrun_types::{
        ExitCompletion, Gpa, GuestArch, HostMapping, HostRegionKind, IoDirection, MemoryProt,
        VcpuExitHandler, VcpuExitReason, VcpuRunControl, VmConfig, X86CoreRegs, X86SegmentReg,
        X86SpecialRegs, X86TableReg,
    };
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, mpsc};
    use std::time::{Duration, Instant};

    // Win10 19045 permits one partition with mapped memory per process.
    static SLOT: Mutex<()> = Mutex::new(());
    const RAM: usize = 4 << 20;
    const CODE: usize = 0xe000;
    const PF_COUNT: usize = 0xa000;
    const LEAVES: usize = 0x10000;
    const WINDOW: usize = 0x1000000;
    const DATA: usize = 0x200000;

    // Relocation-free guest image in a read-only COFF section, never executed on the host.
    // R8..R10 are monitor scratch, R11 checksum, R12/R13 timestamps. No host pointers.
    core::arch::global_asm!(
        r#"
        .section .rdata$e008,"dr"
        .globl reims_e008_image
        reims_e008_image:
        .macro e008_stamp dest
            lfence
            rdtsc
            lfence
            shl rdx, 32
            or rax, rdx
            mov \dest, rax
        .endm
        cmp ebx, 2
        je .Le008_out
        cmp ebx, 3
        je .Le008_switch
        cmp ebx, 4
        je .Le008_warm
        push 0x1b
        push 0xd000
        push 2
        push 0x23
        push {user}
        iretq

        # First-touch every backing page by identity, leaving all shadow leaves absent.
        .Le008_warm:
        e008_stamp r12
        .Le008_warm_loop:
        mov [rsi], rcx
        add rsi, 4096
        dec ecx
        jnz .Le008_warm_loop
        jmp .Le008_end

        .Le008_out:
        e008_stamp r12
        .Le008_io_loop:
        out 0xe8, al
        dec ecx
        jnz .Le008_io_loop
        jmp .Le008_end

        .Le008_switch:
        e008_stamp r12
        mov eax, 0x1000
        .Le008_cr3_loop:
        xor eax, 0x2000
        mov cr3, rax
        dec ecx
        jnz .Le008_cr3_loop
        .Le008_end:
        e008_stamp r13
        jmp .Le008_done

        .org reims_e008_image + 0x200
        # Only a non-present user write to the current page can be repaired.
        cmp qword ptr [rsp], 6
        jne .Le008_bad
        cmp word ptr [rsp+16], 0x23
        jne .Le008_bad
        mov r8, cr2
        cmp r8, rdi
        jne .Le008_bad
        mov r9, r8
        sub r9, {window}
        cmp r9, 0x1000000
        jae .Le008_bad
        test r9d, 4095
        jnz .Le008_bad
        mov r10d, r9d
        shr r9d, 12
        cmp qword ptr [r9*8 + {leaves}], 0
        jne .Le008_bad
        and r10d, 0x1ff000
        or r10d, {data_flags}
        mov [r9*8 + {leaves}], r10
        invlpg [r8]
        inc qword ptr [{count}]
        add rsp, 8
        iretq
        .Le008_bad:
        out 0xef, al
        ud2

        .org reims_e008_image + 0x400
        .Le008_done:
        mov al, 0x5a
        out 0xe9, al
        ud2

        .org reims_e008_image + 0x1000
        test ebx, ebx
        jnz .Le008_faults
        e008_stamp r12
        .Le008_loads:
        .irp page,0,1,2,3,4,5,6,7
        mov r14, [rsi + 4096 * \page]
        .endr
        dec ecx
        jnz .Le008_loads
        jmp .Le008_user_end

        .Le008_faults:
        e008_stamp r12
        .Le008_store:
        mov [rdi], rcx
        mov rax, [rdi]
        add r11, rax
        add rdi, 4096
        dec ecx
        jnz .Le008_store
        .Le008_user_end:
        e008_stamp r13
        int 0x80
        ud2
        .org reims_e008_image + 8192
        .purgem e008_stamp
        .text
        "#,
        user = const CODE + 4096,
        window = const WINDOW,
        leaves = const LEAVES,
        data_flags = const DATA | 7,
        count = const PF_COUNT,
    );

    unsafe extern "C" {
        static reims_e008_image: [u8; 8192];
    }

    struct Ram(NonNull<u8>, Layout);

    impl Drop for Ram {
        fn drop(&mut self) {
            // SAFETY: VM and vCPU drop before this unique allocation.
            unsafe { dealloc(self.0.as_ptr(), self.1) }
        }
    }

    impl Ram {
        fn new() -> Result<Self, VmmError> {
            let layout = Layout::from_size_align(RAM, 4096)
                .map_err(|e| VmmError::MemoryMap(e.to_string()))?;
            // SAFETY: non-zero size, valid page alignment.
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })
                .ok_or_else(|| VmmError::MemoryMap("E008 allocation failed".into()))?;
            let ram = Self(ptr, layout);
            // SAFETY: the assembly section pads this immutable image to exactly 8192 bytes.
            ram.write(CODE, unsafe { &reims_e008_image })?;
            ram.tables()?;
            Ok(ram)
        }

        fn range(&self, addr: usize, len: usize) -> Result<*mut u8, VmmError> {
            if addr > RAM || len > RAM - addr {
                return Err(VmmError::MemoryMap(format!("E008 GPA {addr:#x} + {len}")));
            }
            // SAFETY: the checked range lies inside the live 4 MiB allocation.
            Ok(unsafe { self.0.as_ptr().add(addr) })
        }

        fn write(&self, addr: usize, bytes: &[u8]) -> Result<(), VmmError> {
            let ptr = self.range(addr, bytes.len())?;
            // SAFETY: checked allocation range, vCPU has not started.
            unsafe { guest_write_bytes(ptr, bytes) };
            Ok(())
        }

        fn read(&self, addr: usize) -> Result<u64, VmmError> {
            let mut bytes = [0; 8];
            let ptr = self.range(addr, 8)?;
            // SAFETY: checked allocation range, vCPU has stopped.
            unsafe { guest_read_bytes(ptr, &mut bytes) };
            Ok(u64::from_le_bytes(bytes))
        }

        fn tables(&self) -> Result<(), VmmError> {
            let put = |addr, value: u64| self.write(addr, &value.to_le_bytes());
            for root in [0x1000, 0x3000] {
                put(root, 0x2007)?;
            }
            put(0x2000, 0x4007)?;
            put(0x4000, 0x5007)?;
            put(0x4008, 0x6007)?;
            for i in 0..8 {
                put(0x4040 + i * 8, (LEAVES + i * 4096) as u64 | 7)?;
            }
            for addr in (0x1000..RAM).step_by(4096) {
                let flags = match addr {
                    0xc000 | DATA..=0x207000 => 7,
                    0xf000 => 5,
                    _ => 3,
                };
                put(0x5000 + addr / 512, addr as u64 | flags)?;
            }
            put(0x7008, 0x00af_9b00_0000_ffff)?;
            put(0x7010, 0x00cf_9300_0000_ffff)?;
            put(0x7018, 0x00cf_f300_0000_ffff)?;
            put(0x7020, 0x00af_fb00_0000_ffff)?;
            put(0x7028, 0x0000_8b00_9000_0067)?; // busy TSS, high qword zero
            put(0x9004, 0xc000)?; // RSP0
            self.write(0x9066, &104u16.to_le_bytes())?; // no I/O permission bitmap
            put(0x8000 + 14 * 16, 0x8e00_0008_0000 | (CODE + 0x200) as u64)?;
            put(0x8800, 0xee00_0008_0000 | (CODE + 0x400) as u64)
        }
    }

    fn long_mode(base: X86SpecialRegs) -> X86SpecialRegs {
        let segment = |selector, attributes, base, limit| X86SegmentReg {
            base,
            limit,
            selector,
            attributes,
        };
        let table = |base, limit| X86TableReg { base, limit };
        let data = segment(0x10, 0xc093, 0, u32::MAX);
        X86SpecialRegs {
            cs: segment(8, 0xa09b, 0, u32::MAX),
            ss: data,
            ds: data,
            es: data,
            fs: data,
            gs: data,
            tr: segment(0x28, 0x8b, 0x9000, 103),
            gdtr: table(0x7000, 0x37),
            idtr: table(0x8000, 0xfff),
            cr0: 0x8005_0033,
            cr3: 0x1000,
            cr4: 0x620,
            efer: 0x500,
            ..base
        }
    }

    struct Exits {
        seen: AtomicU64,
        expected_io: u64,
    }

    impl VcpuExitHandler for Exits {
        fn on_exit(&self, _: u32, exit: VcpuExitReason) -> Result<ExitCompletion, VmmError> {
            let index = self.seen.fetch_add(1, Ordering::Relaxed);
            if let VcpuExitReason::IoPort(io) = exit
                && io.direction == IoDirection::Write
                && io.size == 1
            {
                if index < self.expected_io && io.port == 0xe8 {
                    return Ok(ExitCompletion::Continue);
                }
                if index == self.expected_io && io.port == 0xe9 && io.data == 0x5a {
                    return Ok(ExitCompletion::Control(VcpuRunControl::Stop));
                }
            }
            Err(VmmError::Device(format!(
                "E008 unexpected exit {index}: {exit:?}"
            )))
        }
    }

    fn timed_run(cpu: &mut VcpuHandle, exits: &Exits) -> Result<u128, VmmError> {
        let cancel = cpu.canceller.clone();
        let (done, wait) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let watchdog = scope.spawn(move || {
                if wait.recv_timeout(Duration::from_secs(5)) == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    cancel.cancel()?;
                    return Err(VmmError::Device("E008 watchdog expired".into()));
                }
                Ok(())
            });
            let start = Instant::now();
            let result = cpu.vcpu.run(exits);
            let ns = start.elapsed().as_nanos();
            drop(done);
            watchdog
                .join()
                .map_err(|_| VmmError::Device("E008 watchdog failed".into()))??;
            if result? != VcpuRunControl::Stop || ns == 0 {
                return Err(VmmError::Device("E008 incomplete run".into()));
            }
            Ok(ns)
        })
    }

    fn with_vm<T>(
        run: impl FnOnce(&Ram, &mut VcpuHandle) -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        let _slot = SLOT
            .lock()
            .map_err(|_| VmmError::Device("E008 slot poisoned".into()))?;
        let ram = Ram::new()?;
        let vm = WhpFactory
            .create_vm(VmConfig {
                arch: GuestArch::X86_64,
                vcpu_count: 1,
                enable_x2apic: false,
                intercept_msr_gp: false,
                cpuid_policy: Vec::new(),
            })
            .map_err(|e| match e {
                VmmError::HypervisorUnavailable(_) => VmmError::Unsupported("WHP unavailable"),
                other => other,
            })?;
        let mapping = HostMapping {
            host_ptr: ram.0.as_ptr() as usize,
            byte_len: RAM as u64,
            backing: HostRegionKind::Anonymous,
            backing_offset: 0,
            prot: MemoryProt::RWX,
            track_dirty: false,
        };
        // SAFETY: ram outlives the local partition, handle and scoped canceller on all paths.
        let token = unsafe { vm.map_region(Gpa(0), mapping) }?;
        let result = vm.create_vcpu(0).and_then(|mut cpu| run(&ram, &mut cpu));
        vm.unmap_region(token)?;
        result
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        Mov = 0,
        Fault = 1,
        Out = 2,
        Switch = 3,
        Warm = 4,
    }

    fn sample(
        ram: &Ram,
        cpu: &mut VcpuHandle,
        case: Case,
        n: u64,
    ) -> Result<(Timing, RefillProof), VmmError> {
        let regs = long_mode(cpu.vcpu.get_x86_sregs()?);
        cpu.vcpu.set_x86_sregs(&regs)?;
        cpu.vcpu.set_x86_regs(&X86CoreRegs {
            rip: CODE as u64,
            rsp: 0xc000,
            rflags: 2,
            rbx: case as u64,
            rcx: if case == Case::Mov { n / 8 } else { n },
            rsi: DATA as u64,
            rdi: WINDOW as u64,
            ..Default::default()
        })?;
        let exits = Exits {
            seen: AtomicU64::new(0),
            expected_io: if case == Case::Out { n } else { 0 },
        };
        let before = ram.read(PF_COUNT)?;
        let host_ns = timed_run(cpu, &exits)?;
        let end = cpu.vcpu.get_x86_regs()?;
        let host_vm_exits = exits.seen.load(Ordering::Relaxed);
        let pf_count = ram.read(PF_COUNT)?.wrapping_sub(before);
        let checksum = end.r11;
        let faults = if case == Case::Fault { n } else { 0 };
        if host_vm_exits != exits.expected_io + 1
            || pf_count != faults
            || checksum != faults * (faults + 1) / 2
            || (case == Case::Mov && end.r14 != 512 - 7)
            || end.rcx != 0
            || end.r13 <= end.r12
        {
            return Err(VmmError::Device(format!(
                "E008 invalid result: {host_vm_exits} exits, {pf_count} faults, {end:?}"
            )));
        }
        for i in 0..faults as usize {
            let page = DATA + (i % 512) * 4096;
            if ram.read(LEAVES + i * 8)? != page as u64 | 0x67
                || (i + 512 >= faults as usize && ram.read(page)? != n - i as u64)
            {
                return Err(VmmError::Device(format!("E008 bad refill at page {i}")));
            }
        }
        Ok((
            Timing {
                operations: n,
                host_ns,
                guest_cycles: end.r13 - end.r12,
                host_vm_exits,
            },
            RefillProof {
                pf_count,
                checksum,
                host_vm_exits,
            },
        ))
    }

    pub fn verify_zero_vmexit_pf_refill() -> Result<RefillProof, VmmError> {
        with_vm(|ram, cpu| Ok(sample(ram, cpu, Case::Fault, 64)?.1))
    }

    pub fn measure_hw_mmu_probe() -> Result<ProbeReport, VmmError> {
        with_vm(|ram, cpu| {
            let mut time = |case, n| sample(ram, cpu, case, n).map(|s| s.0);
            time(Case::Warm, 512)?;
            let mov = time(Case::Mov, 2_000_000)?;
            let refill = time(Case::Fault, 4096)?;
            let vmexit = time(Case::Out, 1000)?;
            let cr3 = time(Case::Switch, 4096)?;
            let vmexit_over_pf_ratio = vmexit.ns_per_op() / refill.ns_per_op();
            Ok(ProbeReport {
                mov,
                refill,
                vmexit,
                cr3,
                vmexit_over_pf_ratio,
            })
        })
    }
}
