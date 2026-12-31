//! Live Win10 WHP snapshot regression. Only one mapped partition per process (P013).
use crate::common::{kernel, section};

use fyrun_control::protocol::ControlHandler;
use fyrun_machine_x86::{Boot, Machine, MachineControlHandle, Topology, X86GuestProfile};
use fyrun_types::{
    BusAccessResult, Gpa, GuestArch, VcpuRunControl, VmConfig, X86TableReg, X86VcpuRunState,
};
use std::{
    fs,
    io::Cursor,
    path::PathBuf,
    sync::mpsc::Receiver,
    thread,
    time::{Duration, Instant},
};

use crate::WHP_SERIAL as SERIAL;
const RESET: [u8; 8] = [0xba, 0xf9, 0x0c, 0, 0, 0xb0, 6, 0xee];

fn machine(n: u16, ram_mib: u64, boot: Boot<'_>) -> Machine {
    let topology = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(n).unwrap(),
        ram_mib << 20,
        None,
    )
    .unwrap();
    let config = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: n,
        enable_x2apic: false,
        intercept_msr_gp: matches!(boot, Boot::Ovmf { .. }),
        cpuid_policy: vec![],
    };
    Machine::whp(topology, config, boot).unwrap()
}

fn synthetic(n: u16, interrupts: bool) -> Machine {
    let mut code = vec![if interrupts { 0xfb } else { 0xfa }, 0xf4];
    // Running past HLT without going through the interrupt gate would reboot too early.
    code.extend(RESET);
    machine(
        n,
        4,
        Boot::Linux {
            bzimage: &kernel::image(&code),
            initrd: &[],
            cmdline: "",
        },
    )
}

fn halted(m: &mut Machine) -> u64 {
    m.with_cpu(0, |c| {
        assert_eq!(c.get_run_state()?, X86VcpuRunState::Halted);
        Ok(c.get_x86_regs()?.rip)
    })
    .unwrap()
}

fn run_to_halt(m: &mut Machine) -> u64 {
    m.resume().unwrap();
    thread::sleep(Duration::from_millis(60));
    assert!(!m.is_stopped());
    assert_eq!(m.pause().unwrap(), VcpuRunControl::Stop);
    halted(m)
}

fn save(m: &mut Machine) -> Cursor<Vec<u8>> {
    let rip = halted(m);
    let mut data = Cursor::new(Vec::new());
    m.save(&mut data).unwrap();
    assert_eq!(halted(m), rip);
    data.set_position(0);
    data
}

#[test]
fn cli_hlt_stays_parked_across_fresh_restore_and_retry() {
    let _slot = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut src = synthetic(1, false);
    let rip = run_to_halt(&mut src);
    let mut data = save(&mut src);
    src.close().unwrap();
    let mut dst = synthetic(1, false);
    for _ in 0..2 {
        data.set_position(0);
        dst.restore(&mut data).unwrap();
        assert_eq!(halted(&mut dst), rip);
        assert_eq!(run_to_halt(&mut dst), rip);
    }
    dst.close().unwrap();
}

#[test]
fn sti_hlt_wakes_through_restored_pic_and_interrupt_gate() {
    let _slot = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut src = synthetic(1, true);
    let mut gate = [0u8; 16];
    gate[2] = 0x10;
    gate[5] = 0x8e;
    gate[6] = 3;
    src.memory()
        .write_gpa(Gpa(0x40000 + 16 * 0x21), &gate)
        .unwrap();
    // IRQ1 writes a marker before rebooting. Fall-through would miss the marker.
    let mut handler = vec![0xc6, 4, 0x25, 0, 0, 5, 0, 0x21];
    handler.extend(RESET);
    src.memory().write_gpa(Gpa(0x30000), &handler).unwrap();
    src.with_cpu(0, |c| {
        let mut s = c.get_x86_sregs()?;
        s.idtr = X86TableReg {
            base: 0x40000,
            limit: 4095,
        };
        c.set_x86_sregs(&s)
    })
    .unwrap();
    for (port, v) in [
        (0x20, 0x11),
        (0x21, 0x20),
        (0x21, 4),
        (0x21, 1),
        (0x21, 0xfd),
    ] {
        assert_eq!(src.bus().io_write(port, &[v]), BusAccessResult::Handled);
    }
    let rip = run_to_halt(&mut src);
    let mut data = save(&mut src);
    src.close().unwrap();
    let mut dst = synthetic(1, true);
    dst.restore(&mut data).unwrap();
    assert_eq!(halted(&mut dst), rip);
    assert_eq!(run_to_halt(&mut dst), rip);
    dst.resume().unwrap();
    let irq = dst.interrupts().source(32).unwrap();
    irq.set_gsi_level(1, true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !dst.is_stopped() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(dst.pause().unwrap(), VcpuRunControl::Reboot);
    let mut marker = [0];
    dst.memory().read_gpa(Gpa(0x50000), &mut marker).unwrap();
    assert_eq!(marker, [0x21]);
    assert!(!dst.interrupts().pending_pic().unwrap());
    dst.close().unwrap();
}

#[test]
fn failure_on_ap_rolls_back_an_already_halted_bsp() {
    let _slot = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut m = synthetic(2, false);
    let rip = run_to_halt(&mut m);
    const TAG: u64 = 0x2314_acdf_7610_abb7;
    m.with_cpu(1, |c| {
        let mut g = c.get_x86_regs()?;
        g.rax = TAG;
        c.set_x86_regs(&g)
    })
    .unwrap();
    let mut data = save(&mut m);
    // RAX starts the CPU record. XCR0 is word 24. Staging accepts its width,
    // then the real AP setter rejects it after the BSP has been committed.
    let offset = data
        .get_ref()
        .windows(8)
        .position(|v| v == TAG.to_le_bytes())
        .unwrap()
        + 24 * 8;
    let mut bad = data.clone();
    bad.get_mut()[offset..offset + 8].fill(0);
    let before = m
        .with_cpu(0, |c| {
            let mut g = c.get_x86_regs()?;
            g.rbx = TAG;
            c.set_x86_regs(&g)?;
            c.get_x86_regs()
        })
        .unwrap();
    let err = m.restore(&mut bad).unwrap_err();
    assert!(err.to_string().contains("XCR0"), "{err}");
    assert_eq!(m.with_cpu(0, |c| c.get_x86_regs()).unwrap(), before);
    assert_eq!(halted(&mut m), rip);
    assert!(m.resume().is_err());
    m.restore(&mut data).unwrap();
    assert_eq!(run_to_halt(&mut m), rip);
    m.close().unwrap();
}

// WHP keeps the periodic LAPIC timer running while the host copies RAM.
// Sample the serialized activity word, since a new tick can already have woken the live VP.
fn save_shell(src: &mut Machine) -> (Cursor<Vec<u8>>, u64) {
    for _ in 0..8 {
        thread::sleep(Duration::from_millis(35));
        assert_eq!(src.pause().unwrap(), VcpuRunControl::Stop);
        let g = src.with_cpu(0, |c| c.get_x86_regs()).unwrap();
        if src.with_cpu(0, |c| c.get_run_state()).unwrap() == X86VcpuRunState::Halted {
            let mut data = Cursor::new(Vec::new());
            let sections = src.save(&mut data).unwrap();
            let (_, start) = section::q35(data.get_ref(), &sections);
            // Q35 v2 starts with layout, PCI and IRQ state, then the CPU record.
            // RIP/RFLAGS are words 16/17. Activity follows the tables at word 46.
            let key = [g.rip, g.rflags].map(u64::to_le_bytes);
            let prefix = &data.get_ref()[start..start + 65536];
            let rip = prefix
                .windows(16)
                .position(|v| v == key.as_flattened())
                .unwrap();
            let activity = rip + (46 - 16) * 8;
            if prefix[activity..activity + 8] == 1u64.to_le_bytes() {
                eprintln!(
                    "Q35 saved Halted at RIP={:#x}, RFLAGS={:#x}",
                    g.rip, g.rflags
                );
                data.set_position(0);
                return (data, g.rip);
            }
        }
        src.resume().unwrap();
    }
    panic!("failed to capture a halted shell between timer ticks");
}

fn wait_serial(com: &Receiver<u8>, needle: &str, timeout: Duration) {
    let start = Instant::now();
    let mut bytes = Vec::new();
    while let Some(left) = timeout.checked_sub(start.elapsed()) {
        let Ok(byte) = com.recv_timeout(left) else {
            break;
        };
        bytes.push(byte);
        if bytes.ends_with(needle.as_bytes()) {
            eprintln!("COM1 {needle} after {:?}", start.elapsed());
            return;
        }
        assert!(
            !bytes.ends_with(b"Exception Type"),
            "firmware exception on COM1"
        );
    }
    panic!("missing {needle}: {}", String::from_utf8_lossy(&bytes));
}

#[test]
fn debian_ovmf_shell_halted_snapshot_answers_com1() {
    let _slot = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(dir) = std::env::var_os("FYRUN_OVMF_DIR").map(PathBuf::from) else {
        eprintln!(
            "SKIP debian_ovmf_shell_halted_snapshot_answers_com1: set FYRUN_OVMF_DIR to a directory containing OVMF_CODE_4M.fd and OVMF_VARS_4M.fd"
        );
        return;
    };
    let code = dir.join("OVMF_CODE_4M.fd");
    let vars = dir.join("OVMF_VARS_4M.fd");
    if (!code.try_exists().unwrap() || !vars.try_exists().unwrap())
        && (std::env::var_os("FYRUN_ALLOW_MISSING_OVMF").as_deref()
            == Some(std::ffi::OsStr::new("1"))
            || std::env::var_os("REIMS_ALLOW_MISSING_OVMF").as_deref()
                == Some(std::ffi::OsStr::new("1")))
    {
        eprintln!("SKIP missing Debian OVMF pair in {dir:?}");
        return;
    }
    let code = fs::read(code).unwrap();
    let vars = fs::read(vars).unwrap();
    assert_eq!(code.len() + vars.len(), 4 << 20);
    let create = || {
        machine(
            1,
            256,
            Boot::Ovmf {
                code: &code,
                vars: &vars,
            },
        )
    };
    let mut src = create();
    let com = src.take_com1().unwrap();
    src.resume().unwrap();
    wait_serial(&com, "UEFI Interactive Shell v2.2", Duration::from_secs(15));
    thread::sleep(Duration::from_secs(6));
    wait_serial(&com, "Shell>", Duration::from_secs(8));
    let (mut data, rip) = save_shell(&mut src);
    src.close().unwrap();

    let mut dst = create();
    let com = dst.take_com1().unwrap();
    dst.restore(&mut data).unwrap();
    dst.with_cpu(0, |c| {
        assert_eq!(c.get_x86_regs()?.rip, rip);
        let state = c.get_run_state()?;
        let lapic = c.get_lapic_state()?;
        let word = |at: usize| u32::from_le_bytes(lapic[at..at + 4].try_into().unwrap());
        let timer = word(0x320);
        let irr = word(0x210);
        eprintln!("restored {state:?}, timer={timer:#x}, IRR1={irr:#x}");
        if state != X86VcpuRunState::Halted {
            assert_eq!(state, X86VcpuRunState::Runnable);
            assert_eq!(timer & 0x100ff, 0x20);
            assert_ne!(irr & 1, 0, "wake without a timer IRQ");
        }
        Ok(())
    })
    .unwrap();
    dst.resume().unwrap();
    let control = MachineControlHandle::new(dst);
    control.serial_write(b"ver\r").unwrap();
    wait_serial(&com, "UEFI Interactive Shell v2.2", Duration::from_secs(8));
    wait_serial(&com, "Shell>", Duration::from_secs(4));
    let mut dst = control.into_machine().unwrap();
    assert!(!dst.is_stopped());
    assert_eq!(dst.pause().unwrap(), VcpuRunControl::Stop);
    dst.close().unwrap();
}
