use crate::pci::endpoint_work;
use crate::{
    Boot, Interrupts, ReimsGpuDevice, Result, Topology, device, invalid, lock,
    pci::Pci,
    platform_wire::{Platform, PlatformOptions},
    topology::Memory,
    vcpu_loop::{Control, Cpu, Runner},
};
use fyrun_core::bus::DeviceBus;
use fyrun_devices::PciSlot;
use fyrun_hypervisor::{HypervisorVcpu, HypervisorVm};
use fyrun_types::{BlockBackend, GuestArch, GuestMemory, VcpuRunControl as Run, VmmError};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread::{Builder, JoinHandle};

pub struct Machine {
    workers: Vec<JoinHandle<()>>,
    pub(crate) cpus: Vec<Arc<Cpu>>,
    pub(crate) control: Arc<Control>,
    pub(crate) platform: Platform,
    pub(crate) endpoints: endpoint_work::EndpointWork,
    pub(crate) pci: Arc<Pci>,
    pub(crate) intx: Arc<crate::irq::intx::Intx>,
    pub(crate) irq: Arc<Interrupts>,
    pub(crate) bus: Arc<DeviceBus>,
    pub(crate) gpu: Option<Arc<ReimsGpuDevice>>,
    pub(crate) topology: Topology,
    pub(crate) option_rom: Option<Vec<u8>>,
    pub(crate) native: crate::gpu::binding::Display,
    pub(crate) notify_on_resume: bool,
    pub(crate) gpu_rom_size: u32,
    pub(crate) memory: Memory,
    pub(crate) vars: Option<crate::firmware_vars::VarsStore>,
    pub(crate) failed_load: bool,
    pub(crate) rejected_load: bool,
    pub(crate) wireless: Option<crate::wireless::Work>,
    pub(crate) bt_identity: Arc<std::sync::OnceLock<[u8; 6]>>,
    pub(crate) writable_disks: Vec<(String, Arc<dyn BlockBackend>)>,
    closed: bool,
}
impl Machine {
    /// Inject an already-created backend. Use whp() for live WHP partitions.
    pub fn new(topology: Topology, hv: Arc<dyn HypervisorVm>, boot: Boot<'_>) -> Result<Self> {
        Self::with_platform(topology, hv, boot, PlatformOptions::default())
    }
    pub fn with_platform(
        topology: Topology,
        hv: Arc<dyn HypervisorVm>,
        boot: Boot<'_>,
        options: PlatformOptions,
    ) -> Result<Self> {
        Self::assemble(topology, hv, boot, options, false)
    }
    fn assemble(
        mut topology: Topology,
        hv: Arc<dyn HypervisorVm>,
        boot: Boot<'_>,
        mut options: PlatformOptions,
        installed: bool,
    ) -> Result<Self> {
        let apple = options.apple_profile.is_some();
        let policy = if apple && !installed {
            Some(Arc::new(crate::boot::cpuid_apple::policy(
                topology.blueprint.vcpu_count,
                hv.caps().tsc_deadline_supported,
                &[],
            )?))
        } else {
            None
        };
        if let Some(window) = options.mmio64 {
            topology.plan.ranges.push(fyrun_types::AddressRange {
                kind: fyrun_types::AddressRangeKind::PciMmio64,
                start: window.base,
                size: window.size,
            });
            topology.plan.validate()?;
        }
        let memory = topology.allocate(&boot, hv)?;
        let mut cpus = vec![];
        let mut cancel = vec![];
        for id in 0..u32::from(topology.blueprint.vcpu_count) {
            let mut handle = memory.hv.create_vcpu(id)?;
            if handle.vcpu.vcpu_id() != id || handle.canceller.vcpu_id() != id {
                return Err(device("unexpected vCPU identity"));
            }
            boot.init(handle.vcpu.as_mut(), memory.mem.as_ref(), &topology)?;
            cpus.push(Arc::new(Cpu::new(
                handle.vcpu,
                apple.then_some(options.ignore_unknown_msr),
                policy.clone(),
            )));
            cancel.push(handle.canceller);
        }
        let control = Arc::new(Control::new(cancel));
        let bus = Arc::new(DeviceBus::new());
        let pm_base = options.pm.base;
        let mmio64 = options.mmio64;
        let irq = Interrupts::install(&bus, memory.hv.clone(), control.clone())?;
        let option_rom = options.option_rom.take();
        if option_rom.is_some() {
            options.nographic = false;
        }
        let platform = Platform::install(
            &topology,
            &boot,
            options,
            &bus,
            memory.mem.clone(),
            &irq,
            control.clone(),
        )?;
        let pci = Pci::install(
            &bus,
            memory.mem.clone(),
            control.clone(),
            platform.reset.clone(),
            pm_base,
            mmio64,
        )?;
        Ok(Self {
            endpoints: endpoint_work::EndpointWork {
                isa: Some(platform.isa.clone()),
                ..Default::default()
            },
            platform,
            workers: vec![],
            cpus,
            control,
            pci,
            intx: crate::irq::intx::Intx::new(&irq),
            irq,
            bus,
            gpu: None,
            option_rom,
            native: Default::default(),
            notify_on_resume: false,
            gpu_rom_size: 0,
            topology,
            memory,
            vars: None,
            failed_load: false,
            rejected_load: false,
            wireless: None,
            bt_identity: Default::default(),
            writable_disks: Vec::new(),
            closed: false,
        })
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn whp(topology: Topology, config: fyrun_types::VmConfig, boot: Boot<'_>) -> Result<Self> {
        Self::whp_with_platform(topology, config, boot, PlatformOptions::default())
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn whp_with_platform(
        topology: Topology,
        mut config: fyrun_types::VmConfig,
        boot: Boot<'_>,
        options: PlatformOptions,
    ) -> Result<Self> {
        use fyrun_hypervisor::HypervisorFactory;
        use std::sync::{Mutex, Weak};
        static ACTIVE: Mutex<Option<Weak<dyn HypervisorVm>>> = Mutex::new(None);
        if config.vcpu_count != topology.blueprint.vcpu_count || config.arch != GuestArch::X86_64 {
            return Err(invalid("WHP config mismatch"));
        }
        // A panic in create_vm leaves the previous weak slot intact.
        let mut slot = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(invalid("P013: live WHP partition already active"));
        }
        if config.cpuid_policy.is_empty() {
            config.cpuid_policy = crate::boot::cpuid::default_whp_cpuid_policy(config.vcpu_count)?;
        }
        // WHP enforces the probed deadline capability on every CPUID answer.
        options.configure_vm(&mut config, true)?;
        let hv = fyrun_hypervisor_whp::WhpFactory.create_vm(config)?;
        *slot = Some(Arc::downgrade(&hv));
        drop(slot);
        Self::assemble(topology, hv, boot, options, true)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn kvm(topology: Topology, config: fyrun_types::VmConfig, boot: Boot<'_>) -> Result<Self> {
        Self::kvm_with_platform(topology, config, boot, PlatformOptions::default())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn kvm_with_platform(
        topology: Topology,
        config: fyrun_types::VmConfig,
        boot: Boot<'_>,
        options: PlatformOptions,
    ) -> Result<Self> {
        use fyrun_hypervisor::HypervisorFactory;
        if config.vcpu_count != topology.blueprint.vcpu_count || config.arch != GuestArch::X86_64 {
            return Err(invalid("KVM config mismatch"));
        }
        let mut config = config;
        if options.apple_profile.is_some() {
            options.configure_vm(
                &mut config,
                fyrun_hypervisor_kvm::caps::probe_host_caps()?.tsc_deadline_supported,
            )?;
        }
        let hv = fyrun_hypervisor_kvm::KvmFactory.create_vm(config)?;
        if !hv.caps().split_irqchip {
            return Err(VmmError::Unsupported("Q35 requires KVM split irqchip"));
        }
        Self::assemble(topology, hv, boot, options, true)
    }

    pub fn bus(&self) -> &DeviceBus {
        &self.bus
    }
    pub fn memory(&self) -> &dyn GuestMemory {
        self.memory.mem.as_ref()
    }
    /// Shared DMA view for caller-supplied PCI functions. Mappings remain owned by the machine.
    pub fn dma_memory(&self) -> Arc<dyn GuestMemory> {
        self.memory.mem.clone()
    }
    pub fn interrupts(&self) -> &Arc<Interrupts> {
        &self.irq
    }
    pub fn topology(&self) -> &Topology {
        &self.topology
    }
    /// Drain asynchronous pool updates without exposing a second PCI writer.
    pub fn flush_gpu_pool(&self) -> Result<()> {
        self.gpu
            .as_ref()
            .ok_or_else(|| device("GPU not attached"))?
            .flush_pool()
    }
    pub fn is_stopped(&self) -> bool {
        self.control.stopped()
    }
    pub fn terminal(&self) -> Result<Run> {
        self.control.outcome()
    }
    pub(crate) fn idle(&self) -> Result<()> {
        if self.closed || self.failed_load || !self.workers.is_empty() {
            return Err(device(
                "machine closed, failed restore or workers not joined",
            ));
        }
        self.control.outcome()?;
        Ok(())
    }
    pub fn with_cpu<T>(
        &mut self,
        id: usize,
        f: impl FnOnce(&mut dyn HypervisorVcpu) -> Result<T>,
    ) -> Result<T> {
        self.idle()?;
        let cpu = self.cpus.get(id).ok_or_else(|| invalid("CPU index"))?;
        let mut cpu = lock(&cpu.vcpu)?;
        f(cpu.as_mut())
    }
    pub fn attach_image(
        &mut self,
        slot: PciSlot,
        path: impl AsRef<std::path::Path>,
        format: fyrun_types::DiskFormat,
        gsi: u32,
    ) -> Result<()> {
        use fyrun_types::DiskFormat;
        let disk: Arc<dyn BlockBackend> = match format {
            DiskFormat::RawSparse => {
                Arc::new(fyrun_storage::RawImageBackend::open_read_only(path, 512)?)
            }
            DiskFormat::Qcow2V3 => Arc::new(fyrun_storage::Qcow2ReadBackend::open_read_only(path)?),
        };
        self.attach_nvme(slot, disk, gsi)
    }
    pub fn attach_nvme(
        &mut self,
        slot: PciSlot,
        block: Arc<dyn BlockBackend>,
        gsi: u32,
    ) -> Result<()> {
        self.idle()?;
        if gsi >= 24 {
            return Err(invalid("NVMe GSI"));
        }
        let (routed, irq) = self.pci_irq(slot, 0)?;
        // Direct-boot callers may still supply a board-specific IRQ. A firmware
        // machine must agree with the INTA entry published in PCI0._PRT.
        let irq = if gsi == routed {
            irq
        } else if self
            .topology
            .plan
            .ranges
            .iter()
            .any(|r| r.kind == fyrun_types::AddressRangeKind::Firmware)
        {
            return Err(invalid("OVMF NVMe GSI disagrees with _PRT"));
        } else {
            self.irq.for_slot(slot as u8)
        };
        self.install_nvme(slot, block, irq, gsi)
    }
    pub fn resume(&mut self) -> Result<()> {
        self.idle()?;
        if self.rejected_load {
            return Err(device(
                "restore failed, reload a valid snapshot before resume",
            ));
        }
        if let Some(error) = self.gpu.as_ref().and_then(|gpu| gpu.fault()) {
            self.control.fail(error.clone());
            return Err(error);
        }
        // Advance writable disk mtime before vCPUs start running (both cold
        // boot and after a successful restore) so any subsequent write diverges
        // from an earlier snapshot even within the same filesystem clock tick.
        for (slot, backend) in &self.writable_disks {
            if !backend.caps().read_only {
                backend
                    .bump_modified_before_run()
                    .map_err(|e| device(format!("prepare writable disk {slot} before run: {e}")))?;
            }
        }
        self.control.begin()?;
        if self.notify_on_resume {
            self.notify_gpu_resume();
        }
        self.notify_on_resume = true;
        // ReimsGpu exposes a mutex-backed sticky error only. Poll once per
        // machine, even when the guest is in HLT. Hot exits use the existing
        // atomic stop flag. Synchronous MMIO faults are checked inline.
        if let Some(gpu) = self.gpu.clone() {
            let control = self.control.clone();
            let monitor = Builder::new()
                .name("x86-gpu-fault".into())
                .spawn(move || {
                    while !control.stopped() {
                        if let Some(error) = gpu.fault() {
                            control.fail(error);
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                })
                .map_err(device)
                .inspect_err(|e| self.control.fail(e.clone()))?;
            self.workers.push(monitor);
        }
        match self
            .endpoints
            .start(self.control.clone(), self.platform.clock.clone())
        {
            Ok(Some(worker)) => self.workers.push(worker),
            Ok(None) => {}
            Err(e) => {
                self.control.fail(e);
                return self.join().map(drop);
            }
        }
        for (id, cpu) in self.cpus.iter().enumerate() {
            let runner = Runner {
                cpu: cpu.clone(),
                bus: self.bus.clone(),
                irq: self.irq.clone(),
                control: self.control.clone(),
                gpu: self.gpu.clone(),
            };
            match Builder::new()
                .name(format!("x86-{id}"))
                .spawn(move || runner.worker())
            {
                Ok(h) => self.workers.push(h),
                Err(e) => {
                    self.control.fail(device(e));
                    return self.join().map(drop);
                }
            }
        }
        Ok(())
    }
    pub fn join(&mut self) -> Result<Run> {
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                self.control.fail(device("vCPU unwind"))
            }
        }
        if let Some(error) = self.gpu.as_ref().and_then(|gpu| gpu.fault()) {
            self.control.fail(error);
        }
        self.control.outcome()
    }
    pub fn pause(&mut self) -> Result<Run> {
        self.control.stop(Run::Stop);
        self.join()
    }
    /// Request terminal shutdown and reap every worker, preserving a prior guest exit.
    pub fn stop(&mut self) -> Result<Run> {
        self.control.stop(Run::Shutdown);
        self.join()
    }
    fn teardown(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let stopped = self.pause().and_then(|reason| {
            if matches!(reason, Run::Shutdown | Run::Reboot)
                && let Some(store) = self.vars.take()
            {
                store.flush(self.memory())?;
            }
            Ok(())
        });
        self.cpus.clear();
        let gpu = if let Some(gpu) = self.gpu.take() {
            catch_unwind(AssertUnwindSafe(|| gpu.close())).unwrap_or_else(|_| {
                std::mem::forget(gpu);
                Err(device("GPU close panic"))
            })
        } else {
            Ok(())
        };
        let wireless = self.wireless.take().map_or(Ok(()), |mut work| work.close());
        let endpoints = self.endpoints.close();
        let unmapped = self.memory.unmap();
        let mut failures = [stopped, gpu, wireless, endpoints, unmapped]
            .into_iter()
            .filter_map(|r| r.err());
        match failures.next() {
            None => Ok(()),
            Some(first) => Err(failures.fold(first, |a, b| {
                VmmError::Device(format!("{a}, teardown: {b}"))
            })),
        }
    }
    pub fn close(mut self) -> Result<()> {
        self.teardown()
    }
}
impl Drop for Machine {
    fn drop(&mut self) {
        if let Err(e) = self.teardown() {
            eprintln!("machine drop: {e}")
        }
    }
}
