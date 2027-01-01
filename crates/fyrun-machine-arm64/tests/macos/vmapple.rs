//! AArch64 firmware probe. Every guest comparison branches to HVC #255 on failure.
mod cfg;
mod control;
use crate::common::{Asm, ICC_EOIR1_EL1, ICC_IAR1_EL1, ICC_IGRPEN1_EL1, ICC_PMR_EL1};
use fyrun_arm64::{ExitReason, HvcOutcome, Platform};
use fyrun_hypervisor::HypervisorVm;
use fyrun_machine_arm64::platform::{
    Arm64HypervisorVm, Arm64Machine, Arm64MachineBackends, Arm64MachineConfig, Arm64MachineProfile,
    RAM_BASE, psci, vmapple_pci_intx_gsi,
};
use fyrun_storage::MemoryImageBackend;
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, MsiMessage};
use std::sync::Arc;

const FW: u64 = 0x100000;
const CFG: u64 = 0x400000;
const BDIF: u64 = 0x30000000;
const GPIO: u64 = 0x20060000;
const AES: u64 = 0x30220000;
const RTC: u64 = 0x30240000;
const MSI: u64 = 0x1fff0040;
const GIC: u64 = 0x10000000;
const ECID: u64 = 0x1234_fedc_9876_abcd;
const RAM: u64 = 8 << 20;
const BANNER: &[u8] = b"AVP early boot\n";

fn machine(image: Vec<u8>) -> Arm64Machine {
    let disk =
        |byte| Arc::new(MemoryImageBackend::new([vec![0; 512], vec![byte; 512]].concat()).unwrap());
    Arm64Machine::new_with_backends(
        Arm64MachineConfig::vmapple(RAM)
            .with_vcpus(2)
            .with_serial("X".repeat(32)),
        Arm64MachineBackends {
            vmapple_firmware: Some(image),
            vmapple_ecid: ECID,
            virtio_blk_disk: Some(disk(0xd5)),
            vmapple_aux_disk: Some(disk(0x79)),
            ..Default::default()
        },
    )
    .unwrap()
}

fn store(a: &mut Asm, addr: u64, v: u64, wide: bool) {
    a.mov_imm(1, addr);
    a.mov_imm(2, v);
    if wide {
        a.str64(2, 1, 0)
    } else {
        a.str32(2, 1, 0)
    }
}
fn compare(a: &mut Asm, reg: u8, expected: u64) {
    a.mov_imm(3, expected);
    a.cmp_reg(reg, 3);
    a.bcond(1, "fail");
}
fn check(a: &mut Asm, addr: u64, expected: u64, wide: bool) {
    a.mov_imm(1, addr);
    if wide {
        a.ldr64(2, 1, 0)
    } else {
        a.ldr32(2, 1, 0)
    }
    compare(a, 2, expected);
}
fn disk_read(a: &mut Asm, id: u64, byte: u8) {
    let r = RAM_BASE + 0x1000;
    let dst = r + 0x400 + id * 512;
    let descriptors = [r + 64, 16, dst, (0x30001 << 32) | 512, r + 80, 1];
    for (i, word) in descriptors.into_iter().enumerate() {
        store(a, r + 8 * i as u64, word, true);
    }
    store(a, r + 72, 1, true);
    store(a, r + 80, 0xff, true);
    store(a, BDIF + (id << 16) + 0x408, r, true);
    check(a, r + 80, 0, true);
    for i in 0..64 {
        check(a, dst + i * 8, u64::from_le_bytes([byte; 8]), true);
    }
}
fn fifo(a: &mut Asm, word: u32) {
    store(a, AES + 0x200, u64::from(word), false)
}
fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn vector(a: &mut Asm, key: &[u8], iv: &[u8], plain: &[u8], cipher: &[u8]) {
    for (enc, input, output) in [(true, plain, cipher), (false, cipher, plain)] {
        let header = 0x10000000
            | (((key.len() as u32 - 16) / 8) << 22)
            | (u32::from(enc) << 20)
            | (u32::from(!iv.is_empty()) << 16);
        fifo(a, header);
        for word in key.as_chunks::<4>().0 {
            fifo(a, u32::from_le_bytes(*word));
        }
        if !iv.is_empty() {
            fifo(a, 0x20000000);
            for word in iv.as_chunks::<4>().0 {
                fifo(a, u32::from_le_bytes(*word));
            }
        }
        words(a, store, 0x2000, input);
        for word in [0x50000000 | input.len() as u32, 0x00010001, 0x2000, 0x3000] {
            fifo(a, word);
        }
        words(a, check, 0x3000, output);
        if !iv.is_empty() {
            fifo(a, 0x60000001);
            fifo(a, 0x4000);
            words(a, check, 0x4000, &cipher[cipher.len() - 16..]);
        }
    }
}

fn words(a: &mut Asm, op: fn(&mut Asm, u64, u64, bool), offset: u64, data: &[u8]) {
    for (i, w) in data.as_chunks::<8>().0.iter().enumerate() {
        let addr = RAM_BASE + offset + 8 * i as u64;
        op(a, addr, u64::from_le_bytes(*w), true);
    }
}

fn nist(a: &mut Asm) {
    let key: Vec<u8> = (0..32).collect();
    for (len, answer) in [
        (16, "69c4e0d86a7b0430d8cdb78070b4c55a"),
        (24, "dda97ca4864cdfe06eaf70a0ec0d7191"),
        (32, "8ea2b7ca516745bfeafc49904b496089"),
    ] {
        let input = bytes("00112233445566778899aabbccddeeff");
        vector(a, &key[..len], &[], &input, &bytes(answer));
    }
    let plain = bytes("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
    vector(
        a,
        &bytes("2b7e151628aed2a6abf7158809cf4f3c"),
        &key[..16],
        &plain,
        &bytes("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2"),
    );
    vector(
        a,
        &bytes("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4"),
        &key[..16],
        &plain,
        &bytes("f58c4c04d6e5f1ba779eabfb5f7bfbd69cfc4e967edb808d679f777bc6702c7d"),
    );
}

fn firmware() -> Vec<u8> {
    let mut a = Asm::new();
    a.mov_imm(1, 0x20010000);
    for &b in BANNER {
        a.mov_imm(2, b as u64);
        a.strb(2, 1, 0);
    }
    check(&mut a, CFG, 2, false);
    check(&mut a, CFG + 4, 2, false);
    check(&mut a, CFG + 24, ECID, true);
    check(&mut a, CFG + 32, RAM, true);
    a.mov_imm(1, CFG + 0x584);
    for (i, &v) in b"Apple M1 (Virtual)\0".iter().enumerate() {
        a.ldrb(2, 1, i as u32);
        compare(&mut a, 2, v as u64);
    }
    store(&mut a, 0x4ffff8, !0, true);
    check(&mut a, 0x4ffff8, 0, true);
    check(&mut a, RTC + 64, 0xf001, true);
    a.mov_imm(1, RTC);
    a.ldr64(9, 1, 0);
    a.hvc(1);
    a.ldr64(10, 1, 0);
    a.add_imm(9, 9, 10);
    a.cmp_reg(9, 10);
    a.bcond(1, "fail");
    disk_read(&mut a, 0, 0xd5);
    disk_read(&mut a, 1, 0x79);
    nist(&mut a);
    for (off, val) in GIC_SETUP {
        store(&mut a, GIC + off, u64::from(val), false);
    }
    a.mov_imm(1, 0xf8);
    a.msr(ICC_PMR_EL1, 1);
    a.mov_imm(1, 1);
    a.msr(ICC_IGRPEN1_EL1, 1);
    store(&mut a, AES + 0x1c, 0x24, false);
    fifo(&mut a, 0x88000042);
    check(&mut a, AES + 0x18, 0x20, false);
    check(&mut a, AES + 0x30, 0x42, false);
    a.mrs(4, ICC_IAR1_EL1);
    compare(&mut a, 4, 50);
    store(&mut a, AES + 0x18, 32, false);
    a.msr(ICC_EOIR1_EL1, 4);
    check(&mut a, MSI - 0x38, 0x80a0_0080, false);
    for intid in [160, 287] {
        store(&mut a, MSI, intid, false);
        a.wfi();
        a.mrs(4, ICC_IAR1_EL1);
        compare(&mut a, 4, intid);
        a.msr(ICC_EOIR1_EL1, 4);
    }
    // A third MSI comes from PCI while the firmware is sleeping.
    a.wfi();
    a.mrs(4, ICC_IAR1_EL1);
    compare(&mut a, 4, 160);
    a.msr(ICC_EOIR1_EL1, 4);
    store(&mut a, GPIO + 0x40c, 8, false);
    store(&mut a, GPIO + 0x410, 8, false);
    a.wfi();
    a.mrs(4, ICC_IAR1_EL1);
    compare(&mut a, 4, 37);
    store(&mut a, GPIO + 0x41c, 8, false);
    a.msr(ICC_EOIR1_EL1, 4);
    a.mov_imm(1, 0x20070000);
    a.ldrb(2, 1, 0);
    compare(&mut a, 2, 3);
    a.strb(2, 1, 0);
    a.hvc(2);
    a.label("fail");
    a.hvc(255);
    a.finish().into_iter().flat_map(u32::to_le_bytes).collect()
}

macro_rules! probe {
    ($vm:ident,$out:ident) => {{
        assert_eq!($out.reason, ExitReason::Hvc(1));
        assert_eq!($vm.platform().uart().tx_bytes().unwrap(), BANNER);
        $vm.platform().advance_time(240).unwrap();
        assert_eq!(
            $vm.run(10000).unwrap().reason,
            ExitReason::Wfi,
            "{:x?}",
            $vm.state()
        );
        let m = $vm.platform();
        let seq = m.wake().current_seq();
        let msg = MsiMessage {
            address: MSI,
            data: 160,
        };
        m.pci().intx_sink(6).signal_msi(msg).unwrap();
        assert_ne!(seq, m.wake().current_seq());
        assert_eq!($vm.run(100).unwrap().reason, ExitReason::Wfi);
        $vm.platform().trigger_power_button().unwrap();
        assert_eq!($vm.run(100).unwrap().reason, ExitReason::Hvc(2));
        assert_eq!($vm.platform().vmapple().unwrap().panic.events(), 3);
        assert_eq!($vm.platform().gic().pending_irq(0).unwrap(), None);
    }};
}
#[test]
fn firmware_interpreter() {
    let m = machine(firmware());
    let cpu = m.initial_cpu_state();
    let (mut vm, out) = crate::common::run_interpreter(m, cpu, 1000);
    probe!(vm, out);
}
#[test]
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
fn firmware_jit() {
    let m = machine(firmware());
    let cpu = m.initial_cpu_state();
    let (mut vm, out) = crate::common::run_jit(m, cpu, 1000);
    probe!(vm, out);
    assert!(vm.stats().native_retired > 0);
}

#[test]
fn layout_and_conduit() {
    let mut cfg = Arm64MachineConfig::vmapple(RAM).with_vcpus(32);
    assert_eq!(cfg.profile, Arm64MachineProfile::Vmapple);
    assert_eq!(cfg.platform.pool_room_base, Gpa(5 << 30));
    assert_eq!(cfg.platform.pool_room_size, 1019 << 30);
    cfg.validate().unwrap();
    assert!(cfg.clone().with_vcpus(33).validate().is_err());
    for pc in [FW - 4, FW + 1, FW * 2, RAM_BASE + RAM] {
        cfg.entry_pc = pc;
        assert!(cfg.validate().is_err());
    }
    cfg.entry_pc = RAM_BASE;
    cfg.validate().unwrap();
    let mut m = machine(vec![]);
    for addr in [
        crate::common::GICD_BASE,
        crate::common::ITS_BASE,
        crate::common::PL011_BASE,
        crate::common::AUX_BASE,
        crate::common::ECAM_BASE,
    ] {
        assert!(m.read_u32(addr).is_err());
    }
    for (slot, role) in [(6, 1), (15, 2)] {
        let base = 0x40000000 + (slot << 15);
        assert_eq!(m.read_u32(base).unwrap(), 0x1a00_106b);
        m.write_u32(base + 0x9c, 0x303c).unwrap();
        m.write_u32(base + 0xa0, 4).unwrap();
        assert_eq!(m.read_u32(base + 0xa4).unwrap(), role);
    }
    for id in 0xc1000000..=0xc10000ff {
        let mut r = std::array::from_fn(|i| 17 + i as u64);
        r[0] = id;
        let before = r;
        assert_eq!(m.smc(0, 0, &mut r).unwrap(), HvcOutcome::Continue);
        assert_eq!(r[0], u64::MAX);
        assert_eq!(r[1..], before[1..]);
    }
    let mut keys = fyrun_arm64::PauthKeys::default();
    for id in [0xc100_00f0, 0xc100_00ff] {
        let mut r = [id; 31];
        m.hvc_with_pauth(0, 0, &mut r, &mut keys).unwrap();
        assert_eq!(r[0], u64::MAX);
    }
    for power in [0xffff, 0x1ffff, 0x20000, u64::MAX] {
        let mut r = [0; 31];
        r[0] = psci::PSCI_CPU_SUSPEND_64;
        r[1] = power;
        let result = m.psci().handle(0, &mut r).unwrap();
        if power <= 0x1ffff {
            assert_eq!((result, r[0]), (HvcOutcome::Wfi, 0))
        } else {
            assert_eq!((result, r[0]), (HvcOutcome::Continue, u64::MAX - 1))
        }
    }
}

const GIC_SETUP: [(u64, u32); 8] = [
    (0, 0x32),
    (0x10014, 0),
    (0x84, !0),
    (0x94, !0),
    (0xa0, !0),
    (0x104, !0),
    (0x114, 1),
    (0x120, 1 << 31),
];
fn enable(m: &mut Arm64Machine) {
    for (off, value) in GIC_SETUP {
        m.write_u32(GIC + off, value).unwrap();
    }
    m.gic().sysreg_write(0, ICC_PMR_EL1, 0xf8).unwrap();
    m.gic().sysreg_write(0, ICC_IGRPEN1_EL1, 1).unwrap();
}
#[test]
fn rng_descriptor_table_spans_a_page_after_reset() {
    use fyrun_types::MmioHandler;

    let m = machine(vec![]);
    let rng = &m.devices().virtio_rng;
    rng.config_write(4, 2, 6).unwrap();
    for _ in 0..2 {
        let mut size = [0; 2];
        assert_eq!(rng.mmio_read(24, &mut size), BusAccessResult::Handled);
        assert_eq!(usize::from(u16::from_le_bytes(size)) * 16, 4096);
        rng.reset().unwrap();
    }
}

#[test]
fn msi_and_intx() {
    let mut m = machine(vec![]);
    enable(&mut m);
    for slot in 0..32 {
        for pin in 0..4 {
            let gsi = vmapple_pci_intx_gsi(slot, pin);
            assert_eq!(gsi, 32 + u32::from((slot + pin) % 16));
            assert_eq!(m.pci().intx_gsi(slot, pin), gsi);
        }
    }
    for value in [0x80, 0x9f, 0x120] {
        m.write_u32(MSI, value).unwrap();
        let pending = GIC + 0x200 + (u64::from(value) / 32) * 4;
        assert_eq!(m.read_u32(pending).unwrap(), 0);
    }
    for id in [160, 287] {
        m.write_u16(MSI, id).unwrap();
        let id = u64::from(id);
        assert_eq!(m.gic().sysreg_read(0, ICC_IAR1_EL1).unwrap(), Some(id));
        m.gic().sysreg_write(0, ICC_EOIR1_EL1, id).unwrap();
    }
    let msg = MsiMessage {
        address: MSI,
        data: 0x4a0,
    };
    for hv in [false, true] {
        let seq = m.wake().current_seq();
        assert!(!m.wfi(0).unwrap());
        if hv {
            Arm64HypervisorVm::new(m.gic().clone(), 32)
                .signal_msi(msg)
                .unwrap();
        } else {
            m.pci().intx_sink(6).signal_msi(msg).unwrap();
        }
        assert_ne!(seq, m.wake().current_seq());
        assert!(m.wfi(0).unwrap());
        assert_eq!(m.gic().acknowledge(0).unwrap(), 160);
        m.gic().sysreg_write(0, ICC_EOIR1_EL1, 160).unwrap();
        assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    }
}

#[test]
fn restore_partial_fifo_and_reset() {
    let mut m = machine(vec![0xaa]);
    enable(&mut m);
    m.write_u8(FW, 0xcd).unwrap();
    m.write_u32(CFG, 9).unwrap();
    m.write_u64(RTC + 24, 0xabcdef9876543210).unwrap();
    m.write_u8(0x20070000, 2).unwrap();
    m.write_u32(GPIO + 0x410, 8).unwrap();
    m.trigger_power_button().unwrap();
    m.write_u32(AES + 0x200, 0x20000000).unwrap();
    m.write_u32(AES + 0x200, 42).unwrap();
    let snapshot = m.save_vmstate(&m.initial_cpu_state()).unwrap();
    m.reset().unwrap();
    assert_eq!(m.read_u8(FW).unwrap(), 0xaa);
    assert_eq!(m.read_u32(CFG).unwrap(), 2);
    assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    assert_eq!(m.vmapple().unwrap().panic.events(), 0);
    assert!(m.restore_vmstate(&snapshot[..snapshot.len() - 1]).is_err());
    assert_eq!(m.read_u32(CFG).unwrap(), 2);
    assert_eq!(m.restore_vmstate(&snapshot).unwrap().pc, FW);
    assert_eq!(m.read_u8(FW).unwrap(), 0xcd);
    assert_eq!(m.read_u32(CFG).unwrap(), 9);
    assert_eq!(m.read_u32(RTC + 28).unwrap(), 0xabcdef98);
    assert_eq!(m.gic().pending_irq(0).unwrap(), Some(37));
    assert_eq!(m.vmapple().unwrap().panic.events(), 2);
    for word in [2, 3, 4, 0x60000001, 0] {
        m.write_u32(AES + 0x200, word).unwrap();
    }
    assert_eq!(m.read_u64(RAM_BASE).unwrap(), (2 << 32) | 42);
    assert_eq!(m.read_u64(RAM_BASE + 8).unwrap(), (4 << 32) | 3);
    let linux = crate::common::build_machine(8, 2);
    assert!(linux.restore_vmstate(&snapshot).is_err());
}
#[test]
fn malformed_dma_and_irq_clear() {
    let mut m = machine(vec![]);
    enable(&mut m);
    m.write_u32(AES + 0x1c, 4).unwrap();
    for command in [
        &[0xf0000000][..],
        &[0x11000000, 0x5000000f, 0x10001, 0, 0],
        &[0x50000010, 0, 0, 0],
    ] {
        for &word in command {
            m.write_u32(AES + 0x200, word).unwrap();
        }
        assert_eq!(m.gic().pending_irq(0).unwrap(), Some(50));
        m.write_u32(AES + 0x18, 4).unwrap();
        assert_eq!(m.gic().pending_irq(0).unwrap(), None);
    }
    for (len, flags, size) in [(15, 0x30001, 512), (16, 1, 512), (16, 0x30001, 0x8000001)] {
        let r = RAM_BASE;
        let descriptors = [r + 64, len, r + 512, (flags << 32) | size, r + 80, 1];
        m.write_u8(r + 80, 0).unwrap();
        for (i, v) in descriptors.into_iter().enumerate() {
            m.write_u64(r + 8 * i as u64, v).unwrap();
        }
        m.write_u64(BDIF + 0x408, r).unwrap();
        assert_eq!(m.read_u8(r + 80).unwrap(), 1);
    }
    assert_eq!(
        m.bus().mmio_write(Gpa(0x4ffff9), &[1, 2]),
        BusAccessResult::Fault
    );
    let mut buf = [0; 8];
    m.memory().read_gpa(Gpa(RAM_BASE + 512), &mut buf).unwrap();
    assert_eq!(buf, [0; 8]);
}

#[test]
fn gpu_and_console_share_intx_until_last_release() {
    let mut m = machine(vec![]);
    let gpu = m.devices().gpu.irq_sink().clone();
    let console = m
        .pci()
        .intx_sink(fyrun_devices::PciSlot::VirtioConsole as u8);
    for (first, last) in [(&gpu, &console), (&console, &gpu)] {
        first.set_gsi_level(36, true).unwrap();
        last.set_gsi_level(36, true).unwrap();
        first.set_gsi_level(36, false).unwrap();
        assert_eq!(m.read_u32(GIC + 0x208).unwrap(), 16);
        last.set_gsi_level(36, false).unwrap();
        assert_eq!(m.read_u32(GIC + 0x208).unwrap(), 0);
    }
    gpu.set_gsi_level(36, true).unwrap();
    m.reset().unwrap();
    assert_eq!(m.read_u32(GIC + 0x208).unwrap(), 0);
    console.set_gsi_level(36, true).unwrap();
    assert_eq!(m.read_u32(GIC + 0x208).unwrap(), 16);
    console.set_gsi_level(36, false).unwrap();
    assert_eq!(m.read_u32(GIC + 0x208).unwrap(), 0);
}

#[test]
fn register_widths_and_unreachable_dma() {
    let mut m = machine(vec![]);
    assert_eq!(m.read_u16(CFG + 0x51e).unwrap(), b'X' as u16);
    m.write_u64(AES + 0x200, 0xf0000000_80000042).unwrap();
    assert_eq!(m.read_u32(AES + 0x30).unwrap(), 0x42);
    assert_eq!(m.read_u32(AES + 0x18).unwrap(), 0);
    assert_eq!(m.read_u8(BDIF).unwrap(), 1);
    assert_eq!(m.read_u16(BDIF + 8).unwrap(), 0x420);
    m.write_u64(BDIF + 0x100408, !0).unwrap();
    assert_eq!(m.vmapple().unwrap().bdif.dma_faults(), 0);
    m.write_u64(BDIF + 0x408, !0).unwrap();
    m.write_u64(BDIF + 0x408, RAM_BASE).unwrap();
    assert_eq!(m.vmapple().unwrap().bdif.dma_faults(), 2);
}

#[test]
fn vmapple_nic_omits_control_queue_while_linux_keeps_standard() {
    let slot = u64::from(fyrun_devices::PciSlot::VirtioNet as u8);
    let read_nic = |m: &mut Arm64Machine, ecam: u64| -> (u32, u16) {
        let base = ecam + (slot << 15);
        // Select common config word 0 (device_feature_select = 0), read device_feature[31:0].
        m.write_u32(base + 0x9c, 0).unwrap();
        m.write_u32(base + 0xa0, 4).unwrap();
        m.write_u32(base + 0xa4, 0).unwrap();
        m.write_u32(base + 0x9c, 4).unwrap();
        m.write_u32(base + 0xa0, 4).unwrap();
        let features_lo = m.read_u32(base + 0xa4).unwrap();
        // Read num_queues (common config offset 18, 2 bytes).
        m.write_u32(base + 0x9c, 18).unwrap();
        m.write_u32(base + 0xa0, 2).unwrap();
        let queues = m.read_u16(base + 0xa4).unwrap();
        (features_lo, queues)
    };
    const CONTROL_BITS: u32 = (1 << 17) | (1 << 18) | (1 << 23) | (1 << 2);

    let mut apple = machine(vec![]);
    let (apple_features, apple_queues) = read_nic(&mut apple, 0x4000_0000);
    assert_eq!(apple_features & CONTROL_BITS, 0);
    assert_eq!(apple_queues, 2);

    let mut linux = crate::common::build_machine(8, 1);
    let (linux_features, linux_queues) = read_nic(&mut linux, crate::common::ECAM_BASE);
    assert_eq!(linux_features & CONTROL_BITS, CONTROL_BITS);
    assert_eq!(linux_queues, 3);
}
