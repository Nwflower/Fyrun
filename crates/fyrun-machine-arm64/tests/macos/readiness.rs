//! Executable AArch64 Linux boot protocol probe, no proprietary firmware required.
use crate::common::fdt::parse_fdt;
use crate::common::*;
use fyrun_arm64::{ExitReason, PauthPolicy};
use fyrun_machine_arm64::platform::{
    Arm64MachineBackends, ECAM_SIZE, FdtChosen, linux_image::LinuxImage,
};
use fyrun_machine_arm64::{Arm64Machine, Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, MmioHandler};

fn header() -> [u8; 64] {
    let mut h = [0; 64];
    h[..4].copy_from_slice(&0x1400_0010u32.to_le_bytes()); // B +64
    h[8..16].copy_from_slice(&0x80000u64.to_le_bytes());
    h[16..24].copy_from_slice(&0x200001u64.to_le_bytes());
    h[56..60].copy_from_slice(b"ARM\x64");
    h
}

#[test]
fn image_header_bounds_and_machine_alignment() {
    let mut image = header();
    let detect = |bytes: &[u8]| LinuxImage::detect(bytes, RAM_BASE, None);
    // Placement fields measured from the uncompressed Alpine 6.12.115-0-virt Image.
    let mut alpine = header();
    alpine[8..16].fill(0);
    alpine[16..24].copy_from_slice(&0x0212_0000u64.to_le_bytes());
    alpine[24..32].copy_from_slice(&10u64.to_le_bytes());
    let layout = detect(&alpine).unwrap().unwrap();
    assert_eq!(
        (layout.load, layout.end),
        (RAM_BASE, RAM_BASE + 0x0212_0000)
    );

    assert!(detect(&image[..60]).is_err());
    assert!(LinuxImage::detect(&image, RAM_BASE, Some(ENTRY_PA)).is_err());
    image[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(detect(&image).is_err());
    image[16..24].fill(0);
    image[8..16].fill(0);
    assert_eq!(detect(&image).unwrap().unwrap().load, RAM_BASE + 0x80000);
    image[24] = 1;
    assert!(detect(&image).is_err());
    assert!(
        Arm64MachineConfig::new(RAM_BASE, 0x401000)
            .validate()
            .is_err()
    );
    let mut cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20);
    cfg.fdt_pa += 4096;
    assert!(cfg.validate().is_err());
    assert!(
        Arm64MachineConfig::new(u64::MAX - 4095, 0x4000)
            .validate()
            .is_err()
    );
}

#[test]
fn image_fdt_secondary_timer_serial_and_reset_handover() {
    let image = header();
    let kernel = LinuxImage::detect(&image, RAM_BASE, None).unwrap().unwrap();
    let mut cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20).with_vcpus(2);
    cfg.exec_config.pauth_policy = PauthPolicy::ImpdefFast;
    cfg.entry_pc = kernel.load;
    cfg.fdt_pa = kernel.end.next_multiple_of(16384);
    let rd = RAM_BASE + 0x40_0000;
    let m = Arm64Machine::new_with_backends(
        cfg,
        Arm64MachineBackends {
            chosen: FdtChosen {
                cmdline: Some("console=ttyAMA0".into()),
                initrd_range: Some((rd, rd + 4)),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    m.memory().write_gpa(Gpa(rd), b"init").unwrap();
    m.memory().write_gpa(Gpa(kernel.load), &image).unwrap();
    let fdt = parse_fdt(m.fdt());
    let chosen = fdt.find("chosen").unwrap();
    assert_eq!(chosen.string("bootargs"), Some("console=ttyAMA0"));
    assert_eq!(chosen.cells("linux,initrd-start").unwrap(), [1, 0x40_0000]);
    assert_eq!(chosen.cells("linux,initrd-end").unwrap(), [1, 0x40_0004]);
    assert_eq!(fdt.find("psci").unwrap().string("method"), Some("hvc"));
    assert_eq!(
        fdt.find("cpu@1").unwrap().string("enable-method"),
        Some("psci")
    );
    assert_eq!(
        fdt.find("timer").unwrap().cells("interrupts").unwrap(),
        [1, 13, 4, 1, 14, 4, 1, 11, 4, 1, 10, 4]
    );
    let uart = fdt.find("pl011@9000000").unwrap();
    assert_eq!(uart.string("clock-names"), Some("uartclk\0apb_pclk"));
    let clock = fdt.find("apb-clock").unwrap().cells("phandle").unwrap()[0];
    assert_eq!(uart.cells("clocks").unwrap(), [clock, clock]);
    let mut bsp = Asm::new();
    bsp.emit(0xd503233f); // PACIASP
    bsp.emit(0xd50323bf); // AUTIASP
    bsp.ldr32(8, 0, 0);
    bsp.mov_imm(9, RESULT_PA);
    bsp.str32(8, 9, 0);
    bsp.mov_imm(0, 0x84000000);
    bsp.hvc(0);
    bsp.str64(0, 9, 8);
    bsp.mov_imm(0, 0xc4000003);
    bsp.mov_imm(1, 1);
    bsp.mov_imm(2, ENTRY_PA);
    bsp.mov_imm(3, rd);
    bsp.hvc(0);
    bsp.label("wait");
    bsp.ldr64(10, 9, 24);
    bsp.cbz(10, "wait", true);
    bsp.mov_imm(0, 0x84000009);
    bsp.hvc(0);
    let mut ap = Asm::new();
    ap.mov_imm(9, RESULT_PA);
    ap.str64(0, 9, 16);
    ap.ldrb(1, 0, 0);
    ap.mov_imm(2, UART_DR);
    ap.str32(1, 2, 0);
    ap.mrs(3, CNTFRQ_EL0);
    ap.str64(3, 9, 24);
    ap.label("park");
    ap.wfi();
    ap.b("park");
    write_words(m.memory(), kernel.load + 64, &bsp.finish());
    write_words(m.memory(), ENTRY_PA, &ap.finish());
    let cpu = m.initial_cpu_state();
    assert_eq!(cpu.pc, RAM_BASE + 0x80000);
    assert_eq!(&cpu.x[..4], &[m.fdt_pa(), 0, 0, 0]);
    let runner = Arm64SmpRunner::new(&m, SmpEngineKind::Interpreter);
    let out = runner.run(cpu, 2_000_000).unwrap();
    assert_eq!(out.vcpus[0].reason, ExitReason::SystemReset);
    assert!(out.vcpus[1].started);
    assert_eq!(read_u32(m.memory(), RESULT_PA), 0xedfe0dd0);
    assert_eq!(read_u64(m.memory(), RESULT_PA + 8), 0x10001);
    assert_eq!(read_u64(m.memory(), RESULT_PA + 16), rd);
    assert_eq!(read_u64(m.memory(), RESULT_PA + 24), m.config().cntfrq_hz);
    assert_eq!(m.uart().tx_bytes().unwrap(), b"i");
    assert!(m.psci().system_reset().unwrap());
    m.reset().unwrap();
    assert!(!m.psci().system_reset().unwrap());
    assert!(!m.psci().is_online(1).unwrap());
    let mut off = Asm::new();
    hvc_system_off(&mut off);
    write_words(m.memory(), kernel.load, &off.finish());
    let out = runner.run(m.initial_cpu_state(), 32).unwrap();
    assert_eq!(out.vcpus[0].reason, ExitReason::SystemOff);
    assert!(m.psci().system_off().unwrap());
}

#[test]
fn aux_ecam_its_and_graphics_capabilities() {
    let mut m = build_machine(16, 2);
    assert_eq!(m.read_u32(AUX_BASE).unwrap(), 2);
    assert_eq!(m.read_u32(AUX_BASE + 4).unwrap(), 2);
    assert_eq!(m.read_u64(AUX_BASE + 0x20).unwrap(), 16 << 20);
    assert_eq!(
        m.read_u64(AUX_BASE + AUX_META_OFFSET + 8).unwrap(),
        RAM_BASE
    );
    assert_eq!(
        m.read_u64(AUX_BASE + 0x500).unwrap().to_le_bytes(),
        *b"FYRUN000"
    );
    assert_eq!(m.read_u32(ITS_BASE + 0xffe8).unwrap(), 0x30);
    assert_eq!(m.read_u32(ecam(4, 1, 0)).unwrap(), u32::MAX);
    assert_ne!(m.read_u32(ecam(4, 0, 0)).unwrap(), u32::MAX);
    assert_eq!(
        m.pci().mmio_read(ECAM_SIZE + (4 << 15), &mut [0; 4]),
        BusAccessResult::Fault
    );
    let mut cap = m.read_u8(ecam(4, 0, 0x34)).unwrap();
    for _ in 0..48 {
        assert!(cap >= 0x40);
        let entry = m.read_u16(ecam(4, 0, u16::from(cap))).unwrap();
        if entry as u8 == 0x11 {
            return;
        }
        cap = (entry >> 8) as u8;
    }
    panic!("missing graphics MSI-X capability");
}

#[test]
fn compact_linuxvirt_raw_handoff_keeps_legacy_revision_and_reset_address() {
    use fyrun_machine_arm64::platform::{XnuBootSpec, XnuImage};
    let mut machine = build_machine(16, 2);
    let data = [0; 0x4001];
    let base = RAM_BASE + 0x80000;
    let cpu = machine
        .load_xnu_boot(&XnuBootSpec {
            image: XnuImage::Raw {
                data: &data,
                load_gpa: base,
                entry_gpa: base,
            },
            virt_base: RAM_BASE,
            boot_args_gpa: 0,
            adt_gpa: 0,
            command_line: "-v",
            random_seed: [9; 64],
            ecid: 1,
            machine_type: 0,
            boot_flags: 7,
            video: Default::default(),
        })
        .unwrap();
    let args = base + 0x8000;
    assert_eq!(cpu.x[0], args);
    assert_ne!(args, machine.fdt_pa());
    machine.reset().unwrap();
    assert_eq!(read_u32(machine.memory(), args), 0x0002_0002);
    assert_eq!(read_u64(machine.memory(), args + 96), args + 0x4000);
    assert_eq!(read_u64(machine.memory(), args + 720), 7);
    assert_eq!(read_u64(machine.memory(), args + 728), 16 << 20);
}
