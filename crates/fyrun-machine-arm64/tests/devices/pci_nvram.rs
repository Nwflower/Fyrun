//! Exercise real ECAM endpoints and decode the ADT installed in guest RAM.
#![deny(unsafe_code)]

use crate::common::{RAM_BASE, read_bytes, read_u32, read_u64};
use fyrun_core::bus::DeviceBus;
use fyrun_machine_arm64::platform::{
    AdtNode, Arm64Machine, Arm64MachineBackends, Arm64MachineConfig, XnuBootSpec, XnuImage,
    XnuPayloads,
};
use fyrun_storage::MemoryImageBackend;
use fyrun_types::{
    BusAccessResult::{Fault, Handled, Unmapped},
    Gpa,
};
use std::sync::{Arc, Barrier};

fn map(bus: &DeviceBus, ecam: u64, base: u64) {
    assert_eq!(
        bus.mmio_write(Gpa(ecam + 16), &(base as u32).to_le_bytes()),
        Handled
    );
    assert_eq!(bus.mmio_write(Gpa(ecam + 4), &6u16.to_le_bytes()), Handled);
}

#[test]
fn slot_six_survives_slot_three_command_and_bar_changes() {
    let mut cfg = Arm64MachineConfig::vmapple(8 << 20);
    cfg.vcpu_count = 4;
    let m = cfg.address_map();
    let machine = Arm64Machine::new(cfg).unwrap();
    let bus = machine.bus();
    let net = m.ecam + (3 << 15);
    let blk = m.ecam + (6 << 15);
    let fixed = Gpa(m.pci_mmio + 0x20);
    let first = m.pci_mmio + 0x10_0000;
    let second = m.pci_mmio + 0x20_0000;
    map(bus, blk, m.pci_mmio);
    assert_eq!(bus.mmio_read(fixed, &mut [0; 4]), Handled);
    let old = bus.snapshot().unwrap();
    assert_eq!(bus.mmio_write(Gpa(net + 4), &[0, 0]), Handled);
    assert!(Arc::ptr_eq(&old, &bus.snapshot().unwrap()));
    map(bus, net, first);
    let before = bus.generation().unwrap();
    let start = Barrier::new(2);
    let (mut handled, mut unmapped, mut fault) = (0u64, 0u64, 0u64);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            start.wait();
            for n in 0..25_000 {
                let command = Gpa(net + 4);
                assert_eq!(bus.mmio_write(command, &[6, 0]), Handled);
                assert_eq!(bus.mmio_write(command, &[0, 0]), Handled);
                assert_eq!(bus.mmio_write(command, &[6, 0]), Handled);
                let next = if n % 2 == 0 { second } else { first };
                assert_eq!(
                    bus.mmio_write(Gpa(net + 16), &(next as u32).to_le_bytes()),
                    Handled
                );
            }
        });
        start.wait();
        while handled + unmapped + fault < 100_000 || !writer.is_finished() {
            match bus.mmio_read(fixed, &mut [0; 4]) {
                Handled => handled += 1,
                Unmapped => unmapped += 1,
                Fault => fault += 1,
            }
        }
        writer.join().unwrap();
    });
    eprintln!("ECAM writes=100000 handled={handled} unmapped={unmapped} fault={fault}");
    assert_eq!((unmapped, fault), (0, 0));
    assert_eq!(bus.generation().unwrap() - before, 75_000);
    assert_eq!(bus.mmio_read(Gpa(first), &mut [0; 4]), Handled);
    assert_eq!(bus.mmio_read(Gpa(second), &mut [0; 4]), Unmapped);
}

#[test]
fn conflicting_ecam_write_preserves_header_and_snapshot() {
    let cfg = Arm64MachineConfig::vmapple(8 << 20);
    let m = cfg.address_map();
    let machine = Arm64Machine::new(cfg).unwrap();
    let bus = machine.bus();
    let net = m.ecam + (3 << 15);
    let base = m.pci_mmio + 0x10_0000;
    map(bus, net, base);
    map(bus, m.ecam + (6 << 15), m.pci_mmio);
    let other = base + 0x10_0000;
    bus.register_mmio(Gpa(other), 4096, machine.pci().clone())
        .unwrap();
    let old = bus.snapshot().unwrap();
    let reg = Gpa(net + 16);
    let mut saved = [0; 4];
    assert_eq!(bus.mmio_read(reg, &mut saved), Handled);
    for invalid in [m.pci_mmio, other, m.ecam] {
        assert_eq!(bus.mmio_write(reg, &(invalid as u32).to_le_bytes()), Fault);
        assert!(Arc::ptr_eq(&old, &bus.snapshot().unwrap()));
        let mut now = [0; 4];
        assert_eq!(bus.mmio_read(reg, &mut now), Handled);
        assert_eq!(now, saved);
        assert_eq!(bus.mmio_read(Gpa(base), &mut [0; 4]), Handled);
    }
}

const OFFSET: usize = 0xa0_0000;
const BANK: usize = 8192;

// One executable segment at VA zero and LC_MAIN pointing past its commands.
fn kernel() -> [u8; 132] {
    let mut file = [0; 132];
    for (at, word) in [
        (0, 0xfeed_facfu32),
        (4, 0x0100_000c),
        (12, 2),
        (16, 2),
        (20, 96),
        (32, 0x19),
        (36, 72),
        (64, 0x4000),
        (80, 132),
        (88, 5),
        (92, 5),
        (104, 0x8000_0028),
        (108, 24),
        (112, 128),
        (128, 0xd65f_03c0),
    ] {
        file[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    file[40..46].copy_from_slice(b"__TEXT");
    file
}

fn handoff(aux: Option<Vec<u8>>) -> (u32, Vec<u8>) {
    let mut backends = Arm64MachineBackends::default();
    if let Some(image) = aux {
        backends.vmapple_aux_disk = Some(Arc::new(MemoryImageBackend::new(image).unwrap()));
    }
    let mut machine =
        Arm64Machine::new_with_backends(Arm64MachineConfig::vmapple(8 << 20), backends).unwrap();
    let spec = XnuBootSpec {
        image: XnuImage::MachO(&kernel()),
        virt_base: 0,
        adt_gpa: 0,
        boot_args_gpa: 0,
        command_line: "-v",
        random_seed: [1; 64],
        ecid: 7,
        machine_type: 0,
        boot_flags: 7,
        video: Default::default(),
    };
    let payloads = XnuPayloads {
        ramdisk: Some(vec![0x42; 4096]),
        ..Default::default()
    };
    let args = machine
        .load_xnu_boot_with_payloads(&spec, payloads)
        .unwrap()
        .x[0];
    let mem = machine.memory();
    let addr = RAM_BASE + read_u64(mem, args + 96);
    let len = read_u32(mem, args + 104) as usize;
    let tree = AdtNode::decode(&read_bytes(mem, addr, len)).unwrap();
    let chosen = tree.child("chosen").unwrap();
    assert_eq!(
        chosen.property("nvram-bank-size").unwrap(),
        (BANK as u32).to_le_bytes()
    );
    let index = chosen.property("nvram-current-bank").unwrap();
    let data = chosen.property("nvram-proxy-data").unwrap();
    assert_eq!(data.len(), BANK);
    (u32::from_le_bytes(index.try_into().unwrap()), data.to_vec())
}

fn image(a: &[u8], b: &[u8]) -> Vec<u8> {
    [vec![0; OFFSET], a.to_vec(), b.to_vec()].concat()
}

fn bank(generation: u32, tag: u8) -> Vec<u8> {
    let mut data = handoff(None).1;
    data[20..24].copy_from_slice(&generation.to_le_bytes());
    data[48..52].copy_from_slice(&[b'k', b'=', tag, 0]);
    let (mut a, mut b) = (1u64, 0u64);
    for &byte in &data[20..] {
        a += u64::from(byte);
        b += a;
    }
    let checksum = ((b % 65521) << 16 | (a % 65521)) as u32;
    data[16..20].copy_from_slice(&checksum.to_le_bytes());
    data
}

#[test]
fn absent_short_zero_and_invalid_aux_use_empty_bank_zero() {
    let empty = handoff(None);
    assert_eq!(empty.0, 0);
    assert_eq!(&empty.1[4..9], b"nvram");
    let mut invalid = bank(3, b'a');
    assert_eq!(handoff(Some(image(&invalid, &[]))), empty);
    invalid[0] ^= 1;
    assert_eq!(handoff(Some(image(&invalid, &invalid))), empty);
    assert_eq!(handoff(Some(vec![0; OFFSET + 2 * BANK])), empty);
}

#[test]
fn one_valid_bank_keeps_its_index_and_exact_bytes() {
    let a = bank(1, b'a');
    let zero = [0; BANK];
    assert_eq!(handoff(Some(image(&a, &zero))), (0, a.clone()));
    assert_eq!(handoff(Some(image(&zero, &a))), (1, a));
}

#[test]
fn highest_valid_generation_wins_and_ties_choose_zero() {
    let a = bank(1, b'a');
    let b = bank(2, b'b');
    assert_eq!(handoff(Some(image(&a, &b))), (1, b.clone()));
    assert_eq!(handoff(Some(image(&b, &a))), (0, b));
    assert_eq!(handoff(Some(image(&a, &bank(1, b'b')))), (0, a));
}

#[test]
fn bad_header_or_adler_on_newer_bank_retains_older_generation() {
    let a = bank(1, b'a');
    let b = bank(2, b'b');
    for at in [1, 16, 20, BANK - 1] {
        let mut corrupt = b.clone();
        corrupt[at] ^= 1;
        assert_eq!(handoff(Some(image(&a, &corrupt))), (0, a.clone()));
    }
}
