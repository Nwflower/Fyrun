//! Exercise both board-wired PCI functions through real split rings and RAW files.

use crate::common::{RAM_BASE, read_bytes, read_u16, read_u32};
use fyrun_devices::virtio::{DEVICE, NOTIFY, VERSION_1, VirtioPci};
use fyrun_machine_arm64::platform::{Arm64Machine, Arm64MachineBackends, Arm64MachineConfig};
use fyrun_storage::RawImageBackend;
use fyrun_types::{
    BlockBackend, BlockCaps, BusAccessResult::Handled, Gpa, GuestMemory, MmioHandler, VmStateCodec,
    VmmError,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

const RO: u64 = 1 << 5;
const BLK_SIZE: u64 = 1 << 6;
const FLUSH: u64 = 1 << 9;
const BARRIER: u32 = 0x10000;
const SECTOR: u64 = 24;
const LEN: usize = 3 * 4096;
const CAPACITY: u64 = 64 * 1024;

struct Image(PathBuf);

impl Image {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("j23-{}-{name}.raw", std::process::id()));
        fs::File::create_new(&path)
            .unwrap()
            .set_len(CAPACITY)
            .unwrap();
        Self(path)
    }

    fn open(&self, sector: u32, ro: bool) -> Arc<Disk> {
        let raw = if ro {
            RawImageBackend::open_read_only(&self.0, sector)
        } else {
            RawImageBackend::open_read_write(&self.0, sector)
        };
        Arc::new(Disk {
            raw: raw.unwrap(),
            writes: AtomicUsize::new(0),
            flushes: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
        })
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        fs::remove_file(&self.0).unwrap();
    }
}

struct Disk {
    raw: RawImageBackend,
    writes: AtomicUsize,
    flushes: AtomicUsize,
    fail: AtomicBool,
}

impl BlockBackend for Disk {
    fn caps(&self) -> BlockCaps {
        self.raw.caps()
    }
    fn read_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), VmmError> {
        self.raw.read_at(offset, dst)
    }
    fn write_at(&self, offset: u64, src: &[u8]) -> Result<(), VmmError> {
        self.writes.fetch_add(1, SeqCst);
        self.raw.write_at(offset, src)
    }
    fn flush(&self) -> Result<(), VmmError> {
        self.flushes.fetch_add(1, SeqCst);
        if self.fail.load(SeqCst) {
            return Err(VmmError::Storage("injected flush failure".into()));
        }
        self.raw.flush()
    }
    fn discard(&self, offset: u64, len: u64) -> Result<(), VmmError> {
        self.raw.discard(offset, len)
    }
}

fn machine(root: &Arc<Disk>, aux: &Arc<Disk>) -> Arm64Machine {
    Arm64Machine::new_with_backends(
        Arm64MachineConfig::vmapple(8 << 20),
        Arm64MachineBackends {
            virtio_blk_disk: Some(root.clone()),
            vmapple_aux_disk: Some(aux.clone()),
            ..Default::default()
        },
    )
    .unwrap()
}

struct Queue<'a> {
    m: &'a Arm64Machine,
    dev: &'a VirtioPci,
    base: u64,
}

impl<'a> Queue<'a> {
    fn start(m: &'a Arm64Machine, role: u64, caps: BlockCaps, flush: bool) -> Self {
        let dev = match role {
            1 => &m.devices().virtio_blk,
            2 => m.vmapple().unwrap().aux_blk.as_ref().unwrap(),
            _ => panic!("invalid role"),
        };
        let base = RAM_BASE + role * 0x20000;
        let read = |addr, n| {
            let mut bytes = [0; 8];
            assert_eq!(dev.mmio_read(addr, &mut bytes[..n]), Handled);
            u64::from_le_bytes(bytes)
        };
        let write = |addr, n, value: u64| {
            assert_eq!(dev.mmio_write(addr, &value.to_le_bytes()[..n]), Handled)
        };
        assert_eq!(dev.config_read(0, 4).unwrap(), 0x1a00_106b);
        assert_eq!(dev.config_read(0xae, 1).unwrap(), 1);
        dev.config_write(4, 2, 6).unwrap();
        assert_eq!(read(DEVICE + 60, 4), role);
        assert_eq!(read(DEVICE, 8), CAPACITY / 512);
        assert_eq!(read(DEVICE + 20, 4), u64::from(caps.sector_size));
        let offered = read(4, 4);
        assert_eq!(offered & RO != 0, caps.read_only);
        assert_eq!(offered & (FLUSH | BLK_SIZE), FLUSH | BLK_SIZE);
        let features = VERSION_1 | (offered & (RO | BLK_SIZE)) | if flush { FLUSH } else { 0 };
        write(20, 1, 3);
        for page in 0..2 {
            write(8, 4, page);
            write(12, 4, features >> (32 * page));
        }
        write(20, 1, 11);
        write(24, 2, 8);
        write(32, 8, base);
        write(40, 8, base + 0x400);
        write(48, 8, base + 0x800);
        write(28, 2, 1);
        write(20, 1, 15);
        assert_eq!(read(20, 1), 15);
        Self { m, dev, base }
    }

    fn submit(&self, op: u32, sector: u64, data: &[u8], output: usize) -> Vec<u8> {
        let mem = self.m.memory();
        let put = |a, b: &[u8]| mem.write_gpa(Gpa(a), b).unwrap();
        let mut input = op.to_le_bytes().to_vec();
        input.extend([0; 4]);
        input.extend(sector.to_le_bytes());
        input.extend(data);
        let b = self.base;
        let (avail, used, src, dst) = (b + 0x400, b + 0x800, b + 0x1000, b + 0x10000);
        put(src, &input);
        put(dst, &vec![0xff; output + 1]);
        for (desc, addr, len, flags) in [
            (b, src, input.len(), 0x10001u32),
            (b + 16, dst, output + 1, 2),
        ] {
            put(desc, &addr.to_le_bytes());
            put(desc + 8, &(len as u32).to_le_bytes());
            put(desc + 12, &flags.to_le_bytes());
        }
        let index = read_u16(mem, used + 2);
        let slot = u64::from(index % 8);
        put(avail + 4 + 2 * slot, &0u16.to_le_bytes());
        put(avail + 2, &(index + 1).to_le_bytes());
        assert_eq!(self.dev.mmio_write(NOTIFY, &[0, 0]), Handled);
        assert_eq!(read_u16(mem, used + 2), index + 1);
        assert_eq!(read_u32(mem, used + 8 + 8 * slot) as usize, output + 1);
        read_bytes(mem, dst, output + 1)
    }
}

fn payload(tag: u8) -> Vec<u8> {
    (0..LEN).map(|i| (i as u8) ^ (i >> 8) as u8 ^ tag).collect()
}

#[test]
fn both_roles_persist_across_board_and_file_reopen() {
    let images = [Image::new("root"), Image::new("aux")];
    let open = || [images[0].open(512, false), images[1].open(4096, false)];
    {
        let disks = open();
        let m = machine(&disks[0], &disks[1]);
        for (role, disk) in [1, 2].into_iter().zip(&disks) {
            let q = Queue::start(&m, role, disk.caps(), true);
            assert_eq!(q.submit(1, SECTOR, &payload(role as u8), 0), [0]);
            assert_eq!(disk.flushes.load(SeqCst), 0);
            assert_eq!(q.submit(4, 0, &[], 0), [0]);
            assert_eq!(disk.flushes.load(SeqCst), 1);
            assert_eq!(q.submit(BARRIER, 0, &[], 0), [0]);
            assert_eq!(disk.flushes.load(SeqCst), 2);
        }
        drop(m);
        for disk in &disks {
            assert_eq!(disk.flushes.load(SeqCst), 3);
            assert_eq!(Arc::strong_count(disk), 1);
        }
    }
    let disks = open();
    let m = machine(&disks[0], &disks[1]);
    for (role, (image, disk)) in [1, 2].into_iter().zip(images.iter().zip(&disks)) {
        let mut expected = payload(role as u8);
        let mut host = vec![0; CAPACITY as usize];
        let offset = SECTOR as usize * 512;
        host[offset..offset + LEN].copy_from_slice(&expected);
        assert_eq!(fs::read(&image.0).unwrap(), host);
        let q = Queue::start(&m, role, disk.caps(), true);
        expected.push(0);
        assert_eq!(q.submit(0, SECTOR, &[], LEN), expected);
    }
}

#[test]
fn readonly_and_out_of_range_writes_never_reach_media() {
    let root = Image::new("readonly");
    let aux = Image::new("aligned");
    fs::write(&root.0, vec![0xa5; CAPACITY as usize]).unwrap();
    let ro = root.open(512, true);
    let rw = aux.open(4096, false);
    let m = machine(&ro, &rw);
    let first = Queue::start(&m, 1, ro.caps(), true);
    let second = Queue::start(&m, 2, rw.caps(), true);
    assert_eq!(first.submit(1, SECTOR, &payload(1), 0), [1]);
    for sector in [1, CAPACITY / 512 - 8, u64::MAX] {
        assert_eq!(second.submit(1, sector, &payload(2), 0), [1]);
    }
    assert_eq!(second.submit(1, SECTOR, &[7; 512], 0), [1]);
    drop(m);
    assert_eq!(ro.writes.load(SeqCst), 0);
    assert_eq!(rw.writes.load(SeqCst), 0);
    assert_eq!(ro.flushes.load(SeqCst), 0);
    assert_eq!(fs::read(&root.0).unwrap(), vec![0xa5; CAPACITY as usize]);
    assert_eq!(fs::read(&aux.0).unwrap(), vec![0; CAPACITY as usize]);
}

#[test]
fn fences_propagate_errors_and_shutdown_attempts_both_disks() {
    let root = Image::new("fences");
    let aux = Image::new("writethrough");
    let a = root.open(512, false);
    let b = aux.open(512, false);
    let m = machine(&a, &b);
    let q = Queue::start(&m, 1, a.caps(), true);
    let wt = Queue::start(&m, 2, b.caps(), false);
    a.fail.store(true, SeqCst);
    for op in [4, BARRIER] {
        assert_eq!(q.submit(op, 0, &[], 0), [1]);
    }
    assert_eq!(a.flushes.load(SeqCst), 2);
    assert_eq!(wt.submit(1, SECTOR, &payload(2), 0), [0]);
    assert_eq!(b.flushes.load(SeqCst), 1);
    let board = m.vmapple().unwrap();
    let err = board.flush_storage().unwrap_err().to_string();
    assert!(err.contains("ROOT") && !err.contains("AUX"));
    assert_eq!(b.flushes.load(SeqCst), 2);
    b.fail.store(true, SeqCst);
    assert_eq!(wt.submit(1, SECTOR, &payload(3), 0), [1]);
    let err = board.quiesce().unwrap_err().to_string();
    assert!(err.contains("ROOT") && err.contains("AUX"));
    a.fail.store(false, SeqCst);
    b.fail.store(false, SeqCst);
    board.quiesce().unwrap();
    board.resume().unwrap();
    drop(m);
    assert_eq!(a.flushes.load(SeqCst), 6);
    assert_eq!(b.flushes.load(SeqCst), 6);
}

#[test]
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
fn sender_discards_native_code_once_per_shareable_ic() {
    use crate::common::{ENTRY_PA, TEST_RAM_MIB, build_machine, write_words};
    use fyrun_arm64::CpuState;
    use fyrun_jit::Tier1JitEngine;
    for ic in [0xd508_711f, 0xd50b_7521] {
        let m = build_machine(TEST_RAM_MIB, 2);
        write_words(m.memory(), ENTRY_PA, &[0x9100_0400, ic]);
        let mut jit = Tier1JitEngine::with_arena(
            m.config().exec_config,
            m.vcpu_platform(0).unwrap(),
            0,
            1 << 20,
        )
        .unwrap();
        let mut state = CpuState {
            pc: ENTRY_PA,
            ..Default::default()
        };
        state.x[1] = ENTRY_PA;
        jit.replace_state(state).unwrap();
        assert_eq!(jit.run(1).unwrap().retired, 1);
        assert_eq!(jit.stats().native_retired, 1);
        let before = jit.stats();
        assert_eq!(jit.run(1).unwrap().retired, 1);
        assert_eq!(m.tlbi_broadcast_hub().ic_epoch(), 1);
        assert_eq!(jit.stats().cache_flushes - before.cache_flushes, 1);
        // An empty second reset is invisible to cache_flushes, but clears FastTLB again.
        assert_eq!(
            jit.stats().fast_invalidations - before.fast_invalidations,
            1
        );
    }
}
