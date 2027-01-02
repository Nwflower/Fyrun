//! WHP and KVM Q35 assembly and process lifetime.
use super::boot_control::{BootControlHandler, start_control_server};
use super::boot_window::{BootWindowHandles, WindowBackend};
use super::q35_args::Args;
use super::snapshot::{publish, restore, validate_snapshot_target};
use crate::shared::cli_args::{AppError, EXIT_OK, EXIT_REBOOT};
use fyrun_control::protocol::{ControlEndpointSpec, ControlHandler, PortForwardInfo};
use fyrun_devices::{
    pc::routing::slot_gsi,
    virtio::{NetBackend, SendOutcome},
};
use fyrun_host::HostLibrary;
use fyrun_host::output::combine;
use fyrun_host::window::AgentCursorState;
use fyrun_machine_x86::{
    BootMedia, Machine, MachineControlHandle, NativeGpuOptions, PlatformOptions, Topology,
    X86GuestProfile, X86NativeWindow, native_gpu_factory_with_window,
};
use fyrun_types::{
    AudioDirection, DisplayMode, Gpa, GuestArch, ReimsGpuConfig, VcpuRunControl as Run, VmmError,
};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::Path,
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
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

fn read(p: &Path) -> Result<Vec<u8>> {
    fs::read(p).map_err(|e| error(format!("read {}: {e}", p.display())))
}

fn machine(a: &mut Args<'_>) -> Result<Machine> {
    #[cfg(target_os = "linux")]
    fyrun_machine_x86::probe_kvm()?;
    let profile = if a.apple.is_some() {
        X86GuestProfile::MacOsQ35
    } else {
        X86GuestProfile::LinuxGpu
    };
    let topology = Topology::for_profile(profile, a.cpus, a.ram, a.pool)?;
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
    let media = if let Some(path) = a.code {
        BootMedia::firmware(read(path)?, a.vars.map(read).transpose()?)
    } else {
        BootMedia::linux(
            read(a.kernel.ok_or_else(|| error("missing kernel"))?)?,
            a.initrd.map(read).transpose()?.unwrap_or_default(),
            a.cmdline.unwrap_or("console=ttyS0,115200n8").to_owned(),
            None,
        )
        .map_err(error)?
    };
    let mut m = Machine::boot_native(topology, &media, platform)?;
    if !a.vars_readonly
        && let (Some(code), Some(vars)) = (a.code, a.vars)
    {
        super::devices::check_vars_disks(vars, a.disks().map(|d| d.path))?;
        m.bind_firmware_vars(code, vars)?;
    }
    Ok(m)
}

fn attach(
    m: &mut Machine,
    a: &Args<'_>,
    library: Option<Arc<HostLibrary>>,
    native_window: Option<Arc<X86NativeWindow>>,
) -> Result<()> {
    for (slot, d) in a.nvme_disks() {
        m.attach_nvme(slot, d.open(&a.devices)?, slot_gsi(slot, 0)?)?;
    }
    if let Some(d) = &a.blk {
        m.attach_virtio_blk(d.open(&a.devices)?, *b"FyRun-disk-000000001")?;
    }
    if a.xhci || (a.gpu.or(a.devices.gpu).is_some() && a.native.requested()) {
        m.attach_xhci()?;
    }
    if a.net {
        m.attach_virtio_net(
            Arc::new(Disconnected),
            a.devices.net_mac.unwrap_or([2, 0, 0, 0, 0, 1]),
        )?;
    }
    if a.sound {
        for dir in [AudioDirection::Output, AudioDirection::Input] {
            m.attach_virtio_sound(Arc::new(fyrun_host::adapters::HostAudioBackend::new(dir)?))?;
        }
    }
    if let Some(spec) = &a.plugin {
        m.attach_plugin(spec.clone())?;
    }
    if let Some(cid) = a.cid {
        if a.plugin
            .as_ref()
            .is_some_and(|p| p.hello.kind == fyrun_types::RdbpDeviceKind::Vsock)
        {
            m.attach_plugin_vsock(cid)?;
        } else {
            m.attach_virtio_vsock(fyrun_machine_x86::VsockPort::new(cid, a.socket.as_ref())?)?;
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
        let factory =
            unsafe { native_gpu_factory_with_window(lib, cfg.clone(), opts, native_window) };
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
    native_window: Option<&Arc<X86NativeWindow>>,
) -> Result<(Serial<'a>, Option<(String, BootWindowHandles)>)> {
    let (width, height) = a.display.unwrap_or((1280, 720));
    let has_native_gpu = a.gpu.or(a.devices.gpu).is_some();
    let virtio = !has_native_gpu && (a.display.is_some() || a.screenshot.is_some());
    let window = if a.native.requested() && native_window.is_none() {
        let backend = if has_native_gpu {
            WindowBackend::NativeGpu
        } else {
            WindowBackend::Virtio {
                gpu: m.attach_virtio_gpu(fyrun_devices::virtio::GpuDisplayConfig {
                    width,
                    height,
                    scanouts: 1,
                })?,
                keyboard: m.attach_virtio_keyboard()?,
                tablet: m.attach_virtio_tablet()?,
            }
        };
        Some((
            a.window_title.into(),
            BootWindowHandles {
                backend,
                width,
                height,
            },
        ))
    } else {
        if virtio {
            m.attach_virtio_gpu(fyrun_devices::virtio::GpuDisplayConfig {
                width,
                height,
                scanouts: 1,
            })?;
        }
        None
    };
    if let Some(path) = a.load {
        restore(m, path)?;
        if let Some(win) = native_window {
            win.after_restore()?;
        }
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
    native_window: Option<Arc<X86NativeWindow>>,
    agent_cursor: Arc<Mutex<AgentCursorState>>,
    quiesced: &mut Option<bool>,
) -> Result<u8> {
    let (mut serial, window) = match prepare(&mut m, a, native_window.as_ref()) {
        Ok(prepared) => prepared,
        Err(e) => return combine(Err(e), close(m, quiesced)),
    };
    let handle = Arc::new(MachineControlHandle::new(m).with_forwards(forwards));
    let result = (|| {
        let escape = Arc::new(AtomicBool::new(false));
        let handler = BootControlHandler::with_native_window(
            handle.clone(),
            window,
            (native_window, agent_cursor),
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
            fyrun_host::output::publish_with(path, "q35-screen", |out| {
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
    for (left, right) in a.disk_pairs() {
        crate::shared::device_resources::ensure_distinct_disks(Some(left), Some(right))?;
    }
    let devices = super::devices::open(&a.devices)?;
    let forwards = devices.forwards();
    let agent_cursor = Arc::new(Mutex::new(AgentCursorState::default()));
    let native_window = (lib.is_some() && a.native.requested()).then(|| {
        X86NativeWindow::new(
            a.window_title.into(),
            a.native.fullscreen,
            a.native.hotkey.clone(),
            a.control.is_some(),
            agent_cursor.clone(),
        )
    });
    let is_apple = a.apple.is_some();
    let mut m = machine(a)?;
    attach(&mut m, a, lib, native_window.clone())?;
    // AudioDxe uses ICH9 before the guest's AppleVirtIOSound driver loads.
    if is_apple && a.sound {
        let output = fyrun_host::adapters::HostAudioBackend::new(AudioDirection::Output)?;
        m.attach_hda(Some(Arc::new(output)))?;
    }
    if let Err(e) = super::devices::attach(devices, &mut m, &a.devices, is_apple) {
        return combine(Err(e), close(m, quiesced));
    }
    execute(m, a, forwards, native_window, agent_cursor, quiesced)
}

pub fn run(mut a: Args<'_>) -> std::result::Result<ExitCode, AppError> {
    let flag = if a.gpu.is_some() {
        "--gpu-dylib"
    } else {
        "--reims-gpu-lib"
    };
    crate::shared::native_gpu::launch(a.gpu.or(a.devices.gpu), flag, |lib, quiesced| {
        start(&mut a, lib, quiesced)
    })
    .map(ExitCode::from)
    .map_err(|e| match e {
        VmmError::HypervisorUnavailable(msg) => AppError::WhpUnavailable(msg),
        _ => AppError::Runtime(e.to_string()),
    })
}
