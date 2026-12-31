//! Live WHP tests of MSI, doorbells, interrupt windows, AP startup, and cancellation.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use crate::common::*;
use fyrun_hypervisor::VcpuHandle;
use fyrun_types::{
    DoorbellMatch, DoorbellToken, ExitCompletion, Gpa, IoDirection, MsiMessage, NotifierHandle,
    VcpuExitReason, VcpuRunControl, VmmError, X86VcpuRunState,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

const STOP: ExitCompletion = ExitCompletion::Control(VcpuRunControl::Stop);

/// Auto-reset Win32 event.
struct Event(HANDLE);

// SAFETY: Win32 event handles are usable from any thread.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Event {
    fn new() -> Self {
        // SAFETY: creates an unnamed auto-reset event with default security.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!handle.is_null());
        Self(handle)
    }

    fn notifier(&self) -> NotifierHandle {
        NotifierHandle::WindowsEvent(self.0 as usize)
    }

    fn wait(&self, ms: u32) -> bool {
        // SAFETY: the handle is live until `Drop`.
        match unsafe { WaitForSingleObject(self.0, ms) } {
            WAIT_OBJECT_0 => true,
            WAIT_TIMEOUT => false,
            other => panic!("WaitForSingleObject returned {other:#x}"),
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn msi(address: u64, data: u32) -> MsiMessage {
    MsiMessage { address, data }
}

/// Runs a guest that enables its APIC, reports readiness on port 0xE0, and halts with interrupts
/// on. `raise` is called after the guest had time to halt; returns the vectors the guest took.
fn deliver_to_halted(guest: &Guest, cpu: &mut VcpuHandle, raise: impl Fn() + Sync) -> Vec<u32> {
    let mut code = ENABLE_APIC.to_vec();
    // out 0xE0, al; sti; hlt
    code.extend([0xE6, 0xE0, 0xFB, 0xF4]);
    guest.program(&code);
    cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
    let vectors = Mutex::new(Vec::new());
    let (ready, halted) = std::sync::mpsc::channel();
    let ready = Mutex::new(ready);
    let raise = &raise;
    thread::scope(|scope| {
        scope.spawn(move || {
            halted.recv().expect("guest ready");
            thread::sleep(Duration::from_millis(20));
            raise();
        });
        run_ok(cpu, |exit| match exit {
            VcpuExitReason::IoPort(io) if io.port == 0xE0 => {
                ready.lock().expect("ready").send(()).expect("send");
                Ok(ExitCompletion::Continue)
            }
            VcpuExitReason::IoPort(io) if io.port == PORT_VECTOR => {
                vectors.lock().expect("vectors").push(io.data);
                Ok(ExitCompletion::Continue)
            }
            VcpuExitReason::IoapicEoi { vector } => {
                vectors
                    .lock()
                    .expect("vectors")
                    .push(0xE00 | u32::from(vector));
                Ok(ExitCompletion::Continue)
            }
            other => unexpected(other),
        });
    });
    vectors.into_inner().expect("vectors")
}

#[test]
fn msi_wakes_a_halted_guest_and_runs_its_idt_handler() {
    for enable_x2apic in [false, true] {
        let mut cfg = config(1);
        cfg.enable_x2apic = enable_x2apic;
        let guest = Guest::new(cfg);
        let mut cpu = guest.vcpu(0);
        for (name, message, want) in [
            ("fixed", msi(0xFEE0_0000, 0x0051), &[0x51][..]),
            ("lowest priority", msi(0xFEE0_0000, 0x0152), &[0x52]),
            ("broadcast", msi(0xFEEF_F000, 0x0053), &[0x53]),
            ("NMI, vector ignored", msi(0xFEE0_0000, 0x0477), &[2]),
            (
                "level, with EOI exit",
                msi(0xFEE0_0000, 0xC054),
                &[0xE54, 0x54],
            ),
        ] {
            let got = deliver_to_halted(&guest, &mut cpu, || {
                guest.vm.signal_msi(message).expect("signal MSI");
            });
            assert_eq!(got, want, "{name}, x2apic={enable_x2apic}");
        }
        assert!(guest.vm.signal_msi(msi(0xFEE0_0000, 0x0005)).is_err());
        assert!(guest.vm.signal_msi(msi(0xD000_0000, 0x0051)).is_err());
        guest
            .vm
            .signal_msi(msi(0xFEE0_0000, 0x8051))
            .expect("level de-assert is a no-op");
    }
}

#[test]
fn guest_switches_to_x2apic_and_takes_an_msi() {
    let mut cfg = config(1);
    cfg.enable_x2apic = true;
    let guest = Guest::new(cfg);
    let mut cpu = guest.vcpu(0);
    // push rax; mov al, 0x51; out PORT_VECTOR, al; pop rax; iretq
    guest.set_stub(0x51, &[0x50, 0xB0, 0x51, 0xE6, 0xF0, 0x58, 0x48, 0xCF]);
    // xor edx, edx; then (mov ecx, msr; mov eax, value; wrmsr) for APIC_BASE.EXTD and SVR.
    let mut code = vec![0x31, 0xD2];
    for (msr, value) in [(0x1Bu32, 0xFEE0_0D00u32), (0x80F, 0x1FF)] {
        code.push(0xB9);
        code.extend(msr.to_le_bytes());
        code.push(0xB8);
        code.extend(value.to_le_bytes());
        code.extend([0x0F, 0x30]);
    }
    // out 0xE0, al; sti; hlt
    code.extend([0xE6, 0xE0, 0xFB, 0xF4]);
    guest.program(&code);
    let vectors = AtomicU32::new(0);
    run_ok(&mut cpu, |exit| match exit {
        VcpuExitReason::IoPort(io) if io.port == 0xE0 => {
            guest.vm.signal_msi(msi(0xFEE0_0000, 0x51))?;
            Ok(ExitCompletion::Continue)
        }
        VcpuExitReason::IoPort(io) if io.port == PORT_VECTOR => {
            vectors.fetch_add(1, Ordering::Relaxed);
            Ok(ExitCompletion::Continue)
        }
        other => unexpected(other),
    });
    assert_eq!(vectors.load(Ordering::Relaxed), 1);
    let base = cpu.vcpu.get_x86_sregs().expect("sregs").apic_base;
    assert_eq!(base, 0xFEE0_0D00, "x2APIC mode is visible in APIC_BASE");
}

fn bell(gpa: u64, length: u32, match_value: Option<u64>) -> DoorbellMatch {
    DoorbellMatch {
        gpa: Gpa(gpa),
        length,
        match_value,
    }
}

#[test]
fn doorbell_wakes_the_event_for_every_guest_write() {
    const ROUNDS: u32 = 2000;
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let event = Event::new();
    let token = guest
        .vm
        .register_doorbell(bell(MMIO, 4, Some(7)), event.notifier())
        .expect("register")
        .expect("first doorbell is accelerated");

    // mov eax, 7; mov ecx, 1; again: mov [rbx], eax; spin: pause; cmp [rsi], ecx; jne spin;
    // inc ecx; cmp ecx, ROUNDS + 1; jne again
    let mut code = vec![0xB8, 7, 0, 0, 0, 0xB9, 1, 0, 0, 0];
    code.extend([0x89, 0x03, 0xF3, 0x90, 0x39, 0x0E, 0x75, 0xFA]);
    code.extend([0xFF, 0xC1, 0x81, 0xF9]);
    code.extend((ROUNDS + 1).to_le_bytes());
    code.extend([0x75, 0xEE]);
    guest.program(&code);
    guest.ram.write(DATA, &0u32.to_le_bytes());
    cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
    thread::scope(|scope| {
        scope.spawn(|| {
            // The guest waits for each acknowledgement, so one lost wakeup stops everything.
            for round in 1..=ROUNDS {
                assert!(event.wait(10_000), "lost doorbell {round}");
                guest.ram.write(DATA, &round.to_le_bytes());
            }
        });
        // A matching write never exits to the handler.
        run_ok(&mut cpu, unexpected);
    });
    assert!(!event.wait(0), "one signal per write");

    // Another value misses the match and arrives as MMIO; so does every write once unregistered.
    let count_mmio = |cpu: &mut VcpuHandle, value: u64| {
        guest.program(&[0x89, 0x03]);
        let mut regs = start_regs(0);
        regs.rax = value;
        cpu.vcpu.set_x86_regs(&regs).expect("regs");
        let seen = AtomicU32::new(0);
        run_ok(cpu, |exit| match exit {
            VcpuExitReason::Mmio(m) if m.direction == IoDirection::Write => {
                assert_eq!(m.data, value);
                seen.fetch_add(1, Ordering::Relaxed);
                Ok(ExitCompletion::Continue)
            }
            other => unexpected(other),
        });
        seen.load(Ordering::Relaxed)
    };
    assert_eq!(count_mmio(&mut cpu, 8), 1);
    assert_eq!(count_mmio(&mut cpu, 7), 0);
    assert!(event.wait(1000));
    guest.vm.unregister_doorbell(token).expect("unregister");
    assert_eq!(count_mmio(&mut cpu, 7), 1);
    assert!(!event.wait(0));
    assert!(guest.vm.unregister_doorbell(token).is_err(), "stale token");
}

#[test]
fn concurrent_duplicate_doorbells_fall_back_without_failfast() {
    const THREADS: u64 = 8;
    let guest = Guest::new(config(1));
    let vm = &guest.vm;
    let event = Event::new();
    let unique_only = vm.caps().doorbell_unique_match_only;
    for _ in 0..50 {
        let start = Barrier::new(THREADS as usize);
        // Same (length, value) at different GPAs: on Win10 a second one ends the process.
        let tokens: Vec<Option<DoorbellToken>> = thread::scope(|scope| {
            let workers: Vec<_> = (0..THREADS)
                .map(|i| {
                    let (start, event) = (&start, &event);
                    scope.spawn(move || {
                        start.wait();
                        vm.register_doorbell(bell(MMIO + i * 0x1000, 4, Some(0)), event.notifier())
                            .expect("a duplicate is not an error")
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().expect("worker"))
                .collect()
        });
        let registered: Vec<_> = tokens.into_iter().flatten().collect();
        assert_eq!(
            registered.len(),
            if unique_only { 1 } else { THREADS as usize }
        );
        for token in registered {
            vm.unregister_doorbell(token).expect("unregister");
        }
    }
    // Distinct tuples coexist; a conflicting width at the same GPA falls back.
    let register = |b| vm.register_doorbell(b, event.notifier()).expect("register");
    assert!(register(bell(MMIO, 4, Some(1))).is_some());
    assert!(register(bell(MMIO, 4, Some(2))).is_some());
    assert!(register(bell(MMIO, 2, Some(2))).is_none());
    assert!(
        vm.register_doorbell(bell(MMIO, 4, None), NotifierHandle::LinuxEventFd(3))
            .is_err()
    );
    // Dropping the VM with doorbells still registered tears them down.
}

#[test]
fn interrupt_window_fires_even_when_the_guest_halts_first() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    let answer_window = |windows: &AtomicU32, vectors: &AtomicU32, exit| match exit {
        VcpuExitReason::InterruptWindow => {
            windows.fetch_add(1, Ordering::Relaxed);
            Ok(ExitCompletion::InjectInterrupt { vector: 0x41 })
        }
        VcpuExitReason::IoPort(io) if io.port == PORT_VECTOR => {
            assert_eq!(io.data, 0x41);
            vectors.fetch_add(1, Ordering::Relaxed);
            Ok(ExitCompletion::Continue)
        }
        other => unexpected(other),
    };
    for (name, code) in [
        ("sti; nop; nop", &[0xFB, 0x90, 0x90][..]),
        ("sti; hlt", &[0xFB, 0xF4][..]),
    ] {
        guest.program(code);
        cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
        cpu.vcpu.request_interrupt_window(true).expect("arm");
        let (windows, vectors) = (AtomicU32::new(0), AtomicU32::new(0));
        run_ok(&mut cpu, |exit| answer_window(&windows, &vectors, exit));
        assert_eq!(windows.load(Ordering::Relaxed), 1, "{name}");
        assert_eq!(vectors.load(Ordering::Relaxed), 1, "{name}");
    }

    // A vCPU already halted when the window is requested.
    guest.program(&[0xFB, 0xF4]);
    cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
    let canceller = Arc::clone(&cpu.canceller);
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(30));
            canceller.cancel().expect("cancel");
        });
        let stopped = cpu.vcpu.run(&OnExit(|_, exit| match exit {
            VcpuExitReason::Canceled => Ok(STOP),
            other => unexpected(other),
        }));
        assert_eq!(stopped, Ok(VcpuRunControl::Stop));
    });
    assert_eq!(cpu.vcpu.get_run_state(), Ok(X86VcpuRunState::Halted));
    cpu.vcpu.request_interrupt_window(true).expect("arm");
    let (windows, vectors) = (AtomicU32::new(0), AtomicU32::new(0));
    run_ok(&mut cpu, |exit| answer_window(&windows, &vectors, exit));
    assert_eq!(windows.load(Ordering::Relaxed), 1);
    assert_eq!(vectors.load(Ordering::Relaxed), 1);

    // A withdrawn request stays silent, and an interrupt the guest masks is refused, not lost.
    guest.program(&[0xFB, 0x90, 0x90, 0xFA, 0xE6, 0xE1]);
    cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
    cpu.vcpu.request_interrupt_window(true).expect("arm");
    cpu.vcpu.request_interrupt_window(false).expect("disarm");
    let refused = run(&mut cpu, |exit| match exit {
        VcpuExitReason::IoPort(io) if io.port == 0xE1 => {
            Ok(ExitCompletion::InjectInterrupt { vector: 0x41 })
        }
        other => unexpected(other),
    });
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("cannot accept interrupt")),
        "{refused:?}"
    );
}

#[test]
fn guest_init_sipi_starts_an_ap_that_waits_inside_run() {
    let guest = Guest::new(config(2));
    let mut bsp = guest.vcpu(0);
    let mut ap = guest.vm.create_vcpu(1).expect("vCPU 1");
    assert_eq!(ap.vcpu.get_run_state(), Ok(X86VcpuRunState::WaitForSipi));
    // Real-mode AP code at 0x1C000 (SIPI vector 0x1C): out 0xCC, al; hlt.
    guest.ram.write(0x1C000, &[0xE6, 0xCC, 0xF4]);
    // mov ebx, 0xFEE00300; for INIT then SIPI: mov dword [rbx+0x10], 1 << 24; mov dword [rbx], ICR
    let mut code = vec![0xBB, 0x00, 0x03, 0xE0, 0xFE];
    for icr in [0x4500u32, 0x461C] {
        code.extend([0xC7, 0x43, 0x10, 0, 0, 0, 1, 0xC7, 0x03]);
        code.extend(icr.to_le_bytes());
    }
    guest.program(&code);
    let started = AtomicU32::new(0);
    // Round 2 restarts an AP that already ran and sits in HLT inside the hypervisor.
    for round in 1..=2 {
        thread::scope(|scope| {
            scope.spawn(|| {
                let result = run(&mut ap, |exit| match exit {
                    VcpuExitReason::IoPort(io) if io.port == 0xCC => {
                        started.fetch_add(1, Ordering::Relaxed);
                        Ok(STOP)
                    }
                    other => unexpected(other),
                });
                assert_eq!(result, Ok(VcpuRunControl::Stop));
            });
            thread::sleep(Duration::from_millis(20));
            bsp.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
            run_ok(&mut bsp, unexpected);
        });
        assert_eq!(started.load(Ordering::Relaxed), round);
        let regs = ap.vcpu.get_x86_regs().expect("regs");
        assert_eq!(regs.rip, 2, "real-mode entry at 1C00:0000");
    }
}

#[test]
fn halted_vcpu_rejects_events_it_cannot_take_while_waiting_for_sipi() {
    let guest = Guest::new(config(2));
    let mut ap = guest.vcpu(1);
    let nmi = fyrun_types::X86PendingEvent::Nmi;
    let refused: Result<(), VmmError> = ap.vcpu.set_pending_event(nmi);
    assert!(refused.is_err());
    ap.vcpu
        .set_run_state(X86VcpuRunState::Runnable)
        .expect("start");
    ap.vcpu.set_pending_event(nmi).expect("NMI");
}
