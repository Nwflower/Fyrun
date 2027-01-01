//! Modern VirtIO PCI endpoints. The machine owns BAR routing and INTA# wiring.
#![deny(unsafe_code)]
mod blk;
mod console;
mod fs;
mod gpu;
mod input;
mod net;
mod rng;
mod sound;
mod transport;
mod vsock;

use crate::PciSlot;
pub use blk::BlockProfile;
pub use console::{CONSOLE_BUFFER, CONSOLE_MULTIPORT, CONSOLE_SIZE, ConsoleBackend};
pub use fs::{FsAttr, FsBackend, FsChanges, FsError, FsResult, LocalDirFsBackend};
use fyrun_types::{BlockBackend, BlockCaps, GuestMemory, IrqSink, VmmError};
pub use gpu::backend::*;
pub use gpu::gpu_3d::*;
pub use gpu::{GpuBackendKind, GpuDisplayConfig, Soft2dBackend, proto as gpu_proto};
pub use input::{TABLET_ABS_MAX, VirtioInput, VirtioInputInjector};
pub use net::{NetBackend, NetProfile, SendOutcome, TcpSegmentation, TxFrame, TxOffload};
pub use rng::{RngBackend, RngProfile, VirtioRng};
use sound::pcm::Pcm;
pub use sound::{AudioBackend, AudioDirection, AudioFormat, PcmSampleFormat};
use std::sync::{Arc, Mutex, MutexGuard};
use transport::msix::Interrupts;
pub use transport::pci::{BAR_SIZE, COMMON, DEVICE, ISR, NOTIFY, PBA, TABLE};
use transport::queue::{Batch, Chain, Dma, Queue};
pub use transport::queue::{EVENT_IDX, GPU_MAX_BYTES, INDIRECT_DESC, MAX_QUEUE, need_event};
use transport::{msix, queue, vmstate};

pub const VERSION_1: u64 = 1 << 32;
pub const ACKNOWLEDGE: u8 = 1;
pub const DRIVER: u8 = 2;
pub const DRIVER_OK: u8 = 4;
pub const FEATURES_OK: u8 = 8;
pub const NEEDS_RESET: u8 = 64;
pub const FAILED: u8 = 128;
type Result<T> = std::result::Result<T, VmmError>;
fn fault(s: &str) -> VmmError {
    VmmError::Device(s.into())
}

// Callers establish fixed wire field widths before decoding.
fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn le32(b: &[u8]) -> u32 {
    u32::from(le16(b)) | (u32::from(le16(&b[2..])) << 16)
}
fn le64(b: &[u8]) -> u64 {
    u64::from(le32(b)) | (u64::from(le32(&b[4..])) << 32)
}

enum Backend {
    Fs(fs::Info),
    Console(Arc<dyn ConsoleBackend>, u8),
    Vsock(Arc<dyn fyrun_types::VsockBackend>, u64),
    Gpu(gpu::Info),
    Input(VirtioInput),
    Rng(VirtioRng),
    Net(Arc<dyn NetBackend>, [u8; 6], NetProfile),
    Sound(Arc<dyn AudioBackend>, AudioDirection),
    Block(Arc<dyn BlockBackend>, blk::Config, [u8; 20], PciSlot),
}
#[derive(Default)]
struct Media {
    console: console::Console,
    fs: fs::Session,
    events: u32,
    vsock_reset: bool,
    input: input::InputState,
    net: net::Network,
    pcm: Pcm,
}
#[derive(Clone)]
struct Regs {
    command: u16,
    bar4: u64,
    bar: u32,
    line: u8,
    window: [u8; 12],
    irq: Interrupts,
    status: u8,
    generation: u8,
    device_select: u32,
    driver_select: u32,
    features: u64,
    config_vector: u16,
    selected: u16,
    queues: Vec<Queue>,
}
impl Regs {
    fn new(count: usize) -> Self {
        Self {
            command: 0,
            bar4: 0,
            bar: 0,
            line: 0,
            window: [0; 12],
            irq: Interrupts {
                table: vec![[0; 16]; (count + 1).max(msix::MIN_VECTORS)],
                ..Default::default()
            },
            status: 0,
            generation: 0,
            device_select: 0,
            driver_select: 0,
            features: 0,
            config_vector: u16::MAX,
            selected: 0,
            queues: vec![Queue::default(); count],
        }
    }
    fn running(&self) -> bool {
        self.command & 4 != 0 && self.status & (DRIVER_OK | FAILED | NEEDS_RESET) == DRIVER_OK
    }
    fn changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.status & DRIVER_OK != 0 {
            self.irq.raise(self.config_vector, true)
        }
    }
}
struct State {
    regs: Regs,
    media: Media,
    // Host-only scheduling and delivery state, never serialized.
    epoch: u64,
    busy: bool,
    resetting: bool,
    reset_error: Option<VmmError>,
    continuation: Option<Arc<dyn Fn() + Send + Sync>>,
    gpu_error: Option<VmmError>,
    pending: u32,
    fs_active: u32,
    forgets: std::collections::BTreeMap<u64, u64>,
    paused: bool,
    delivering: bool,
    line: bool,
}

pub struct VirtioPci {
    mem: Arc<dyn GuestMemory>,
    sink: Arc<dyn IrqSink>,
    gsi: u32,
    backend: Backend,
    state: Arc<Mutex<State>>,
    gpu_worker: Option<gpu::Worker>,
}
impl VirtioPci {
    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| fault("virtio state poisoned"))
    }
    fn new(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Backend,
        media: Media,
        count: usize,
    ) -> Self {
        let mut regs = Regs::new(count);
        backend.limits(&mut regs);
        Self {
            mem,
            sink,
            gsi,
            backend,
            gpu_worker: None,
            state: Arc::new(Mutex::new(State {
                regs,
                media,
                epoch: 0,
                busy: false,
                resetting: false,
                reset_error: None,
                continuation: None,
                gpu_error: None,
                pending: 0,
                fs_active: 0,
                forgets: Default::default(),
                paused: false,
                delivering: false,
                line: false,
            })),
        }
    }
    pub fn net(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn NetBackend>,
        mac: [u8; 6],
    ) -> Result<Self> {
        Self::net_with_profile(mem, sink, gsi, backend, mac, NetProfile::Standard)
    }
    pub fn net_with_profile(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn NetBackend>,
        mac: [u8; 6],
        profile: NetProfile,
    ) -> Result<Self> {
        let mut media = Media::default();
        media.net.mac = mac;
        media.net.link = backend.link_up()?;
        backend.set_mac(mac)?;
        Ok(Self::new(
            mem,
            sink,
            gsi,
            Backend::Net(backend, mac, profile),
            media,
            if profile == NetProfile::Vmapple { 2 } else { 3 },
        ))
    }
    pub fn sound(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn AudioBackend>,
    ) -> Self {
        let direction = backend.direction();
        Self::new(
            mem,
            sink,
            gsi,
            Backend::Sound(backend, direction),
            Media::default(),
            4,
        )
    }
    pub fn block(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn BlockBackend>,
        id: [u8; 20],
    ) -> Result<Self> {
        Self::block_with_profile(mem, sink, gsi, backend, id, BlockProfile::Standard)
    }
    /// Slot-addressed Q35 disks support queue-local completion interrupts.
    pub fn block_at(
        slot: PciSlot,
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn BlockBackend>,
        id: [u8; 20],
    ) -> Result<Self> {
        Self::block_at_with_profile(slot, mem, sink, gsi, backend, id, BlockProfile::MultiQueue)
    }
    pub fn block_with_profile(
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn BlockBackend>,
        id: [u8; 20],
        profile: BlockProfile,
    ) -> Result<Self> {
        Self::block_at_with_profile(PciSlot::VirtioBlk, mem, sink, gsi, backend, id, profile)
    }
    pub fn block_at_with_profile(
        slot: PciSlot,
        mem: Arc<dyn GuestMemory>,
        sink: Arc<dyn IrqSink>,
        gsi: u32,
        backend: Arc<dyn BlockBackend>,
        id: [u8; 20],
        profile: BlockProfile,
    ) -> Result<Self> {
        if let BlockProfile::AppleVmapple { role, .. } = profile
            && !matches!(role, 1 | 2)
        {
            return Err(VmmError::InvalidConfig("invalid VMApple disk role".into()));
        }
        if !matches!(
            slot,
            PciSlot::VirtioBlk | PciSlot::VirtioBlk2 | PciSlot::VirtioBlk3 | PciSlot::VirtioBlk4
        ) {
            return Err(VmmError::InvalidConfig("invalid VirtIO block slot".into()));
        }
        let caps = backend.caps();
        caps.validate()?;
        Ok(Self::new(
            mem,
            sink,
            gsi,
            Backend::Block(backend, blk::Config { caps, profile }, id, slot),
            Media::default(),
            profile.queues().into(),
        ))
    }
    pub fn slot(&self) -> PciSlot {
        match self.backend {
            Backend::Fs(_) => PciSlot::VirtioFs,
            Backend::Console(..) => PciSlot::VirtioConsole,
            Backend::Gpu(_) => PciSlot::VirtioGpu,
            Backend::Rng(_) => PciSlot::VirtioRng,
            Backend::Input(VirtioInput::Keyboard) => PciSlot::VirtioInputKeyboard,
            Backend::Input(VirtioInput::Tablet) => PciSlot::VirtioInputTablet,
            Backend::Vsock(..) => PciSlot::VirtioVsock,
            Backend::Net(..) => PciSlot::VirtioNet,
            Backend::Block(.., slot) => slot,
            Backend::Sound(_, AudioDirection::Output) => PciSlot::VirtioSoundOut,
            Backend::Sound(_, AudioDirection::Input) => PciSlot::VirtioSoundIn,
        }
    }
    pub fn offered_features(&self) -> u64 {
        VERSION_1
            | EVENT_IDX
            | INDIRECT_DESC
            | match self.backend {
                Backend::Console(..) => CONSOLE_SIZE | CONSOLE_MULTIPORT,
                Backend::Fs(_) => 0,
                Backend::Net(_, _, profile) => profile.features(),
                Backend::Gpu(ref g) => g.caps.features,
                Backend::Vsock(..) | Backend::Sound(..) | Backend::Rng(_) | Backend::Input(_) => 0,
                Backend::Block(_, config, ..) => {
                    blk::features(config.caps)
                        | if config.profile == BlockProfile::MultiQueue {
                            blk::MQ
                        } else {
                            0
                        }
                }
            }
    }
    fn valid_features(&self, f: u64) -> bool {
        f & VERSION_1 != 0
            && f & !self.offered_features() == 0
            && (!matches!(self.backend, Backend::Net(..)) || net::valid(f))
    }
    fn device_config(&self, m: &Media) -> Vec<u8> {
        match self.backend {
            Backend::Fs(ref f) => f.config.to_vec(),
            Backend::Console(..) => m.console.config(),
            Backend::Gpu(ref g) => g.config(m.events),
            Backend::Input(k) => m.input.config(k),
            Backend::Rng(_) => Vec::new(),
            Backend::Vsock(_, cid) => cid.to_le_bytes().to_vec(),
            Backend::Net(..) => {
                // AppleVirtIONet checks that DEVICE_CFG covers the entire
                // packed prefix through duplex before reading even the MAC.
                let mut b = Vec::with_capacity(17);
                b.extend(m.net.mac);
                b.extend(u16::from(m.net.link).to_le_bytes());
                b.extend(1u16.to_le_bytes());
                b.extend(1500u16.to_le_bytes());
                // Unknown speed and duplex. Do not offer SPEED_DUPLEX.
                b.extend(u32::MAX.to_le_bytes());
                b.push(u8::MAX);
                b
            }
            Backend::Sound(..) => {
                // VirtIO 1.3 virtio_snd_config includes controls (16 bytes total).
                let mut b = vec![0; 16];
                b[4] = 1;
                b
            }
            Backend::Block(_, config, ..) => blk::config(config),
        }
    }
}

impl Backend {
    fn max_size(&self, i: usize) -> u16 {
        match self {
            Self::Gpu(_) if i == 1 => 16,
            Self::Gpu(g) if g.caps.features & gpu_proto::VIRGL != 0 => 256,
            Self::Rng(rng) => rng.queue_size(),
            Self::Gpu(_) | Self::Input(_) => 64,
            _ => MAX_QUEUE,
        }
    }
    fn limits(&self, r: &mut Regs) {
        for (i, q) in r.queues.iter_mut().enumerate() {
            q.size = self.max_size(i);
        }
    }
}
