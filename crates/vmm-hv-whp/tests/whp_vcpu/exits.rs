//! Live WHP tests of exit decoding, emulator writeback, and `ExitCompletion` semantics.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::common::*;
use vmm_contracts::{
    ExitCompletion, IoDirection, MemoryProt, MmioAccess, VcpuExitReason, VcpuRunControl, VmmError,
};

const STOP: ExitCompletion = ExitCompletion::Control(VcpuRunControl::Stop);
const READ_VALUE: u64 = 0x1122_3344_5566_7788;

fn mmio_only(
    exit: VcpuExitReason,
    f: impl Fn(MmioAccess) -> ExitCompletion,
) -> Result<ExitCompletion, VmmError> {
    match exit {
        VcpuExitReason::Mmio(access) => Ok(f(access)),
        other => unexpected(other),
    }
}

#[test]
fn port_io_reads_and_writes_use_exact_widths() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    // mov edx, 0x1E9 before the DX forms; every read starts from RAX = all ones.
    let dx = [0xBA, 0xE9, 0x01, 0, 0];
    for (insn, size, want) in [
        (&[0xEC][..], 1, 0xFFFF_FFFF_FFFF_FF88),
        (&[0x66, 0xED][..], 2, 0xFFFF_FFFF_FFFF_7788),
        (&[0xED][..], 4, 0x5566_7788),
    ] {
        let end = guest.program(&[&dx, insn].concat());
        cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
        run_ok(&mut cpu, |exit| match exit {
            VcpuExitReason::IoPort(io) => {
                assert_eq!(
                    (io.port, io.size, io.direction),
                    (0x1E9, size, IoDirection::Read)
                );
                Ok(ExitCompletion::IoRead {
                    value: READ_VALUE as u32,
                })
            }
            other => unexpected(other),
        });
        let regs = cpu.vcpu.get_x86_regs().expect("regs");
        assert_eq!(regs.rax, want, "in, {size} bytes");
        assert_eq!(regs.rip, end + DONE.len() as u64, "RIP advanced once");
    }
    for (insn, size, want) in [
        (&[0xEE][..], 1, 0xEF),
        (&[0x66, 0xEF][..], 2, 0xBEEF),
        (&[0xEF][..], 4, 0xDEAD_BEEF),
    ] {
        guest.program(&[&dx, insn].concat());
        let mut regs = start_regs(0);
        regs.rax = 0x7777_7777_DEAD_BEEF;
        cpu.vcpu.set_x86_regs(&regs).expect("regs");
        let seen = AtomicU32::new(0);
        run_ok(&mut cpu, |exit| match exit {
            VcpuExitReason::IoPort(io) => {
                assert_eq!((io.size, io.direction), (size, IoDirection::Write));
                seen.store(io.data, Ordering::Relaxed);
                Ok(ExitCompletion::Continue)
            }
            other => unexpected(other),
        });
        assert_eq!(seen.load(Ordering::Relaxed), want, "out, {size} bytes");
    }
}

#[test]
fn mmio_reads_and_writes_use_exact_widths() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    for (insn, size, want) in [
        (&[0x8A, 0x03][..], 1, 0xFFFF_FFFF_FFFF_FF88),
        (&[0x66, 0x8B, 0x03][..], 2, 0xFFFF_FFFF_FFFF_7788),
        (&[0x8B, 0x03][..], 4, 0x5566_7788),
        (&[0x48, 0x8B, 0x03][..], 8, READ_VALUE),
        // movzx eax, byte [rbx]
        (&[0x0F, 0xB6, 0x03][..], 1, 0x88),
    ] {
        let end = guest.program(insn);
        cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
        run_ok(&mut cpu, |exit| {
            mmio_only(exit, |m| {
                assert_eq!(
                    (m.gpa.0, m.size, m.direction),
                    (MMIO, size, IoDirection::Read)
                );
                ExitCompletion::MmioRead { value: READ_VALUE }
            })
        });
        let regs = cpu.vcpu.get_x86_regs().expect("regs");
        assert_eq!(regs.rax, want, "{insn:02x?}");
        assert_eq!(regs.rip, end + DONE.len() as u64, "RIP advanced once");
    }
    for (insn, size, want) in [
        (&[0x88, 0x03][..], 1, 0x88),
        (&[0x66, 0x89, 0x03][..], 2, 0x7788),
        (&[0x89, 0x03][..], 4, 0x5566_7788),
        (&[0x48, 0x89, 0x03][..], 8, READ_VALUE),
    ] {
        guest.program(insn);
        let mut regs = start_regs(0);
        regs.rax = READ_VALUE;
        cpu.vcpu.set_x86_regs(&regs).expect("regs");
        let seen = AtomicU64::new(0);
        run_ok(&mut cpu, |exit| {
            mmio_only(exit, |m| {
                assert_eq!((m.size, m.direction), (size, IoDirection::Write));
                seen.store(m.data, Ordering::Relaxed);
                ExitCompletion::Continue
            })
        });
        assert_eq!(seen.load(Ordering::Relaxed), want, "{insn:02x?}");
    }
}

#[test]
fn mmio_flags_read_modify_write_and_string_operands() {
    // Declared first so it outlives the VM that maps it, also when an assertion unwinds.
    let rom = HostRam::new(4096);
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);

    // cmp [rbx], eax with equal operands sets ZF.
    guest.program(&[0x39, 0x03]);
    let mut regs = start_regs(0);
    regs.rax = READ_VALUE & 0xFFFF_FFFF;
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    run_ok(&mut cpu, |exit| {
        mmio_only(exit, |_| ExitCompletion::MmioRead { value: READ_VALUE })
    });
    let rflags = cpu.vcpu.get_x86_regs().expect("regs").rflags;
    assert_ne!(rflags & (1 << 6), 0, "ZF after cmp, rflags {rflags:#x}");

    // or [rbx], eax reads, then writes the combined value.
    guest.program(&[0x09, 0x03]);
    regs.rax = 0xF000_0000;
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let trace = Mutex::new(Vec::new());
    run_ok(&mut cpu, |exit| {
        mmio_only(exit, |m| {
            trace
                .lock()
                .expect("trace")
                .push((m.direction, m.data as u32));
            match m.direction {
                IoDirection::Read => ExitCompletion::MmioRead { value: 0x0F },
                IoDirection::Write => ExitCompletion::Continue,
            }
        })
    });
    assert_eq!(
        *trace.lock().expect("trace"),
        [(IoDirection::Read, 0), (IoDirection::Write, 0xF000_000F)]
    );

    // rep movsb from read-only memory to MMIO: the source comes from the mapping, not the handler.
    rom.write(0, b"reims");
    let rom_token = map(&*guest.vm, 0x10_0000, rom.mapping(MemoryProt::RO, false));
    guest.program(&[0xF3, 0xA4]);
    let mut regs = start_regs(0);
    (regs.rsi, regs.rdi, regs.rcx) = (0x10_0000, MMIO, 5);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let bytes = Mutex::new(Vec::new());
    run_ok(&mut cpu, |exit| {
        mmio_only(exit, |m| {
            bytes.lock().expect("bytes").push(m.data as u8);
            ExitCompletion::Continue
        })
    });
    assert_eq!(*bytes.lock().expect("bytes"), b"reims");
    assert_eq!(cpu.vcpu.get_x86_regs().expect("regs").rcx, 0);

    // A store to the read-only page is a device write (flash command), and leaves it unchanged.
    guest.program(&[0x88, 0x03]);
    let mut regs = start_regs(0);
    (regs.rbx, regs.rax) = (0x10_0000, 0x90);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let writes = AtomicU32::new(0);
    run_ok(&mut cpu, |exit| {
        mmio_only(exit, |m| {
            assert_eq!((m.gpa.0, m.data), (0x10_0000, 0x90));
            writes.fetch_add(1, Ordering::Relaxed);
            ExitCompletion::Continue
        })
    });
    assert_eq!(writes.load(Ordering::Relaxed), 1);
    assert_eq!(rom.read(0, 5), b"reims");
    guest.vm.unmap_region(rom_token).expect("unmap ROM");
}

#[test]
fn control_retires_writes_and_leaves_reads_in_place() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    for (name, insn, advance) in [
        ("out", &[0xE6, 0xE9][..], 2),
        ("mov [m], eax", &[0x89, 0x03][..], 2),
        ("wrmsr", &[0x0F, 0x30][..], 2),
        ("in", &[0xE4, 0xE9][..], 0),
        ("mov eax, [m]", &[0x8B, 0x03][..], 0),
        ("rdmsr", &[0x0F, 0x32][..], 0),
    ] {
        guest.program(insn);
        let mut regs = start_regs(0);
        regs.rcx = 0xDEAD_BEEF;
        cpu.vcpu.set_x86_regs(&regs).expect("regs");
        let exits = AtomicU32::new(0);
        let result = run(&mut cpu, |_| {
            exits.fetch_add(1, Ordering::Relaxed);
            Ok(STOP)
        });
        assert_eq!(result, Ok(VcpuRunControl::Stop));
        assert_eq!(exits.load(Ordering::Relaxed), 1, "{name}");
        let after = cpu.vcpu.get_x86_regs().expect("regs");
        assert_eq!(after.rip - CODE, advance, "{name}");
        assert_eq!(after.rax, u64::MAX, "{name} must not touch RAX");
    }

    // The read that `Control` left in place completes on the next run.
    guest.program(&[0x8B, 0x03]);
    cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
    assert_eq!(run(&mut cpu, |_| Ok(STOP)), Ok(VcpuRunControl::Stop));
    run_ok(&mut cpu, |exit| {
        mmio_only(exit, |_| ExitCompletion::MmioRead { value: 0x42 })
    });
    assert_eq!(cpu.vcpu.get_x86_regs().expect("regs").rax, 0x42);
}

#[test]
fn interrupted_rep_string_io_never_replays_an_element() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);

    // rep insb of a 5-byte FIFO, stopped while reading the third byte.
    guest.program(&[0xF3, 0x6C]);
    let mut regs = start_regs(0);
    (regs.rdx, regs.rcx, regs.rdi) = (0x1E9, 5, DATA);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let fifo = AtomicU32::new(1);
    let pop = |exit| match exit {
        VcpuExitReason::IoPort(_) => Ok(ExitCompletion::IoRead {
            value: fifo.fetch_add(1, Ordering::Relaxed),
        }),
        other => unexpected(other),
    };
    let stop_at_third = |exit| {
        if fifo.load(Ordering::Relaxed) == 3 {
            Ok(STOP)
        } else {
            pop(exit)
        }
    };
    assert_eq!(run(&mut cpu, stop_at_third), Ok(VcpuRunControl::Stop));
    let mid = cpu.vcpu.get_x86_regs().expect("regs");
    assert_eq!((mid.rip, mid.rcx, mid.rdi), (CODE, 3, DATA + 2));
    run_ok(&mut cpu, pop);
    assert_eq!(guest.ram.read(DATA, 5), [1, 2, 3, 4, 5]);
    assert_eq!(cpu.vcpu.get_x86_regs().expect("regs").rcx, 0);

    // rep outsb whose second write asks to stop: the instruction retires with each byte sent once.
    guest.program(&[0xF3, 0x6E]);
    let mut regs = start_regs(0);
    (regs.rdx, regs.rcx, regs.rsi) = (0x1E9, 5, DATA);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let sent = Mutex::new(Vec::new());
    let result = run(&mut cpu, |exit| match exit {
        VcpuExitReason::IoPort(io) => {
            let mut sent = sent.lock().expect("sent");
            sent.push(io.data);
            Ok(if sent.len() == 2 {
                STOP
            } else {
                ExitCompletion::Continue
            })
        }
        other => unexpected(other),
    });
    assert_eq!(result, Ok(VcpuRunControl::Stop));
    assert_eq!(*sent.lock().expect("sent"), [1, 2, 3, 4, 5]);
    let after = cpu.vcpu.get_x86_regs().expect("regs");
    assert_eq!((after.rip, after.rcx), (CODE + 2, 0));
}

#[test]
fn handler_errors_and_mismatched_answers_stop_without_side_effects() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    guest.program(&[0x8B, 0x03]);
    let failure = VmmError::Device("device failed".into());
    assert_eq!(
        run(&mut cpu, |_| Err(failure.clone())),
        Err(failure.clone())
    );
    for wrong in [
        ExitCompletion::Continue,
        ExitCompletion::IoRead { value: 1 },
        ExitCompletion::MsrRead { value: 1 },
    ] {
        assert!(run(&mut cpu, |_| Ok(wrong)).is_err(), "{wrong:?}");
    }
    let regs = cpu.vcpu.get_x86_regs().expect("regs");
    assert_eq!((regs.rip, regs.rax), (CODE, u64::MAX));

    // A handler panic crosses the emulator DLL as an error code and resurfaces here.
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(&mut cpu, |exit| -> Result<ExitCompletion, VmmError> {
            std::panic::panic_any(format!("{exit:?}"))
        })
    }));
    let payload = panicked.expect_err("handler panic must propagate");
    assert!(
        payload
            .downcast_ref::<String>()
            .is_some_and(|s| s.starts_with("Mmio"))
    );

    // Fetching instructions from a device page, or an operand the emulator cannot decode.
    let mut regs = start_regs(0);
    regs.rip = MMIO;
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let fetch = run(&mut cpu, unexpected).expect_err("fetch from MMIO");
    assert!(fetch.to_string().contains("instruction fetch"), "{fetch}");
    guest.program(&[0x0F, 0x10, 0x03]);
    cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
    let sse = run(&mut cpu, unexpected).expect_err("movups from MMIO");
    assert!(sse.to_string().contains("status 0x2"), "{sse}");
}
