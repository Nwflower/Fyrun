//! One mapped WHP machine at a time. No guest polling or host helper processes.
use super::kernel;

use super::smp_rng;
use fyrun_machine_x86::{Boot, Machine, Topology, X86GuestProfile};
use fyrun_types::{
    Gpa, GuestArch, MsiMessage, VcpuRunControl as Run, VmConfig, X86CoreRegs,
    X86VcpuRunState as State,
};
use std::{
    io::Cursor,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const RESET: [u8; 8] = [0xba, 0xf9, 0x0c, 0, 0, 0xb0, 6, 0xee];

fn icr(code: &mut Vec<u8>, id: u8, value: u32) {
    // xAPIC ICR high, then low. EBX points to FEE00300h.
    code.extend([0xc7, 0x43, 0x10, 0, 0, 0, id, 0xc7, 3]);
    code.extend(value.to_le_bytes());
}

fn program(start: u8) -> Vec<u8> {
    let mut code = vec![0xbb, 0, 3, 0xe0, 0xfe];
    for id in 1..start {
        icr(&mut code, id, 0x4500);
        icr(&mut code, id, 0x461c);
    }
    // Shared 64-bit path. Enable the local APIC, load IDTR, derive stack
    // and result slot from the physical LAPIC ID, independent of start order.
    code.extend([
        0xbf, 0, 0, 0xe0, 0xfe, 0xc7, 0x87, 0xf0, 0, 0, 0, 0xff, 1, 0, 0,
    ]);
    code.extend([0x0f, 1, 0x1c, 0x25, 0x40, 0x80, 0, 0]); // lidt [8040h]
    code.extend([0x8b, 0x4f, 0x20, 0xc1, 0xe9, 24]); // ecx = ID
    code.extend([0x89, 0xcc, 0xc1, 0xe4, 12, 0x81, 0xc4, 0, 0, 7, 0]);
    code.extend([0x89, 0xce, 0xc1, 0xe6, 4, 0x81, 0xc6, 0, 0, 5, 0]);
    // All selectors are identical because CF8 is shared across CPUs.
    code.extend([0xba, 0xf8, 0x0c, 0, 0, 0xb8, 0, 0x70, 0, 0x80, 0xef]);
    code.extend([0x83, 0xc2, 4, 0xed, 0x89, 6]); // CFC
    code.extend([0xbf, 0, 0, 7, 0xe0, 0x8b, 7, 0x89, 0x46, 4]); // ECAM
    code.extend([0xbf, 8, 0x40, 0, 0xc0, 0x8b, 7, 0x89, 0x46, 8]); // MSI-X data
    code.extend([0xf0, 0xff, 4, 0x25, 0, 1, 5, 0]); // lock inc dword [50100h]
    // INC's parity flag depends on which CPU incremented first. Leave
    // deterministic flags for the full core-register comparison at HLT.
    code.extend([0x39, 0xc9]); // cmp ecx, ecx
    code.extend([0xba, 2, 4, 0, 0, 0x89, 0xc8, 0xee]); // debugcon ready(ID)
    code.extend([0xfb, 0xf4]); // sti; hlt
    code.extend(RESET); // falling through instead of taking an IRQ fails the test
    code
}

fn trampoline() -> Vec<u8> {
    // SIPI 1Ch starts at 1C00:0000. Reuse direct boot's GDT and identity map.
    let mut code = vec![0xfa, 0x31, 0xc0, 0x8e, 0xd8, 0x0f, 1, 0x16, 0x30, 0x80];
    code.extend([0x66, 0xb8, 0x20, 6, 0, 0, 0x0f, 0x22, 0xe0]); // CR4.PAE
    code.extend([0x66, 0xb8, 0, 0x90, 0, 0, 0x0f, 0x22, 0xd8]); // CR3
    code.extend([
        0x66, 0xb9, 0x80, 0, 0, 0xc0, 0x0f, 0x32, 0x80, 0xcc, 1, 0x0f, 0x30,
    ]); // LME
    code.extend([0x66, 0xb8, 0x33, 0, 5, 0x80, 0x0f, 0x22, 0xc0]); // PE | PG
    code.extend([0x66, 0xea, 0x40, 0xc0, 1, 0, 0x10, 0]);
    code.resize(64, 0);
    code.extend([0xb8, 0x18, 0, 0, 0, 0x8e, 0xd8, 0x8e, 0xc0, 0x8e, 0xd0]);
    code.extend(program(1));
    code
}

fn gate(m: &Machine, vector: u8, handler: &[u8]) {
    let mut entry = [0u8; 16];
    entry[1] = vector;
    entry[2] = 0x10;
    entry[5] = 0x8e;
    entry[6] = 3;
    let v = u64::from(vector);
    m.memory().write_gpa(Gpa(0x40000 + v * 16), &entry).unwrap();
    m.memory()
        .write_gpa(Gpa(0x30000 + v * 256), handler)
        .unwrap();
}

pub fn machine(n: u8, start: u8) -> Machine {
    let count = u16::from(n);
    let topology = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(count).unwrap(),
        3 << 20,
        None,
    )
    .unwrap();
    let config = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: count,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: vec![],
    };
    let mut m = Machine::whp(
        topology,
        config,
        Boot::Linux {
            bzimage: &kernel::image(&program(start)),
            initrd: &[],
            cmdline: "",
        },
    )
    .unwrap();
    for id in 0..n {
        let expected = if id == 0 {
            State::Runnable
        } else {
            State::WaitForSipi
        };
        assert_eq!(
            m.with_cpu(id.into(), |c| c.get_run_state()).unwrap(),
            expected
        );
    }
    smp_rng::install(&mut m);
    m.memory()
        .write_gpa(Gpa(0x8030), &[31, 0, 0, 0x80, 0, 0])
        .unwrap();
    m.memory()
        .write_gpa(Gpa(0x8040), &[255, 15, 0, 0, 4, 0, 0, 0, 0, 0])
        .unwrap();
    m.memory().write_gpa(Gpa(0x1c000), &trampoline()).unwrap();
    // External 41h to BSP -> fixed IPI 52h to AP1 -> RNG MSI-X 63h to BSP.
    let mut send = vec![0xbb, 0, 3, 0xe0, 0xfe];
    icr(&mut send, 1, 0x4052);
    send.extend([0xfb, 0xf4]);
    send.extend(RESET);
    gate(&m, 0x41, &send);
    gate(
        &m,
        0x52,
        &[
            0x89, 0x0c, 0x25, 4, 1, 5, 0, // record receiving AP
            0x66, 0xc7, 4, 0x25, 2, 4, 6, 0, 1, 0, // publish avail.idx
            0xbf, 0, 0x10, 0, 0xc0, 0x66, 0xc7, 7, 0, 0, // notify queue 0
            0xfa, 0xf4,
        ],
    );
    gate(
        &m,
        0x63,
        &[
            0x89, 0x0c, 0x25, 8, 1, 5, 0, // record receiving BSP
            0xba, 4, 6, 0, 0, 0xb8, 0, 0x20, 0, 0, 0x66, 0xef, // S5
        ],
    );
    m.memory().write_gpa(Gpa(0x50108), &[255; 4]).unwrap();
    m
}

fn read(m: &Machine, addr: u64) -> u32 {
    let mut buf = [0; 4];
    m.memory().read_gpa(Gpa(addr), &mut buf).unwrap();
    u32::from_le_bytes(buf)
}

pub fn states(m: &mut Machine, n: u8, start: u8) -> Vec<u64> {
    (0..n)
        .map(|i| {
            let expected = if i < start {
                State::Halted
            } else {
                State::WaitForSipi
            };
            m.with_cpu(i.into(), |c| {
                let regs = c.get_x86_regs()?;
                assert_eq!(c.get_run_state()?, expected, "CPU {i}: {regs:x?}");
                Ok(regs.rip)
            })
            .unwrap()
        })
        .collect()
}

pub fn boot(m: &mut Machine, n: u8, start: u8) -> Vec<u64> {
    let ready = m.take_debugcon().unwrap();
    m.resume().unwrap();
    let mut ids = Vec::new();
    for _ in 0..start {
        ids.push(ready.recv_timeout(Duration::from_secs(1)).unwrap());
    }
    ids.sort_unstable();
    assert_eq!(ids, (0..start).collect::<Vec<_>>());
    // Debugcon precedes STI/HLT. If a host preemption lands in that gap,
    // give just the runnable CPUs another entry before taking the snapshot.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        thread::sleep(Duration::from_millis(2));
        assert_eq!(m.pause().unwrap(), Run::Stop);
        if (0..start).all(|i| m.with_cpu(i.into(), |c| c.get_run_state()).unwrap() == State::Halted)
        {
            break;
        }
        assert!(Instant::now() < deadline, "guest never halted");
        m.resume().unwrap();
    }
    assert_eq!(read(m, 0x50100), u32::from(start));
    for i in 0..start {
        let addr = 0x50000 + 16 * u64::from(i);
        assert_eq!(read(m, addr), 0x10441af4);
        assert_eq!(read(m, addr + 4), 0x10441af4);
        assert_eq!(read(m, addr + 8), 0x63);
    }
    states(m, n, start)
}

pub fn wake(m: &mut Machine) {
    m.resume().unwrap();
    m.interrupts()
        .source(32)
        .unwrap()
        .signal_msi(MsiMessage {
            address: 0xfee00000,
            data: 0x41,
        })
        .unwrap();
    let start = Instant::now();
    while !m.is_stopped() && start.elapsed() < Duration::from_secs(1) {
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(m.pause().unwrap(), Run::Shutdown);
    assert_eq!(read(m, 0x50104), 1);
    assert_eq!(read(m, 0x50108), 0);
    assert_eq!(read(m, 0x61000), 0xa5a5a5a5);
}

pub fn cycle(n: u8) -> Vec<X86CoreRegs> {
    let mut m = machine(n, n);
    let memory = Arc::downgrade(&m.dma_memory());
    let irq = Arc::downgrade(m.interrupts());
    let rips = boot(&mut m, n, n);
    let regs = |m: &mut Machine| {
        (0..n)
            .map(|id| m.with_cpu(id.into(), |cpu| cpu.get_x86_regs()).unwrap())
            .collect::<Vec<_>>()
    };
    let expected = regs(&mut m);
    let mut saved = Cursor::new(Vec::new());
    m.save(&mut saved).unwrap();
    saved.set_position(0);
    m.restore(&mut saved).unwrap();
    assert_eq!(states(&mut m, n, n), rips);
    m.resume().unwrap();
    thread::sleep(Duration::from_millis(2));
    assert_eq!(m.pause().unwrap(), Run::Stop);
    assert_eq!(states(&mut m, n, n), rips);
    assert_eq!(regs(&mut m), expected);
    wake(&mut m);
    m.close().unwrap();
    assert!(memory.upgrade().is_none() && irq.upgrade().is_none());
    expected
}
