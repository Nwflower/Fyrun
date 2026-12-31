//! Live WHP tests of the sticky cancel protocol, alone and racing with interrupts.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::common::*;
use fyrun_hypervisor::VcpuHandle;
use fyrun_types::{ExitCompletion, MsiMessage, VcpuExitReason, VcpuRunControl, X86VcpuRunState};

const STOP: ExitCompletion = ExitCompletion::Control(VcpuRunControl::Stop);

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::hint::spin_loop();
    }
}

#[test]
fn cancel_before_run_is_delivered_exactly_once() {
    let guest = Guest::new(config(1));
    let mut cpu = guest.vcpu(0);
    guest.program(&[]);
    let canceled = AtomicU32::new(0);
    let run_counting = |cpu: &mut VcpuHandle| {
        cpu.vcpu.set_x86_regs(&start_regs(0)).expect("regs");
        let result = cpu.vcpu.run(&OnExit(|_, exit| match exit {
            VcpuExitReason::Canceled => {
                canceled.fetch_add(1, Ordering::Relaxed);
                Ok(ExitCompletion::Continue)
            }
            VcpuExitReason::IoPort(_) => Ok(STOP),
            other => unexpected(other),
        }));
        assert_eq!(result, Ok(VcpuRunControl::Stop));
        canceled.swap(0, Ordering::Relaxed)
    };
    assert_eq!(run_counting(&mut cpu), 0);
    for _ in 0..3 {
        cpu.canceller.cancel().expect("cancel");
    }
    assert_eq!(run_counting(&mut cpu), 1, "pending cancels merge");
    assert_eq!(run_counting(&mut cpu), 0, "and leave nothing behind");

    let VcpuHandle { vcpu, canceller } = cpu;
    assert_eq!(canceller.vcpu_id(), 0);
    drop(vcpu);
    canceller.cancel().expect("cancelling a dropped vCPU");
}

/// Both vCPUs halt in a loop while one thread cancels them and another sends each an MSI, 10,000
/// times at once. Every round needs both wakeups on both vCPUs before the next one starts, so a
/// single lost cancel or interrupt stalls the test, and a spurious one breaks the final counts.
#[test]
fn ten_thousand_concurrent_cancels_and_msis_lose_no_wakeup() {
    const ROUNDS: u32 = 10_000;
    const VCPUS: u32 = 2;
    let guest = Guest::new(config(VCPUS as u16));
    // Vector 0x60: inc dword [r15]; push rbx; mov ebx, EOI; mov dword [rbx], 0; pop rbx; iretq
    let mut isr = vec![0x41, 0xFF, 0x07, 0x53, 0xBB, 0xB0, 0x00, 0xE0, 0xFE];
    isr.extend([0xC7, 0x03, 0, 0, 0, 0, 0x5B, 0x48, 0xCF]);
    guest.set_stub(0x60, &isr);
    // Enable the APIC; mov dword [r15+4], 1; loop: sti; hlt; jmp loop
    let mut code = ENABLE_APIC.to_vec();
    code.extend([0x41, 0xC7, 0x47, 0x04, 1, 0, 0, 0, 0xFB, 0xF4, 0xEB, 0xFC]);
    guest.program(&code);

    let slot = |id: u32| DATA + u64::from(id) * 0x100;
    let cancels: Vec<AtomicU64> = (0..VCPUS).map(|_| AtomicU64::new(0)).collect();
    let finish = AtomicU32::new(0);
    let mut cpus: Vec<VcpuHandle> = (0..VCPUS)
        .map(|id| {
            let mut cpu = guest.vcpu(id);
            cpu.vcpu
                .set_run_state(X86VcpuRunState::Runnable)
                .expect("start");
            cpu
        })
        .collect();
    let cancellers: Vec<_> = cpus.iter().map(|c| Arc::clone(&c.canceller)).collect();

    let round_start = AtomicU32::new(0);
    thread::scope(|scope| {
        for cpu in &mut cpus {
            let (cancels, finish) = (&cancels, &finish);
            scope.spawn(move || {
                let id = cpu.vcpu.vcpu_id() as usize;
                while finish.load(Ordering::Acquire) == 0 {
                    let result = cpu.vcpu.run(&OnExit(|_, exit| match exit {
                        VcpuExitReason::Canceled => {
                            let count = cancels[id].fetch_add(1, Ordering::AcqRel) + 1;
                            // Alternate between leaving the loop and re-entering in place.
                            let leave = count & 1 == 0 || finish.load(Ordering::Acquire) != 0;
                            Ok(if leave {
                                STOP
                            } else {
                                ExitCompletion::Continue
                            })
                        }
                        other => unexpected(other),
                    }));
                    assert_eq!(result, Ok(VcpuRunControl::Stop));
                }
            });
        }
        let (round_start, finish, vm, guest_ref) = (&round_start, &finish, &guest.vm, &guest);
        let stop_on_panic = |result: thread::Result<()>| {
            finish.store(1, Ordering::Release);
            for canceller in &cancellers {
                canceller.cancel().expect("final cancel");
            }
            result.expect("stress controller");
        };
        let msi_thread = scope.spawn(move || {
            for round in 1..=ROUNDS {
                wait_until("round start", || {
                    round_start.load(Ordering::Acquire) >= round
                        || finish.load(Ordering::Acquire) != 0
                });
                for id in 0..VCPUS {
                    vm.signal_msi(MsiMessage {
                        address: 0xFEE0_0000 | u64::from(id) << 12,
                        data: 0x60,
                    })
                    .expect("signal MSI");
                }
            }
        });
        let controller = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_until("both APICs", || {
                (0..VCPUS).all(|id| guest_ref.ram.read_u32(slot(id) + 4) == 1)
            });
            for round in 1..=ROUNDS {
                round_start.store(round, Ordering::Release);
                for canceller in &cancellers {
                    canceller.cancel().expect("cancel");
                }
                wait_until("both wakeups on both vCPUs", || {
                    (0..VCPUS).all(|id| {
                        cancels[id as usize].load(Ordering::Acquire) >= u64::from(round)
                            && guest_ref.ram.read_u32(slot(id)) >= round
                    })
                });
            }
            for id in 0..VCPUS {
                let seen = cancels[id as usize].load(Ordering::Acquire);
                assert_eq!(seen, u64::from(ROUNDS), "vCPU {id} cancels");
                assert_eq!(guest_ref.ram.read_u32(slot(id)), ROUNDS, "vCPU {id} MSIs");
            }
        }));
        stop_on_panic(controller);
        msi_thread.join().expect("MSI thread");
    });
    drop(cpus);
    for canceller in &cancellers {
        canceller.cancel().expect("cancel after teardown");
    }
}
