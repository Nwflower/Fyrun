//! Apple Q35 guest-visible CPU, firmware and native graphics contracts.
use fyrun_devices::pc::{
    Window,
    smbios::{AppleModel, AppleProfile},
};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{Boot, Machine, PlatformOptions, Topology, X86GuestProfile};
use fyrun_types::{
    BusAccessResult::Handled, CpuidExit, Gpa, GuestArch, MsrExit, VcpuExitReason as Exit,
    VcpuRunControl as Run, VmConfig, X86PendingEvent as Event,
};
use std::{io::Cursor, sync::Arc};

#[cfg(all(windows, target_arch = "x86_64"))]
use crate::common::kernel;

fn topology(n: u16) -> Topology {
    Topology::new(
        X86GuestProfile::MacOsQ35.blueprint(n).unwrap(),
        4 << 20,
        None,
    )
    .unwrap()
}
fn apple() -> PlatformOptions {
    PlatformOptions {
        apple_profile: Some(AppleProfile::new(AppleModel::MacPro7_1, 17)),
        ..Default::default()
    }
}
fn config(n: u16) -> VmConfig {
    VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: n,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: vec![],
    }
}
fn scripted(n: u16, exits: Vec<Exit>, options: PlatformOptions) -> Machine {
    Machine::with_platform(
        topology(n),
        Arc::new(MockHypervisorVm::with_scripted_exits(exits)),
        Boot::Manual,
        options,
    )
    .unwrap()
}
const LEAVES: &[(u32, u32)] = &[
    (0, 0),
    (1, 0),
    (4, 0),
    (4, 1),
    (4, 2),
    (4, 3),
    (4, 4),
    (7, 0),
    (11, 0),
    (11, 1),
    (11, 2),
    (0x15, 0),
    (0x16, 0),
    (0x40000000, 0),
    (0x40000010, 0),
    (0x80000001, 0),
    (0x80000007, 0),
];

fn check_cpu(rows: &[[u32; 4]], n: u32, deadline: bool) {
    let [a, b, c, d] = rows[0];
    assert!(a >= 0x16);
    assert_eq!([b, d, c], [0x756e6547, 0x49656e69, 0x6c65746e]);
    let [a, b, c, _] = rows[1];
    assert_eq!((a >> 8) & 15, 6);
    assert_eq!((b >> 16) & 255, n.next_power_of_two());
    assert_eq!(c >> 31, 1);
    assert_eq!(c & (1 << 24) != 0, deadline);
    for (i, [a, b, c, _]) in rows[2..6].iter().copied().enumerate() {
        assert_eq!(a >> 26, n - 1);
        assert_eq!(a >> 14 & 4095, if i == 3 { n - 1 } else { 0 });
        assert_eq!((b >> 22) + 1, [8, 8, 4, 16][i]);
        assert_eq!(c + 1, [64, 64, 1024, 8192][i]);
    }
    assert_eq!(rows[6], [0; 4]);
    assert_eq!(rows[7][1] & (1 << 16), 0);
    assert_eq!(rows[8], [0, 1, 0x100, 0]);
    assert_eq!(rows[9], [n.next_power_of_two().ilog2(), n, 0x201, 0]);
    assert_eq!(rows[10], [0, 0, 2, 0]);
    let [den, num, crystal, _] = rows[11];
    let [khz, bus, c, d] = rows[14];
    assert!(khz > 100_000);
    assert_eq!(
        u64::from(num) * u64::from(crystal),
        u64::from(khz) * 1000 * u64::from(den)
    );
    let mhz = (khz + 500) / 1000;
    assert_eq!(rows[12], [mhz, mhz, 100, 0]);
    assert_eq!(rows[13][0], 0x40000010);
    assert_eq!([bus, c, d], [100_000, 0, 0]);
    assert_eq!(rows[15][2] & !0x121, 0);
    assert_eq!(rows[15][3] & !0x2c10_0800, 0);
    assert_eq!(rows[16][3], 1 << 8);
}
#[test]
fn mock_cpuid_and_partition_policy() {
    let script = LEAVES
        .iter()
        .flat_map(|&(leaf, subleaf)| {
            [
                Exit::Cpuid(CpuidExit {
                    leaf,
                    subleaf,
                    instruction_len: 2,
                }),
                Exit::Halt,
            ]
        })
        .collect();
    let mut m = scripted(1, script, apple());
    let mut rows = vec![];
    for _ in LEAVES {
        m.resume().unwrap();
        assert_eq!(m.join().unwrap(), Run::Stop);
        let g = m.with_cpu(0, |c| c.get_x86_regs()).unwrap();
        rows.push([g.rax, g.rbx, g.rcx, g.rdx].map(|v| v as u32));
    }
    check_cpu(&rows, 1, false);
    let mut cfg = config(3);
    apple().configure_vm(&mut cfg, true).unwrap();
    let policy: Vec<_> = LEAVES
        .iter()
        .map(|&(leaf, sub)| {
            let r = cfg
                .cpuid_policy
                .iter()
                .find(|e| e.leaf == leaf && e.subleaf == sub)
                .unwrap();
            [r.eax, r.ebx, r.ecx, r.edx]
        })
        .collect();
    check_cpu(&policy, 3, true);
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn whp_guest_reads_apple_leaves() {
    use std::time::{Duration, Instant};
    let deadline = fyrun_hypervisor_whp::caps::probe_host_caps()
        .unwrap()
        .tsc_deadline_supported;
    let mut code = vec![0xbf, 0, 0, 3, 0]; // mov edi, 30000h
    for &(leaf, sub) in LEAVES {
        code.push(0xb8);
        code.extend(leaf.to_le_bytes());
        code.push(0xb9);
        code.extend(sub.to_le_bytes());
        code.extend([
            0x0f, 0xa2, 0x89, 7, 0x89, 0x5f, 4, 0x89, 0x4f, 8, 0x89, 0x57, 12, 0x83, 0xc7, 16,
        ]);
    }
    code.extend([0xba, 0xf9, 0x0c, 0, 0, 0xb0, 6, 0xee]);
    let mut m = Machine::whp_with_platform(
        topology(3),
        config(3),
        Boot::Linux {
            bzimage: &kernel::image(&code),
            initrd: &[],
            cmdline: "",
        },
        apple(),
    )
    .unwrap();
    m.resume().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !m.is_stopped() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(m.pause().unwrap(), Run::Reboot);
    let mut rows = vec![[0u32; 4]; LEAVES.len()];
    for (i, value) in rows.iter_mut().flatten().enumerate() {
        let mut b = [0; 4];
        m.memory()
            .read_gpa(Gpa(0x30000 + i as u64 * 4), &mut b)
            .unwrap();
        *value = u32::from_le_bytes(b);
    }
    eprintln!(
        "WHP TSC {} kHz, deadline={deadline}, signature={:x}",
        rows[14][0], rows[1][0]
    );
    check_cpu(&rows, 3, deadline);
    m.close().unwrap();
}

fn msr(index: u32, write: Option<u64>) -> Exit {
    Exit::Msr(MsrExit {
        index,
        is_write: write.is_some(),
        value: write.unwrap_or(0),
        instruction_len: 2,
    })
}
fn step(m: &mut Machine) -> (u64, Event) {
    m.resume().unwrap();
    assert_eq!(m.join().unwrap(), Run::Stop);
    m.with_cpu(0, |cpu| {
        let g = cpu.get_x86_regs()?;
        Ok((g.rax | g.rdx << 32, cpu.get_pending_event()?))
    })
    .unwrap()
}
#[test]
fn xnu_msr_shadow_and_strict_unknown() {
    let big = 0xffff_ff80_1234_5678;
    let cases = [
        (0x35, Some(0), 0x10001),
        (0x3a, None, 1),
        (0x3a, Some(7), 7),
        (0x8b, Some(0), 0),
        (0xcd, Some(0), 5),
        (0xce, Some(0), 0x0000_0800_0000_1800),
        (0x175, Some(big), big),
        (0x176, Some(big + 1), big + 1),
        (0x1a0, None, 1),
        (0x1a0, Some(big), big),
        (0x606, Some(123), 0),
    ];
    let mut script = vec![];
    for (i, w, _) in cases {
        if w.is_some() {
            script.push(msr(i, w));
        }
        script.extend([msr(i, None), Exit::Halt]);
    }
    script.extend([
        msr(0x175, Some(1)),
        Exit::Halt,
        msr(0x175, None),
        Exit::Halt,
    ]);
    let mut m = scripted(1, script, apple());
    for (index, _, value) in cases {
        assert_eq!(step(&mut m), (value, Event::None), "MSR {index:x}");
    }
    let mut image = Cursor::new(vec![]);
    m.save(&mut image).unwrap();
    step(&mut m);
    image.set_position(0);
    m.restore(&mut image).unwrap();
    assert_eq!(step(&mut m), (big, Event::None));
    for opts in [
        PlatformOptions::default(),
        PlatformOptions {
            ignore_unknown_msr: false,
            ..apple()
        },
    ] {
        let mut strict = scripted(1, vec![msr(0x606, None), Exit::Halt], opts);
        assert_eq!(
            step(&mut strict).1,
            Event::Exception {
                vector: 13,
                error_code: Some(0),
                payload: 0
            }
        );
    }
}

#[test]
fn smp_halt_reenters_backend_and_single_halt_stops() {
    for n in [1, 2] {
        let mut m = scripted(n, vec![Exit::Halt, Exit::Shutdown], apple());
        m.with_cpu(0, |cpu| {
            let mut g = cpu.get_x86_regs()?;
            g.rflags |= 0x200;
            cpu.set_x86_regs(&g)
        })
        .unwrap();
        m.resume().unwrap();
        assert_eq!(
            m.join().unwrap(),
            if n == 1 { Run::Stop } else { Run::Shutdown }
        );
    }
}

#[test]
fn smp_parked_workers_wait_for_pause() {
    let mut m = scripted(
        2,
        vec![
            Exit::Cpuid(CpuidExit {
                leaf: 0xb,
                subleaf: 1,
                instruction_len: 2,
            }),
            Exit::Halt,
        ],
        apple(),
    );
    m.with_cpu(0, |cpu| {
        let mut g = cpu.get_x86_regs()?;
        g.rflags |= 0x200;
        cpu.set_x86_regs(&g)
    })
    .unwrap();
    m.resume().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(40));
    assert!(!m.is_stopped());
    assert_eq!(m.pause().unwrap(), Run::Stop);
    assert_eq!(m.with_cpu(1, |cpu| cpu.get_x86_regs()).unwrap().rdx, 1);
    assert_eq!(
        m.with_cpu(0, |cpu| cpu.get_run_state()).unwrap(),
        fyrun_types::X86VcpuRunState::Halted
    );
}

fn fw(m: &Machine, selector: u16, len: usize) -> Vec<u8> {
    assert_eq!(m.bus().io_write(0x510, &selector.to_le_bytes()), Handled);
    (0..len)
        .map(|_| {
            let mut b = [0];
            assert_eq!(m.bus().io_read(0x511, &mut b), Handled);
            b[0]
        })
        .collect()
}
fn file(m: &Machine, name: &str) -> Vec<u8> {
    let count = u32::from_be_bytes(fw(m, 0x19, 4).try_into().unwrap()) as usize;
    let dir = fw(m, 0x19, 4 + 64 * count);
    let e = dir[4..]
        .as_chunks::<64>()
        .0
        .iter()
        .find(|e| e[8..].split(|b| *b == 0).next() == Some(name.as_bytes()))
        .unwrap();
    fw(
        m,
        u16::from_be_bytes([e[4], e[5]]),
        u32::from_be_bytes(e[..4].try_into().unwrap()) as usize,
    )
}
#[test]
fn firmware_only_advertises_an_attached_smc() {
    for apple_smc in [false, true] {
        let m = Machine::with_platform(
            topology(1),
            Arc::new(MockHypervisorVm::default()),
            Boot::Manual,
            PlatformOptions {
                osk: apple_smc.then(|| fyrun_devices::pc::smc::Osk::new([0; 64])),
                ..apple()
            },
        )
        .unwrap();
        let aml = file(&m, "etc/acpi/tables");
        assert_eq!(aml.windows(4).any(|b| b == b"SMC_"), apple_smc);
    }
}

#[test]
fn firmware_pool_and_bootorder() {
    let t = topology(3).with_pool_size(2 << 20).unwrap();
    assert_eq!(t.pool().unwrap().gpa, Gpa(1 << 32));
    let opts = PlatformOptions {
        bootorder: Some("/pci@i0cf8/nvme@a".into()),
        mmio64: Some(Window {
            base: 5 << 30,
            size: 2 << 30,
        }),
        ..apple()
    };
    let m = Machine::with_platform(t, Arc::new(MockHypervisorVm::default()), Boot::Manual, opts)
        .unwrap();
    assert_eq!(fw(&m, 4, 2), [0, 0]);
    assert_eq!(file(&m, "bootorder"), b"/pci@i0cf8/nvme@a\0");
    assert_eq!(
        file(&m, "etc/reserved-memory-end"),
        (5u64 << 30).to_le_bytes()
    );
    let s = file(&m, "etc/smbios/smbios-tables");
    for sig in [[128, 96, 0, 128], [131, 8, 0, 131]] {
        assert!(s.windows(4).any(|b| b == sig));
    }
    let aml = file(&m, "etc/acpi/tables");
    for sig in [b"EC__", b"CPU0"] {
        assert!(aml.windows(4).any(|b| b == sig));
    }
}
