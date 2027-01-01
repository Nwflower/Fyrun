//! VirtualMac-only wiring and one bounded, versioned board snapshot.
use crate::platform::{
    Arm64MachineBackends, Arm64MachineConfig,
    adt::{NvramBank, nvram_generation},
    apple_aes::{self, AppleAes},
    devices::VirtioEndpoint,
    pcie::PciHost,
    pl061::{self, Pl061},
    timer::GenericTimer,
    vmapple_bdif::VmappleBdif,
    vmapple_cfg::{self, VmappleCfg},
    vmapple_misc::{FW_SIZE, PvPanic, VmappleDmaConfig, VmappleFirmware},
    vmapple_rtc::VmappleRtc,
};
use crate::{
    gic::{
        GicV2m, GicV3,
        snapshot::{Reader, Writer},
    },
    smp::VcpuWake,
};
use fyrun_core::{bus::DeviceBus, vmstate::VmStateManager};
use fyrun_devices::{
    PciSlot,
    virtio::{BlockProfile, VirtioPci},
};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{
    BlockBackend, GicV3InterruptSink, GicV3IrqKind, Gpa, GuestMemory, VmStateCodec, VmmError,
};
use std::{
    io::{Read, Write},
    sync::Arc,
};

pub(in crate::platform) struct Spi {
    gic: Arc<GicV3>,
    intid: u32,
    wake: Arc<VcpuWake>,
}
impl Spi {
    pub(in crate::platform) fn set(&self, high: bool) -> Result<(), VmmError> {
        self.gic
            .set_irq(GicV3IrqKind::Spi, self.intid, None, high)?;
        if high {
            self.wake.notify_all();
        }
        Ok(())
    }
}

pub struct VmappleDevices {
    sources: Arc<crate::platform::irq::IntxSources>,
    pub bdif: Arc<VmappleBdif>,
    pub firmware: VmappleFirmware,
    pub cfg: Arc<VmappleCfg>,
    pub aes: Arc<AppleAes>,
    pub gpio: Arc<Pl061>,
    pub panic: Arc<PvPanic>,
    pub rtc: Arc<VmappleRtc>,
    pub aux_blk: Option<Arc<VirtioPci>>,
    pub gicv2m: Arc<GicV2m>,
}

pub(in crate::platform) fn root_profile(
    pci: &PciHost,
    root: &Option<Arc<dyn BlockBackend>>,
) -> BlockProfile {
    if pci.gic().v2m().is_some() && root.is_some() {
        BlockProfile::AppleVmapple {
            role: 1,
            plaintext: true,
        }
    } else {
        BlockProfile::Standard
    }
}
fn attach_aux(
    pci: &PciHost,
    mem: Arc<dyn GuestMemory>,
    disk: Arc<dyn BlockBackend>,
) -> Result<Arc<VirtioPci>, VmmError> {
    let slot = PciSlot::VirtioBlk2;
    let dev = Arc::new(VirtioPci::block_at_with_profile(
        slot,
        mem,
        pci.intx_sink(slot as u8),
        pci.intx_gsi(slot as u8, 0),
        disk,
        *b"fyrun-apple-aux00000",
        BlockProfile::AppleVmapple {
            role: 2,
            plaintext: true,
        },
    )?);
    pci.attach(slot as u8, Box::new(VirtioEndpoint { dev: dev.clone() }))?;
    Ok(dev)
}
impl VmappleDevices {
    /// Region 2 starts with two consecutive CHRP banks. Read a single cold-boot image.
    pub(in crate::platform) fn aux_nvram(
        &self,
        bank_size: u32,
    ) -> Result<Option<NvramBank>, VmmError> {
        const OFFSET: u64 = 0x00a0_0000;
        let Some(aux) = &self.bdif.disks[1] else {
            return Ok(None);
        };
        if aux.caps().capacity_bytes < OFFSET + 2 * u64::from(bank_size) {
            return Ok(None);
        }
        let mut pair = vec![0; 2 * bank_size as usize];
        aux.read_at(OFFSET, &mut pair)?;
        let (first, second) = pair.split_at(bank_size as usize);
        let (index, data) = match (nvram_generation(first), nvram_generation(second)) {
            (None, None) => return Ok(None),
            (Some(a), Some(b)) if b > a => (1, second),
            (Some(_), _) => (0, first),
            (None, Some(_)) => (1, second),
        };
        Ok(Some(NvramBank {
            index,
            data: data.to_vec(),
        }))
    }

    /// Call with vCPUs stopped to observe shutdown errors before releasing the board.
    pub fn flush_storage(&self) -> Result<(), VmmError> {
        let mut errors = Vec::new();
        for (role, disk) in ["ROOT", "AUX"].into_iter().zip(&self.bdif.disks) {
            if let Some(disk) = disk {
                let caps = disk.caps();
                if !caps.read_only
                    && caps.supports_flush
                    && let Err(e) = disk.flush()
                {
                    errors.push(format!("{role}: {e}"));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(VmmError::Device(errors.join(", ")))
        }
    }

    pub(in crate::platform) fn attach(
        config: &Arm64MachineConfig,
        backends: &mut Arm64MachineBackends,
        bus: &DeviceBus,
        pci: &PciHost,
        mem: &Arc<GuestMemoryManager>,
        timer: Arc<GenericTimer>,
    ) -> Result<Arc<Self>, VmmError> {
        let map = config.address_map();
        let frame = map
            .gicv2m
            .ok_or_else(|| VmmError::InvalidConfig("missing vmapple MSI frame".into()))?;
        let gicv2m = GicV2m::new(pci.gic(), pci.wake.clone(), true)?;
        bus.register_mmio(Gpa(frame), map.gicv2m_size, gicv2m.clone())?;
        let firmware = VmappleFirmware::map(
            mem.clone(),
            backends.vmapple_firmware.take().unwrap_or_default(),
        )?;
        let cfg = Arc::new(VmappleCfg::new(
            config,
            backends.vmapple_ecid,
            backends.vmapple_rng_seed,
            backends.vmapple_cfg_memory.then(|| mem.clone()),
        )?);
        let irq = |intid| Spi {
            intid,
            gic: pci.gic().clone(),
            wake: pci.wake.clone(),
        };
        let aes = Arc::new(AppleAes::new(mem.clone(), irq(50)));
        let rtc = Arc::new(VmappleRtc::new(timer)?);
        let gpio = Arc::new(Pl061::new(irq(37)));
        let panic = Arc::new(PvPanic::default());
        let bdif = Arc::new(VmappleBdif {
            dma_faults: Default::default(),
            mem: mem.clone(),
            disks: [
                backends.virtio_blk_disk.clone(),
                backends.vmapple_aux_disk.clone(),
            ],
        });
        let aux_blk = backends
            .vmapple_aux_disk
            .take()
            .map(|d| attach_aux(pci, mem.clone(), d))
            .transpose()?;
        bus.register_mmio(vmapple_cfg::BASE, vmapple_cfg::SIZE as u64, cfg.clone())?;
        bus.register_mmio(Gpa(0x004f_fff8), 8, Arc::new(VmappleDmaConfig))?;
        bus.register_mmio(Gpa(0x2006_0000), 4096, gpio.clone())?;
        bus.register_mmio(Gpa(0x2007_0000), 2, panic.clone())?;
        bus.register_mmio(Gpa(0x3000_0000), 2 << 20, bdif.clone())?;
        bus.register_mmio(Gpa(0x3022_0000), 0x4000, aes.clone())?;
        bus.register_mmio(Gpa(0x3023_0000), 0x4000, Arc::new(apple_aes::Reserved))?;
        bus.register_mmio(Gpa(0x3024_0000), 4096, rtc.clone())?;
        Ok(Arc::new(Self {
            sources: pci.sources.clone(),
            bdif,
            firmware,
            cfg,
            aes,
            gpio,
            panic,
            rtc,
            aux_blk,
            gicv2m,
        }))
    }
    pub(in crate::platform) fn register(
        self: &Arc<Self>,
        manager: &mut VmStateManager,
    ) -> Result<(), VmmError> {
        manager.register(self.clone())?;
        if let Some(dev) = &self.aux_blk {
            manager.register(dev.clone())?;
        }
        Ok(())
    }
    pub(in crate::platform) fn reset(&self, gic: &GicV3) -> Result<(), VmmError> {
        // Release the physical level and its contributing sources together.
        for (line, mask) in self.sources.lock()?.iter_mut().enumerate() {
            if *mask != 0 {
                gic.set_irq(GicV3IrqKind::Spi, 64 + line as u32, None, false)?;
                *mask = 0;
            }
        }
        self.firmware.reset()?;
        self.cfg.reset()?;
        self.gpio.reset()?;
        self.panic.restore(0);
        self.rtc.lock()?[1..].fill(0);
        self.aes.reset()?;
        if let Some(dev) = &self.aux_blk {
            dev.reset()?;
        }
        Ok(())
    }
}

impl Drop for VmappleDevices {
    fn drop(&mut self) {
        if let Err(e) = self.flush_storage() {
            eprintln!("VMApple storage flush on drop failed: {e}");
        }
    }
}

impl VmStateCodec for VmappleDevices {
    fn device_kind(&self) -> &'static str {
        "arm64-vmapple-board"
    }
    fn instance_id(&self) -> String {
        "avp0".into()
    }
    fn state_version(&self) -> u32 {
        1
    }
    // All transactions are synchronous with paused vCPUs. No DMA worker to drain.
    fn quiesce(&self) -> Result<(), VmmError> {
        self.flush_storage()
    }
    fn resume(&self) -> Result<(), VmmError> {
        Ok(())
    }
    fn save_to(&self, out: &mut dyn Write) -> Result<(), VmmError> {
        let mut w = Writer::new();
        w.buf.resize(FW_SIZE as usize, 0);
        self.firmware.save(&mut w.buf)?;
        w.buf.resize(FW_SIZE as usize + vmapple_cfg::SIZE, 0);
        self.cfg.read(0, &mut w.buf[FW_SIZE as usize..])?;
        for reg in *self.rtc.lock()? {
            w.u64(reg);
        }
        w.bytes(&*self.sources.lock()?);
        w.u8(self.panic.events());
        w.bytes(&self.gpio.lock()?.bytes());
        self.aes.lock()?.save(&mut w);
        out.write_all(&w.buf)
            .map_err(|e| VmmError::VmState(format!("save AVP: {e}")))
    }
    fn load_from(&self, version: u32, input: &mut dyn Read) -> Result<(), VmmError> {
        if version != 1 {
            return Err(VmmError::VmState("unsupported AVP version".into()));
        }
        let mut firmware = vec![0; FW_SIZE as usize];
        let mut cfg = vec![0; vmapple_cfg::SIZE];
        let mut tail = Vec::new();
        input
            .read_exact(&mut firmware)
            .and_then(|_| input.read_exact(&mut cfg))
            .and_then(|_| input.take(1024).read_to_end(&mut tail))
            .map_err(|e| VmmError::VmState(format!("restore AVP: {e}")))?;
        let mut r = Reader::new(&tail);
        let rtc = [r.u64()?, r.u64()?, r.u64()?];
        let mut sources = [0; 16];
        r.bytes(&mut sources)?;
        let events = r.u8()?;
        let mut gpio = [0; 8];
        r.bytes(&mut gpio)?;
        let aes = apple_aes::State::decode(&mut r)?;
        if events > 3 || !r.finished() {
            return Err(VmmError::VmState("invalid AVP payload".into()));
        }
        self.firmware.restore(&firmware)?;
        self.cfg.write(0, &cfg)?;
        *self.rtc.lock()? = rtc;
        *self.sources.lock()? = sources;
        self.panic.restore(events);
        self.gpio.restore(pl061::Registers::decode(gpio))?;
        self.aes.restore(aes)
    }
}
