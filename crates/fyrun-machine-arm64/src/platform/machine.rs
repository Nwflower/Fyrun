//! Complete ARM64 `vmapple` machine: GICv3, timer, PL011, RTC, PSCI, PCIe devices, FDT, and VMState.
use super::codec::{
    restore_machine_vmstate, restore_smp_vmstate, save_machine_vmstate, save_smp_vmstate,
};
use super::devices::{self, Arm64MachineBackends, AttachedDevices};
use super::fdt::build_vmapple_fdt_with_chosen;
use super::pcie::PciHost;
use super::pl011::Pl011;
use super::psci::Psci;
use super::rtc::Pl031;
use super::timer::GenericTimer;
pub use super::vcpu_plat::Arm64VcpuPlatform;
use super::vcpu_plat::PlatformContext;
use super::vmapple_aux::{AUX_SIZE, VmappleAux};
use super::{AUX_BASE, Arm64MachineConfig, Arm64MachineProfile, vmapple_machine::VmappleDevices};
use crate::atomic::{AtomicOp, ExclusiveMonitor};
use crate::gic::GicV3;
use crate::smp::{TlbiBroadcast, VcpuWake};
use crate::{CpuState, HvcOutcome, Invalidate, Platform, Pstate};
use fyrun_core::bus::DeviceBus;
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{BusAccessResult, Gpa, GuestMemory, MmioHandler, VmmError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Arm64Machine {
    config: Arm64MachineConfig,
    // Field drop order: `devices` (including native GPU) must drop before `context`
    // releases its RAM lease and `GuestMemoryManager` shared section backing.
    devices: AttachedDevices,
    pci: Arc<PciHost>,
    vmapple: Option<Arc<VmappleDevices>>,
    uart: Arc<Pl011>,
    aux: Arc<VmappleAux>,
    context: PlatformContext,
    pub(super) profile: Option<super::profile::RuntimeProfile>,
    pub(crate) gate: crate::smp::PauseGate,
    usb_clock: Mutex<Option<Instant>>,
    fdt: Vec<u8>,
    pub(super) xnu: Option<super::xnu_boot::Handoff>,
}

impl Arm64Machine {
    pub fn new(config: Arm64MachineConfig) -> Result<Self, VmmError> {
        Self::new_with_backends(config, Arm64MachineBackends::default())
    }

    pub fn new_with_backends(
        mut config: Arm64MachineConfig,
        mut backends: Arm64MachineBackends,
    ) -> Result<Self, VmmError> {
        let profile = backends
            .tuning_profile
            .take()
            .map(|p| super::profile::RuntimeProfile::apply(p, &mut config.exec_config))
            .transpose()?;
        config.validate()?;
        config.exec_config.validate()?;
        let layout = config.memory_layout()?;
        let share_guest_ram = backends
            .native_gpu
            .as_ref()
            .is_some_and(|gpu| gpu.import_guest_ram);
        let memory =
            super::ram::allocate_guest_ram(layout, config.platform.ram_size, share_guest_ram)?;
        let bus = Arc::new(DeviceBus::new());
        let mem_dyn: Arc<dyn GuestMemory> = memory.clone();
        let gic = GicV3::new(config.vcpu_count, mem_dyn)?;
        let addr_map = config.address_map();
        bus.register_mmio(Gpa(addr_map.gicd), addr_map.gicd_size, gic.dist_handler())?;
        if let Some(its) = addr_map.its {
            bus.register_mmio(Gpa(its), addr_map.its_size, gic.its_handler())?;
        }
        bus.register_mmio(Gpa(addr_map.gicr), addr_map.gicr_size, gic.redist_handler())?;
        let timer = GenericTimer::new(config.vcpu_count, config.cntfrq_hz, gic.clone())?;
        let uart = Pl011::new(gic.clone(), addr_map.pl011_intid);
        if let Some(sink) = backends.tx_sink.take() {
            uart.set_tx_sink(Some(sink))?;
        }
        let uart_handler: Arc<dyn MmioHandler> = uart.clone();
        bus.register_mmio(Gpa(addr_map.pl011), addr_map.pl011_size, uart_handler)?;
        let rtc = Pl031::new(timer.clone(), gic.clone(), addr_map.pl031_intid)?;
        let rtc_handler: Arc<dyn MmioHandler> = rtc.clone();
        bus.register_mmio(Gpa(addr_map.pl031), addr_map.pl031_size, rtc_handler)?;
        let aux = VmappleAux::new(config.platform.clone(), config.vcpu_count)?;

        let psci = Psci::for_board(
            config.vcpu_count,
            config.profile == Arm64MachineProfile::Vmapple,
            backends.vmapple_ecid,
        )?;
        let pci = PciHost::new(&bus, memory.clone(), gic.clone(), layout)?;
        let vmapple = match config.profile {
            Arm64MachineProfile::LinuxVirt => {
                backends.legacy_sound = true;
                bus.register_mmio(Gpa(AUX_BASE), AUX_SIZE, aux.clone())?;
                None
            }
            Arm64MachineProfile::Vmapple => Some(VmappleDevices::attach(
                &config,
                &mut backends,
                &bus,
                &pci,
                &memory,
                timer.clone(),
            )?),
        };
        let chosen = std::mem::take(&mut backends.chosen);
        let devices =
            devices::attach_all_with_backends(&pci, &bus, &memory, &config.platform, backends)?;
        if vmapple.is_some() {
            devices.xhci.attach_keyboard(super::UsbPorts::KEYBOARD)?;
        }
        let monitor = ExclusiveMonitor::shared(usize::from(config.vcpu_count));
        let tlbi = TlbiBroadcast::shared();
        monitor.try_attach_tlbi(tlbi.clone())?;
        if config.profile == Arm64MachineProfile::Vmapple {
            tlbi.set_cpu_profile(crate::Arm64CpuProfile::Vmapple)?;
        }
        let wake = pci.wake.clone();
        let fdt = if vmapple.is_some() {
            Vec::new()
        } else {
            let fdt = build_vmapple_fdt_with_chosen(&config.platform, config.vcpu_count, &chosen)?;
            let ram_end = config
                .platform
                .ram_base
                .0
                .checked_add(config.platform.ram_size)
                .ok_or_else(|| VmmError::InvalidConfig("RAM range overflow".into()))?;
            let fdt_end = config
                .fdt_pa
                .checked_add(fdt.len() as u64)
                .ok_or_else(|| VmmError::InvalidConfig("FDT range overflow".into()))?;
            if config.fdt_pa < config.platform.ram_base.0 || fdt_end > ram_end {
                return Err(VmmError::InvalidConfig(
                    "FDT does not fit inside guest RAM".into(),
                ));
            }
            if (config.fdt_pa..fdt_end).contains(&config.entry_pc)
                || chosen
                    .initrd_range
                    .is_some_and(|(start, end)| start < fdt_end && config.fdt_pa < end)
            {
                return Err(VmmError::InvalidConfig(
                    "FDT overlaps entry or initrd".into(),
                ));
            }
            memory.write_gpa(Gpa(config.fdt_pa), &fdt)?;
            fdt
        };
        let fw_lease = vmapple.as_ref().map(|v| v.firmware.lease()).transpose()?;
        let ram_len = usize::try_from(config.platform.ram_size)
            .map_err(|_| VmmError::InvalidConfig("ram_size exceeds host usize".into()))?;
        let ram_lease = memory.acquire_lease(Gpa(config.platform.ram_base.0), ram_len)?;
        Ok(Self {
            gate: crate::smp::PauseGate::new(config.vcpu_count),
            usb_clock: Mutex::new(None),
            profile,
            context: PlatformContext {
                standalone: true,
                addr_map,
                fw_lease,
                ram_base: config.platform.ram_base.0,
                ram_size: config.platform.ram_size,
                vcpu_count: config.vcpu_count,
                memory,
                bus,
                gic,
                timer,
                rtc,
                psci,
                monitor,
                tlbi,
                wake,
                ram_lease,
            },
            config,
            uart,
            aux,
            vmapple,
            pci,
            devices,
            fdt,
            xnu: None,
        })
    }

    pub fn vmapple(&self) -> Option<&Arc<VmappleDevices>> {
        self.vmapple.as_ref()
    }
    pub fn trigger_power_button(&self) -> Result<(), VmmError> {
        self.vmapple()
            .ok_or(VmmError::Unsupported("no PL061 on LinuxVirt"))?
            .gpio
            .trigger_power_button()
    }
    pub fn config(&self) -> &Arm64MachineConfig {
        &self.config
    }
    pub fn memory(&self) -> &Arc<GuestMemoryManager> {
        &self.context.memory
    }
    pub fn bus(&self) -> &Arc<DeviceBus> {
        &self.context.bus
    }
    pub fn gic(&self) -> &Arc<GicV3> {
        &self.context.gic
    }
    pub fn timer(&self) -> &Arc<GenericTimer> {
        &self.context.timer
    }
    pub fn uart(&self) -> &Arc<Pl011> {
        &self.uart
    }
    pub fn rtc(&self) -> &Arc<Pl031> {
        &self.context.rtc
    }
    pub fn aux(&self) -> &Arc<VmappleAux> {
        &self.aux
    }
    pub fn psci(&self) -> &Arc<Psci> {
        &self.context.psci
    }
    pub fn pci(&self) -> &Arc<PciHost> {
        &self.pci
    }
    pub fn devices(&self) -> &AttachedDevices {
        &self.devices
    }
    /// Resets the shared xHCI microframe pacing baseline (used on pause, resume, and reset).
    pub(crate) fn freeze_usb_clock(&self) {
        *self.usb_clock.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Advances xHCI 125 us microframes from host time while running and unfrozen.
    /// Shared by both the SMP/JIT runner and external runners (Monitor).
    pub fn service_usb_clock(&self) -> Result<(), VmmError> {
        let mut last = self.usb_clock.lock().unwrap_or_else(|p| p.into_inner());
        if self.gate.paused() || self.gate.frozen() || !self.devices.xhci.running()? {
            *last = None;
            return Ok(());
        }
        let now = Instant::now();
        let prev = *last.get_or_insert(now);
        let step = (now.saturating_duration_since(prev).as_micros() / 125).min(u128::from(u32::MAX))
            as u32;
        if step > 0 {
            self.devices.xhci.advance_microframes(step)?;
            *last = Some(prev + Duration::from_micros(u64::from(step) * 125));
        }
        Ok(())
    }

    /// Retry deferred host transfers and shared xHCI pacing from BSP or an external event loop.
    pub fn service_peripherals(&self) -> Result<(), VmmError> {
        self.service_usb_clock()?;
        if self.devices.poll_audio {
            for sound in &self.devices.virtio_sound {
                sound.poll()?;
            }
        }
        if let Some(port) = &self.devices.host_port {
            port.poll(&self.devices.xhci)?;
        }
        if let Some(console) = &self.devices.virtio_console {
            console.poll()?;
        }
        if let Some(radio) = &self.devices.radio {
            drop(radio.pause()?);
        }
        Ok(())
    }
    pub(crate) fn polls_peripherals(&self) -> bool {
        self.devices.host_port.is_some()
            || self.devices.virtio_console.is_some()
            || self.devices.xhci.running().unwrap_or(false)
    }
    fn inject_key_inner(
        &self,
        evdev: Option<u16>,
        hid: Option<u8>,
        pressed: bool,
    ) -> Result<(), VmmError> {
        if self.vmapple.is_some() && self.devices.xhci.has_keyboard(super::UsbPorts::KEYBOARD)? {
            let usage = hid
                .or_else(|| evdev.and_then(super::gpu::hid_keymap::evdev_to_hid_usage))
                .filter(|&u| matches!(u, 4..=231))
                .ok_or_else(|| VmmError::InvalidConfig("unsupported key".into()))?;
            self.devices
                .xhci
                .key(super::UsbPorts::KEYBOARD, usage, pressed)?;
        } else {
            let code = evdev
                .or_else(|| {
                    hid.and_then(|u| super::gpu::hid_keymap::hid_usage_to_evdev(u16::from(u)))
                })
                .filter(|&c| (1..=248).contains(&c))
                .ok_or_else(|| VmmError::InvalidConfig("unsupported key".into()))?;
            self.devices
                .virtio_input_keyboard
                .injector()
                .send_key(code, pressed)?;
        }
        self.context.wake.notify_all();
        Ok(())
    }
    /// Injects a Linux evdev key event through the machine's single active keyboard path.
    pub fn inject_key(&self, code: u16, pressed: bool) -> Result<(), VmmError> {
        if !(1..=248).contains(&code) {
            return Err(VmmError::InvalidConfig("unsupported key".into()));
        }
        self.inject_key_inner(Some(code), None, pressed)
    }
    /// Injects a USB HID Usage Page 0x07 key event through the machine's single active keyboard path.
    pub fn inject_hid_key(&self, usage: u16, pressed: bool) -> Result<(), VmmError> {
        let hid = u8::try_from(usage)
            .ok()
            .filter(|&u| matches!(u, 4..=231))
            .ok_or_else(|| VmmError::InvalidConfig("unsupported key".into()))?;
        self.inject_key_inner(None, Some(hid), pressed)
    }
    pub fn keyboard(&self) -> fyrun_devices::virtio::VirtioInputInjector {
        self.devices.virtio_input_keyboard.injector()
    }
    pub fn tablet(&self) -> fyrun_devices::virtio::VirtioInputInjector {
        self.devices.virtio_input_tablet.injector()
    }
    pub fn gpu_display(&self, index: u32) -> Result<fyrun_devices::virtio::GpuDisplay, VmmError> {
        if let Some(frame) = self.devices.gpu.native_display(index) {
            return frame;
        }
        self.devices.virtio_gpu.gpu_display(index)
    }
    pub fn push_rx_bytes(&self, bytes: &[u8]) -> Result<(), VmmError> {
        self.uart.push_rx_bytes(bytes)?;
        self.context.wake.notify_all();
        Ok(())
    }
    pub fn profile_sha256(&self) -> Option<[u8; 32]> {
        self.profile.as_ref().map(|p| p.digest)
    }
    pub fn host_simd_cap(&self) -> fyrun_types::HostSimdCap {
        self.profile
            .as_ref()
            .map_or(fyrun_types::HostSimdCap::Auto, |p| p.cap)
    }
    pub fn monitor(&self) -> &Arc<ExclusiveMonitor> {
        &self.context.monitor
    }
    pub fn tlbi_broadcast_hub(&self) -> &Arc<TlbiBroadcast> {
        &self.context.tlbi
    }
    pub fn wake(&self) -> &Arc<VcpuWake> {
        &self.context.wake
    }
    pub fn begin_external_run(
        self: &Arc<Self>,
        realtime: bool,
    ) -> Result<crate::smp::ExternalRunSession, VmmError> {
        self.gate.begin_external(Arc::clone(self), realtime)
    }
    pub fn fdt(&self) -> &[u8] {
        &self.fdt
    }
    pub fn fdt_pa(&self) -> u64 {
        self.config.fdt_pa
    }

    /// Acquires an independent per-vCPU platform handle sharing memory, GICv3, bus, and SMP hubs.
    pub fn vcpu_platform(&self, _vcpu: u16) -> Result<Arm64VcpuPlatform, VmmError> {
        self.context.fork()
    }

    pub fn initial_cpu_state(&self) -> CpuState {
        let mut cpu = CpuState {
            pc: self.config.entry_pc,
            ..CpuState::default()
        };
        cpu.x[0] = self.config.fdt_pa;
        cpu.pstate = Pstate::default();
        cpu.sp_el1 = self
            .config
            .platform
            .ram_base
            .0
            .wrapping_add(self.config.platform.ram_size)
            .wrapping_sub(0x1000);
        cpu.sys.cntfrq_el0 = self.config.cntfrq_hz;
        if let Some(boot) = &self.xnu {
            cpu.pc = boot.entry;
            cpu.x[0] = boot.args_gpa;
            cpu.sys.cpacr_el1 = 3 << 20;
            cpu.sys.sctlr_el1 = 0;
        }
        cpu
    }

    pub fn save_vmstate(&self, cpu: &CpuState) -> Result<Vec<u8>, VmmError> {
        save_machine_vmstate(self, cpu)
    }
    pub fn restore_vmstate(&self, bytes: &[u8]) -> Result<CpuState, VmmError> {
        restore_machine_vmstate(self, bytes)
    }
    pub fn save_smp_vmstate(&self, cpus: &[CpuState]) -> Result<Vec<u8>, VmmError> {
        save_smp_vmstate(self, cpus)
    }
    pub fn restore_smp_vmstate(&self, bytes: &[u8]) -> Result<Vec<CpuState>, VmmError> {
        restore_smp_vmstate(self, bytes)
    }
    pub fn load_snapshot(&self, bytes: &[u8]) -> Result<CpuState, VmmError> {
        restore_machine_vmstate(self, bytes)
    }
    pub fn clear_exclusive(&self) -> Result<(), VmmError> {
        self.context.monitor.clear_all()
    }
    /// Reset the stopped machine's CPU handover and transport state before a fresh run.
    pub fn reset(&self) -> Result<(), VmmError> {
        self.context.psci.reset()?;
        for vcpu in 0..self.config.vcpu_count {
            self.context.timer.quiesce_vcpu(vcpu)?;
        }
        for device in [
            &self.devices.virtio_vsock,
            &self.devices.virtio_fs,
            &self.devices.virtio_console,
        ]
        .into_iter()
        .flatten()
        {
            device.reset()?;
        }
        if let Some(avp) = self.vmapple() {
            avp.reset(self.gic())?;
            self.devices.virtio_blk.reset()?;
        }
        if let Some(boot) = &self.xnu {
            boot.install(self.context.memory.as_ref())?;
        } else if self.vmapple.is_none() {
            self.context
                .memory
                .write_gpa(Gpa(self.fdt_pa()), self.fdt())?;
        }
        self.context.monitor.clear_all()?;
        self.freeze_usb_clock();
        self.context.wake.clear_stop();
        Ok(())
    }
    pub fn advance_time(&self, ticks: u64) -> Result<(), VmmError> {
        self.context.timer.advance(ticks)?;
        self.context.rtc.sync()
    }
    pub fn map_msi_event(
        &self,
        device_id: u32,
        event_id: u32,
        lpi: u32,
        vcpu: u16,
    ) -> Result<(), VmmError> {
        self.context
            .gic
            .map_msi_event(device_id, event_id, lpi, vcpu)
    }
}

impl Platform for Arm64Machine {
    fn read(&mut self, gpa: Gpa, bytes: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.context.read(gpa, bytes)
    }
    fn write(&mut self, gpa: Gpa, bytes: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.context.write(gpa, bytes)
    }
    fn cntvct(&mut self, _vcpu: u16, _retired: u64) -> Result<u64, VmmError> {
        self.context.cntvct(_vcpu, _retired)
    }
    fn hvc(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
    ) -> Result<HvcOutcome, VmmError> {
        self.context.hvc(vcpu, imm, registers)
    }
    fn smc_with_pauth(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
        pauth: &crate::PauthKeys,
    ) -> Result<HvcOutcome, VmmError> {
        self.context.smc_with_pauth(vcpu, imm, registers, pauth)
    }
    fn hvc_with_pauth(
        &mut self,
        vcpu: u16,
        imm: u16,
        registers: &mut [u64; 31],
        pauth: &mut crate::PauthKeys,
    ) -> Result<HvcOutcome, VmmError> {
        self.context.hvc_with_pauth(vcpu, imm, registers, pauth)
    }
    fn sysreg_read(&mut self, vcpu: u16, id: u16) -> Result<Option<u64>, VmmError> {
        self.context.sysreg_read(vcpu, id)
    }
    fn sysreg_write(&mut self, vcpu: u16, id: u16, value: u64) -> Result<bool, VmmError> {
        self.context.sysreg_write(vcpu, id, value)
    }
    fn pending_irq(&mut self, vcpu: u16) -> Result<Option<u32>, VmmError> {
        self.context.pending_irq(vcpu)
    }
    fn wfi(&mut self, vcpu: u16) -> Result<bool, VmmError> {
        self.service_peripherals()?;
        self.context.wfi(vcpu)
    }
    fn irq_flag(&self, vcpu: u16) -> Option<Arc<std::sync::atomic::AtomicU32>> {
        self.context.irq_flag(vcpu)
    }
    fn isr_flag(&self, vcpu: u16) -> Option<Arc<std::sync::atomic::AtomicU32>> {
        self.context.isr_flag(vcpu)
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        self.context.exclusive_monitor()
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        self.context.is_ram_pa(pa, len)
    }
    fn is_smp(&self) -> bool {
        self.context.is_smp()
    }
    fn read_ram_scalar(&mut self, pa: Gpa, bytes: &mut [u8]) -> Result<bool, VmmError> {
        self.context.read_ram_scalar(pa, bytes)
    }
    fn write_ram_scalar(&mut self, pa: Gpa, bytes: &[u8]) -> Result<bool, VmmError> {
        self.context.write_ram_scalar(pa, bytes)
    }
    fn atomic_ram(
        &mut self,
        pa: Gpa,
        op: AtomicOp,
        operand: u64,
        compare: u64,
        bytes: u8,
    ) -> Result<Option<u64>, VmmError> {
        self.context.atomic_ram(pa, op, operand, compare, bytes)
    }
    fn cas_pair_ram(
        &mut self,
        pa: Gpa,
        expected: u128,
        desired: u128,
        bytes: u8,
    ) -> Result<Option<u128>, VmmError> {
        self.context.cas_pair_ram(pa, expected, desired, bytes)
    }
    fn tlbi_broadcast(&self, kind: Invalidate, operand: u64) {
        self.context.tlbi_broadcast(kind, operand)
    }
    fn ic_broadcast(&self, pa: Option<u64>) {
        self.context.ic_broadcast(pa)
    }
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        self.context.tlbi_sync()
    }
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
impl fyrun_jit::JitPlatform for Arm64Machine {
    const INLINE_CORE_REGS: bool = true;

    fn pac_hvc_fast(&self) -> Option<Arc<dyn fyrun_arm64::native::PacHvcFast>> {
        self.context.pac_hvc_fast()
    }

    fn ram(&self) -> Option<fyrun_jit::Ram<'_>> {
        self.context.ram()
    }
}
