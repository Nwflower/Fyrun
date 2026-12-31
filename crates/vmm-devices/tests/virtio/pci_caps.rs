use super::support::*;
use vmm_contracts::{BusAccessResult::Fault, VsockBackend, VsockPacket};

struct Entropy;
impl RngBackend for Entropy {
    fn fill(&mut self, bytes: &mut [u8]) -> Res<()> {
        bytes.fill(0xa5);
        Ok(())
    }
}

struct Socket;
impl ConsoleBackend for Socket {
    fn send(&self, _: u32, _: &[u8]) -> Res<SendOutcome> {
        Err(VmmError::Device("unexpected console traffic".into()))
    }
}
impl VsockBackend for Socket {
    fn guest_cid(&self) -> u64 {
        3
    }
    fn send_packet(&self, _: VsockPacket) -> Res<()> {
        Err(VmmError::Device("unexpected vsock traffic".into()))
    }
    fn recv_packet(&self) -> Res<Option<VsockPacket>> {
        Ok(None)
    }
    fn reset(&self) -> Res<()> {
        Ok(())
    }
}

fn check_window(d: &VirtioPci, cap: u16) -> Res<()> {
    assert_eq!(d.config_read(cap + 8, 4)?, 0);
    assert_eq!(d.config_read(cap + 12, 4)?, 0);
    d.config_write(cap + 4, 1, 0)?;
    d.config_write(cap + 8, 4, 18)?; // common.num_queues
    d.config_write(cap + 12, 4, 2)?;
    let queues = read(d, COMMON + 18, 2);
    assert_ne!(queues, 0);
    assert_eq!(u64::from(d.config_read(cap + 16, 2)?), queues);
    Ok(())
}

fn check_msix(d: &VirtioPci, cap: u16) -> Res<()> {
    assert_eq!(d.config_read(cap, 1)?, 0x11);
    let vectors = u64::from(d.config_read(cap + 2, 2)? & 0x7ff) + 1;
    assert_eq!(vectors, 5.max(read(d, COMMON + 18, 2) + 1));
    assert_eq!(d.config_read(cap + 4, 4)?, TABLE as u32);
    assert_eq!(d.config_read(cap + 8, 4)?, PBA as u32);
    assert!(TABLE + vectors * 16 <= BAR_SIZE);
    assert!(PBA + vectors.div_ceil(64) * 8 <= BAR_SIZE);
    Ok(())
}

fn check_virtio_cap(d: &VirtioPci, cap: u16, device_len: u64) -> Res<()> {
    assert_eq!(d.config_read(cap, 1)?, 9);
    let kind = d.config_read(cap + 3, 1)?;
    let cap_len = if matches!(kind, 2 | 5) { 20 } else { 16 };
    assert_eq!(d.config_read(cap + 2, 1)?, cap_len);
    assert!(u32::from(cap) + cap_len <= 256);
    assert_eq!(d.config_read(cap + 4, 1)?, 0);
    if kind == 5 {
        assert_eq!(cap, 0x94);
        return check_window(d, cap);
    }

    let (pos, base, size, minimum, align) = match kind {
        1 => (0x50, COMMON, 56, 56, 4),
        2 => {
            assert_eq!(d.config_read(cap + 16, 4)?, 4);
            (0x60, NOTIFY, 16.max(4 * read(d, COMMON + 18, 2)), 2, 2)
        }
        3 => (0x74, ISR, 1, 1, 1),
        4 => (0x84, DEVICE, device_len, 0, 4),
        _ => {
            return Err(VmmError::Device(format!(
                "unexpected VirtIO capability {kind}"
            )));
        }
    };
    let offset = u64::from(d.config_read(cap + 8, 4)?);
    let len = u64::from(d.config_read(cap + 12, 4)?);
    // Linux maps from start=0. Even DEVICE_CFG with minlen=0 needs length > start.
    assert!(
        len > 0 && len >= minimum,
        "{:?} type {kind} length {len}",
        d.slot()
    );
    assert!(offset.is_multiple_of(align) && offset + len <= BAR_SIZE);
    assert_eq!((cap, offset, len), (pos, base, size));
    if kind == 4 {
        read(d, offset + len - 1, 1);
        assert_eq!(d.mmio_read(offset + len, &mut [0]), Fault);
    }
    Ok(())
}

fn check_caps(d: &VirtioPci, device_len: u64) -> Res<()> {
    assert_ne!(d.config_read(6, 2)? & 0x10, 0);
    d.config_write(16, 4, u32::MAX)?;
    assert_eq!(d.config_read(16, 4)?, !(BAR_SIZE as u32 - 1));
    d.config_write(16, 4, 0x8000_0000)?;
    d.config_write(4, 2, 2)?;

    let mut cap = d.config_read(0x34, 1)? as u16;
    let mut chain = Vec::new();
    while cap != 0 {
        assert!((0x40..=0xfc).contains(&cap) && cap.is_multiple_of(4));
        assert!(!chain.contains(&cap), "cycle at {cap:#x}");
        chain.push(cap);
        if cap == 0x40 {
            check_msix(d, cap)?;
        } else {
            check_virtio_cap(d, cap, device_len)?;
        }
        cap = d.config_read(cap + 1, 1)? as u16;
    }
    if device_len == 0 {
        assert_eq!(chain, [0x40, 0x50, 0x60, 0x74, 0x94]);
        for i in (0x84..0x94).step_by(4) {
            assert_eq!(d.config_read(i, 4)?, 0);
        }
    } else {
        assert_eq!(chain, [0x40, 0x50, 0x60, 0x74, 0x84, 0x94]);
    }
    Ok(())
}

#[test]
fn rng_skips_device_cfg_and_keeps_pci_cfg() -> Res<()> {
    let rng = VirtioPci::rng(ram(), Arc::new(Irq::default()), 19, Entropy);
    assert_eq!(rng.slot(), PciSlot::VirtioRng);
    check_caps(&rng, 0)
}

#[test]
fn configured_devices_keep_their_mapped_regions() -> Res<()> {
    check_caps(&Guest::block(Disk::new(false)).d, 48)?;
    check_caps(&Guest::net(Arc::new(Nic::default())).d, 12)?;
    for direction in [AudioDirection::Input, AudioDirection::Output] {
        check_caps(&Guest::sound(Audio::new(direction)).d, 12)?;
    }
    let irq = Arc::new(Irq::default());
    for kind in [VirtioInput::Keyboard, VirtioInput::Tablet] {
        check_caps(&VirtioPci::input(ram(), irq.clone(), 19, kind), 136)?;
    }
    let display = GpuDisplayConfig {
        width: 64,
        height: 64,
        scanouts: 1,
    };
    check_caps(&VirtioPci::gpu(ram(), irq.clone(), 19, display)?, 16)?;
    let local = LocalDirFsBackend::new(env!("CARGO_MANIFEST_DIR"), true)
        .map_err(|e| VmmError::Device(e.to_string()))?;
    check_caps(
        &VirtioPci::fs(ram(), irq.clone(), 19, local, "audit", 4, None)?,
        40,
    )?;
    check_caps(
        &VirtioPci::console(ram(), irq.clone(), 19, Arc::new(Socket), 8, 80, 25)?,
        12,
    )?;
    check_caps(&VirtioPci::vsock(ram(), irq, 19, Arc::new(Socket))?, 8)
}
