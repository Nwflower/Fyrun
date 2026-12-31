use crate::common::{process_sample, smp_guest::*};
use std::{
    io::Cursor,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use vmm_contracts::{
    BusAccessResult, Gpa, IoPortHandler, IrqSink, MsiMessage, VcpuRunControl as Run,
    X86VcpuRunState as State,
};
use vmm_machine_x86::Machine;

static SERIAL: Mutex<()> = Mutex::new(());

#[test]
fn init_sipi_and_ipi_to_msix_shutdown() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for n in [2, 4] {
        let mut m = machine(n, n);
        boot(&mut m, n, n);
        wake(&mut m);
        m.close().unwrap();
    }
}

#[test]
fn ten_cold_boot_and_halted_restore_cycles() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let expected = cycle(2);
    let warm = process_sample::sample();
    for _ in 1..10 {
        assert_eq!(cycle(2), expected);
        // Other serialized test threads can retire during this test.
        assert!(process_sample::sample().threads <= warm.threads);
    }
}

#[test]
fn failed_ap_commit_replays_both_halts_before_valid_retry() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = machine(2, 2);
    let rips = boot(&mut m, 2, 2);
    const TAG: u64 = 0x04af_6ce1_5512_f108;
    m.with_cpu(1, |c| {
        let mut g = c.get_x86_regs()?;
        g.rax = TAG;
        c.set_x86_regs(&g)
    })
    .unwrap();
    let mut saved = Cursor::new(Vec::new());
    m.save(&mut saved).unwrap();
    let mut bad = saved.get_ref().clone();
    // RAX starts each Q35 v2 CPU record. WHP rejects AP XCR0 (word 24)
    // only after the BSP has already been restored.
    let offset = bad.windows(8).position(|b| b == TAG.to_le_bytes()).unwrap() + 24 * 8;
    bad[offset..offset + 8].fill(0);
    let before: Vec<_> = (0..2)
        .map(|id| {
            m.with_cpu(id, |c| {
                let mut regs = c.get_x86_regs()?;
                regs.rbx = TAG + id as u64;
                c.set_x86_regs(&regs)?;
                c.get_x86_regs()
            })
            .unwrap()
        })
        .collect();
    let e = m.restore(&mut Cursor::new(bad)).unwrap_err();
    assert!(
        e.to_string().contains("vCPU 1") && e.to_string().contains("XCR0"),
        "{e}"
    );
    assert!(m.resume().is_err());
    for (i, regs) in before.into_iter().enumerate() {
        assert_eq!(m.with_cpu(i, |c| c.get_x86_regs()).unwrap(), regs);
    }
    assert_eq!(states(&mut m, 2, 2), rips);
    saved.set_position(0);
    m.restore(&mut saved).unwrap();
    assert_eq!(states(&mut m, 2, 2), rips);
    wake(&mut m);
    m.close().unwrap();
}

fn await_stop(m: &Machine) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while !m.is_stopped() {
        assert!(Instant::now() < deadline, "terminal exit not published");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn runnable_bsp_reboots_after_restoring_a_halted_ap() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = machine(2, 2);
    let rips = boot(&mut m, 2, 2);
    // Only the BSP should execute the CF9 instruction sequence after HLT.
    m.with_cpu(0, |c| c.set_run_state(State::Runnable)).unwrap();
    let mut saved = Cursor::new(Vec::new());
    m.save(&mut saved).unwrap();
    saved.set_position(0);
    m.restore(&mut saved).unwrap();
    assert_eq!(
        m.with_cpu(0, |c| c.get_run_state()).unwrap(),
        State::Runnable
    );
    assert_eq!(m.with_cpu(1, |c| c.get_run_state()).unwrap(), State::Halted);
    m.resume().unwrap();
    await_stop(&m);
    assert_eq!(m.join().unwrap(), Run::Reboot);
    assert_eq!(
        m.with_cpu(1, |c| Ok(c.get_x86_regs()?.rip)).unwrap(),
        rips[1]
    );
    assert_eq!(m.stop().unwrap(), Run::Reboot);
    assert!(m.resume().is_err());
    m.close().unwrap();
}

struct BadMsi(Arc<dyn IrqSink>);
impl IoPortHandler for BadMsi {
    fn io_read(&self, _: u16, _: &mut [u8]) -> BusAccessResult {
        BusAccessResult::Fault
    }
    fn io_write(&self, _: u16, data: &[u8]) -> BusAccessResult {
        assert_eq!(data, [1]); // ECX held APIC ID 1
        self.0
            .signal_msi(MsiMessage {
                address: 0,
                data: 0x52,
            })
            .unwrap_err();
        BusAccessResult::Fault
    }
}

#[test]
fn fatal_delivery_from_ap_cancels_halted_and_waiting_siblings() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = machine(4, 2);
    boot(&mut m, 4, 2);
    let irq = m.interrupts().source(32).unwrap();
    m.bus()
        .register_io(0x99, 1, Arc::new(BadMsi(irq.clone())))
        .unwrap();
    // AP1's interrupt handler issues OUT 99h while holding its own CPU lock.
    m.memory()
        .write_gpa(Gpa(0x35200), &[0x89, 0xc8, 0xe6, 0x99, 0xf4])
        .unwrap();
    m.resume().unwrap();
    irq.signal_msi(MsiMessage {
        address: 0xfee01000,
        data: 0x52,
    })
    .unwrap();
    await_stop(&m);
    let cause = m.join().unwrap_err();
    assert!(cause.to_string().contains("outside 0xFEE"), "{cause}");
    assert_eq!(m.pause().unwrap_err(), cause);
    assert_eq!(m.close().unwrap_err(), cause);
}

#[test]
fn forced_shutdown_and_drop_during_mixed_smp_execution() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for explicit in [false, true] {
        let mut m = machine(4, 2);
        let irq = Arc::downgrade(m.interrupts());
        boot(&mut m, 4, 2);
        m.resume().unwrap();
        if explicit {
            assert_eq!(m.stop().unwrap(), Run::Shutdown);
            assert!(m.resume().is_err());
        }
        drop(m);
        assert!(irq.upgrade().is_none());
    }
}

#[test]
fn fresh_restore_of_two_halts_and_two_waiting_aps() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut src = machine(4, 2);
    let rips = boot(&mut src, 4, 2);
    let mut saved = Cursor::new(Vec::new());
    src.save(&mut saved).unwrap();
    src.close().unwrap();
    let mut dst = machine(4, 2);
    saved.set_position(0);
    dst.restore(&mut saved).unwrap();
    assert_eq!(states(&mut dst, 4, 2), rips);
    wake(&mut dst);
    dst.close().unwrap();
}
