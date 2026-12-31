//! Live execution session for `fyrun boot`: serial log/echo, scripting, control server,
//! interactive console, display window, screenshot capture, and ordered teardown.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fyrun_control::protocol::{ControlEndpointSpec, ControlHandler, PortForwardInfo};
use fyrun_devices::virtio::{GpuDisplay, VirtioPci};
use fyrun_machine_x86::{Machine, MachineControlHandle};
use fyrun_types::{VcpuRunControl as Run, VmmError};

use super::boot_console::RawConsoleGuard;
use super::boot_control::{BootControlHandler, start_control_server};
use super::boot_window::BootWindowHandles;
use fyrun_host::output::combine;

const MAX_CAPTURED_SERIAL_BYTES: usize = 4 * 1024 * 1024;
const SERIAL_TICK: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootExitReason {
    PowerOff,
    Reboot,
    Halted,
    UserEscape,
    Timeout,
    ExpectedMatched,
    ForceStop,
}

#[derive(Debug, Clone)]
pub(crate) struct ScriptedInput {
    pub(crate) after_expect: Option<String>,
    pub(crate) delay: Duration,
    pub(crate) bytes: Vec<u8>,
}

pub(crate) struct BootSessionConfig {
    pub(crate) control: Option<ControlEndpointSpec>,
    pub(crate) native: crate::shared::native_mode::WindowArgs,
    pub(crate) priority: bool,
    pub(crate) save: Option<PathBuf>,
    pub(crate) forwards: Vec<PortForwardInfo>,
    pub(crate) serial_log: Option<PathBuf>,
    pub(crate) quiet_serial: bool,
    pub(crate) timeout: Option<Duration>,
    pub(crate) expect: Option<String>,
    pub(crate) scripted_inputs: Vec<ScriptedInput>,
    pub(crate) interactive: bool,
    pub(crate) window: Option<(String, BootWindowHandles)>,
    pub(crate) screenshot_gpu: Option<Arc<VirtioPci>>,
    pub(crate) screenshot_out: Option<PathBuf>,
}

pub(crate) struct BootSessionReport {
    pub(crate) reason: BootExitReason,
    pub(crate) elapsed: Duration,
    pub(crate) exit_count: u64,
    pub(crate) serial_bytes: usize,
    pub(crate) display_frames: u64,
}

fn device_err(msg: impl ToString) -> VmmError {
    VmmError::Device(msg.to_string())
}

fn ensure_parent(path: &Path, label: &str) -> Result<(), VmmError> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(p).map_err(|e| device_err(format!("{label} {}: {e}", p.display())))?;
    }
    Ok(())
}

fn open_serial_log_append(path: &Path) -> Result<File, VmmError> {
    ensure_parent(path, "create serial log dir")?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| device_err(format!("open serial log {}: {e}", path.display())))
}

fn save_screenshot_atomic(path: &Path, png: &[u8]) -> Result<(), VmmError> {
    static NEXT_SHOT: AtomicU64 = AtomicU64::new(0);
    ensure_parent(path, "create screenshot dir")?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = NEXT_SHOT.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".fyrun-shot-{}-{ts}-{seq}.partial",
        std::process::id()
    ));
    let mut f =
        File::create(&tmp).map_err(|e| device_err(format!("temp {}: {e}", tmp.display())))?;
    let res = f
        .write_all(png)
        .and_then(|()| f.flush())
        .and_then(|()| f.sync_all());
    drop(f);
    let res = res.and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = res {
        if let Err(cleanup) = fs::remove_file(&tmp) {
            eprintln!("[fyrun] screenshot cleanup: {cleanup}");
        }
        return Err(device_err(format!(
            "save screenshot {}: {e}",
            path.display()
        )));
    }
    Ok(())
}

struct SerialSink {
    rx: Receiver<u8>,
    log: Option<File>,
    echo_stdout: bool,
    captured: Arc<Mutex<Vec<u8>>>,
    expect: Option<String>,
    expect_window: Vec<u8>,
    expect_cap: usize,
    matched: bool,
    total_bytes: usize,
}

impl SerialSink {
    fn new(
        rx: Receiver<u8>,
        log: Option<File>,
        echo_stdout: bool,
        expect: Option<String>,
        captured: Arc<Mutex<Vec<u8>>>,
    ) -> Self {
        let expect_cap = expect.as_ref().map_or(0, |p| (p.len() * 4).max(4096));
        Self {
            rx,
            log,
            echo_stdout,
            captured,
            expect,
            expect_window: Vec::with_capacity(expect_cap),
            expect_cap,
            matched: false,
            total_bytes: 0,
        }
    }

    fn process(&mut self, data: &[u8]) -> Result<(), VmmError> {
        if data.is_empty() {
            return Ok(());
        }
        if let Some(f) = &mut self.log {
            f.write_all(data)
                .map_err(|e| device_err(format!("write serial log: {e}")))?;
        }
        if self.echo_stdout {
            let mut out = io::stdout().lock();
            out.write_all(data)
                .and_then(|()| out.flush())
                .map_err(|e| device_err(format!("write serial stdout: {e}")))?;
        }
        self.total_bytes = self.total_bytes.saturating_add(data.len());
        let mut buf = self.captured.lock().unwrap_or_else(|p| p.into_inner());
        let take = data
            .len()
            .min(MAX_CAPTURED_SERIAL_BYTES.saturating_sub(buf.len()));
        buf.extend_from_slice(&data[..take]);
        drop(buf);
        if let Some(ref needle) = self.expect
            && !self.matched
        {
            self.expect_window.extend_from_slice(data);
            let trim = self.expect_window.len().saturating_sub(self.expect_cap);
            self.expect_window.drain(..trim);
            self.matched = String::from_utf8_lossy(&self.expect_window).contains(needle.as_str());
        }
        Ok(())
    }

    fn drain_available(&mut self) -> Result<(), VmmError> {
        let pending: Vec<u8> = self.rx.try_iter().collect();
        self.process(&pending)
    }
}

fn spawn_scripter(
    items: Vec<ScriptedInput>,
    captured: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    control: Arc<MachineControlHandle>,
) -> Result<Option<JoinHandle<()>>, VmmError> {
    if items.is_empty() {
        return Ok(None);
    }
    thread::Builder::new()
        .name("boot-scripter".into())
        .spawn(move || {
            let mut scan_from = 0usize;
            for item in items {
                if let Some(wait_for) = item.after_expect {
                    let overlap = wait_for.len().saturating_sub(1);
                    loop {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        let matched = {
                            let buf = captured
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            let slice = &buf[scan_from.min(buf.len())..];
                            if String::from_utf8_lossy(slice).contains(wait_for.as_str()) {
                                scan_from = buf.len();
                                true
                            } else {
                                scan_from = buf.len().saturating_sub(overlap);
                                false
                            }
                        };
                        if matched {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                let wake = Instant::now() + item.delay;
                while !stop.load(Ordering::Acquire) && Instant::now() < wake {
                    thread::sleep(Duration::from_millis(25));
                }
                for &b in &item.bytes {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    if let Err(e) = control.serial_write(&[b]) {
                        eprintln!("[fyrun] script serial write: {}", e.message);
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
        })
        .map(Some)
        .map_err(|e| device_err(format!("spawn boot-scripter thread: {e}")))
}

pub(crate) fn run_session(
    mut machine: Machine,
    cfg: BootSessionConfig,
) -> Result<BootSessionReport, VmmError> {
    let start = Instant::now();
    let stdio_control = matches!(cfg.control, Some(ControlEndpointSpec::Stdio));
    let echo_stdout = !cfg.quiet_serial && !stdio_control;
    let com1_rx = machine
        .take_com1()
        .ok_or_else(|| device_err("COM1 receiver already claimed"))?;
    let serial_log = cfg
        .serial_log
        .as_deref()
        .map(open_serial_log_append)
        .transpose()?;
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut serial = SerialSink::new(
        com1_rx,
        serial_log,
        echo_stdout,
        cfg.expect.clone(),
        captured.clone(),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let escape_requested = Arc::new(AtomicBool::new(false));
    let handle = Arc::new(MachineControlHandle::new(machine).with_forwards(cfg.forwards));
    let control_handler = BootControlHandler::new(
        handle.clone(),
        cfg.window,
        &cfg.native,
        cfg.priority,
        stop.clone(),
        escape_requested.clone(),
    )?;

    // Start control plane BEFORE resume() so `ready` is always emitted first with bound forwards.
    let mut server = cfg
        .control
        .as_ref()
        .map(|spec| start_control_server(spec, control_handler.clone()))
        .transpose()?;
    if let Err(e) = handle.vm_resume()
        && !matches!(handle.stop_reason(), Some("shutdown" | "reboot"))
    {
        return Err(device_err(format!("resume VM: {}", e.message)));
    }

    let console_guard = if cfg.interactive && !stdio_control {
        RawConsoleGuard::try_enter()
    } else {
        None
    };
    let mut monitor_err: Option<VmmError> = None;
    let console_thread = match console_guard.as_ref() {
        Some(g) => match g.spawn_pump(stop.clone(), escape_requested.clone(), handle.clone()) {
            Ok(t) => Some(t),
            Err(e) => {
                monitor_err = Some(e);
                None
            }
        },
        None => None,
    };
    let scripter = if monitor_err.is_none() {
        match spawn_scripter(cfg.scripted_inputs, captured, stop.clone(), handle.clone()) {
            Ok(t) => t,
            Err(e) => {
                monitor_err = Some(e);
                None
            }
        }
    } else {
        None
    };

    let mut last_frame = None;
    let mut host_stop_reason = None;
    if monitor_err.is_none() {
        let monitor = BootMonitor {
            handle: &handle,
            escape_requested: &escape_requested,
            gpu: cfg.screenshot_gpu.as_deref(),
            start,
            timeout: cfg.timeout,
            has_control: cfg.control.is_some(),
        };
        match monitor.run(&mut serial, &mut last_frame) {
            Ok(reason) => host_stop_reason = reason,
            Err(e) => monitor_err = Some(e),
        }
    }

    stop.store(true, Ordering::Release);
    if let Some(t) = console_thread
        && t.join().is_err()
    {
        eprintln!("[fyrun] console thread panicked");
    }
    drop(console_guard);
    if let Some(t) = scripter
        && t.join().is_err()
    {
        eprintln!("[fyrun] script thread panicked");
    }

    let server_stop = server.as_mut().map_or(Ok(()), |s| s.stop());
    drop(server);
    let server_stop = combine(server_stop, control_handler.finish());

    let exit_count = handle.status().vm_exits;
    let mut machine = Arc::try_unwrap(handle)
        .map_err(|_| device_err("control handle still retained on shutdown"))?
        .into_machine()?;
    let machine_stop = machine.pause();
    if let Err(e) = serial.drain_available() {
        monitor_err.get_or_insert(e);
    }
    if let Some(file) = &mut serial.log
        && let Err(e) = file.flush()
    {
        monitor_err.get_or_insert(device_err(format!("flush serial log: {e}")));
    }

    snapshot_active_frame(cfg.screenshot_gpu.as_deref(), &mut last_frame);
    drop(cfg.screenshot_gpu);
    let display_frames = capture_display(&machine, last_frame, cfg.screenshot_out.as_deref());
    let saved = if machine_stop.is_ok()
        && monitor_err.is_none()
        && server_stop.is_ok()
        && let Some(path) = cfg.save
    {
        super::snapshot::publish(&mut machine, &path)
    } else {
        Ok(())
    };
    let close_res = combine(saved, machine.close());

    if let Err(e) = server_stop {
        monitor_err.get_or_insert(e);
    }
    let terminal = match (machine_stop, close_res) {
        (Ok(r), Ok(())) => r,
        (Err(e), Ok(())) | (Ok(_), Err(e)) => return Err(e),
        (Err(e), Err(c)) => return Err(device_err(format!("{e}; close: {c}"))),
    };
    if let Some(e) = monitor_err {
        return Err(e);
    }

    let reason = match (host_stop_reason, terminal) {
        (_, Run::Reboot) => BootExitReason::Reboot,
        (Some(r), _) => r,
        (None, Run::Shutdown) => BootExitReason::PowerOff,
        (None, Run::Stop | Run::Continue) => BootExitReason::ForceStop,
    };
    Ok(BootSessionReport {
        reason,
        elapsed: start.elapsed(),
        exit_count,
        serial_bytes: serial.total_bytes,
        display_frames,
    })
}

struct BootMonitor<'a> {
    handle: &'a MachineControlHandle,
    escape_requested: &'a AtomicBool,
    gpu: Option<&'a VirtioPci>,
    start: Instant,
    timeout: Option<Duration>,
    has_control: bool,
}

impl BootMonitor<'_> {
    fn run(
        &self,
        serial: &mut SerialSink,
        last_frame: &mut Option<GpuDisplay>,
    ) -> Result<Option<BootExitReason>, VmmError> {
        let mut buf = Vec::with_capacity(4096);
        loop {
            match serial.rx.recv_timeout(SERIAL_TICK) {
                Ok(byte) => {
                    buf.clear();
                    buf.push(byte);
                    buf.extend(serial.rx.try_iter().take(4095));
                    serial.process(&buf)?;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(device_err("COM1 channel disconnected"));
                }
            }
            snapshot_active_frame(self.gpu, last_frame);
            if serial.matched {
                thread::sleep(SERIAL_TICK);
                return Ok(Some(BootExitReason::ExpectedMatched));
            }
            if self.escape_requested.load(Ordering::Acquire) {
                return Ok(Some(BootExitReason::UserEscape));
            }
            if self.handle.stop_reason().is_some() {
                thread::sleep(SERIAL_TICK);
                return Ok(None);
            }
            if self.timeout.is_some_and(|t| self.start.elapsed() >= t) {
                return Ok(Some(BootExitReason::Timeout));
            }
            if !self.has_control && self.handle.status().state == "paused" {
                return Ok(Some(BootExitReason::Halted));
            }
        }
    }
}

fn snapshot_active_frame(gpu: Option<&VirtioPci>, cache: &mut Option<GpuDisplay>) {
    let Some(gpu) = gpu else { return };
    if let Ok(d) = gpu.gpu_display(0)
        && d.active
        && d.frame_count > 0
        && d.width > 0
        && d.height > 0
        && cache
            .as_ref()
            .is_none_or(|c| c.frame_count != d.frame_count)
    {
        *cache = Some(d);
    }
}

fn capture_display(
    machine: &Machine,
    cached: Option<GpuDisplay>,
    screenshot_out: Option<&Path>,
) -> u64 {
    let live = machine.gpu_display(0).ok();
    let frame = live
        .as_ref()
        .filter(|d| d.active && d.frame_count > 0)
        .cloned()
        .or(cached)
        .or(live);
    let Some(display) = frame else { return 0 };
    if let Some(out_path) = screenshot_out
        && display.active
    {
        match display.encode_png() {
            Ok(png) => match save_screenshot_atomic(out_path, &png) {
                Ok(()) => eprintln!(
                    "[fyrun] saved display screenshot: {} ({}x{}, frames={}, {} bytes)",
                    out_path.display(),
                    display.width,
                    display.height,
                    display.frame_count,
                    png.len()
                ),
                Err(e) => eprintln!("[fyrun] warning: screenshot {}: {e}", out_path.display()),
            },
            Err(e) => eprintln!("[fyrun] warning: encode screenshot PNG: {e}"),
        }
    }
    display.frame_count
}
