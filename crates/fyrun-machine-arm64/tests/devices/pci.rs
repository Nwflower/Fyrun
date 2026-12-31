use crate::common::*;
use fyrun_arm64::ExitReason;
use fyrun_machine_arm64::Arm64Machine;
use fyrun_machine_arm64::platform::{GITS_TRANSLATER_GPA, pci_intx_gsi, pci_requester_id};
use fyrun_types::{Gpa, GuestMemory};

const GPU_SLOT: u8 = 0x04;
const XHCI_SLOT: u8 = 0x05;
const BLK_SLOT: u8 = 0x06;
const NET_SLOT: u8 = 0x03;
const VGPU_SLOT: u8 = 0x09;
const NVME_SLOT: u8 = 0x0a;
const WLAN_SLOT: u8 = 0x1c;

const BLK_BAR0: u64 = PCI_MMIO_PA + 0x0010_0000;
const COMMON: u64 = 0;
const NOTIFY: u64 = 0x1000;
const TABLE: u64 = 0x4000;

const CMD_Q_PA: u64 = DATA_PA;
const LPI_CONFIG_PA: u64 = DATA_PA + 0x1000;
const LPI_PEND_PA: u64 = DATA_PA + 0x2000;
const DEV_TBL_PA: u64 = DATA_PA + 0x4000;
const COLL_TBL_PA: u64 = DATA_PA + 0x5000;
const ITT_PA: u64 = DATA_PA + 0x6000;
const DESC_PA: u64 = DATA_PA + 0x10000;
const AVAIL_PA: u64 = DATA_PA + 0x11000;
const USED_PA: u64 = DATA_PA + 0x12000;
const REQ_PA: u64 = DATA_PA + 0x13000;
const STATUS_PA: u64 = DATA_PA + 0x13100;
const IO_BUF_PA: u64 = DATA_PA + 0x14000;

const LPI_BASE: u32 = 8192;

fn gic_enable(asm: &mut Asm) {
    asm.mov_imm(1, GICD_CTLR);
    asm.mov_imm32(2, 0x32);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICD_BASE + 0x84);
    asm.mov_imm32(2, 0xffff_ffff);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICD_BASE + 0x88);
    asm.mov_imm32(2, 0xffff_ffff);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_WAKER);
    asm.mov_imm32(2, 0);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_CTLR);
    asm.mov_imm32(2, 1);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_IGROUPR0);
    asm.mov_imm32(2, 0xffff_ffff);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICR0_ISENABLER0);
    asm.mov_imm32(2, 0x4800_000f);
    asm.str32(2, 1, 0);
    asm.mov_imm(1, GICD_ISENABLER1);
    asm.mov_imm32(2, 0xffff_ffff);
    asm.str32(2, 1, 0);
    asm.mov_imm32(2, 7);
    asm.msr(ICC_SRE_EL1, 2);
    asm.mov_imm32(2, 0xf8);
    asm.msr(ICC_PMR_EL1, 2);
    asm.mov_imm32(2, 1);
    asm.msr(ICC_IGRPEN1_EL1, 2);
}

fn lpi_program(propbaser_pa: u64, expected_lpi: u32) -> (Vec<u32>, Vec<u32>) {
    let mut handler = Asm::new();
    handler.mrs(20, ICC_IAR1_EL1);
    handler.mov_imm(21, RESULT_PA);
    handler.str64(20, 21, 0);
    handler.msr(ICC_EOIR1_EL1, 20);
    handler.eret();

    let mut asm = Asm::new();
    asm.mov_imm(1, VECTOR_PA);
    asm.msr(0xc600, 1);
    gic_enable(&mut asm);
    asm.mov_imm(1, GICR0_PROPBASER);
    asm.mov_imm(2, propbaser_pa | 0xf);
    asm.str64(2, 1, 0);
    asm.daif_clr(2);
    asm.nop();
    asm.mov_imm(1, RESULT_PA);
    asm.ldr64(2, 1, 0);
    asm.mov_imm(3, u64::from(expected_lpi));
    asm.cmp_reg(2, 3);
    asm.bcond(COND_EQ, "ok");
    asm.mov_imm(1, RESULT_PA + 8);
    asm.mov_imm(2, 0xdead);
    asm.str64(2, 1, 0);
    asm.b("done");
    asm.label("ok");
    asm.mov_imm(1, RESULT_PA + 8);
    asm.mov_imm(2, 0x600d);
    asm.str64(2, 1, 0);
    asm.label("done");
    hvc_system_off(&mut asm);
    (asm.finish(), handler.finish())
}

fn install(machine: &Arm64Machine, main: Vec<u32>, handler: Vec<u32>) {
    write_words(machine.memory(), ENTRY_PA, &main);
    write_words(machine.memory(), VECTOR_PA, &vector_table(&handler));
}

fn setup_lpi_config(machine: &mut Arm64Machine) {
    machine
        .memory()
        .write_gpa(Gpa(LPI_CONFIG_PA), &[0xa1])
        .unwrap();
    machine
        .write_u64(GICR0_PROPBASER, LPI_CONFIG_PA | 0xf)
        .unwrap();
    machine.write_u64(GICR_BASE + 0x78, LPI_PEND_PA).unwrap();
}

fn setup_its_command_queue(machine: &mut Arm64Machine, device_id: u32, event_id: u32, lpi: u32) {
    machine
        .write_u64(ITS_BASER0, DEV_TBL_PA | (1 << 63))
        .unwrap();
    machine
        .write_u64(ITS_BASER1, COLL_TBL_PA | (1 << 63))
        .unwrap();
    let mut cmds = Vec::new();
    let packets: [[u64; 4]; 4] = [
        [
            (u64::from(device_id) << 32) | 0x08,
            7,
            ITT_PA | (1 << 63),
            0,
        ],
        [0x09, 0, 1u64 << 63, 0],
        [
            (u64::from(device_id) << 32) | 0x0a,
            (u64::from(lpi) << 32) | u64::from(event_id),
            0,
            0,
        ],
        [0x05, 0, 0, 0],
    ];
    for packet in packets {
        for word in packet {
            cmds.extend_from_slice(&word.to_le_bytes());
        }
    }
    machine.memory().write_gpa(Gpa(CMD_Q_PA), &cmds).unwrap();
    machine.write_u64(ITS_CBASER, CMD_Q_PA | (1 << 63)).unwrap();
    machine.write_u64(ITS_CWRITER, 4 * 32).unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    assert_eq!(machine.read_u64(ITS_CREADR).unwrap() & !1, 4 * 32);
}

fn setup_virtio_blk(machine: &mut Arm64Machine) {
    machine
        .write_u32(ecam(BLK_SLOT, 0, 0x10), BLK_BAR0 as u32)
        .unwrap();
    machine.write_u16(ecam(BLK_SLOT, 0, 0x04), 0x0006).unwrap();
    machine
        .write_u64(BLK_BAR0 + TABLE, GITS_TRANSLATER_GPA)
        .unwrap();
    machine.write_u32(BLK_BAR0 + TABLE + 8, 0).unwrap();
    machine.write_u32(BLK_BAR0 + TABLE + 12, 0).unwrap();
    machine.write_u16(ecam(BLK_SLOT, 0, 0x42), 0x8000).unwrap();

    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&0u32.to_le_bytes());
    req[8..16].copy_from_slice(&0u64.to_le_bytes());
    machine.memory().write_gpa(Gpa(REQ_PA), &req).unwrap();
    let mut desc = Vec::new();
    for (addr, len, flags, next) in [
        (REQ_PA, 16u32, 1u16, 1u16),
        (IO_BUF_PA, 512, 3, 2),
        (STATUS_PA, 1, 2, 0),
    ] {
        desc.extend_from_slice(&addr.to_le_bytes());
        desc.extend_from_slice(&len.to_le_bytes());
        desc.extend_from_slice(&flags.to_le_bytes());
        desc.extend_from_slice(&next.to_le_bytes());
    }
    machine.memory().write_gpa(Gpa(DESC_PA), &desc).unwrap();
    let mut avail = vec![0u8; 64];
    avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    avail[4..6].copy_from_slice(&0u16.to_le_bytes());
    machine.memory().write_gpa(Gpa(AVAIL_PA), &avail).unwrap();

    let common = BLK_BAR0 + COMMON;
    machine.write_u8(common + 20, 1).unwrap();
    machine.write_u8(common + 20, 3).unwrap();
    machine.write_u32(common, 0).unwrap();
    let feat_lo = machine.read_u32(common + 4).unwrap();
    assert_ne!(feat_lo & (1 << 6), 0);
    machine.write_u32(common + 8, 0).unwrap();
    machine.write_u32(common + 12, feat_lo).unwrap();
    machine.write_u32(common, 1).unwrap();
    let feat_hi = machine.read_u32(common + 4).unwrap();
    assert_ne!(feat_hi & 1, 0);
    machine.write_u32(common + 8, 1).unwrap();
    machine.write_u32(common + 12, 1).unwrap();
    machine.write_u8(common + 20, 11).unwrap();
    machine.write_u16(common + 22, 0).unwrap();
    machine.write_u16(common + 24, 4).unwrap();
    machine.write_u16(common + 26, 0).unwrap();
    machine.write_u64(common + 32, DESC_PA).unwrap();
    machine.write_u64(common + 40, AVAIL_PA).unwrap();
    machine.write_u64(common + 48, USED_PA).unwrap();
    machine.write_u16(common + 28, 1).unwrap();
    machine.write_u8(common + 20, 15).unwrap();
    machine.write_u16(BLK_BAR0 + NOTIFY, 0).unwrap();
}

fn check_lpi_result(machine: &Arm64Machine) {
    assert_eq!(read_u64(machine.memory(), RESULT_PA), u64::from(LPI_BASE));
    assert_eq!(read_u64(machine.memory(), RESULT_PA + 8), 0x600d);
    assert_eq!(read_u16(machine.memory(), USED_PA + 2), 1);
    assert_eq!(read_u8(machine.memory(), STATUS_PA), 0);
    let expected = fyrun_machine_arm64::platform::backends::deterministic_disk_bytes(1);
    assert_eq!(
        read_bytes(machine.memory(), IO_BUF_PA, expected.len()),
        expected
    );
}

#[test]
fn pci_ecam_enumerates_attached_devices() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    let ids = [
        (GPU_SLOT, 0x1234u16, 0x5247u16),
        (XHCI_SLOT, 0x1b36, 0x000d),
        (BLK_SLOT, 0x1af4, 0x1042),
        (NET_SLOT, 0x1af4, 0x1041),
        (VGPU_SLOT, 0x1af4, 0x1050),
        (NVME_SLOT, 0x1b36, 0x0010),
        (WLAN_SLOT, 0x1234, 0x5248),
    ];
    for (slot, vendor, device) in ids {
        let id = machine.read_u32(ecam(slot, 0, 0)).unwrap();
        assert_eq!(id & 0xffff, u32::from(vendor), "slot {slot:#x} vendor");
        assert_eq!(id >> 16, u32::from(device), "slot {slot:#x} device");
    }
    assert_eq!(machine.read_u32(ecam(0x1f, 0, 0)).unwrap(), 0xffff_ffff);
    let gpu_class = machine.read_u32(ecam(GPU_SLOT, 0, 0x08)).unwrap();
    assert_eq!(gpu_class >> 16, 0x0380);
    let msix = machine.read_u32(ecam(BLK_SLOT, 0, 0x40)).unwrap();
    assert_eq!(msix & 0xff, 0x11);
    let bar_probe = machine.read_u32(ecam(BLK_SLOT, 0, 0x10)).unwrap();
    assert_eq!(bar_probe & 0x7fff, 0);
    assert_eq!(pci_intx_gsi(BLK_SLOT, 0), 32 + 6 * 4);
}

#[test]
fn guest_ecam_reads_reims_gpu_and_nvme_ids() {
    let machine = build_machine(TEST_RAM_MIB, 1);
    let mut asm = Asm::new();
    for (index, offset) in [
        ecam(GPU_SLOT, 0, 0),
        ecam(NVME_SLOT, 0, 0),
        ecam(BLK_SLOT, 0, 0),
        ecam(WLAN_SLOT, 0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        asm.mov_imm(1, offset);
        asm.ldr32(2, 1, 0);
        asm.mov_imm(3, RESULT_PA + index as u64 * 8);
        asm.str32(2, 3, 0);
    }
    hvc_system_off(&mut asm);
    write_words(machine.memory(), ENTRY_PA, &asm.finish());
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 200);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    let memory = vm.platform().memory();
    assert_eq!(read_u32(memory, RESULT_PA), 0x5247_1234);
    assert_eq!(read_u32(memory, RESULT_PA + 8), 0x0010_1b36);
    assert_eq!(read_u32(memory, RESULT_PA + 16), 0x1042_1af4);
    assert_eq!(read_u32(memory, RESULT_PA + 24), 0x5248_1234);
}

#[test]
fn interpreter_virtio_blk_dma_msix_to_its_lpi() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    setup_lpi_config(&mut machine);
    setup_its_command_queue(&mut machine, pci_requester_id(BLK_SLOT, 0), 0, LPI_BASE);
    setup_virtio_blk(&mut machine);
    let (main, handler) = lpi_program(LPI_CONFIG_PA, LPI_BASE);
    install(&machine, main, handler);
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 2000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    check_lpi_result(vm.platform());
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[test]
fn jit_virtio_blk_dma_msix_to_its_lpi() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    setup_lpi_config(&mut machine);
    setup_its_command_queue(&mut machine, pci_requester_id(BLK_SLOT, 0), 0, LPI_BASE);
    setup_virtio_blk(&mut machine);
    let (main, handler) = lpi_program(LPI_CONFIG_PA, LPI_BASE);
    install(&machine, main, handler);
    let cpu = machine.initial_cpu_state();
    let (engine, outcome) = run_jit(machine, cpu, 2000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    check_lpi_result(engine.platform());
}

#[test]
fn its_command_queue_int_inv_sync_delivers_lpi() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    setup_lpi_config(&mut machine);
    machine
        .write_u64(ITS_BASER0, DEV_TBL_PA | (1 << 63))
        .unwrap();
    machine
        .write_u64(ITS_BASER1, COLL_TBL_PA | (1 << 63))
        .unwrap();
    let blk_devid = pci_requester_id(BLK_SLOT, 0);
    let packets: [[u64; 4]; 6] = [
        [
            (u64::from(blk_devid) << 32) | 0x08,
            7,
            ITT_PA | (1 << 63),
            0,
        ],
        [0x09, 0, 1u64 << 63, 0],
        [
            (u64::from(blk_devid) << 32) | 0x0a,
            u64::from(LPI_BASE) << 32,
            0,
            0,
        ],
        [(u64::from(blk_devid) << 32) | 0x03, 0, 0, 0],
        [0x0c, 0, 0, 0],
        [0x05, 0, 0, 0],
    ];
    let mut cmds = Vec::new();
    for packet in packets {
        for word in packet {
            cmds.extend_from_slice(&word.to_le_bytes());
        }
    }
    machine.memory().write_gpa(Gpa(CMD_Q_PA), &cmds).unwrap();
    machine.write_u64(ITS_CBASER, CMD_Q_PA | (1 << 63)).unwrap();
    machine.write_u64(ITS_CWRITER, 6 * 32).unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    assert_eq!(machine.read_u64(ITS_CREADR).unwrap() & !1, 6 * 32);
    let (main, handler) = lpi_program(LPI_CONFIG_PA, LPI_BASE);
    install(&machine, main, handler);
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 2000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(
        read_u64(vm.platform().memory(), RESULT_PA),
        u64::from(LPI_BASE)
    );
    assert_eq!(read_u64(vm.platform().memory(), RESULT_PA + 8), 0x600d);
}

#[test]
fn its_direct_msi_helper_routes_lpi() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    let lpi = 8200u32;
    let mut config = vec![0u8; 16];
    config[usize::from((lpi - LPI_BASE) as u8)] = 0xa1;
    machine
        .memory()
        .write_gpa(Gpa(LPI_CONFIG_PA), &config)
        .unwrap();
    machine
        .write_u64(GICR0_PROPBASER, LPI_CONFIG_PA | 0xf)
        .unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    machine.map_msi_event(0, 5, lpi, 0).unwrap();
    machine.gic().deliver_msi(0, 5).unwrap();
    let (main, handler) = lpi_program(LPI_CONFIG_PA, lpi);
    install(&machine, main, handler);
    let cpu = machine.initial_cpu_state();
    let (vm, outcome) = run_interpreter(machine, cpu, 2000);
    assert_eq!(outcome.reason, ExitReason::SystemOff);
    assert_eq!(read_u64(vm.platform().memory(), RESULT_PA), u64::from(lpi));
    assert_eq!(read_u64(vm.platform().memory(), RESULT_PA + 8), 0x600d);
}
