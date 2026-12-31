use std::sync::{
    Arc, Barrier, Mutex, Weak,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use vmm_contracts::{
    BusAccessResult::*, Gpa, GuestMemory, IoPortHandler, PinnedGuestSlice, VmStateCodec, VmmError,
};
use vmm_devices::pc::{fw_cfg::*, *};

const HIGH: u64 = 1 << 32;
const DATA: u64 = 0x1000;
const DESC: u64 = HIGH + 64;
struct Memory {
    bytes: Mutex<Vec<u8>>,
    max: AtomicUsize,
    block: Option<Barrier>,
    device: Mutex<Weak<FwCfg>>,
}
impl Memory {
    fn new(block: bool) -> Self {
        Self {
            bytes: Mutex::new(vec![0; 65536]),
            max: AtomicUsize::new(0),
            block: block.then(|| Barrier::new(2)),
            device: Mutex::default(),
        }
    }
    fn descriptor(&self, desc: u64, ctl: u32, len: u32, addr: u64) {
        let mut d = ctl.to_be_bytes().to_vec();
        d.extend(len.to_be_bytes());
        d.extend(addr.to_be_bytes());
        self.write_gpa(Gpa(desc), &d).unwrap();
    }
    fn get(&self, addr: u64, n: usize) -> Vec<u8> {
        let mut b = vec![0; n];
        self.read_gpa(Gpa(addr), &mut b).unwrap();
        b
    }
    fn range(&self, addr: Gpa, size: usize) -> Result<std::ops::Range<usize>, VmmError> {
        let start = (addr.0 & !HIGH) as usize;
        if size > 65536 || start > 65536 - size {
            return Err(VmmError::MemoryMap("out of test RAM".into()));
        }
        Ok(start..start + size)
    }
}
impl GuestMemory for Memory {
    fn ram_size(&self) -> u64 {
        65536
    }
    fn read_gpa(&self, gpa: Gpa, dst: &mut [u8]) -> Result<(), VmmError> {
        if gpa.0 == DESC
            && dst.len() == 16
            && let Some(b) = &self.block
        {
            let fw = self.device.lock().unwrap().upgrade().unwrap();
            assert_eq!(fw.io_read(1, &mut [0]), Fault); // reentry must not deadlock
            b.wait();
            b.wait();
        }
        if gpa.0 == 64 && dst.len() == 16 {
            return Err(VmmError::MemoryMap("missing high address".into()));
        }
        let r = self.range(gpa, dst.len())?;
        dst.copy_from_slice(&self.bytes.lock().unwrap()[r]);
        Ok(())
    }
    fn write_gpa(&self, gpa: Gpa, src: &[u8]) -> Result<(), VmmError> {
        let r = self.range(gpa, src.len())?;
        self.max.fetch_max(src.len(), Ordering::Relaxed);
        self.bytes.lock().unwrap()[r].copy_from_slice(src);
        Ok(())
    }
    fn load_u16_atomic(&self, _: Gpa) -> Result<u16, VmmError> {
        Err(VmmError::Unsupported("atomic"))
    }
    fn store_u16_atomic(&self, _: Gpa, _: u16) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("atomic"))
    }
    fn pin_range(&self, _: Gpa, _: usize) -> Result<PinnedGuestSlice, VmmError> {
        Err(VmmError::Unsupported("pin"))
    }
}
fn setup(block: bool) -> (Arc<FwCfg>, Arc<Memory>) {
    let mem = Arc::new(Memory::new(block));
    let mut cat = Catalog::new(&PlatformConfig::default()).unwrap();
    cat.add_file("z", vec![5; 9000], false).unwrap();
    cat.add_file("a", vec![0; 8], true).unwrap();
    let fw = Arc::new(FwCfg::new(cat, mem.clone()));
    *mem.device.lock().unwrap() = Arc::downgrade(&fw);
    (fw, mem)
}
fn select(fw: &FwCfg, sel: u16) {
    assert_eq!(fw.io_write(0, &sel.to_le_bytes()), Handled);
}
fn read(fw: &FwCfg, n: usize) -> Vec<u8> {
    (0..n)
        .map(|_| {
            let mut b = [0];
            assert_eq!(fw.io_read(1, &mut b), Handled);
            b[0]
        })
        .collect()
}
fn transfer(fw: &Arc<FwCfg>, mem: &Memory, ctl: u32, len: u32, addr: u64, err: bool) {
    mem.descriptor(DESC, ctl, len, addr);
    let dma = fw.dma_ports();
    assert_eq!(dma.io_write(0, &1u32.to_be_bytes()), Handled);
    assert_eq!(dma.io_write(4, &64u32.to_be_bytes()), Handled);
    assert_eq!(mem.get(DESC, 4), u32::from(err).to_be_bytes());
}

#[test]
fn pio_and_sorted_directory() {
    let (fw, _) = setup(false);
    let mut sig = [0; 8];
    assert_eq!(fw.dma_ports().io_read(0, &mut sig), Handled);
    assert_eq!(&sig, b"QEMU CFG");
    assert_eq!(read(&fw, 6), b"QEMU\0\0");
    for (sel, num, n) in [
        (0, 0x554d4551u64, 4),
        (1, 3, 4),
        (3, 4 * 1024 * 1024 * 1024, 8),
        (4, 0, 2),
        (5, 4, 2),
        (15, 4, 2),
    ] {
        select(&fw, sel);
        assert_eq!(fw.io_write(1, &[77]), Handled);
        assert_eq!(read(&fw, n), num.to_le_bytes()[..n]);
    }
    select(&fw, 25);
    let dir = read(&fw, 132);
    assert_eq!(&dir[..4], &2u32.to_be_bytes());
    for (i, (size, name)) in [(8u32, b'a'), (9000, b'z')].into_iter().enumerate() {
        let e = &dir[4 + i * 64..4 + (i + 1) * 64];
        assert_eq!(&e[..4], &size.to_be_bytes());
        assert_eq!(&e[4..9], &[0, 32 + i as u8, 0, 0, name]);
        assert!(e[9..].iter().all(|b| *b == 0));
    }
    select(&fw, 0xffff);
    assert_eq!(read(&fw, 2), [0, 0]);
}
#[test]
fn catalog_rejects_bad_names_and_selector_exhaustion() {
    let mut cat = Catalog::new(&PlatformConfig::default()).unwrap();
    for bad in ["", "a\0b", &"x".repeat(56)] {
        assert!(cat.add_file(bad, vec![], false).is_err());
    }
    for i in 32..0x4000 {
        cat.add_file(&i.to_string(), vec![], false).unwrap();
    }
    assert!(cat.add_file("extra", vec![], false).is_err());
    let mut cat = Catalog::new(&PlatformConfig::default()).unwrap();
    cat.add_file("a", vec![], false).unwrap();
    assert!(cat.add_file("a", vec![], true).is_err());
}
#[test]
fn dma_priority_chunking_padding_and_address_latch() {
    let (fw, mem) = setup(false);
    transfer(&fw, &mem, (33 << 16) | 8 | 2 | 16 | 4, 10000, DATA, false);
    assert_eq!(mem.max.load(Ordering::Relaxed), 4096);
    assert_eq!(mem.get(DATA, 9000), vec![5; 9000]);
    assert_eq!(mem.get(DATA + 9000, 1000), vec![0; 1000]);
    mem.descriptor(64, 2, 4, DATA);
    assert_eq!(fw.dma_ports().io_write(4, &64u32.to_be_bytes()), Handled);
    assert_eq!(mem.get(64, 4), 1u32.to_be_bytes());
    assert_eq!(fw.dma_ports().io_write(0, &u64::MAX.to_be_bytes()), Fault);
    assert_eq!(fw.dma_ports().io_write(4, &70000u32.to_be_bytes()), Fault);
    transfer(&fw, &mem, 2, 8, u64::MAX - 3, true);
}
#[test]
fn dma_skip_write_bounds_and_read_only() {
    let (fw, mem) = setup(false);
    mem.write_gpa(Gpa(DATA), b"abcdefghi").unwrap();
    transfer(&fw, &mem, (32 << 16) | 8 | 4, 2, u64::MAX, false);
    transfer(&fw, &mem, 16 | 4, 6, DATA, false);
    select(&fw, 32);
    assert_eq!(read(&fw, 8), b"\0\0abcdef");
    transfer(&fw, &mem, (32 << 16) | 8 | 16, 9, DATA, true);
    select(&fw, 32);
    assert_eq!(read(&fw, 8), b"\0\0abcdef");
    transfer(&fw, &mem, 8 | 16, 1, DATA, true);
    assert_eq!(read(&fw, 4), b"QEMU");
    transfer(&fw, &mem, 16, 1, DATA, true);
    transfer(&fw, &mem, (32 << 16) | 8 | 16, 1, 99999, true);
}
#[test]
fn migration_restores_writable_files_offset_and_high_latch() {
    let (fw, mem) = setup(false);
    mem.write_gpa(Gpa(DATA), b"abc").unwrap();
    transfer(&fw, &mem, (32 << 16) | 8 | 16, 3, DATA, false);
    select(&fw, 32);
    assert_eq!(read(&fw, 1), b"a");
    assert_eq!(fw.dma_ports().io_write(0, &1u32.to_be_bytes()), Handled);
    fw.quiesce().unwrap();
    let mut bytes = vec![];
    fw.save_to(&mut bytes).unwrap();
    let (next, ram) = setup(false);
    next.quiesce().unwrap();
    assert!(next.load_from(1, &mut &bytes[..bytes.len() - 1]).is_err());
    let mut unchanged = vec![];
    next.save_to(&mut unchanged).unwrap();
    assert_eq!(unchanged[0..10], [0; 10]);
    next.load_from(1, &mut &bytes[..]).unwrap();
    next.resume().unwrap();
    ram.descriptor(DESC, 2, 2, DATA);
    assert_eq!(next.dma_ports().io_write(4, &64u32.to_be_bytes()), Handled);
    assert_eq!(ram.get(DATA, 2), b"bc");
}
#[test]
fn quiesce_drains_memory_callback_before_snapshot() {
    let (fw, mem) = setup(true);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| transfer(&fw, &mem, 8 | 2, 4, DATA, false));
        let barrier = mem.block.as_ref().unwrap();
        barrier.wait();
        scope.spawn(|| {
            fw.quiesce().unwrap();
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(20))
                .is_err()
        );
        barrier.wait();
        rx.recv().unwrap();
    });
    assert_eq!(fw.io_read(1, &mut [0]), Fault);
    assert_eq!(mem.get(DATA, 4), b"QEMU");
}
fn e820(catalog: &Catalog) -> Vec<(u64, u64, u32)> {
    let entries = catalog.file("etc/e820").unwrap();
    assert_eq!(entries.len() % 20, 0);
    entries
        .as_chunks::<20>()
        .0
        .iter()
        .map(|b| {
            (
                u64::from_le_bytes(b[..8].try_into().unwrap()),
                u64::from_le_bytes(b[8..16].try_into().unwrap()),
                u32::from_le_bytes(b[16..].try_into().unwrap()),
            )
        })
        .collect()
}

#[test]
fn ovmf_default_e820_and_no_empty_aperture_hint() {
    let mut c = PlatformConfig::default();
    let expected = [
        (0, 1 << 30, 1),
        (0xe000_0000, 1 << 28, 2),
        (1 << 32, 3 << 30, 1),
    ];
    let default = build_firmware_tables(&c).unwrap();
    assert_eq!(default.catalog.file("etc/reserved-memory-end"), None);
    assert_eq!(e820(&default.catalog), expected);

    c.hpet = Some(Hpet {
        base: 0xfed0_0000,
        block_id: 0x8086_a201,
        min_tick: 128,
    });
    let with_hpet = build_firmware_tables(&c).unwrap();
    assert!(with_hpet.catalog.file("etc/reserved-memory-end").is_none());
    assert_eq!(e820(&with_hpet.catalog), expected);
    for base in [
        0xfec0_0000,
        0xfee0_0000,
        0xfed0_0000,
        default.layout.vars_start,
        default.layout.code_start,
    ] {
        c.shared_pool = Some(Window { base, size: 4096 });
        assert!(layout::build(&c).is_err(), "overlap at {base:#x}");
    }
}

#[test]
fn reserved_end_covers_high_ram_and_rounds_up_without_overflow() {
    let mut c = PlatformConfig {
        reserved_end: 1,
        ..Default::default()
    };
    let check = |config: &PlatformConfig, expected: u64| {
        let tables = build_firmware_tables(config).unwrap();
        assert_eq!(tables.layout.reserved_end, expected);
        assert_eq!(
            tables.catalog.file("etc/reserved-memory-end").unwrap(),
            expected.to_le_bytes()
        );
    };
    check(&c, 7 << 30);
    c.ram_bytes = 1 << 30;
    check(&c, 4 << 30);
    c.ram_bytes = 4 << 30;
    c.reserved_end = 0;
    c.shared_pool = Some(Window {
        base: 0xf000_0000,
        size: 4096,
    });
    check(&c, 7 << 30);
    c.memory.high_ram_base = 8 << 30;
    c.ram_bytes += 1 << 20;
    check(&c, 12 << 30);
    c.shared_pool = Some(Window {
        base: 12 << 30,
        size: 4096,
    });
    check(&c, 13 << 30);
    c.reserved_end = (14 << 30) + 1;
    check(&c, 15 << 30);
    c.reserved_end = u64::MAX;
    assert!(build_firmware_tables(&c).is_err());
}

#[test]
fn firmware_layout_e820_pool_and_flash() {
    let c = PlatformConfig {
        shared_pool: Some(Window {
            base: 8 << 30,
            size: 1 << 30,
        }),
        reserved_end: 7 << 30,
        ..Default::default()
    };
    let tables = build_firmware_tables(&c).unwrap();
    assert_eq!(
        tables.catalog.file("etc/reserved-memory-end").unwrap(),
        (9u64 << 30).to_le_bytes()
    );
    let spans = e820(&tables.catalog);
    assert!(spans.contains(&(0, 1 << 30, 1)));
    assert!(spans.contains(&(1 << 32, 3 << 30, 1)));
    assert!(spans.contains(&(0xe0000000, 1 << 28, 2)));
    assert!(spans.contains(&(8 << 30, 1 << 30, 2)));
    assert_eq!(tables.layout.code_start + c.code_len, 1 << 32);
    assert_eq!(
        tables.layout.vars_start + c.vars_len,
        tables.layout.code_start
    );
    let mut c = c;
    c.reserved_end = 10 << 30;
    assert_eq!(layout::build(&c).unwrap().reserved_end, 10 << 30);
    c.mmio64 = c.shared_pool;
    assert!(layout::build(&c).is_err());
    c.mmio64 = None;
    c.vars_len = 1 << 32;
    assert!(layout::build(&c).is_err());
}
