#![allow(dead_code)]

pub mod endpoint_io;
pub mod endpoints;
pub mod fw_trace;
pub mod gpu_mock;
pub mod kernel;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod process_sample;
pub mod q35_devices;
pub mod recorder;
pub mod section;
#[cfg(all(windows, target_arch = "x86_64"))]
pub mod smp_guest;
pub mod smp_rng;
pub mod virgl_rig;
pub mod virtio_io;
pub mod virtio_queue;
pub mod virtio_support;

use fyrun_devices::PciSlot;
use fyrun_machine_x86::{Machine, Topology, X86GuestProfile};
use fyrun_types::{BusAccessResult::Handled, DiskFormat, Gpa};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

pub fn topology(n: u16) -> Topology {
    Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(n).unwrap(),
        4 << 20,
        None,
    )
    .unwrap()
}

pub const BAR: u64 = 0xc000_0000;
pub const NVME: u64 = 0xe005_0000;

pub fn cfg(slot: PciSlot) -> u64 {
    0xe000_0000 + ((slot as u64) << 15)
}

pub fn base(slot: PciSlot) -> u64 {
    BAR + ((slot as u64) << 16)
}

pub fn map(m: &Machine, slot: PciSlot) {
    write(m, cfg(slot) + 16, base(slot) as u32);
    write(m, cfg(slot) + 4, 6);
}

pub fn write(m: &Machine, addr: u64, v: u32) {
    assert_eq!(
        m.bus().mmio_write(Gpa(addr), &v.to_le_bytes()),
        Handled,
        "{addr:#x}"
    );
}
pub fn read(m: &Machine, addr: u64) -> u32 {
    let mut data = [0; 4];
    assert_eq!(
        m.bus().mmio_read(Gpa(addr), &mut data),
        Handled,
        "{addr:#x}"
    );
    u32::from_le_bytes(data)
}
pub struct Disk(pub PathBuf);
impl Drop for Disk {
    fn drop(&mut self) {
        fs::remove_file(&self.0).unwrap()
    }
}
impl Disk {
    pub fn new(qcow: bool) -> Self {
        static ID: AtomicU32 = AtomicU32::new(0);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let (path, mut file) = loop {
            let seq = ID.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("q35-{pid}-{seq}"));
            match fs::File::create_new(&path) {
                Ok(file) => break (path, file),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("failed to create temp disk {}: {err}", path.display()),
            }
        };
        if qcow {
            let mut meta = vec![0; 5 * 4096];
            for (off, word) in [
                (0, 0x5146_49fbu32),
                (4, 3),
                (20, 12),
                (28, 4096),
                (36, 1),
                (44, 4096),
                (52, 12288),
                (56, 1),
                (96, 4),
                (100, 104),
            ] {
                meta[off..off + 4].copy_from_slice(&word.to_be_bytes());
            }
            for (off, ptr) in [
                (4096, (1u64 << 63) | 8192),
                (8192, (1 << 63) | 20480),
                (12288, 16384),
            ] {
                meta[off..off + 8].copy_from_slice(&ptr.to_be_bytes());
            }
            for i in 0..6 {
                meta[16385 + 2 * i] = 1
            }
            file.write_all(&meta).unwrap();
        }
        file.write_all(&[0x5a; 4096]).unwrap();
        Self(path)
    }
    pub fn attach(&self, m: &mut Machine, format: DiskFormat) {
        m.attach_image(PciSlot::NvmeSystem, &self.0, format, 19)
            .unwrap();
        write(m, NVME + 16, BAR as u32);
        write(m, NVME + 4, 6);
        assert_eq!(read(m, BAR + 8), 0x10400);
    }
}
