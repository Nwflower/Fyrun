//! Q35 platform composition. All handlers receive offsets relative to their own window.
use crate::{
    Boot, Interrupts, Machine, Result, Topology, invalid, isa::Isa, lock, vcpu_loop::Control,
};
use fyrun_core::{bus::DeviceBus, vmstate::VmStateManager};
use fyrun_devices::pc::{
    AcpiPm, CpuTopology, DebugCon, PlatformConfig, PlatformEvent, PlatformEventSink, PmConfig,
    ResetPort, VirtualClock, Window, build_apple_firmware_tables, build_firmware_tables,
    fw_cfg::{self, FwCfg},
    smbios::AppleProfile,
    smc::{self, AppleSmc, Osk},
};
use fyrun_types::{
    BusAccessResult as Access, GuestMemory, IoPortHandler, VcpuRunControl, VmStateCodec,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Receiver,
    },
    time::Instant,
};

/// Machine-specific platform inputs. RAM, CPU count, shared pool and flash
/// geometry are derived from Topology and Boot rather than duplicated here.
pub struct PlatformOptions {
    pub apple_profile: Option<AppleProfile>,
    /// Only effective for Apple guests. Set false for strict MSR diagnostics.
    pub ignore_unknown_msr: bool,
    /// Open Firmware device paths separated by newlines.
    pub bootorder: Option<String>,
    /// Set false for graphical firmware before attaching a GPU.
    pub nographic: bool,
    pub option_rom: Option<Vec<u8>>,
    /// Supply for Apple guests. The secret is never embedded in firmware tables.
    pub osk: Option<Osk>,
    /// Monotonic nanoseconds shared by the PM timer, PIT and RTC.
    pub clock: Arc<dyn VirtualClock>,
    pub pm: PmConfig,
    pub mmio64: Option<Window>,
    /// Optional exclusive floor for PCI64 allocations, rounded up to 1 GiB.
    pub reserved_end: u64,
}

impl PlatformOptions {
    /// Apply before creating an injected partition. A live HypervisorVm cannot
    /// change its CPUID exit list or enable the MSR exception bitmap.
    pub fn configure_vm(
        &self,
        config: &mut fyrun_types::VmConfig,
        deadline_supported: bool,
    ) -> Result<()> {
        if self.apple_profile.is_some() {
            crate::boot::cpuid_apple::configure(config, deadline_supported)?;
        }
        Ok(())
    }
}

struct Monotonic(Instant);
impl VirtualClock for Monotonic {
    fn now_ns(&self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }
}
impl Default for PlatformOptions {
    fn default() -> Self {
        Self {
            apple_profile: None,
            ignore_unknown_msr: true,
            bootorder: None,
            nographic: true,
            option_rom: None,
            osk: None,
            clock: Arc::new(Monotonic(Instant::now())),
            pm: PlatformConfig::default().pm,
            mmio64: None,
            reserved_end: 0,
        }
    }
}

pub(crate) struct Timeline {
    pub(crate) source: Arc<dyn VirtualClock>,
    pub(crate) offset: AtomicU64,
}
impl VirtualClock for Timeline {
    fn now_ns(&self) -> u64 {
        self.source
            .now_ns()
            .wrapping_add(self.offset.load(Ordering::Acquire))
    }
}
impl Timeline {
    pub fn restore(&self, ns: u64) {
        self.offset
            .store(ns.wrapping_sub(self.source.now_ns()), Ordering::Release);
    }
}

impl PlatformEventSink for Control {
    fn signal(&self, event: PlatformEvent) -> Result<()> {
        self.stop(match event {
            PlatformEvent::PowerOff => VcpuRunControl::Shutdown,
            PlatformEvent::Reset => VcpuRunControl::Reboot,
        });
        self.outcome().map(drop)
    }
}

// Only these two windows share a lock. A concurrent guest request waits for
// DMA completion, so a Fault here still exposes e.g. descriptor writeback errors.
struct FwWindow {
    cfg: Arc<FwCfg>,
    serial: Arc<Mutex<()>>,
    dma: bool,
}
impl IoPortHandler for FwWindow {
    fn io_read(&self, o: u16, d: &mut [u8]) -> Access {
        let Ok(_guard) = lock(&self.serial) else {
            return Access::Fault;
        };
        if self.dma {
            self.cfg.dma_ports().io_read(o, d)
        } else {
            self.cfg.io_read(o, d)
        }
    }
    fn io_write(&self, o: u16, d: &[u8]) -> Access {
        let Ok(_guard) = lock(&self.serial) else {
            return Access::Fault;
        };
        if self.dma {
            self.cfg.dma_ports().io_write(o, d)
        } else {
            self.cfg.io_write(o, d)
        }
    }
}

pub(crate) struct Console {
    port: DebugCon,
    disconnected: AtomicBool,
}
impl Console {
    pub fn new(port: u16) -> (Self, Receiver<u8>) {
        let (port, rx) = DebugCon::new(port, 65536);
        (
            Self {
                port,
                disconnected: AtomicBool::new(false),
            },
            rx,
        )
    }
}
impl IoPortHandler for Console {
    fn io_read(&self, o: u16, d: &mut [u8]) -> Access {
        self.port.io_read(o, d)
    }
    fn io_write(&self, o: u16, d: &[u8]) -> Access {
        if self.disconnected.load(Ordering::Relaxed) {
            return Access::Handled;
        }
        match self.port.io_write(o, d) {
            Access::Fault => {
                if !self.disconnected.swap(true, Ordering::Relaxed) {
                    eprintln!("console {:#x} disconnected", self.port.port);
                }
                Access::Handled
            }
            status => status,
        }
    }
}

#[derive(Clone)]
struct Firmware {
    config: PlatformConfig,
    apple: Option<AppleProfile>,
    bootorder: Option<String>,
}

pub(crate) struct Platform {
    pub clock: Arc<Timeline>,
    pub reset: Arc<ResetPort>,
    pub pm: Arc<AcpiPm>,
    pub isa: Arc<Isa>,
    debug: Option<Receiver<u8>>,
    serial: Option<Receiver<u8>>,
    pub(crate) devices: Vec<Arc<dyn VmStateCodec>>,
    firmware: Firmware,
    has_smc: bool,
}
impl Platform {
    pub fn install(
        t: &Topology,
        boot: &Boot<'_>,
        opts: PlatformOptions,
        bus: &DeviceBus,
        mem: Arc<dyn GuestMemory>,
        irq: &Arc<Interrupts>,
        control: Arc<Control>,
    ) -> Result<Self> {
        let n = t.blueprint.vcpu_count;
        let mut config = PlatformConfig {
            memory: t.layout(),
            ram_bytes: t.ram,
            mmio64: opts.mmio64,
            shared_pool: t.pool.map(|p| Window {
                base: p.gpa.0,
                size: p.length,
            }),
            reserved_end: opts.reserved_end,
            cpu: CpuTopology {
                sockets: 1,
                cores: u8::try_from(n).map_err(|_| invalid("xAPIC count"))?,
                threads: 1,
                apic_limit: n,
            },
            pm: opts.pm,
            smc_present: opts.osk.is_some(),
            nographic: opts.nographic && opts.apple_profile.is_none(),
            ..PlatformConfig::default()
        };
        if let Boot::Ovmf { code, vars } = boot {
            config.code_len = code.len() as u64;
            config.vars_len = vars.len() as u64;
        }
        if matches!(boot, Boot::Linux { .. }) {
            use fyrun_devices::pc::{DIRECT_RSDP, direct_acpi};
            mem.write_gpa(fyrun_types::Gpa(DIRECT_RSDP), &direct_acpi(&config)?)?;
        }
        Self::wire(
            Firmware {
                config,
                apple: opts.apple_profile,
                bootorder: opts.bootorder,
            },
            opts.osk,
            opts.clock,
            bus,
            mem,
            irq,
            control,
        )
    }

    pub fn staging(&self, mem: Arc<dyn GuestMemory>, irq: &Arc<Interrupts>) -> Result<Self> {
        // SMC state contains indices, never secret bytes. Only response lengths
        // are needed to validate the cursor. No staging device is resumed.
        Self::wire(
            self.firmware.clone(),
            self.has_smc.then(|| Osk::new([0; 64])),
            Arc::new(Monotonic(Instant::now())),
            &DeviceBus::new(),
            mem,
            irq,
            Arc::new(Control::new(vec![])),
        )
    }
    fn wire(
        firmware: Firmware,
        osk: Option<Osk>,
        source: Arc<dyn VirtualClock>,
        bus: &DeviceBus,
        mem: Arc<dyn GuestMemory>,
        irq: &Arc<Interrupts>,
        control: Arc<Control>,
    ) -> Result<Self> {
        let config = &firmware.config;
        let mut tables = match &firmware.apple {
            Some(profile) => build_apple_firmware_tables(config, profile)?,
            None => build_firmware_tables(config)?,
        };
        if let Some(order) = &firmware.bootorder {
            let order = order.strip_suffix('\0').unwrap_or(order);
            if order.is_empty() || order.contains('\0') {
                return Err(invalid("invalid bootorder"));
            }
            let mut bytes = order.as_bytes().to_vec();
            bytes.push(0);
            tables.catalog.add_file("bootorder", bytes, false)?;
        }
        if config
            .mmio64
            .is_some_and(|w| w.base < tables.layout.reserved_end)
        {
            return Err(invalid("MMIO64 below aligned reserved-memory-end"));
        }
        let clock = Arc::new(Timeline {
            source,
            offset: AtomicU64::new(0),
        });
        let reset = Arc::new(ResetPort::new(control.clone()));
        // Slot 0 is the host bridge and has no interrupt pin.
        let pm = Arc::new(AcpiPm::new(
            config.pm,
            clock.clone(),
            irq.for_slot(0),
            control,
        )?);
        bus.register_io(config.pm.base, 12, pm.clone())?;
        let cfg = Arc::new(FwCfg::new(tables.catalog, mem));
        let serial = Arc::new(Mutex::new(()));
        for (base, len, dma) in [(fw_cfg::BASE, 2, false), (fw_cfg::DMA_BASE, 8, true)] {
            bus.register_io(
                base,
                len,
                Arc::new(FwWindow {
                    cfg: cfg.clone(),
                    serial: serial.clone(),
                    dma,
                }),
            )?;
        }
        let (debug, debug_rx) = Console::new(DebugCon::DEFAULT_PORT);
        bus.register_io(DebugCon::DEFAULT_PORT, 1, Arc::new(debug))?;
        let (isa, serial_rx) = Isa::install(bus, clock.clone(), config, irq.for_slot(0))?;
        let mut devices: Vec<Arc<dyn VmStateCodec>> =
            vec![cfg, pm.clone(), reset.clone(), isa.clone()];
        let has_smc = osk.is_some();
        if let Some(osk) = osk {
            let smc = Arc::new(AppleSmc::new(osk));
            bus.register_io(smc::BASE, 32, smc.clone())?;
            devices.push(smc);
        }
        Ok(Self {
            reset,
            clock,
            pm,
            debug: Some(debug_rx),
            isa,
            serial: Some(serial_rx),
            devices,
            firmware,
            has_smc,
        })
    }
    pub fn register(&self, m: &mut VmStateManager) -> Result<()> {
        for dev in &self.devices {
            m.register(dev.clone())?;
        }
        Ok(())
    }
}

impl Machine {
    pub fn take_debugcon(&mut self) -> Option<Receiver<u8>> {
        self.platform.debug.take()
    }
    pub fn take_com1(&mut self) -> Option<Receiver<u8>> {
        self.platform.serial.take()
    }
    pub fn acpi_pm(&self) -> &AcpiPm {
        &self.platform.pm
    }
}
