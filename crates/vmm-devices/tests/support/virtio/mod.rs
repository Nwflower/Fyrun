#![allow(dead_code, unused_imports)]
pub mod gpu;
pub mod renderer;

use std::collections::VecDeque;
pub use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use vmm_contracts::MemoryLayout;
pub use vmm_contracts::{
    BlockBackend, BlockCaps, BusAccessResult::Handled, DiskFormat, Gpa, GuestMemory, IrqSink,
    MmioHandler, MsiMessage, VmStateCodec, VmmError,
};
use vmm_core::memory::GuestMemoryManager;
pub use vmm_devices::{PciSlot, virtio::*};
pub const MAC: [u8; 6] = [2, 3, 4, 5, 6, 7];
pub const ID: [u8; 20] = *b"FyRun-test-000000001";
pub type Res<T> = Result<T, VmmError>;
pub fn ram() -> Arc<GuestMemoryManager> {
    Arc::new(GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 1 << 20).unwrap())
}
#[derive(Default)]
pub struct Irq {
    pub lines: Mutex<Vec<bool>>,
    pub msgs: Mutex<Vec<MsiMessage>>,
    pub reenter: Mutex<Weak<VirtioPci>>,
}
impl IrqSink for Irq {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Res<()> {
        assert_eq!(gsi, 19);
        self.lines.lock().unwrap().push(high);
        if high && let Some(d) = self.reenter.lock().unwrap().upgrade() {
            assert_ne!(read(&d, ISR, 1), 0)
        }
        Ok(())
    }
    fn signal_msi(&self, msg: MsiMessage) -> Res<()> {
        self.msgs.lock().unwrap().push(msg);
        Ok(())
    }
}

#[derive(Default)]
pub struct Nic {
    pub tx: Mutex<Vec<Vec<u8>>>,
    pub rx: Mutex<VecDeque<Vec<u8>>>,
    pub blocked: AtomicBool,
    pub up: AtomicBool,
    pub mac: Mutex<[u8; 6]>,
}
impl NetBackend for Nic {
    fn send(&self, f: &[u8]) -> Res<SendOutcome> {
        if self.blocked.load(SeqCst) {
            return Ok(SendOutcome::WouldBlock);
        }
        self.tx.lock().unwrap().push(f.to_vec());
        Ok(SendOutcome::Sent)
    }
    fn receive(&self) -> Res<Option<Vec<u8>>> {
        Ok(self.rx.lock().unwrap().pop_front())
    }
    fn link_up(&self) -> Res<bool> {
        Ok(self.up.load(SeqCst))
    }
    fn set_mac(&self, mac: [u8; 6]) -> Res<()> {
        *self.mac.lock().unwrap() = mac;
        Ok(())
    }
}

#[derive(Default)]
pub struct Disk {
    pub ro: bool,
    pub data: Mutex<Vec<u8>>,
    pub flushes: AtomicUsize,
    pub flush_error: AtomicBool,
}
impl Disk {
    pub fn new(ro: bool) -> Arc<Self> {
        Arc::new(Self {
            ro,
            data: Mutex::new(vec![0; 4096]),
            ..Self::default()
        })
    }
}
impl BlockBackend for Disk {
    fn caps(&self) -> BlockCaps {
        BlockCaps {
            format: DiskFormat::RawSparse,
            sector_size: 512,
            capacity_bytes: 4096,
            read_only: self.ro,
            supports_trim: true,
            supports_flush: true,
        }
    }
    fn read_at(&self, off: u64, dst: &mut [u8]) -> Res<()> {
        let i = off as usize;
        dst.copy_from_slice(&self.data.lock().unwrap()[i..i + dst.len()]);
        Ok(())
    }
    fn write_at(&self, off: u64, src: &[u8]) -> Res<()> {
        assert!(!self.ro);
        let i = off as usize;
        self.data.lock().unwrap()[i..i + src.len()].copy_from_slice(src);
        Ok(())
    }
    fn flush(&self) -> Res<()> {
        self.flushes.fetch_add(1, SeqCst);
        if self.flush_error.load(SeqCst) {
            return Err(VmmError::Storage("flush failed".into()));
        }
        Ok(())
    }
    fn discard(&self, off: u64, len: u64) -> Res<()> {
        assert!(!self.ro);
        self.data.lock().unwrap()[off as usize..(off + len) as usize].fill(0);
        Ok(())
    }
}
pub struct Audio {
    pub dir: AudioDirection,
    pub format: Mutex<Option<AudioFormat>>,
    pub fail: AtomicBool,
    pub close_error: AtomicBool,
    pub limits: Mutex<VecDeque<usize>>,
    pub capture_byte: Mutex<u8>,
    pub played: Mutex<Vec<u8>>,
    pub sizes: Mutex<Vec<usize>>,
}
impl Audio {
    pub fn new(dir: AudioDirection) -> Arc<Self> {
        Arc::new(Self {
            dir,
            format: Mutex::new(None),
            fail: AtomicBool::new(false),
            close_error: AtomicBool::new(false),
            limits: Mutex::default(),
            capture_byte: Mutex::new(0xa5),
            played: Mutex::default(),
            sizes: Mutex::default(),
        })
    }
    fn frames(&self, n: usize) -> Res<(usize, usize)> {
        if self.fail.load(SeqCst) {
            return Err(VmmError::Device("injected".into()));
        }
        self.sizes.lock().unwrap().push(n);
        let f = self.format.lock().unwrap().unwrap();
        let size = (f.channels * f.bits_per_sample / 8) as usize;
        let frames = (n / size).min(
            self.limits
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(usize::MAX),
        );
        Ok((frames, frames * size))
    }
}
impl AudioBackend for Audio {
    fn direction(&self) -> AudioDirection {
        self.dir
    }
    fn open_stream(&self, f: AudioFormat) -> Res<()> {
        assert!(self.format.lock().unwrap().replace(f).is_none());
        Ok(())
    }
    fn close_stream(&self) -> Res<()> {
        assert!(self.format.lock().unwrap().take().is_some());
        if self.close_error.load(SeqCst) {
            return Err(VmmError::Device("close failed".into()));
        }
        Ok(())
    }
    fn read_frames(&self, bytes: &mut [u8]) -> Res<usize> {
        assert_eq!(self.dir, AudioDirection::Input);
        let (frames, len) = self.frames(bytes.len())?;
        bytes[..len].fill(*self.capture_byte.lock().unwrap());
        Ok(frames)
    }
    fn write_frames(&self, bytes: &[u8]) -> Res<usize> {
        assert_eq!(self.dir, AudioDirection::Output);
        let (frames, len) = self.frames(bytes.len())?;
        self.played.lock().unwrap().extend_from_slice(&bytes[..len]);
        Ok(frames)
    }
}

pub fn read(d: &VirtioPci, a: u64, n: usize) -> u64 {
    let mut buf = [0; 8];
    assert_eq!(d.mmio_read(a, &mut buf[..n]), Handled);
    u64::from_le_bytes(buf)
}
pub fn write(d: &VirtioPci, a: u64, n: usize, v: u64) {
    assert_eq!(d.mmio_write(a, &v.to_le_bytes()[..n]), Handled)
}
pub fn base(i: u16) -> u64 {
    0x1000 * (1 + u64::from(i))
}
pub fn avail(i: u16) -> u64 {
    base(i) + 0x400
}
pub fn used(i: u16) -> u64 {
    base(i) + 0x800
}
pub fn setup(d: &VirtioPci, features: u64) {
    d.config_write(4, 2, 6).unwrap();
    for v in [1, 3] {
        write(d, 20, 1, v)
    }
    for i in 0..2 {
        write(d, 8, 4, i);
        write(d, 12, 4, features >> (32 * i))
    }
    write(d, 20, 1, 11);
    assert_eq!(read(d, 20, 1), 11);
    for i in 0..read(d, 18, 2) as u16 {
        write(d, 22, 2, i.into());
        write(d, 24, 2, 8);
        for (a, v) in [(32, base(i)), (40, avail(i)), (48, used(i))] {
            write(d, a, 8, v)
        }
        write(d, 28, 2, 1);
    }
    write(d, 20, 1, 15);
    assert_eq!(read(d, 20, 1), 15);
}
pub struct Guest {
    pub d: Arc<VirtioPci>,
    pub m: Arc<GuestMemoryManager>,
    pub irq: Arc<Irq>,
}
impl Guest {
    pub fn new(make: impl FnOnce(Arc<GuestMemoryManager>, Arc<Irq>) -> VirtioPci) -> Self {
        let m = ram();
        let irq = Arc::new(Irq::default());
        let d = Arc::new(make(m.clone(), irq.clone()));
        Self { d, m, irq }
    }
    pub fn net(n: Arc<dyn NetBackend>) -> Self {
        Self::new(|m, irq| VirtioPci::net(m, irq, 19, n, MAC).unwrap())
    }
    pub fn sound(a: Arc<Audio>) -> Self {
        Self::new(|m, irq| VirtioPci::sound(m, irq, 19, a))
    }
    pub fn block(b: Arc<Disk>) -> Self {
        Self::new(|m, irq| VirtioPci::block(m, irq, 19, b, ID).unwrap())
    }
    pub fn start(&self) {
        setup(&self.d, self.d.offered_features())
    }
    pub fn get(&self, a: u64, n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        self.m.read_gpa(Gpa(a), &mut v).unwrap();
        v
    }
    pub fn put(&self, a: u64, v: &[u8]) {
        self.m.write_gpa(Gpa(a), v).unwrap()
    }
    pub fn idx(&self, a: u64) -> u16 {
        self.m.load_u16_atomic(Gpa(a + 2)).unwrap()
    }
    pub fn desc(&self, a: u64, addr: u64, n: u32, flags: u16, next: u16) {
        let mut bytes = addr.to_le_bytes().to_vec();
        bytes.extend(n.to_le_bytes());
        bytes.extend(flags.to_le_bytes());
        bytes.extend(next.to_le_bytes());
        self.put(a, &bytes)
    }
    pub fn post(&self, i: u16, head: u16) {
        let n = self.idx(avail(i));
        self.put(avail(i) + 4 + 2 * u64::from(n % 8), &head.to_le_bytes());
        self.put(avail(i) + 2, &n.wrapping_add(1).to_le_bytes());
    }
    pub fn len(&self, i: u16, n: u16) -> u32 {
        u32::from_le_bytes(
            self.get(used(i) + 8 + 8 * u64::from(n % 8), 4)
                .try_into()
                .unwrap(),
        )
    }
    pub fn kick(&self, i: u16) {
        write(&self.d, NOTIFY + 4 * u64::from(i), 2, i.into())
    }
    pub fn submit(&self, i: u16, input: &[u8], out: usize) -> Vec<u8> {
        let a = 0x10000 + 0x20000 * u64::from(i);
        self.put(a, input);
        self.desc(base(i), a, input.len() as u32, 1, 1);
        self.desc(base(i) + 16, a + 0x10000, out as u32, 2, 0);
        let old = self.idx(used(i));
        self.post(i, 0);
        self.kick(i);
        assert_eq!(self.idx(used(i)), old.wrapping_add(1));
        self.get(a + 0x10000, self.len(i, old) as usize)
    }
}
pub fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|v| v.to_le_bytes()).collect()
}
pub fn params(n: u32, ch: u8, fmt: u8, rate: u8) -> Vec<u8> {
    let mut v = words(&[0x101, 0, n * 2, n, 0]);
    v.extend([ch, fmt, rate, 0]);
    v
}
pub fn start_pcm(g: &Guest, params: &[u8]) {
    for req in [params, &words(&[0x102, 0]), &words(&[0x104, 0])] {
        assert_eq!(g.submit(0, req, 4), words(&[0x8000]))
    }
}
