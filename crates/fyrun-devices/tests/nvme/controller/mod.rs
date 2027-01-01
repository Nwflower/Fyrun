use fyrun_devices::nvme::{NVME_BAR0_SIZE, NvmeController, NvmePciConfig};
use fyrun_memory::GuestMemoryManager;
use fyrun_storage::{Qcow2ReadBackend, RawImageBackend};
use fyrun_types::{
    BlockBackend, BlockCaps,
    BusAccessResult::{Fault, Handled, Unmapped},
    DiskFormat, Gpa, GuestMemory, IrqSink, MemoryLayout, MmioHandler, MsiMessage, VmmError,
};
use std::{
    fs::{self, File},
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

const CC: u32 = 0x0046_0001;
const SQ: [u32; 2] = [0x1000, 0x3000];
const CQ: [u32; 2] = [0x2000, 0x4000];
const DEPTH: u32 = 4;
const DISK_SIZE: usize = 256 * 1024;

mod images;
use images::{pattern, qcow};

struct Image(PathBuf);
impl Drop for Image {
    fn drop(&mut self) {
        fs::remove_file(&self.0).unwrap();
    }
}

#[derive(Default)]
struct Line(AtomicBool, AtomicBool);
impl IrqSink for Line {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<(), VmmError> {
        assert_eq!(gsi, 19);
        if self.1.swap(false, Ordering::SeqCst) {
            return Err(VmmError::Device("injected IRQ failure".into()));
        }
        assert_ne!(self.0.swap(high, Ordering::SeqCst), high);
        Ok(())
    }
    fn signal_msi(&self, _: MsiMessage) -> Result<(), VmmError> {
        panic!("INTx device")
    }
}

type Sqe = [u32; 16];

fn command(op: u32, ns: u32, ptr: u32, cdw10: u32, cdw11: u32) -> Sqe {
    let mut sqe = [0; 16];
    sqe[0] = op;
    sqe[1] = ns;
    sqe[6] = ptr;
    sqe[10] = cdw10;
    sqe[11] = cdw11;
    sqe
}

struct Guest {
    dev: NvmeController,
    mem: Arc<GuestMemoryManager>,
    irq: Arc<Line>,
    submitted: [u32; 2],
    consumed: [u32; 2],
    _image: Option<Image>,
}

impl Guest {
    fn new(is_qcow: bool) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!(
            "nvme-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = File::create_new(&path).unwrap();
        let image = Image(path);
        let bytes = if is_qcow { qcow() } else { pattern() };
        file.write_all(&bytes).unwrap();
        drop(file);
        let block: Arc<dyn BlockBackend> = if is_qcow {
            Arc::new(Qcow2ReadBackend::open_read_only(&image.0).unwrap())
        } else {
            Arc::new(RawImageBackend::open_read_only(&image.0, 512).unwrap())
        };
        Self::with_backend(block, Some(image))
    }

    fn with_backend(block: Arc<dyn BlockBackend>, image: Option<Image>) -> Self {
        let mem =
            Arc::new(GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 1 << 20).unwrap());
        let irq = Arc::new(Line::default());
        let dev = NvmeController::new(mem.clone(), block, irq.clone(), 19).unwrap();
        assert_eq!(dev.mmio_read(0, &mut [0; 4]), Unmapped);
        dev.config_write(4, 2, 6).unwrap();
        let g = Self {
            dev,
            mem,
            irq,
            submitted: [0; 2],
            consumed: [0; 2],
            _image: image,
        };
        g.write(0x24, 0x0003_0003);
        g.write(0x28, SQ[0]);
        g.write(0x2c, 0);
        assert_eq!(
            g.dev.mmio_write(0x30, &u64::from(CQ[0]).to_le_bytes()),
            Handled
        );
        g.write(0x14, CC);
        assert_eq!(g.read(0x1c), 1);
        g
    }

    fn write(&self, offset: u64, val: u32) {
        assert_eq!(self.dev.mmio_write(offset, &val.to_le_bytes()), Handled);
    }

    fn read(&self, offset: u64) -> u32 {
        let mut buf = [0; 4];
        assert_eq!(self.dev.mmio_read(offset, &mut buf), Handled);
        u32::from_le_bytes(buf)
    }

    fn bytes(&self, addr: u32, len: usize) -> Vec<u8> {
        let mut buf = vec![0; len];
        self.mem.read_gpa(Gpa(addr.into()), &mut buf).unwrap();
        buf
    }

    fn pending(&self) -> bool {
        self.irq.0.load(Ordering::SeqCst)
    }

    fn submit(&mut self, q: usize, mut cmd: Sqe) {
        let index = self.submitted[q] % DEPTH;
        self.submitted[q] += 1;
        cmd[0] |= self.submitted[q] << 16;
        let raw = cmd.map(u32::to_le_bytes);
        self.mem
            .write_gpa(Gpa((SQ[q] + 64 * index).into()), raw.as_flattened())
            .unwrap();
        self.write(0x1000 + 8 * q as u64, self.submitted[q] % DEPTH);
    }

    fn reap(&mut self, q: usize, cid: u32, status: u32) -> u32 {
        let pos = self.consumed[q];
        let raw = self.bytes(CQ[q] + (pos % DEPTH) * 16, 16);
        let words: Vec<_> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect();
        let phase = 1 ^ ((pos / DEPTH) & 1);
        assert_eq!(words[3] >> 16, (status << 1) | phase);
        assert_eq!(words[3] & 0xffff, cid);
        assert_eq!(words[2], ((q as u32) << 16) | (cid % DEPTH));
        self.consumed[q] += 1;
        self.write(0x1004 + 8 * q as u64, self.consumed[q] % DEPTH);
        words[0]
    }

    fn run(&mut self, q: usize, cmd: Sqe, status: u32) -> u32 {
        self.submit(q, cmd);
        assert!(self.pending());
        let result = self.reap(q, self.submitted[q], status);
        assert!(!self.pending());
        result
    }

    fn create_io(&mut self) {
        self.run(0, command(5, 0, CQ[1], 0x30001, 3), 0);
        self.run(0, command(1, 0, SQ[1], 0x30001, 0x10001), 0);
    }
}

#[test]
fn pci_bar_probe_relocation_and_command_bits() {
    let mut pci = NvmePciConfig::new();
    assert_eq!(pci.config_read(0, 4), 0x0010_1b36);
    assert_eq!(pci.config_read(8, 4) >> 8, 0x010802);
    assert_eq!(pci.config_read(6, 2), 0x10);
    assert_eq!(pci.config_read(0x34, 1), 0x40);
    assert_eq!(pci.config_read(0x40, 1), 0x10);
    assert_eq!(pci.config_read(0x3d, 1), 1);
    pci.config_write(0x10, 4, u32::MAX);
    pci.config_write(0x14, 4, u32::MAX);
    assert_eq!(pci.config_read(0x10, 4), 0xffff_c004);
    assert_eq!(pci.config_read(0x14, 4), u32::MAX);
    assert_eq!(NVME_BAR0_SIZE, 16384);
    pci.config_write(0x10, 4, 0xc001_5fff);
    pci.config_write(0x14, 4, 3);
    assert_eq!(pci.bar0_gpa(), 0x3_c001_4000);
    pci.config_write(4, 1, 6);
    pci.config_write(5, 1, 4);
    assert!(pci.mem_space_enabled() && pci.bus_master_enabled() && pci.intx_disabled());
}

#[test]
fn identify_features_and_queue_lifecycle() {
    let mut g = Guest::new(false);
    let mut cap = [0; 8];
    assert_eq!(g.dev.mmio_read(0, &mut cap), Handled);
    assert_eq!(u64::from_le_bytes(cap), 0x20_1401_003f);
    assert_eq!(g.read(8), 0x10400);
    let mut identify = |ns, cns| {
        g.run(0, command(6, ns, 0x5000, cns, 0), 0);
        g.bytes(0x5000, 4096)
    };
    let c = identify(0, 1);
    assert_eq!(&c[..4], &[0x36, 0x1b, 0x36, 0x1b]);
    assert_eq!(&c[77..84], &[5, 1, 0, 0, 4, 1, 0]);
    assert_eq!(&c[258..260], &[3, 3]);
    assert_eq!(&c[512..520], &[0x66, 0x44, 0, 0, 1, 0, 0, 0]);
    assert!(c[768..].starts_with(b"nqn.2026-12.io.reims:nvme0\0"));
    let n = identify(1, 0);
    assert_eq!(&n[..24], &512u64.to_le_bytes().repeat(3));
    assert_eq!((n[26], n[99], n[130]), (0, 1, 9));
    assert_eq!(&identify(0, 2)[..8], &1u64.to_le_bytes());
    assert_eq!(identify(1, 2), vec![0; 4096]);
    let ids = identify(1, 3);
    assert_eq!(&ids[..4], &[3, 16, 0, 0]);
    assert_eq!(ids[10] >> 4, 4);
    assert_eq!(c[525], 0);
    g.run(0, command(9, 0, 0, 6, 1), 2);
    g.run(0, command(10, 0, 0, 6, 0), 2);
    for fid in [1, 7, 8, 11] {
        assert_eq!(g.run(0, command(9, 0, 0, fid, 1), 0), u32::from(fid == 7));
        assert_eq!(g.run(0, command(10, 0, 0, fid, 0), 0), 1);
    }
    g.run(0, command(1, 0, SQ[1], 0x30001, 0x10001), 0x100);
    g.run(0, command(5, 0, CQ[1], 0x30002, 3), 0x101);
    g.run(0, command(5, 0, CQ[1], 0x30001, 2), 2);
    g.run(0, command(5, 0, CQ[1], 0x30001, 0x10003), 0x108);
    g.run(0, command(5, 0, CQ[1], 0x400001, 3), 0x102);
    g.create_io();
    g.run(0, command(5, 0, CQ[1], 0x30001, 3), 0x101);
    g.run(0, command(1, 0, SQ[1], 0x30001, 0x10001), 0x101);
    g.run(0, command(4, 0, 0, 1, 0), 0x10c);
    g.run(0, command(0, 0, 0, 1, 0), 0);
    g.run(0, command(4, 0, 0, 1, 0), 0);
    g.run(0, command(4, 0, 0, 1, 0), 0x101);
}

fn scatter_reads(qcow: bool) {
    let mut g = Guest::new(qcow);
    g.create_io();
    let disk = pattern();
    for (first, second, count, slba) in [
        (0x11043, 0, 1, 511),
        (0x12f00, 0x15000, 2, 3),
        (0x16000, 0x8000, 64, 7),
        (0x17000, 0x9ff0, 64, 11),
        (0x18300, 0x9ff0, 256, 100),
    ] {
        let mut read = command(2, 1, first, slba, 0);
        read[8] = second;
        read[12] = count - 1;
        let len = count as usize * 512;
        let first_len = len.min(4096 - (first as usize % 4096));
        let mut pages = vec![(first, first_len)];
        let mut rest = len - first_len;
        let mut list = second;
        while rest > 0 {
            let address = if len - first_len <= 4096 {
                second
            } else {
                if list % 4096 == 4088 && rest > 4096 {
                    g.mem
                        .write_gpa(Gpa(list.into()), &0xa000u64.to_le_bytes())
                        .unwrap();
                    list = 0xa000;
                }
                let target = 0x20000 + pages.len() as u32 * 8192;
                g.mem
                    .write_gpa(Gpa(list.into()), &u64::from(target).to_le_bytes())
                    .unwrap();
                list += 8;
                target
            };
            pages.push((address, rest.min(4096)));
            rest = rest.saturating_sub(4096);
        }
        g.run(1, read, 0);
        let got: Vec<_> = pages.into_iter().flat_map(|(p, n)| g.bytes(p, n)).collect();
        let start = slba as usize * 512;
        assert_eq!(got, disk[start..start + len]);
    }
    g.run(1, command(0, 1, 0, 0, 0), 0);
    g.run(1, command(1, 1, 0, 0, 0), 0x182);
}

#[test]
fn raw_prp_reads() {
    scatter_reads(false);
}
#[test]
fn qcow_prp_reads() {
    scatter_reads(true);
}

#[test]
fn interrupt_mask_shared_level_bus_master_and_shutdown() {
    let mut g = Guest::new(false);
    g.create_io();
    g.dev.config_write(4, 2, 2).unwrap();
    g.submit(1, command(0, 1, 0, 0, 0));
    assert!(!g.pending());
    g.dev.config_write(4, 2, 6).unwrap();
    assert!(g.pending());
    g.write(0x0c, 1);
    assert_eq!(g.read(0x10), 1);
    assert!(!g.pending());
    g.write(0x10, 1);
    assert!(g.pending());
    g.dev.config_write(5, 1, 4).unwrap();
    assert!(!g.pending());
    assert_eq!(g.dev.config_read(6, 2).unwrap(), 0x18);
    g.dev.config_write(5, 1, 0).unwrap();
    assert!(g.pending());
    g.submit(0, command(10, 0, 0, 7, 0));
    g.reap(1, 1, 0);
    assert!(g.pending());
    g.reap(0, 3, 0);
    assert!(!g.pending());
    g.submit(1, command(0, 1, 0, 0, 0));
    assert!(g.pending());
    g.write(0x14, CC | (1 << 14));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while g.read(0x1c) == 5 && std::time::Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(g.read(0x1c), 9);
    g.write(0x14, 0);
    assert_eq!(g.read(0x1c), 0);
    assert!(!g.pending());
    g.write(0x14, CC);
    assert_eq!(g.read(0x1c), 1);
    assert_eq!(g.dev.mmio_write(0x1008, &1u32.to_le_bytes()), Fault);
}

#[test]
fn full_cq_resumes_on_ack_and_wraps_phase() {
    let mut g = Guest::new(false);
    g.create_io();
    for _ in 0..6 {
        g.submit(1, command(0, 1, 0, 0, 0));
    }
    assert_eq!(g.bytes(CQ[1] + 48, 16), [0; 16]);
    for cid in 1..=6 {
        g.reap(1, cid, 0);
        assert_eq!(g.pending(), cid < 6);
    }
    for _ in 0..8 {
        g.run(1, command(0, 1, 0, 0, 0), 0);
    }
}

#[test]
fn aer_limit_reset_and_command_errors() {
    let mut g = Guest::new(false);
    for _ in 0..4 {
        g.submit(0, command(12, 0, 0, 0, 0));
        assert!(!g.pending());
    }
    g.run(0, command(12, 0, 0, 0, 0), 0x105);
    g.write(0x14, 0);
    g.write(0x14, CC);
    g.submitted[0] = 0;
    g.consumed[0] = 0;
    g.run(0, command(0xff, 0, 0, 0, 0), 1);
    g.run(0, command(6, 2, 0, 0, 0), 0xb);
    g.create_io();
    g.run(1, command(2, 1, 0, 512, 0), 0x80);
    g.run(1, command(2, 1, 0, u32::MAX, u32::MAX), 0x80);
    g.run(1, command(2, 2, 0, 0, 0), 0xb);
    g.run(1, command(0xff, 1, 0, 0, 0), 1);
    g.run(1, command(2, 1, 0x100000, 0, 0), 4);
    let mut large = command(2, 1, 0x5000, 0, 0);
    large[12] = 256;
    g.run(1, large, 2);
}

#[test]
fn split_registers_validation_and_dma_faults() {
    let g = Guest::new(false);
    g.write(0x14, 0);
    g.write(0x28, 0x1001);
    g.write(0x14, CC);
    assert_eq!(g.read(0x1c), 2);
    g.write(0x14, 0);
    g.write(0x2c, 1);
    g.write(0x28, SQ[0]);
    assert_eq!((g.read(0x28), g.read(0x2c)), (SQ[0], 1));
    g.write(0x14, CC);
    assert_eq!(g.dev.mmio_write(0x1000, &1u32.to_le_bytes()), Fault);
    assert_ne!(g.read(0x1c) & 2, 0);
    assert_eq!(g.dev.mmio_read(3, &mut [0; 4]), Fault);
    assert_eq!(g.dev.mmio_read(0x4000, &mut [0; 4]), Unmapped);
}

#[test]
fn irq_fault_retries_level_without_replaying_command() {
    let g = Guest::new(false);
    let invalid = 0x0000_0001_0000_0001u64.to_le_bytes();
    assert_eq!(g.dev.mmio_write(0x1000, &invalid), Fault);
    g.write(0x0c, 0);
    assert!(!g.pending());
    g.irq.1.store(true, Ordering::SeqCst);
    assert_eq!(g.dev.mmio_write(0x1000, &1u32.to_le_bytes()), Fault);
    assert!(!g.pending());
    g.write(0x1000, 1);
    assert!(g.pending());
    assert_eq!(g.bytes(CQ[0] + 14, 2), [3, 2]); // QID invalid, phase 1
    g.write(0x1004, 1);
    assert!(!g.pending());
}

mod writable;
