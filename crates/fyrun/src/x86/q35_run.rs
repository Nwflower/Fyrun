//! WHP and KVM Q35 assembly and process lifetime.
use super::boot_control::{BootControlHandler, start_control_server};
use super::boot_window::BootWindowHandles;
use super::q35_args::Args;
use super::snapshot::{publish, restore, validate_snapshot_target};
use crate::arm64::snapshot::combine;
use crate::shared::cli_args::{AppError, EXIT_OK, EXIT_REBOOT};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};
use vmm_contracts::{
    AudioBackend, AudioDirection, AudioFormat, DisplayMode, Gpa, GuestArch, ReimsGpuConfig,
    VcpuRunControl as Run, VmConfig, VmmError,
};
use vmm_core::control::{ControlEndpointSpec, ControlHandler, PortForwardInfo};
use vmm_devices::{
    PciSlot,
    pc::routing::slot_gsi,
    virtio::{NetBackend, SendOutcome},
};
use vmm_host::HostLibrary;
use vmm_machine_x86::{
    Boot, Machine, MachineControlHandle, NativeGpuOptions, PlatformOptions, Topology,
    X86GuestProfile, native_gpu_factory,
};

type Result<T> = std::result::Result<T, VmmError>;
fn error(e: impl ToString) -> VmmError {
    VmmError::Device(e.to_string())
}

struct Disconnected;
impl NetBackend for Disconnected {
    fn link_up(&self) -> Result<bool> {
        Ok(false)
    }
    fn send(&self, _: &[u8]) -> Result<SendOutcome> {
        Ok(SendOutcome::Sent)
    }
    fn receive(&self) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn set_mac(&self, _: [u8; 6]) -> Result<()> {
        Ok(())
    }
}

struct Silent(AudioDirection, AtomicUsize);
impl AudioBackend for Silent {
    fn direction(&self) -> AudioDirection {
        self.0
    }
    fn open_stream(&self, format: AudioFormat) -> Result<()> {
        let bytes = usize::from(format.channels) * usize::from(format.bits_per_sample) / 8;
        if bytes == 0 {
            return Err(error("empty audio frame"));
        }
        self.1.store(bytes, Ordering::Release);
        Ok(())
    }
    fn close_stream(&self) -> Result<()> {
        self.1.store(0, Ordering::Release);
        Ok(())
    }
    fn read_frames(&self, data: &mut [u8]) -> Result<usize> {
        data.fill(0);
        self.write_frames(data)
    }
    fn write_frames(&self, data: &[u8]) -> Result<usize> {
        data.len()
            .checked_div(self.1.load(Ordering::Acquire))
            .ok_or_else(|| error("audio closed"))
    }
}

fn read(p: &Path) -> Result<Vec<u8>> {
    fs::read(p).map_err(|e| error(format!("read {}: {e}", p.display())))
}

fn machine(a: &mut Args<'_>) -> Result<Machine> {
    #[cfg(target_os = "linux")]
    vmm_machine_x86::probe_kvm()?;
    let cfg = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: a.cpus,
        enable_x2apic: false,
        intercept_msr_gp: a.code.is_some(),
        cpuid_policy: vec![],
    };
    let profile = if a.apple.is_some() {
        X86GuestProfile::MacOsQ35
    } else {
        X86GuestProfile::LinuxGpu
    };
    let mut topology = Topology::new(profile.blueprint(a.cpus)?, a.ram, None)?;
    if let Some(bytes) = a.pool {
        topology = topology.with_pool_size(bytes)?;
    }
    let platform = PlatformOptions {
        mmio64: a.mmio64,
        nographic: a.apple.is_none()
            && a.rom.is_none()
            && !a.native.requested()
            && a.display.is_none()
            && a.screenshot.is_none(),
        apple_profile: a.apple.take(),
        osk: a.osk.take(),
        option_rom: a.rom.take(),
        bootorder: a.bootorder.take(),
        ..Default::default()
    };
    let (image, aux);
    let boot = if let Some(path) = a.code {
        image = read(path)?;
        aux = match a.vars {
            Some(p) => read(p)?,
            None => {
                // Fill the remainder of a split 2/4 MiB flash with erased bytes.
                let span: usize = if image.len() < 2 << 20 {
                    2 << 20
                } else {
                    4 << 20
                };
                vec![0xff; span.saturating_sub(image.len()).max(4096)]
            }
        };
        Boot::Ovmf {
            code: &image,
            vars: &aux,
        }
    } else {
        image = read(a.kernel.ok_or_else(|| error("missing kernel"))?)?;
        aux = a.initrd.map(read).transpose()?.unwrap_or_default();
        Boot::Linux {
            bzimage: &image,
            initrd: &aux,
            cmdline: a.cmdline.unwrap_or("console=ttyS0,115200n8"),
        }
    };
    #[cfg(windows)]
    {
        Machine::whp_with_platform(topology, cfg, boot, platform)
    }
    #[cfg(target_os = "linux")]
    {
        Machine::kvm_with_platform(topology, cfg, boot, platform)
    }
}

fn attach(m: &mut Machine, a: &Args<'_>, library: Option<Arc<HostLibrary>>) -> Result<()> {
    if let Some(d) = &a.nvme {
        let slot = PciSlot::NvmeSystem;
        m.attach_nvme(slot, d.open(&a.wave)?, slot_gsi(slot, 0)?)?;
    }
    if let Some(d) = &a.blk {
        m.attach_virtio_blk(d.open(&a.wave)?, *b"FyRun-disk-000000001")?;
    }
    if a.xhci {
        m.attach_xhci()?;
    }
    if a.net {
        m.attach_virtio_net(Arc::new(Disconnected), [2, 0, 0, 0, 0, 1])?;
    }
    if a.sound {
        for dir in [AudioDirection::Output, AudioDirection::Input] {
            m.attach_virtio_sound(Arc::new(Silent(dir, AtomicUsize::new(0))))?;
        }
    }
    if let Some(spec) = &a.plugin {
        m.attach_plugin(spec.clone())?;
    }
    if let Some(cid) = a.cid {
        if a.plugin
            .as_ref()
            .is_some_and(|p| p.hello.kind == vmm_contracts::RdbpDeviceKind::Vsock)
        {
            m.attach_plugin_vsock(cid)?;
        } else {
            m.attach_virtio_vsock(vmm_machine_x86::VsockPort::new(cid, a.socket.as_ref())?)?;
        }
    }
    if let Some(lib) = library {
        let pool = m.topology().pool();
        let (width, height) = a.display.unwrap_or((1280, 720));
        let cfg = ReimsGpuConfig {
            guest_arch: GuestArch::X86_64,
            displays: vec![DisplayMode {
                width,
                height,
                refresh_hz: 60,
            }],
            pool_base: pool.map_or(Gpa(0), |p| p.gpa),
            pool_size: pool.map_or(0, |p| p.length),
            enable_dirty_scanout_watch: true,
            enable_route_doorbell: false,
        };
        let opts = NativeGpuOptions {
            connected_displays: 0,
            loads_snapshot: a.load.is_some(),
        };
        // SAFETY: --gpu-dylib explicitly trusts the pinned ABI and its threading contract.
        // The factory retains the module and receives the same config as the transport.
        let factory = unsafe { native_gpu_factory(lib, cfg.clone(), opts) };
        m.attach_gpu(cfg, Default::default(), factory)?;
    }
    Ok(())
}

struct Serial<'a> {
    rx: Receiver<u8>,
    log: Option<File>,
    quiet: bool,
    pattern: Option<&'a [u8]>,
    matched: bool,
    tail: Vec<u8>,
    count: usize,
}

impl Serial<'_> {
    fn output(&mut self, data: &[u8]) -> io::Result<()> {
        if let Some(file) = &mut self.log {
            file.write_all(data)?;
        }
        if !self.quiet {
            let mut stdout = io::stdout().lock();
            stdout.write_all(data)?;
            stdout.flush()?;
        }
        self.count += data.len();
        if let Some(p) = self.pattern
            && !self.matched
        {
            self.tail.extend(data);
            self.matched = self.tail.windows(p.len()).any(|s| s == p);
            self.tail
                .drain(..self.tail.len().saturating_sub(p.len() - 1));
        }
        Ok(())
    }

    fn monitor(
        &mut self,
        handle: &MachineControlHandle,
        a: &Args<'_>,
        escape: &AtomicBool,
    ) -> Result<()> {
        let start = Instant::now();
        let tick = Duration::from_millis(10);
        let mut data = Vec::with_capacity(4096);
        loop {
            match self.rx.recv_timeout(tick) {
                Ok(byte) => {
                    data.clear();
                    data.push(byte);
                    data.extend(self.rx.try_iter().take(4095));
                    self.output(&data).map_err(error)?;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(error("COM1 disconnected")),
            }
            if self.matched || escape.load(Ordering::Acquire) || handle.stop_reason().is_some() {
                // Allow the tail of the UART burst or a terminal RPC reply to complete.
                std::thread::sleep(tick);
                return Ok(());
            }
            if a.timeout.is_some_and(|t| start.elapsed() >= t)
                || (a.control.is_none() && handle.status().state == "paused")
            {
                return Ok(());
            }
        }
    }
}

fn prepare<'a>(
    m: &mut Machine,
    a: &Args<'a>,
) -> Result<(Serial<'a>, Option<(String, BootWindowHandles)>)> {
    let (width, height) = a.display.unwrap_or((1280, 720));
    let virtio = a.gpu.or(a.wave.gpu).is_none() && (a.display.is_some() || a.screenshot.is_some());
    let window = if a.native.requested() {
        let handles = BootWindowHandles {
            gpu: m.attach_virtio_gpu(vmm_devices::virtio::GpuDisplayConfig {
                width,
                height,
                scanouts: 1,
            })?,
            keyboard: m.attach_virtio_keyboard()?,
            tablet: m.attach_virtio_tablet()?,
            width,
            height,
        };
        Some(("FyRun".into(), handles))
    } else {
        if virtio {
            m.attach_virtio_gpu(vmm_devices::virtio::GpuDisplayConfig {
                width,
                height,
                scanouts: 1,
            })?;
        }
        None
    };
    if let Some(path) = a.load {
        restore(m, path)?;
    }
    let serial = Serial {
        rx: m.take_com1().ok_or_else(|| error("COM1 already claimed"))?,
        log: a.serial.map(File::create_new).transpose().map_err(error)?,
        quiet: a.quiet || matches!(a.control, Some(ControlEndpointSpec::Stdio)),
        pattern: a.expect.map(str::as_bytes),
        matched: false,
        tail: vec![],
        count: 0,
    };
    m.resume()?;
    Ok((serial, window))
}

fn close(m: Machine, quiesced: &mut Option<bool>) -> Result<()> {
    *quiesced = Some(m.close_for_exit(5000)?);
    Ok(())
}

fn execute(
    mut m: Machine,
    a: &Args<'_>,
    forwards: Vec<PortForwardInfo>,
    quiesced: &mut Option<bool>,
) -> Result<u8> {
    let (mut serial, window) = match prepare(&mut m, a) {
        Ok(prepared) => prepared,
        Err(e) => return combine(Err(e), close(m, quiesced)),
    };
    let handle = Arc::new(MachineControlHandle::new(m).with_forwards(forwards));
    let result = (|| {
        let escape = Arc::new(AtomicBool::new(false));
        let handler = BootControlHandler::new(
            handle.clone(),
            window,
            &a.native,
            false,
            Arc::default(),
            escape.clone(),
        )?;
        let mut server = a
            .control
            .as_ref()
            .map(|spec| start_control_server(spec, handler.clone()))
            .transpose()?;
        let result = serial.monitor(&handle, a, &escape);
        let stopped = server.as_mut().map_or(Ok(()), |s| s.stop());
        combine(combine(result, stopped), handler.finish())
    })();
    let mut m = Arc::try_unwrap(handle)
        .map_err(|_| error("control clients still active"))?
        .into_machine()?;
    let stopped = m.pause();
    let outcome = (|| {
        let reason = combine(stopped, result)?;
        serial
            .output(&serial.rx.try_iter().collect::<Vec<_>>())
            .map_err(error)?;
        eprintln!(
            "[fyrun] Q35 {reason:?} COM1={} matched={}",
            serial.count, serial.matched
        );
        if let Some(path) = a.save {
            publish(&mut m, path)?;
        }
        if let Some(path) = a.screenshot {
            let frame = m.gpu_display(0)?;
            if !frame.active {
                return Err(error("--screenshot-out: inactive scanout 0"));
            }
            let png = frame.encode_png()?;
            crate::arm64::snapshot::publish_with(path, "q35-screen", |out| {
                out.write_all(&png).map_err(error)
            })?;
        }
        match reason {
            Run::Reboot => Ok(EXIT_REBOOT),
            Run::Continue => Err(error("unexpected continuation after join")),
            _ if a.expect.is_some() && !serial.matched => {
                Err(error("expected text absent from COM1"))
            }
            Run::Shutdown | Run::Stop => Ok(EXIT_OK),
        }
    })();
    combine(outcome, close(m, quiesced))
}

fn start(
    a: &mut Args<'_>,
    lib: Option<Arc<HostLibrary>>,
    quiesced: &mut Option<bool>,
) -> Result<u8> {
    if let Some(path) = a.save {
        validate_snapshot_target(path)?;
    }
    if let Some(profile) = &a.profile {
        eprintln!(
            "[fyrun] Q35 tuning profile {} validated; hardware execution has no ARM JIT or TLB tuning",
            profile.id
        );
    }
    crate::arm64::io::ensure_distinct_disks(a.nvme.as_ref(), a.blk.as_ref())?;
    let devices = crate::shared::device_resources::Devices::open(&a.wave, false)?;
    let forwards = devices.forwards();
    let mut m = machine(a)?;
    attach(&mut m, a, lib)?;
    if let Err(e) = devices.attach_q35(&mut m, &a.wave) {
        return combine(Err(e), close(m, quiesced));
    }
    execute(m, a, forwards, quiesced)
}

pub fn run(mut a: Args<'_>) -> std::result::Result<ExitCode, AppError> {
    let flag = if a.gpu.is_some() {
        "--gpu-dylib"
    } else {
        "--reims-gpu-lib"
    };
    crate::shared::native_gpu::launch(a.gpu.or(a.wave.gpu), flag, |lib, quiesced| {
        start(&mut a, lib, quiesced)
    })
    .map(ExitCode::from)
    .map_err(|e| match e {
        VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
        _ => AppError::Runtime(e.to_string()),
    })
}
