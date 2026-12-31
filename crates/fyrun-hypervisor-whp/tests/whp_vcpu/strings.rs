//! Live WHP tests of `REP` string instructions a handler interrupts part-way.
//!
//! Each case stops at the third element with `Control`, an error, or a panic, checks the exact
//! architectural position, and resumes. An element whose destination completed must never repeat.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;

use crate::common::*;
use fyrun_hypervisor::VcpuHandle;
use fyrun_types::{
    ExitCompletion, IoDirection, VcpuExitReason, VcpuRunControl, VmmError, X86CoreRegs,
    X86PendingEvent,
};

const PORT: u64 = 0x1E9;
const RFLAGS_DF: u64 = 1 << 10;
const REP_INSB: [u8; 2] = [0xF3, 0x6C];
const REP_INSW: [u8; 3] = [0x66, 0xF3, 0x6D];
const REP_OUTSB: [u8; 2] = [0xF3, 0x6E];
const REP_MOVSB: [u8; 2] = [0xF3, 0xA4];
const REP_STOSD: [u8; 2] = [0xF3, 0xAB];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    PortRead,
    PortWrite,
    MmioRead,
    MmioWrite,
}
use Access::*;

#[derive(Clone, Copy, Debug)]
enum End {
    Stop,
    Fail,
    Panic,
}

const READ_ENDS: [End; 3] = [End::Stop, End::Fail, End::Panic];
/// `Control` on a write lets the instruction finish, so only these abandon one.
const WRITE_ENDS: [End; 2] = [End::Fail, End::Panic];

/// Port reads count 1, 2, 3...; an MMIO read returns `a` plus the offset into the page.
#[derive(Default)]
struct Device {
    log: Mutex<Vec<(Access, u64, u64)>>,
}

impl Device {
    fn count(&self, kind: Access) -> usize {
        let log = self.log.lock().expect("log");
        log.iter().filter(|entry| entry.0 == kind).count()
    }

    fn values(&self, kind: Access) -> Vec<u64> {
        let log = self.log.lock().expect("log");
        let of_kind = log.iter().filter(|entry| entry.0 == kind);
        of_kind.map(|entry| entry.2).collect()
    }

    fn offsets(&self, kind: Access) -> Vec<u64> {
        let log = self.log.lock().expect("log");
        let of_kind = log.iter().filter(|entry| entry.0 == kind);
        of_kind.map(|entry| entry.1).collect()
    }

    /// Serves `exit`, except the `trip.1`-th access of kind `trip.0`, which `trip.2` ends.
    fn serve(
        &self,
        exit: VcpuExitReason,
        trip: Option<(Access, usize, End)>,
    ) -> Result<ExitCompletion, VmmError> {
        let (kind, offset, data) = match exit {
            VcpuExitReason::IoPort(io) => match io.direction {
                IoDirection::Read => (PortRead, 0, 0),
                IoDirection::Write => (PortWrite, 0, u64::from(io.data)),
            },
            VcpuExitReason::Mmio(m) => match m.direction {
                IoDirection::Read => (MmioRead, m.gpa.0 - MMIO, 0),
                IoDirection::Write => (MmioWrite, m.gpa.0 - MMIO, m.data),
            },
            other => return unexpected(other),
        };
        let nth = self.count(kind) + 1;
        if let Some((_, _, end)) = trip.filter(|t| t.0 == kind && t.1 == nth) {
            return match end {
                End::Stop => Ok(ExitCompletion::Control(VcpuRunControl::Stop)),
                End::Fail => Err(VmmError::Device("tripped".into())),
                End::Panic => std::panic::panic_any("tripped"),
            };
        }
        let (value, answer) = match kind {
            PortRead => {
                let value = nth as u32;
                (u64::from(value), ExitCompletion::IoRead { value })
            }
            MmioRead => {
                let value = u64::from(b'a') + offset;
                (value, ExitCompletion::MmioRead { value })
            }
            PortWrite | MmioWrite => (data, ExitCompletion::Continue),
        };
        self.log.lock().expect("log").push((kind, offset, value));
        Ok(answer)
    }
}

/// Five elements from `rsi` to `rdi`, through `PORT` where the instruction uses one.
fn string_regs(rsi: u64, rdi: u64) -> X86CoreRegs {
    X86CoreRegs {
        rcx: 5,
        rdx: PORT,
        rsi,
        rdi,
        ..start_regs(0)
    }
}

/// Runs `insn` until `trip`, returning the registers the handler's interruption left behind.
fn interrupt(
    guest: &Guest,
    cpu: &mut VcpuHandle,
    device: &Device,
    (insn, regs): (&[u8], X86CoreRegs),
    trip: (Access, usize, End),
) -> X86CoreRegs {
    guest.program(insn);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let ended = catch_unwind(AssertUnwindSafe(|| {
        run(cpu, |exit| device.serve(exit, Some(trip)))
    }));
    match trip.2 {
        End::Stop => assert_eq!(ended.expect("no panic"), Ok(VcpuRunControl::Stop)),
        End::Fail => assert_eq!(
            ended.expect("no panic"),
            Err(VmmError::Device("tripped".into()))
        ),
        End::Panic => {
            let payload = ended.expect_err("the handler panic must resurface");
            assert_eq!(payload.downcast_ref::<&str>(), Some(&"tripped"));
        }
    }
    let after = cpu.vcpu.get_x86_regs().expect("regs");
    assert_eq!(after.rip, CODE, "{trip:?} stays on the instruction");
    after
}

fn resume(cpu: &mut VcpuHandle, device: &Device) {
    run_ok(cpu, |exit| device.serve(exit, None));
    assert_eq!(cpu.vcpu.get_x86_regs().expect("regs").rcx, 0);
}

#[test]
fn rep_ins_to_ram_resumes_at_the_interrupted_element() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    for end in READ_ENDS {
        let device = Device::default();
        guest.ram.write(DATA, &[0; 8]);
        let start = (&REP_INSB[..], string_regs(0, DATA));
        let mid = interrupt(&guest, &mut cpu, &device, start, (PortRead, 3, end));
        assert_eq!((mid.rcx, mid.rdi), (3, DATA + 2), "{end:?}");
        resume(&mut cpu, &device);
        assert_eq!(guest.ram.read(DATA, 6), [1, 2, 3, 4, 5, 0], "{end:?}");
    }
}

#[test]
fn rep_ins_to_mmio_counts_elements_not_callbacks() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let start = (&REP_INSB[..], string_regs(0, MMIO));
    for end in READ_ENDS {
        let device = Device::default();
        let mid = interrupt(&guest, &mut cpu, &device, start, (PortRead, 3, end));
        assert_eq!((mid.rcx, mid.rdi), (3, MMIO + 2), "{end:?}");
        resume(&mut cpu, &device);
        assert_eq!(device.values(MmioWrite), [1, 2, 3, 4, 5], "{end:?}");
        assert_eq!(device.offsets(MmioWrite), [0, 1, 2, 3, 4], "{end:?}");
    }
    // The third port read succeeded but its store did not, so the element is not complete. The
    // resumed instruction reads the port again; the value already popped is gone.
    for end in WRITE_ENDS {
        let device = Device::default();
        let mid = interrupt(&guest, &mut cpu, &device, start, (MmioWrite, 3, end));
        assert_eq!((mid.rcx, mid.rdi), (3, MMIO + 2), "{end:?}");
        resume(&mut cpu, &device);
        assert_eq!(device.values(MmioWrite), [1, 2, 4, 5, 6], "{end:?}");
        assert_eq!(device.offsets(MmioWrite), [0, 1, 2, 3, 4], "{end:?}");
    }
}

#[test]
fn rep_outs_never_sends_an_element_twice() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    guest.ram.write(DATA, b"abcde");
    let letters = b"abcde".map(u64::from);
    for end in WRITE_ENDS {
        let device = Device::default();
        let start = (&REP_OUTSB[..], string_regs(DATA, 0));
        let mid = interrupt(&guest, &mut cpu, &device, start, (PortWrite, 3, end));
        assert_eq!((mid.rcx, mid.rsi), (3, DATA + 2), "RAM source, {end:?}");
        resume(&mut cpu, &device);
        assert_eq!(device.values(PortWrite), letters, "RAM source, {end:?}");
    }
    let start = (&REP_OUTSB[..], string_regs(MMIO, 0));
    for (kind, ends) in [(MmioRead, &READ_ENDS[..]), (PortWrite, &WRITE_ENDS[..])] {
        for &end in ends {
            let device = Device::default();
            let mid = interrupt(&guest, &mut cpu, &device, start, (kind, 3, end));
            assert_eq!((mid.rcx, mid.rsi), (3, MMIO + 2), "{kind:?}, {end:?}");
            assert_eq!(device.values(PortWrite), letters[..2], "{kind:?}, {end:?}");
            resume(&mut cpu, &device);
            assert_eq!(device.values(PortWrite), letters, "{kind:?}, {end:?}");
        }
    }
}

#[test]
fn rep_movs_and_stos_on_mmio_follow_the_same_rule() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let letters = b"abcde".map(u64::from);
    guest.ram.write(DATA, b"abcde");
    for end in WRITE_ENDS {
        let device = Device::default();
        let start = (&REP_MOVSB[..], string_regs(DATA, MMIO));
        let mid = interrupt(&guest, &mut cpu, &device, start, (MmioWrite, 3, end));
        assert_eq!((mid.rcx, mid.rsi, mid.rdi), (3, DATA + 2, MMIO + 2));
        resume(&mut cpu, &device);
        assert_eq!(device.values(MmioWrite), letters, "{end:?}");

        let device = Device::default();
        let mut regs = string_regs(0, MMIO);
        regs.rax = 0x55;
        let start = (&REP_STOSD[..], regs);
        let mid = interrupt(&guest, &mut cpu, &device, start, (MmioWrite, 3, end));
        assert_eq!((mid.rcx, mid.rdi), (3, MMIO + 8));
        resume(&mut cpu, &device);
        assert_eq!(device.offsets(MmioWrite), [0, 4, 8, 12, 16], "{end:?}");
    }
    for end in READ_ENDS {
        let device = Device::default();
        guest.ram.write(DATA, &[0; 8]);
        let start = (&REP_MOVSB[..], string_regs(MMIO, DATA));
        let mid = interrupt(&guest, &mut cpu, &device, start, (MmioRead, 3, end));
        assert_eq!((mid.rcx, mid.rsi, mid.rdi), (3, MMIO + 2, DATA + 2));
        resume(&mut cpu, &device);
        assert_eq!(device.count(MmioRead), 5, "no device read repeats, {end:?}");
        assert_eq!(guest.ram.read(DATA, 5), b"abcde");
    }
}

#[test]
fn control_from_a_write_survives_a_later_abort() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    guest.program(&REP_MOVSB);
    let regs = string_regs(MMIO, MMIO + 0x1000);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let fault = X86PendingEvent::Exception {
        vector: 13,
        error_code: Some(0),
        payload: 0,
    };
    // The first store asks to stop, then the second load faults.
    let result = run(&mut cpu, |exit| match exit {
        VcpuExitReason::Mmio(m) if m.direction == IoDirection::Write => {
            Ok(ExitCompletion::Control(VcpuRunControl::Reboot))
        }
        VcpuExitReason::Mmio(m) if m.gpa.0 == MMIO => Ok(ExitCompletion::MmioRead { value: 1 }),
        VcpuExitReason::Mmio(_) => Ok(ExitCompletion::InjectException {
            vector: 13,
            error_code: Some(0),
            payload: 0,
        }),
        other => unexpected(other),
    });
    assert_eq!(result, Ok(VcpuRunControl::Reboot));
    assert_eq!(cpu.vcpu.get_pending_event(), Ok(fault));
    let after = cpu.vcpu.get_x86_regs().expect("regs");
    assert_eq!((after.rip, after.rcx), (CODE, 4));
}

#[test]
fn split_and_backward_elements_are_counted_once() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    // The second word straddles a page, so the emulator stores it in two callbacks.
    let device = Device::default();
    let start = (&REP_INSW[..], string_regs(0, DATA + 0xFFD));
    let mid = interrupt(&guest, &mut cpu, &device, start, (PortRead, 3, End::Fail));
    assert_eq!((mid.rcx, mid.rdi), (3, DATA + 0x1001));
    resume(&mut cpu, &device);
    let words = [1, 0, 2, 0, 3, 0, 4, 0, 5, 0];
    assert_eq!(guest.ram.read(DATA + 0xFFD, 10), words);

    let device = Device::default();
    let mut regs = string_regs(0, DATA + 0x108);
    regs.rflags |= RFLAGS_DF;
    let start = (&REP_INSW[..], regs);
    let mid = interrupt(&guest, &mut cpu, &device, start, (PortRead, 3, End::Stop));
    assert_eq!((mid.rcx, mid.rdi), (3, DATA + 0x104));
    resume(&mut cpu, &device);
    let words = [5, 0, 4, 0, 3, 0, 2, 0, 1, 0];
    assert_eq!(guest.ram.read(DATA + 0x100, 10), words);
}

#[test]
fn page_fault_inside_a_string_keeps_finished_elements() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    // GVA 0x4000_0000 is not mapped by the guest. The #PF stub ends the program at once.
    guest.set_stub(14, &DONE);
    guest.program(&REP_INSB);
    let regs = string_regs(0, 0x3FFF_FFFE);
    cpu.vcpu.set_x86_regs(&regs).expect("regs");
    let device = Device::default();
    run_ok(&mut cpu, |exit| device.serve(exit, None));
    let after = cpu.vcpu.get_x86_regs().expect("regs");
    assert_eq!(device.values(MmioWrite), [1, 2]);
    assert_eq!((after.rcx, after.rdi), (3, 0x4000_0000));
    assert_eq!(cpu.vcpu.get_x86_sregs().expect("sregs").cr2, 0x4000_0000);
}
