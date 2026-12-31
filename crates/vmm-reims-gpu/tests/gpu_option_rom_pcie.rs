#[allow(dead_code)] // Shared transport harness also exercises interrupts and pool callbacks.
mod common;
use common::*;
use std::sync::Arc;
use vmm_contracts::{
    AddressRangeKind, BusAccessResult::*, Gpa, GuestMemory, MemoryProt, VmStateCodec, VmmError,
};
use vmm_core::memory::AlignedBacking;
use vmm_reims_gpu::{BAR2_REGION_SIZE, MockEvent, ReimsGpuOptions};

const ROM: u32 = 0xd100_0000;
const HIGH: u64 = 0x2_0000_0000;

fn rig(scanouts: bool, options: ReimsGpuOptions) -> Result<Rig, VmmError> {
    Rig::configured(scanouts, false, false, true, false, Some(options))
}

fn firmware(bytes: Vec<u8>) -> ReimsGpuOptions {
    ReimsGpuOptions {
        option_rom: Some(bytes),
        ..Default::default()
    }
}

fn high_window() -> ReimsGpuOptions {
    ReimsGpuOptions {
        mmio64: Some(HIGH..HIGH + 2 * BAR2_REGION_SIZE),
        ..Default::default()
    }
}

#[test]
fn absent_rom_and_invalid_construction() {
    let r = Rig::new();
    r.command(2);
    for value in [!0x7ff, u32::MAX, ROM | 1] {
        r.gpu.config_write(0x30, 4, value).unwrap();
        assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), 0);
    }
    assert!(r.bus.snapshot().unwrap().mmio().is_empty());
    for bytes in [Vec::new(), vec![0; (16 << 20) + 1]] {
        assert!(rig(false, firmware(bytes)).is_err());
    }
    for range in [0..4096, HIGH..HIGH, HIGH + 1..HIGH + 4096, HIGH..HIGH + 1] {
        assert!(
            rig(
                false,
                ReimsGpuOptions {
                    mmio64: Some(range),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
}

#[test]
fn rom_probe_partial_writes_and_decode_lifetime() {
    let r = rig(false, firmware(vec![0x55, 0xaa])).unwrap();
    let base = Gpa(ROM.into());
    let mut data = [0; 2];
    assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), 0);
    r.gpu.config_write(0x32, 2, ROM >> 16).unwrap();
    r.gpu.config_write(0x30, 2, 0xfff).unwrap();
    assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), ROM | 1);
    assert_eq!(r.bus.mmio_read(base, &mut data), Unmapped);
    r.command(2);
    let old = r.bus.snapshot().unwrap();
    for value in [!0x7ff, u32::MAX] {
        r.gpu.config_write(0x30, 4, value).unwrap();
        assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), !4095);
        assert_eq!(r.bus.mmio_read(base, &mut data), Handled);
        assert_eq!(data, [0x55, 0xaa]);
    }
    r.gpu.config_write(0x30, 1, 0).unwrap();
    assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), ROM);
    assert_eq!(old.mmio_read(base, &mut data), Unmapped);
    assert_eq!(r.bus.mmio_read(base, &mut data), Unmapped);
    r.gpu.config_write(0x30, 1, 1).unwrap();
    assert_eq!(r.bus.mmio_read(base, &mut data), Handled);
    r.command(4);
    assert_eq!(r.bus.mmio_read(base, &mut data), Unmapped);
    r.command(6);
    assert_eq!(r.bus.mmio_read(base, &mut data), Handled);
    r.gpu.reset().unwrap();
    assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), 0);
    assert_eq!(r.bus.mmio_read(base, &mut data), Unmapped);
    r.gpu.config_write(0x30, 4, ROM | 1).unwrap();
    r.command(2);
    assert_eq!(r.bus.mmio_read(base, &mut data), Handled);
    r.gpu.close().unwrap();
    assert_eq!(r.bus.mmio_read(base, &mut data), Unmapped);
}

#[test]
fn immutable_unaligned_rom_reads_and_padding() {
    let mut image: Vec<_> = (0..4099).map(|n| (n % 251) as u8).collect();
    let r = rig(false, firmware(image.clone())).unwrap();
    image.resize(8192, 0);
    r.gpu.config_write(0x30, 4, !0x7ff).unwrap();
    assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), !8191);
    r.gpu.config_write(0x30, 4, ROM | 0x1fff).unwrap();
    assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), ROM | 1);
    r.command(2);
    let events = r.mock.events();
    for width in [1, 2, 4, 8] {
        for offset in [0, 1, 4098, 4100, 8192 - width] {
            let at = Gpa(u64::from(ROM) + offset as u64);
            let mut data = vec![0xff; width];
            assert_eq!(r.bus.mmio_write(at, &data), Handled);
            assert_eq!(r.bus.mmio_read(at, &mut data), Handled);
            assert_eq!(data, image[offset..offset + width]);
        }
    }
    assert_eq!(r.mock.events(), events);
    assert_eq!(r.bus.mmio_read(Gpa(ROM.into()), &mut [0; 3]), Fault);
    assert_eq!(
        r.bus.mmio_read(Gpa(u64::from(ROM) + 8191), &mut [0; 2]),
        Fault
    );
    assert_eq!(r.bus.mmio_write(Gpa(u64::from(ROM) + 8192), &[1]), Unmapped);
}

#[test]
fn rom_rejects_each_bar_and_preserves_prior_decode() {
    let r = rig(true, firmware(vec![0xaa])).unwrap();
    r.enable();
    r.gpu.config_write(0x30, 4, ROM | 1).unwrap();
    for collision in [REG, REGION, PAGES, SCAN, 0xe000_0000, 0x1000] {
        assert!(r.gpu.config_write(0x30, 4, collision as u32 | 1).is_err());
        assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), ROM | 1);
        let mut data = [0];
        assert_eq!(r.bus.mmio_read(Gpa(ROM.into()), &mut data), Handled);
        assert_eq!(data, [0xaa]);
    }
    assert!(r.gpu.config_write(0x10, 4, ROM).is_err());
    assert!(r.gpu.fault().is_none());
}

#[test]
fn bar2_moves_between_windows_and_preserves_independent_bar5() {
    let r = rig(true, high_window()).unwrap();
    r.enable();
    assert!(r.mem.pin_range(Gpa(REGION), 1).is_ok());
    assert_eq!(r.gpu.config_read(0x20, 4).unwrap(), PAGES as u32);
    assert_eq!(r.gpu.config_read(0x24, 4).unwrap(), SCAN as u32 | 8);
    r.gpu.config_write(0x1c, 4, 2).unwrap();
    let at = Gpa(HIGH + REGION);
    assert!(r.mem.pin_range(at, 1).is_ok());
    assert!(r.mem.pin_range(Gpa(REGION), 1).is_err());
    assert!(r.gpu.config_write(0x1c, 4, 1).is_err());
    assert!(r.gpu.config_write(0x18, 4, 0x8000_0000).is_err());
    assert_eq!(r.gpu.config_read(0x1c, 4).unwrap(), 2);
    assert!(r.mem.pin_range(at, 1).is_ok());
    r.gpu.config_write(0x1c, 4, 0).unwrap();
    assert!(r.mem.pin_range(Gpa(REGION), 1).is_ok());
    assert!(r.mem.pin_range(at, 1).is_err());
}

#[test]
fn wide_bar4_doorbells_and_high_ram_exclusion() {
    let r = rig(false, high_window()).unwrap();
    r.mem
        .map_region_slice(
            Gpa(HIGH + 4096),
            Arc::new(AlignedBacking::allocate(4096).unwrap()),
            0,
            4096,
            AddressRangeKind::Ram,
            MemoryProt::RW,
            false,
        )
        .unwrap();
    r.gpu.config_write(0x20, 4, u32::MAX).unwrap();
    r.gpu.config_write(0x24, 4, u32::MAX).unwrap();
    assert_eq!(r.gpu.config_read(0x20, 4).unwrap(), 0xffc0_0004);
    assert_eq!(r.gpu.config_read(0x24, 4).unwrap(), u32::MAX);
    r.gpu.config_write(0x20, 4, 0x0400_0000).unwrap();
    r.gpu.config_write(0x24, 4, 2).unwrap();
    r.gpu.config_write(0x1c, 4, 2).unwrap();
    assert!(r.gpu.config_write(4, 2, 2).is_err()); // BAR2 covers RAM and BAR4.
    r.gpu.config_write(0x18, 4, REGION as u32).unwrap();
    r.command(2);
    assert!(r.gpu.config_write(0x20, 4, 0).is_err()); // RAM
    assert!(r.gpu.config_write(0x20, 4, REGION as u32).is_err()); // BAR2
    assert!(r.gpu.config_write(0x24, 4, 3).is_err()); // Outside MMIO64
    assert_eq!(
        r.bus
            .mmio_write(Gpa(HIGH + 0x0400_0000), &7u32.to_le_bytes()),
        Handled
    );
    assert!(r.mock.events().contains(&MockEvent::Page(0, 7)));
    r.command(0);
    r.gpu.config_write(0x24, 4, 0).unwrap();
    r.gpu.config_write(0x20, 4, PAGES as u32).unwrap();
    r.gpu.config_write(0x18, 4, 0).unwrap();
    assert!(r.gpu.config_write(4, 2, 2).is_err()); // BAR2 covers only RAM.
    assert!(r.bus.snapshot().unwrap().mmio().is_empty());
    assert!(r.gpu.fault().is_none());
}

#[test]
fn capability_walk_and_read_only_endpoint() {
    let r = Rig::new();
    let read = |offset, width| r.gpu.config_read(offset, width).unwrap();
    assert_eq!(read(6, 2) & 0x10, 0x10);
    let mut next = read(0x34, 1);
    for (at, id) in [(0x40, 0x11), (0x50, 0x10)] {
        assert_eq!(next, at);
        assert_eq!(read(next as u16, 1), id);
        next = read(next as u16 + 1, 1);
    }
    assert_eq!(next, 0);
    r.gpu.config_write(0x40, 4, u32::MAX).unwrap();
    assert_eq!(read(0x40, 4), 0xc000_5011);
    assert_eq!(read(0x44, 4), 0x800);
    assert_eq!(read(0x48, 4), 0xc00);
    for at in (0x50..0x8c).step_by(4) {
        let before = read(at, 4);
        r.gpu.config_write(at, 4, u32::MAX).unwrap();
        assert_eq!(read(at, 4), before);
    }
    assert_eq!(read(0x52, 2), 2);
    assert_eq!(read(0x54, 4), 0x8000);
    assert_eq!(read(0x58, 2), 0);
    assert_eq!(read(0x5a, 2), 0);
    assert_eq!(read(0x5c, 4), 0x11);
    assert_eq!(read(0x62, 2), 0x11);
    assert_eq!(read(0x7c, 4), 2);
    assert_eq!(read(0x80, 2), 1);
}

#[test]
fn both_state_versions_restore_rom_and_high_bar_with_probe_active() {
    for version in [1, 2] {
        let r = rig(
            false,
            ReimsGpuOptions {
                timeline: version == 2,
                option_rom: Some(vec![0xab; 4096]),
                ..high_window()
            },
        )
        .unwrap();
        let at = Gpa(ROM.into());
        r.gpu.config_write(0x1c, 4, 2).unwrap();
        r.gpu.config_write(0x30, 4, ROM | 1).unwrap();
        r.command(2);
        r.gpu.config_write(0x30, 4, !0x7ff).unwrap();
        assert_eq!(r.gpu.state_version(), version);
        r.gpu.quiesce().unwrap();
        let mut stream = Vec::new();
        r.gpu.save_to(&mut stream).unwrap();
        assert!(!stream.windows(4096).any(|w| w == [0xab; 4096]));
        r.gpu.resume().unwrap();
        r.gpu.reset().unwrap();
        r.gpu.quiesce().unwrap();
        for (word, value) in [(0, 2), (10, ROM | 3), (10, 0xe000_0001)] {
            let mut corrupt = stream.clone();
            corrupt[word * 4..word * 4 + 4].copy_from_slice(&value.to_le_bytes());
            assert!(r.gpu.load_from(version, &mut corrupt.as_slice()).is_err());
            assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), 0);
            assert!(r.bus.snapshot().unwrap().mmio().is_empty());
        }
        r.gpu.load_from(version, &mut stream.as_slice()).unwrap();
        assert_eq!(r.bus.mmio_read(at, &mut [0]), Fault);
        r.gpu.resume().unwrap();
        assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), !4095);
        assert!(r.mem.pin_range(Gpa(HIGH), 1).is_ok());
        let mut data = [0];
        assert_eq!(r.bus.mmio_read(at, &mut data), Handled);
        assert_eq!(data, [0xab]);
        r.gpu.config_write(0x30, 1, 1).unwrap();
        assert_eq!(r.gpu.config_read(0x30, 4).unwrap(), ROM | 1);
    }
}
