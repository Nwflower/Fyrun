use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use vmm_contracts::{
    BlockBackend, BlockCaps, BusAccessResult::Handled, DiskFormat, Gpa, GuestMemory, IrqSink,
    MemoryLayout, MmioHandler, MsiMessage, VmmError,
};
use vmm_core::memory::GuestMemoryManager;
use vmm_devices::nvme::NvmeController;

pub const CC: u32 = 0x00460001;
pub const TABLE: u64 = 0x2000;
pub const PBA: u64 = 0x3000;
pub const DEPTH: u32 = 8;

pub fn sq(id: usize) -> u32 {
    0x1000 + id as u32 * 0x2000
}
pub fn cq(id: usize) -> u32 {
    sq(id) + 4096
}
pub fn db(id: usize) -> u64 {
    0x1000 + 8 * id as u64
}

pub type Sqe = [u32; 16];
pub fn cmd(op: u32, ns: u32, ptr: u32, a: u32, b: u32) -> Sqe {
    let mut sqe = [0; 16];
    sqe[0] = op;
    sqe[1] = ns;
    sqe[6] = ptr;
    sqe[10] = a;
    sqe[11] = b;
    sqe
}

pub type Hook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Sink {
    pub high: AtomicBool,
    pub messages: Mutex<Vec<MsiMessage>>,
    pub fail: AtomicBool,
    pub hook: Mutex<Option<Hook>>,
}
impl Sink {
    fn callback(&self) {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(f) = hook {
            f();
        }
    }
}
impl IrqSink for Sink {
    fn set_gsi_level(&self, gsi: u32, high: bool) -> Result<(), VmmError> {
        assert_eq!(gsi, 19);
        self.callback();
        assert_ne!(self.high.swap(high, SeqCst), high);
        Ok(())
    }
    fn signal_msi(&self, msg: MsiMessage) -> Result<(), VmmError> {
        self.callback();
        if self.fail.swap(false, SeqCst) {
            return Err(VmmError::Device("MSI failure".into()));
        }
        self.messages.lock().unwrap().push(msg);
        Ok(())
    }
}

pub struct Disk {
    pub data: Mutex<Vec<u8>>,
    pub flushes: AtomicUsize,
    pub fail: AtomicBool,
    pub discards: Mutex<Vec<(u64, u64)>>,
    pub hook: Mutex<Option<Hook>>,
    pub read_only: bool,
    pub trim: bool,
    pub supports_flush: bool,
}

impl Disk {
    pub fn new(read_only: bool, trim: bool) -> Self {
        Self {
            data: Mutex::new(vec![0; 1 << 18]),
            flushes: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            discards: Mutex::default(),
            hook: Mutex::default(),
            read_only,
            trim,
            supports_flush: true,
        }
    }
}

impl BlockBackend for Disk {
    fn caps(&self) -> BlockCaps {
        BlockCaps {
            format: DiskFormat::RawSparse,
            capacity_bytes: 1 << 18,
            sector_size: 512,
            read_only: self.read_only,
            supports_trim: self.trim,
            supports_flush: self.supports_flush,
        }
    }
    fn read_at(&self, offset: u64, data: &mut [u8]) -> Result<(), VmmError> {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(f) = hook {
            f();
        }
        data.copy_from_slice(&self.data.lock().unwrap()[offset as usize..][..data.len()]);
        Ok(())
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), VmmError> {
        assert!(!self.read_only);
        self.data.lock().unwrap()[offset as usize..][..data.len()].copy_from_slice(data);
        Ok(())
    }
    fn flush(&self) -> Result<(), VmmError> {
        self.flushes.fetch_add(1, SeqCst);
        if !self.supports_flush {
            return Err(VmmError::Unsupported("flush"));
        }
        if self.fail.swap(false, SeqCst) {
            return Err(VmmError::Storage("flush failure".into()));
        }
        Ok(())
    }
    fn discard(&self, offset: u64, len: u64) -> Result<(), VmmError> {
        assert!(self.trim && !self.read_only);
        self.discards.lock().unwrap().push((offset, len));
        self.data.lock().unwrap()[offset as usize..][..len as usize].fill(0);
        Ok(())
    }
}

pub struct Guest {
    pub dev: Arc<NvmeController>,
    pub mem: Arc<GuestMemoryManager>,
    pub disk: Arc<Disk>,
    pub irq: Arc<Sink>,
    pub submitted: [u32; 17],
    pub consumed: [u32; 17],
}

impl Guest {
    pub fn new(read_only: bool, trim: bool) -> Self {
        Self::with_disk(Disk::new(read_only, trim))
    }
    pub fn with_disk(disk: Disk) -> Self {
        let disk = Arc::new(disk);
        let mem =
            Arc::new(GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 1 << 20).unwrap());
        let irq = Arc::new(Sink::default());
        let dev =
            Arc::new(NvmeController::new(mem.clone(), disk.clone(), irq.clone(), 19).unwrap());
        dev.config_write(4, 2, 6).unwrap();
        let g = Self {
            dev,
            mem,
            disk,
            irq,
            submitted: [0; 17],
            consumed: [0; 17],
        };
        g.write(0x24, (DEPTH - 1) * 0x10001);
        g.write(0x28, sq(0));
        g.write(0x30, cq(0));
        g.write(0x14, CC);
        assert_eq!(g.read(0x1c), 1);
        g
    }
    pub fn write(&self, offset: u64, value: u32) {
        assert_eq!(self.dev.mmio_write(offset, &value.to_le_bytes()), Handled);
    }
    pub fn read(&self, offset: u64) -> u32 {
        let mut data = [0; 4];
        assert_eq!(self.dev.mmio_read(offset, &mut data), Handled);
        u32::from_le_bytes(data)
    }
    pub fn bytes(&self, addr: u32, len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        self.mem.read_gpa(Gpa(addr.into()), &mut data).unwrap();
        data
    }
    pub fn put(&self, addr: u32, data: &[u8]) {
        self.mem.write_gpa(Gpa(addr.into()), data).unwrap();
    }
    pub fn prepare(&mut self, id: usize, mut command: Sqe) -> u32 {
        let slot = self.submitted[id] % DEPTH;
        self.submitted[id] += 1;
        command[0] |= self.submitted[id] << 16;
        self.put(
            sq(id) + slot * 64,
            command.map(u32::to_le_bytes).as_flattened(),
        );
        self.submitted[id] % DEPTH
    }
    pub fn submit(&mut self, id: usize, command: Sqe) {
        let tail = self.prepare(id, command);
        self.write(db(id), tail);
    }
    pub fn reap(&mut self, id: usize, status: u32) -> u32 {
        let pos = self.consumed[id];
        let data = self.bytes(cq(id) + 16 * (pos % DEPTH), 16);
        let words: Vec<_> = data
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect();
        assert_eq!(
            words[3] >> 16,
            status * 2 + (1 ^ ((pos / DEPTH) & 1)),
            "queue {id} completion {pos}"
        );
        assert_eq!(words[3] & 0xffff, pos + 1);
        assert_eq!(words[2], ((id as u32) << 16) | ((pos + 1) % DEPTH));
        self.consumed[id] += 1;
        self.write(db(id) + 4, self.consumed[id] % DEPTH);
        words[0]
    }
    pub fn run(&mut self, id: usize, command: Sqe, status: u32) -> u32 {
        self.submit(id, command);
        self.reap(id, status)
    }
    pub fn create(&mut self, id: usize, vector: u32) {
        let size = ((DEPTH - 1) << 16) | id as u32;
        self.run(0, cmd(5, 0, cq(id), size, (vector << 16) | 3), 0);
        self.run(0, cmd(1, 0, sq(id), size, ((id as u32) << 16) | 1), 0);
    }
    pub fn vector(&self, index: u32, masked: bool) {
        let offset = TABLE + 16 * u64::from(index);
        self.write(offset, 0xfee0_0000 + 0x1000 * index);
        self.write(offset + 4, 1);
        self.write(offset + 8, 0x40 + index);
        self.write(offset + 12, masked as u32);
    }
}
