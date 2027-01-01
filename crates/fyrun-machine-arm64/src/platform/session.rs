//! Assemble an ARM64 machine before exposing its control socket or display.
//! The launch sequence is one-way. The caller installs boot payloads with
//! exclusive access, then can restore a snapshot before starting services.
use super::{
    Arm64ControlHandler, Arm64ControlServer, Arm64Machine, Arm64MachineBackends,
    Arm64MachineConfig, boot_video::BootWindow, gpu_window::NativeWindow, snapshot,
    vsock::StreamBridge,
};
use crate::{Arm64SmpRunner, CpuState, El0Trace, SmpEngineKind, SmpRunOutcome, smp::LiveTelemetry};
use fyrun_control::protocol::{ControlEndpointSpec, ControlHandler, PortForwardInfo};
use fyrun_host::{IpcAddress, output::combine, window::ExitHotkeySpec};
use fyrun_types::{BlockBackend, VmmError};
use std::{path::Path, sync::Arc};

type Result<T> = std::result::Result<T, VmmError>;

#[derive(Clone, Default)]
pub struct WindowOptions {
    pub title: Option<String>,
    pub fullscreen: bool,
    pub hotkey: Option<ExitHotkeySpec>,
}

#[derive(Default)]
pub struct LaunchOptions {
    pub control: Option<ControlEndpointSpec>,
    pub forwards: Vec<PortForwardInfo>,
    pub window: Option<WindowOptions>,
    pub native_display: Option<(u32, u32)>,
    pub vsock: Option<(u64, Option<IpcAddress>)>,
    pub console_port: Option<String>,
    pub disable_snapshots: bool,
}

pub struct RunOptions {
    pub engine: SmpEngineKind,
    pub per_vcpu_budget: u64,
    pub slice_budget: u64,
    pub realtime: bool,
    pub trace: Option<Arc<El0Trace>>,
    pub telemetry: Option<Arc<LiveTelemetry>>,
    pub jit_stats: bool,
    pub exit_profiling: bool,
}

enum CpuStart {
    Cold,
    Restored(Vec<CpuState>),
    Consumed,
}

/// No user-facing service can observe a partially configured or restored machine.
pub struct PreparedSession {
    cpu_start: CpuStart,
    machine: Arc<Arm64Machine>,
    window: Option<Arc<NativeWindow>>,
    boot_window_title: Option<String>,
    control: Option<ControlEndpointSpec>,
    forwards: Vec<PortForwardInfo>,
    disable_snapshots: bool,
}

impl LaunchOptions {
    /// Resolve host attachments and install the payload before publishing the machine.
    pub fn prepare(
        self,
        config: Arm64MachineConfig,
        mut backends: Arm64MachineBackends,
        install: impl FnOnce(&mut Arm64Machine) -> Result<()>,
    ) -> Result<PreparedSession> {
        let mut boot_window_title = None;
        let window = self.window.map(|opts| {
            let native_title = if backends.native_gpu.is_none() {
                boot_window_title = Some(
                    opts.title
                        .unwrap_or_else(|| BootWindow::DEFAULT_TITLE.into()),
                );
                None
            } else {
                opts.title
            };
            NativeWindow::with_title(
                opts.fullscreen,
                opts.hotkey,
                self.control.is_some(),
                native_title,
            )
        });
        if let Some(gpu) = &mut backends.native_gpu {
            gpu.display = self.native_display;
            gpu.window = window.clone();
        }
        if let Some((cid, endpoint)) = self.vsock {
            if backends.vsock.is_some() {
                return Err(VmmError::InvalidConfig(
                    "multiple ARM64 vsock backends".into(),
                ));
            }
            backends.vsock = Some(Arc::new(StreamBridge::new(cid, endpoint)?));
        }
        let mut machine = Arm64Machine::new_with_backends(config, backends)?;
        if let Some(name) = self.console_port {
            machine
                .devices()
                .virtio_console
                .as_ref()
                .ok_or_else(|| VmmError::Device("missing ARM64 console".into()))?
                .console_add_port(1, &name)?;
        }
        install(&mut machine)?;
        let machine = Arc::new(machine);
        if let Some(w) = &window {
            w.attach_machine(&machine);
        }
        Ok(PreparedSession {
            cpu_start: CpuStart::Cold,
            machine,
            window,
            boot_window_title,
            control: self.control,
            forwards: self.forwards,
            disable_snapshots: self.disable_snapshots,
        })
    }
}

impl PreparedSession {
    pub fn machine(&self) -> &Arc<Arm64Machine> {
        &self.machine
    }

    pub fn restore(mut self, path: &Path, zero_ranges: &[(u64, usize)]) -> Result<Self> {
        let states = snapshot::load_snapshot(&self.machine, path, zero_ranges)?;
        if let Some(window) = &self.window {
            window.after_restore()?;
        }
        // Separate pre-restore output from the live serial stream.
        drop(self.machine.uart().drain_tx()?);
        self.cpu_start = CpuStart::Restored(states);
        Ok(self)
    }

    pub fn start(self, disks: &[Arc<dyn BlockBackend>]) -> Result<RunningSession> {
        let control = if let Some(spec) = self.control {
            let handler = Arc::new(
                Arm64ControlHandler::new(self.machine.clone())
                    .with_forwards(self.forwards)
                    .with_writable_disks(disks.to_vec())
                    .with_snapshots_supported(!self.disable_snapshots),
            );
            let events: Arc<dyn ControlHandler> = match &self.window {
                Some(w) => w.control(handler.clone()),
                None => handler.clone(),
            };
            let server = match spec {
                ControlEndpointSpec::Stdio => Arm64ControlServer::start_stdio(events)?,
                ControlEndpointSpec::NamedPipe(pipe) => {
                    Arm64ControlServer::start(IpcAddress::NamedPipe(pipe), events)?
                }
                ControlEndpointSpec::UnixSocket(path) => {
                    Arm64ControlServer::start(IpcAddress::UnixSocket(path.into()), events)?
                }
            };
            Some((handler, server))
        } else {
            None
        };
        let mut services = RunningSession {
            cpu_start: self.cpu_start,
            machine: self.machine,
            control,
            presenter: None,
            window: self.window,
        };
        if let Some(title) = self.boot_window_title
            && let Some(window) = &services.window
        {
            match BootWindow::open_with_title(services.machine.clone(), window.clone(), title) {
                Ok(presenter) => services.presenter = Some(presenter),
                Err(e) => return combine(Err(e), services.finish().map(|_| ())),
            }
        }
        Ok(services)
    }
}

#[derive(Default)]
pub struct ServiceExit {
    pub reboot: bool,
    pub window_closed: bool,
}

/// Owns the running machine even in headless mode without a control server.
/// Explicit shutdown retains errors from both resources.
#[must_use]
pub struct RunningSession {
    cpu_start: CpuStart,
    machine: Arc<Arm64Machine>,
    control: Option<(Arc<Arm64ControlHandler>, Arm64ControlServer)>,
    presenter: Option<BootWindow>,
    window: Option<Arc<NativeWindow>>,
}

impl RunningSession {
    pub fn machine(&self) -> &Arc<Arm64Machine> {
        &self.machine
    }

    /// Start the vCPUs once, using the same restore point as the attached devices.
    /// The runner stops and joins secondary CPUs before returning to the caller.
    pub fn run(&mut self, opts: RunOptions) -> Result<SmpRunOutcome> {
        let runner = Arm64SmpRunner::new(&self.machine, opts.engine)
            .with_el0_trace(opts.trace)
            .with_jit_stats(opts.jit_stats)
            .with_exit_profiling(opts.exit_profiling)
            .with_telemetry(opts.telemetry)
            .with_slice_budget(opts.slice_budget)
            .with_realtime(opts.realtime);
        match std::mem::replace(&mut self.cpu_start, CpuStart::Consumed) {
            CpuStart::Cold => runner.run(self.machine.initial_cpu_state(), opts.per_vcpu_budget),
            CpuStart::Restored(cpus) => runner.run_restored(&cpus, opts.per_vcpu_budget),
            CpuStart::Consumed => Err(VmmError::InvalidConfig("ARM64 session already ran".into())),
        }
    }

    pub fn finish(self) -> Result<ServiceExit> {
        let stopped = match self.control {
            Some((handler, mut server)) => server.stop().map(|()| handler.reboot_requested()),
            None => Ok(false),
        };
        let reboot = combine(stopped, self.presenter.map_or(Ok(()), BootWindow::finish))?;
        Ok(ServiceExit {
            reboot,
            window_closed: self.window.is_some_and(|w| w.shutdown_requested()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::RAM_BASE;
    use fyrun_devices::virtio::{NetBackend, SendOutcome};
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingNet(Mutex<Vec<[u8; 6]>>);
    impl NetBackend for RecordingNet {
        fn set_mac(&self, mac: [u8; 6]) -> Result<()> {
            self.0.lock().expect("record mac").push(mac);
            Ok(())
        }
        fn send(&self, _: &[u8]) -> Result<SendOutcome> {
            Ok(SendOutcome::Sent)
        }
        fn receive(&self) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn link_up(&self) -> Result<bool> {
            Ok(true)
        }
    }

    #[test]
    fn configured_nic_is_initialized_once_before_payload_install() -> Result<()> {
        let mac = [2, 4, 6, 8, 10, 12];
        let net = Arc::new(RecordingNet::default());
        let backends = Arm64MachineBackends {
            net: Some(net.clone()),
            net_mac: Some(mac),
            ..Default::default()
        };
        let session = LaunchOptions::default().prepare(
            Arm64MachineConfig::new(RAM_BASE, 16 << 20),
            backends,
            |_| {
                assert_eq!(&*net.0.lock().expect("mac"), &[mac]);
                Ok(())
            },
        )?;
        let machine = Arc::downgrade(session.machine());
        let live = session.start(&[])?;
        assert!(Arc::ptr_eq(
            &machine.upgrade().expect("live machine"),
            live.machine()
        ));
        let exit = live.finish()?;
        assert!(!exit.reboot && !exit.window_closed);
        assert!(machine.upgrade().is_none());
        assert_eq!(Arc::strong_count(&net), 1);
        Ok(())
    }

    #[test]
    fn cold_start_consumes_the_entry_state_once() -> Result<()> {
        use fyrun_types::{Gpa, GuestMemory};
        let cfg = Arm64MachineConfig::new(RAM_BASE, 16 << 20);
        let entry = cfg.entry_pc;
        let mut session = LaunchOptions::default()
            .prepare(cfg, Default::default(), |machine| {
                machine
                    .memory()
                    .write_gpa(Gpa(entry), &0xd503201fu32.to_le_bytes()) // NOP
            })?
            .start(&[])?;
        let options = || RunOptions {
            engine: SmpEngineKind::Interpreter,
            per_vcpu_budget: 1,
            slice_budget: 1,
            realtime: false,
            trace: None,
            telemetry: None,
            jit_stats: false,
            exit_profiling: false,
        };
        let outcome = session.run(options())?;
        assert_eq!(outcome.vcpus[0].state.pc, entry + 4);
        assert!(matches!(
            session.run(options()),
            Err(VmmError::InvalidConfig(_))
        ));
        session.finish()?;
        Ok(())
    }

    #[test]
    fn boot_window_title_and_forwarding_survive_window_control() -> Result<()> {
        for title in [None, Some("Managed VM")] {
            let prepared = LaunchOptions {
                window: Some(WindowOptions {
                    title: title.map(str::to_owned),
                    ..Default::default()
                }),
                ..Default::default()
            }
            .prepare(
                Arm64MachineConfig::new(RAM_BASE, 16 << 20),
                Default::default(),
                |_| Ok(()),
            )?;
            assert_eq!(
                prepared.boot_window_title.as_deref(),
                Some(title.unwrap_or("FyRun ARM64 · BootArgs.Video"))
            );
            let forwards = vec![PortForwardInfo::tcp(2233, 22)];
            let inner = Arc::new(
                Arm64ControlHandler::new(prepared.machine.clone()).with_forwards(forwards.clone()),
            );
            assert_eq!(inner.forwards(), forwards);
            assert_eq!(inner.status().forwards, forwards);
            let control = prepared.window.unwrap().control(inner);
            assert_eq!(control.forwards(), forwards);
            assert_eq!(control.status().forwards, forwards);
        }
        Ok(())
    }

    #[test]
    fn failed_boot_window_releases_control_endpoint() -> Result<()> {
        let address = IpcAddress::local(&format!("fyrun-arm64-launch-{}", std::process::id()))?;
        let control = match &address {
            IpcAddress::NamedPipe(pipe) => ControlEndpointSpec::NamedPipe(pipe.clone()),
            IpcAddress::UnixSocket(path) => {
                ControlEndpointSpec::UnixSocket(path.to_str().expect("temp path").to_owned())
            }
        };
        let session = LaunchOptions {
            control: Some(control),
            window: Some(WindowOptions::default()),
            ..Default::default()
        }
        .prepare(
            Arm64MachineConfig::new(RAM_BASE, 16 << 20),
            Default::default(),
            |_| Ok(()),
        )?;
        // There is no XNU display handoff, so opening the presenter fails before
        // any native window is created, but after the control endpoint is bound.
        let machine = Arc::downgrade(session.machine());
        assert!(
            matches!(session.start(&[]), Err(VmmError::InvalidConfig(e)) if e.contains("missing handoff"))
        );
        assert!(machine.upgrade().is_none());
        drop(fyrun_host::ipc::IpcListener::bind(address)?);
        Ok(())
    }

    #[test]
    fn failed_payload_install_releases_device_backends() {
        let net = Arc::new(RecordingNet::default());
        let backends = Arm64MachineBackends {
            net: Some(net.clone()),
            ..Default::default()
        };
        let result = LaunchOptions::default().prepare(
            Arm64MachineConfig::new(RAM_BASE, 16 << 20),
            backends,
            |_| Err(VmmError::Device("injected boot failure".into())),
        );
        assert!(matches!(result, Err(VmmError::Device(e)) if e == "injected boot failure"));
        assert_eq!(Arc::strong_count(&net), 1);
    }
}
