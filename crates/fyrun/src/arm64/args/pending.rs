use super::*;
// Keep paths and missing options unresolved until all flags have been read.
pub(super) struct Pending<'a> {
    pub(super) image: Option<&'a Path>,
    pub(super) load_addr: Option<u64>,
    pub(super) entry_pc: Option<u64>,
    pub(super) initrd: Option<&'a Path>,
    pub(super) cmdline: Option<&'a str>,
    pub(super) dtb_out: Option<&'a Path>,
    pub(super) cpus: u16,
    pub(super) memory_mib: u64,
    pub(super) engine: EngineRequest,
    pub(super) monitor: Option<&'a Path>,
    pub(super) pauth: PauthPolicy,
    pub(super) budget: Option<u64>,
    pub(super) control: Option<ControlEndpointSpec>,
    pub(super) profile_path: Option<&'a str>,
    pub(super) display: Option<GpuDisplayConfig>,
    pub(super) reims_gpu_ram_import: Option<bool>,
    pub(super) slice_budget: u64,
    pub(super) net_nat: bool,
    pub(super) forwards: Vec<PortForwardSpec>,
    pub(super) pool: Option<u64>,
    pub(super) vsock_cid: Option<u64>,
    pub(super) vsock_socket: Option<fyrun_host::IpcAddress>,
    pub(super) plugin_path: Option<&'a str>,
    pub(super) devices: crate::shared::device_options::Options<'a>,
    pub(super) boot: BootOptions<'a>,
    pub(super) sound: bool,
    pub(super) microphone: bool,
    pub(super) board: Arm64MachineProfile,
    pub(super) firmware: Option<&'a Path>,
    pub(super) xnu: bool,
    pub(super) realtime: bool,
    pub(super) nvme: Option<DiskArg<'a>>,
    pub(super) virtio_blk: Option<DiskArg<'a>>,
    pub(super) load_state: Option<&'a Path>,
    pub(super) save_state: Option<&'a Path>,
    pub(super) serial_log: Option<&'a Path>,
    pub(super) emit_jit_stats: bool,
    pub(super) telemetry_log: Option<&'a Path>,
    pub(super) quiet_serial: bool,
    pub(super) expect: Option<&'a str>,
    pub(super) timeout: Option<Duration>,
    pub(super) explicit_board: bool,
    pub(super) explicit_slice_budget: bool,
    pub(super) explicit_jit_stats: bool,
}
impl Default for Pending<'_> {
    fn default() -> Self {
        Self {
            image: None,
            load_addr: None,
            entry_pc: None,
            initrd: None,
            cmdline: None,
            dtb_out: None,
            cpus: 1,
            memory_mib: DEFAULT_MEMORY_MIB,
            engine: EngineRequest::Auto,
            monitor: None,
            pauth: PauthPolicy::FullQarma5,
            budget: None,
            control: None,
            profile_path: None,
            display: None,
            reims_gpu_ram_import: None,
            slice_budget: DEFAULT_SLICE_BUDGET,
            net_nat: false,
            forwards: Vec::new(),
            pool: None,
            vsock_cid: None,
            vsock_socket: None,
            plugin_path: None,
            devices: crate::shared::device_options::Options::default(),
            boot: BootOptions::default(),
            sound: false,
            microphone: false,
            board: Arm64MachineProfile::LinuxVirt,
            firmware: None,
            xnu: false,
            realtime: false,
            nvme: None,
            virtio_blk: None,
            load_state: None,
            save_state: None,
            serial_log: None,
            emit_jit_stats: cfg!(feature = "jit-stats"),
            telemetry_log: None,
            quiet_serial: false,
            expect: None,
            timeout: None,
            explicit_board: false,
            explicit_slice_budget: false,
            explicit_jit_stats: false,
        }
    }
}

impl<'a> Pending<'a> {
    pub(super) fn set_dimension(&mut self, flag: &str, value: &str) -> Result<(), String> {
        let n = value
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=4096).contains(n))
            .ok_or_else(|| format!("{flag} must be in 1..=4096"))?;
        let mode = self.display.get_or_insert(GpuDisplayConfig {
            width: 640,
            height: 480,
            scanouts: 1,
        });
        if flag == "--display-width" {
            mode.width = n;
        } else {
            mode.height = n;
        }
        Ok(())
    }
    fn validate_boot(&mut self) -> Result<(), String> {
        if self.xnu && self.boot.needs_video(self.devices.gpu.is_some()) && !self.explicit_board {
            self.board = Arm64MachineProfile::Vmapple;
        }
        self.boot.validate(
            self.board,
            self.devices.gpu.is_some(),
            self.xnu,
            self.initrd.is_some(),
        )?;
        if self.reims_gpu_ram_import.is_some() && self.devices.gpu.is_none() {
            return Err("--reims-gpu-ram-import requires --reims-gpu-lib".into());
        }
        if self.board != Arm64MachineProfile::Vmapple && (self.sound || self.microphone) {
            return Err("--virtio-sound and --microphone require --machine-profile vmapple".into());
        }
        if self.board == Arm64MachineProfile::Vmapple {
            if self.cpus > 32 || self.memory_mib > ((1 << 40) - RAM_BASE) >> 20 {
                return Err("vmapple supports at most 32 CPUs and RAM ending at 1 TiB".into());
            }
            if self.initrd.is_some()
                || self.dtb_out.is_some()
                || (!self.xnu && self.cmdline.is_some())
            {
                return Err(
                    "vmapple has no Linux FDT: omit --dtb-out, --initrd and non-XNU --cmdline"
                        .into(),
                );
            }
        }
        if self.firmware.is_some()
            && (self.board != Arm64MachineProfile::Vmapple
                || self.image.is_some()
                || self.xnu
                || self.load_addr.is_some()
                || self.entry_pc.is_some())
        {
            return Err("--firmware requires --machine-profile vmapple without --image, --kernel, --xnu-boot, --load-addr or --entry".into());
        }
        if self.image.is_none() && self.firmware.is_none() {
            return Err("either --image or --kernel is required (or vmapple --firmware)".into());
        }
        Ok(())
    }
    fn validate_xnu(&self) -> Result<(), String> {
        if self.xnu {
            if self.initrd.is_some() || self.dtb_out.is_some() {
                return Err("--xnu-boot conflicts with --initrd and --dtb-out".into());
            }
            if self.cmdline.is_some_and(|s| s.len() >= 608)
                || self.load_addr.is_some_and(|n| n % 16384 != 0)
            {
                return Err(
                "--xnu-boot needs a 16 KiB aligned load address and at most 607 command-line bytes"
                    .into(),
            );
            }
        }
        Ok(())
    }
    fn channels(&mut self) -> Result<Option<channels::PluginSpec>, String> {
        if self.net_nat && self.devices.network.is_some() {
            return Err("--net-nat conflicts with --net-mode".into());
        }
        if self.net_nat {
            self.devices.network = Some(Default::default());
        }
        if !self.forwards.is_empty() {
            let net = self
                .devices
                .network
                .as_mut()
                .ok_or("--port-forward requires --net-nat or --net-mode nat")?;
            net.port_forwards = std::mem::take(&mut self.forwards);
            net.validate().map_err(|e| format!("--port-forward: {e}"))?;
        }
        if let (Some(net), Some(mac)) = (&mut self.devices.network, self.devices.net_mac) {
            net.guest_mac = mac;
            net.validate().map_err(|e| format!("--net-mac: {e}"))?;
        }
        let control_addr = match &self.control {
            Some(ControlEndpointSpec::NamedPipe(s)) => {
                Some(fyrun_host::IpcAddress::NamedPipe(s.clone()))
            }
            Some(ControlEndpointSpec::UnixSocket(s)) => {
                Some(fyrun_host::IpcAddress::UnixSocket(s.into()))
            }
            _ => None,
        };
        self.devices
            .validate(&[self.vsock_socket.as_ref(), control_addr.as_ref()])?;
        let plugin = self
            .plugin_path
            .map(channels::PluginSpec::parse)
            .transpose()
            .map_err(|e| format!("--plugin-spec: {e}"))?;
        if let Some(spec) = &plugin {
            self.devices.validate(&[Some(&spec.endpoint)])?;
        }
        Ok(plugin)
    }
    fn validate_layout(&mut self) -> Result<Arm64MachineConfig, String> {
        let ram_size = self
            .memory_mib
            .checked_mul(MemoryLayout::MIB)
            .filter(|n| *n <= isize::MAX as u64)
            .ok_or("--memory-mib exceeds address space")?;
        let ram_end = RAM_BASE
            .checked_add(ram_size)
            .ok_or("--memory-mib overflows physical address space")?;
        if self.vsock_socket.is_some() {
            self.vsock_cid.get_or_insert(3);
        }
        for (flag, addr) in [("--load-addr", self.load_addr), ("--entry", self.entry_pc)] {
            let Some(addr) = addr else { continue };
            if addr & 3 != 0 || addr < RAM_BASE || addr >= ram_end {
                return Err(format!(
                    "{flag} {addr:#x} must be 4-byte aligned inside RAM ({RAM_BASE:#x}..{ram_end:#x})"
                ));
            }
        }
        super::super::vmapple::check_distinct_outputs(&[
            ("--boot-fb-ppm", self.boot.ppm),
            ("--screenshot-out", self.boot.screenshot),
            ("--serial-log", self.serial_log),
            ("--telemetry-log", self.telemetry_log),
            ("--save-state-on-exit", self.save_state),
            ("--dtb-out", self.dtb_out),
        ])?;
        if let Some(path) = self.boot.screenshot {
            if Some(path) == self.load_state {
                return Err("--screenshot-out and --load-state require distinct paths".into());
            }
            fyrun_host::output::validate_new_target("screenshot", path)
                .map_err(|e| format!("--screenshot-out: {e}"))?;
        }
        if self.load_state.is_some() && self.dtb_out.is_some() {
            return Err("--dtb-out cannot be combined with --load-state".into());
        }
        crate::shared::device_options::validate_disks(
            self.nvme.as_ref(),
            self.virtio_blk.as_ref(),
        )?;
        let mut cfg = match self.board {
            Arm64MachineProfile::LinuxVirt => Arm64MachineConfig::new(RAM_BASE, ram_size),
            Arm64MachineProfile::Vmapple => Arm64MachineConfig::vmapple(ram_size),
        }
        .with_vcpus(self.cpus);
        if let Some(size) = self.pool {
            if self.board == Arm64MachineProfile::Vmapple && size > cfg.platform.pool_room_size {
                return Err("--pool-mib exceeds the vmapple pool space below 1 TiB".into());
            }
            cfg.platform.pool_room_size = size;
        }
        cfg.exec_config.pauth_policy = self.pauth;
        if let Some(serial) = self.boot.serial {
            cfg = cfg.with_serial(serial);
        }
        Ok(cfg)
    }
    pub(super) fn resolve(mut self) -> Result<Arm64Args<'a>, String> {
        self.validate_boot()?;
        let firmware = self
            .firmware
            .map(|p| crate::shared::device_options::binary(p, "--firmware", FW_SIZE))
            .transpose()?;
        self.validate_xnu()?;
        let plugin = self.channels()?;
        let config = self.validate_layout()?;
        let explicit_pool = self.pool.is_some();
        let explicit_budget = self.budget.is_some();
        let budget = self
            .budget
            .unwrap_or(if self.timeout.is_some() || self.control.is_some() {
                u64::MAX
            } else {
                DEFAULT_STEP_BUDGET
            });

        let profile = self
            .profile_path
            .map(crate::shared::device_options::profile)
            .transpose()?;
        Ok(Arm64Args {
            realtime: self.realtime || self.control.is_some() || self.vsock_socket.is_some(),
            boot: self.boot,
            sound: self.sound,
            microphone: self.microphone,
            devices: self.devices,
            config,
            firmware,
            xnu: self.xnu,
            image: self.image,
            load_addr: self.load_addr,
            entry_pc: self.entry_pc,
            vsock_cid: self.vsock_cid,
            vsock_socket: self.vsock_socket,
            plugin,
            initrd: self.initrd,
            cmdline: self.cmdline,
            dtb_out: self.dtb_out,
            engine: self.engine,
            monitor: self.monitor,
            explicit_pool,
            explicit_budget,
            explicit_slice_budget: self.explicit_slice_budget,
            explicit_jit_stats: self.explicit_jit_stats,
            budget,
            slice_budget: self.slice_budget,
            control: self.control,
            profile,
            display: self.display,
            reims_gpu_ram_import: self.reims_gpu_ram_import.unwrap_or(true),
            nvme: self.nvme,
            virtio_blk: self.virtio_blk,
            load_state: self.load_state,
            save_state: self.save_state,
            serial_log: self.serial_log,
            emit_jit_stats: self.emit_jit_stats,
            telemetry_log: self.telemetry_log,
            quiet_serial: self.quiet_serial,
            expect: self.expect,
            timeout: self.timeout,
        })
    }
}
