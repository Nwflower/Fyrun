use fyrun_devices::{
    PciSlot,
    pc::routing::slot_gsi,
    usb::XhciController,
    virtio::{NetBackend, SendOutcome},
};
use fyrun_machine_x86::Machine;
use fyrun_types::{
    AudioBackend, AudioDirection, AudioFormat, BlockBackend, BlockCaps, BusAccessResult,
    DiskFormat, DiskLayerBinding, Gpa, VmmError,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

type Result<T> = std::result::Result<T, VmmError>;
pub const DEVICES: [(PciSlot, u32, u32, u64); 6] = [
    (PciSlot::VirtioNet, 0x1041_1af4, 0x020000, 0x8000),
    (PciSlot::Xhci, 0x000d_1b36, 0x0c0330, 0x4000),
    (PciSlot::VirtioBlk, 0x1042_1af4, 0x010000, 0x8000),
    (PciSlot::VirtioSoundOut, 0x1059_1af4, 0x040100, 0x8000),
    (PciSlot::VirtioSoundIn, 0x1059_1af4, 0x040100, 0x8000),
    (PciSlot::NvmeSystem, 0x0010_1b36, 0x010802, 0x4000),
];
pub fn cfg(slot: PciSlot) -> u64 {
    0xe000_0000 + ((slot as u64) << 15)
}
pub fn reg(m: &Machine, gpa: u64) -> u32 {
    let mut buf = [0; 4];
    assert_eq!(
        m.bus().mmio_read(Gpa(gpa), &mut buf),
        BusAccessResult::Handled,
        "{gpa:#x}"
    );
    u32::from_le_bytes(buf)
}
pub fn attach(m: &mut Machine, disk: Arc<dyn BlockBackend>, net: Arc<Nic>) -> Arc<XhciController> {
    let slot = PciSlot::NvmeSystem;
    m.attach_nvme(slot, disk, slot_gsi(slot, 0).unwrap())
        .unwrap();
    let xhci = m.attach_xhci().unwrap();
    m.attach_virtio_net(net, [2, 0, 0, 0, 0, 1]).unwrap();
    m.attach_virtio_blk(Arc::new(RamDisk::default()), *b"FyRun-test-000000001")
        .unwrap();
    for dir in [AudioDirection::Output, AudioDirection::Input] {
        m.attach_virtio_sound(Arc::new(Audio(dir))).unwrap();
    }
    xhci
}

#[derive(Default)]
pub struct Nic {
    pub frames: Mutex<Vec<Vec<u8>>>,
    pub fail_mac: AtomicBool,
}
impl NetBackend for Nic {
    fn send(&self, frame: &[u8]) -> Result<SendOutcome> {
        self.frames.lock().unwrap().push(frame.to_vec());
        Ok(SendOutcome::Sent)
    }
    fn receive(&self) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn link_up(&self) -> Result<bool> {
        Ok(false)
    }
    fn set_mac(&self, _: [u8; 6]) -> Result<()> {
        if self.fail_mac.swap(false, Ordering::SeqCst) {
            return Err(VmmError::Device("injected net resume failure".into()));
        }
        Ok(())
    }
}
struct Audio(AudioDirection);
impl AudioBackend for Audio {
    fn direction(&self) -> AudioDirection {
        self.0
    }
    fn open_stream(&self, _: AudioFormat) -> Result<()> {
        Ok(())
    }
    fn close_stream(&self) -> Result<()> {
        Ok(())
    }
    fn read_frames(&self, _: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_frames(&self, _: &[u8]) -> Result<usize> {
        Ok(0)
    }
}
const SIZE: usize = 8 << 20;
pub struct RamDisk {
    data: Mutex<Vec<u8>>,
    write_gen: AtomicU64,
}
impl Default for RamDisk {
    fn default() -> Self {
        Self {
            data: Mutex::new(vec![0; SIZE]),
            write_gen: AtomicU64::new(0),
        }
    }
}
impl BlockBackend for RamDisk {
    fn caps(&self) -> BlockCaps {
        BlockCaps {
            format: DiskFormat::RawSparse,
            capacity_bytes: SIZE as u64,
            sector_size: 512,
            read_only: false,
            supports_flush: true,
            supports_trim: false,
        }
    }
    fn read_at(&self, off: u64, dst: &mut [u8]) -> Result<()> {
        dst.copy_from_slice(&self.data.lock().unwrap()[off as usize..][..dst.len()]);
        Ok(())
    }
    fn write_at(&self, off: u64, src: &[u8]) -> Result<()> {
        self.write_gen.fetch_add(1, Ordering::Release);
        self.data.lock().unwrap()[off as usize..][..src.len()].copy_from_slice(src);
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        Ok(())
    }
    fn discard(&self, _: u64, _: u64) -> Result<()> {
        Err(VmmError::Unsupported("test disk trim"))
    }
    fn snapshot_binding(&self) -> Result<Option<Vec<DiskLayerBinding>>> {
        Ok(Some(vec![DiskLayerBinding {
            format: DiskFormat::RawSparse,
            file_identity: (u64::MAX, 0),
            physical_bytes: SIZE as u64,
            modified_secs: self.write_gen.load(Ordering::Acquire) as i64,
            modified_nanos: 0,
        }]))
    }
}
