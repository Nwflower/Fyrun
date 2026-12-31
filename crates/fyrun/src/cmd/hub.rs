//! Standalone local interconnects. Only the main thread owns the hub.
use super::usb_cable::Cable;
use crate::shared::{cli_args::AppError, device_options};
use fyrun_host::{net::VirtualSwitchHub, wireless::WirelessBusHub};
use fyrun_types::VmmError;
use std::{
    io::{self, BufRead, Write},
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

const HELP: &str = r"Usage: fyrun hub net-switch --listen <addr> [--nat]
       fyrun hub usb-cable --listen <addr>
       fyrun hub wireless-bus --listen <addr>
  Local Windows pipe name or Linux Unix socket path.
  Writes a JSON ready line. Send quit, close stdin or press Ctrl-C to stop.";

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

enum Hub {
    Switch(VirtualSwitchHub),
    Radio(WirelessBusHub),
    Cable(Box<Cable>),
}

impl Hub {
    fn shutdown(&mut self) -> Result<(), VmmError> {
        match self {
            Self::Switch(h) => h.shutdown(),
            Self::Radio(h) => h.shutdown(),
            Self::Cable(h) => h.shutdown(),
        }
    }

    fn serve(&mut self, kind: &str, listen: &str) -> Result<(), VmmError> {
        let ready = serde_json::json!({
            "event":"ready", "kind":kind, "listen":listen, "pid":std::process::id()
        });
        {
            let mut out = io::stdout().lock();
            writeln!(out, "{ready}")
                .and_then(|()| out.flush())
                .map_err(error)?;
        }
        // A blocking console read cannot own the listener or delay SIGINT cleanup.
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("hub-stdin".into())
            .spawn(move || {
                if let Err(e) = tx.send(read_commands())
                    && let Err(err) = e.0
                {
                    eprintln!("hub stdin: {err}");
                }
            })
            .map_err(error)?;
        while !INTERRUPTED.load(Ordering::Relaxed) {
            let timeout = match self {
                Self::Cable(h) => {
                    h.poll()?;
                    Duration::ZERO
                }
                Self::Switch(h) => {
                    if let Some(e) = h.take_error() {
                        return Err(e);
                    }
                    Duration::from_millis(50)
                }
                Self::Radio(_) => Duration::from_millis(50),
            };
            match rx.recv_timeout(timeout) {
                Ok(r) => return r.map_err(error),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => return Err(error(e)),
            }
        }
        Ok(())
    }
}

fn read_commands() -> io::Result<()> {
    let mut line = Vec::with_capacity(6);
    let mut stdin = io::stdin().lock();
    loop {
        let bytes = stdin.fill_buf()?;
        if bytes.is_empty() {
            return Ok(());
        }
        for &b in bytes {
            if b == b'\n' {
                if line == b"quit" || line == b"quit\r" {
                    return Ok(());
                }
                line.clear();
            } else if line.len() < 6 {
                line.push(b);
            }
        }
        let n = bytes.len();
        stdin.consume(n);
    }
}

fn error(e: impl std::fmt::Display) -> VmmError {
    VmmError::Device(format!("hub: {e}"))
}

pub fn run(args: &[String]) -> Result<ExitCode, AppError> {
    if args.iter().any(|s| matches!(s.as_str(), "--help" | "-h")) {
        eprintln!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    let mut it = args.iter().map(String::as_str);
    let kind = it.next().ok_or_else(|| AppError::Cli(HELP.into()))?;
    let mut nat = false;
    let mut listen = None;
    while let Some(flag) = it.next() {
        match flag {
            "--listen" if listen.is_none() => {
                listen = Some(
                    it.next()
                        .filter(|s| !s.starts_with("--"))
                        .ok_or_else(|| AppError::Cli("missing --listen value".into()))?,
                );
            }
            "--nat" if kind == "net-switch" && !nat => nat = true,
            _ => {
                return Err(AppError::Cli(format!(
                    "invalid or duplicate hub option {flag}\n{HELP}"
                )));
            }
        }
    }
    let listen = listen.ok_or_else(|| AppError::Cli(HELP.into()))?;
    let addr = device_options::address(listen).map_err(AppError::Cli)?;
    let host = match kind {
        "net-switch" | "wireless-bus" => None,
        "usb-cable" => Some(
            device_options::cable_addresses(listen)
                .map_err(AppError::Cli)?
                .1,
        ),
        _ => return Err(AppError::Cli(format!("unknown hub {kind}\n{HELP}"))),
    };
    fyrun_host::console::install_ctrl_c_flag(&INTERRUPTED)
        .map_err(|e| AppError::Runtime(e.to_string()))?;
    let mut hub = if let Some(host) = host {
        Cable::bind(&addr, host).map(Box::new).map(Hub::Cable)
    } else if kind == "net-switch" {
        VirtualSwitchHub::bind(&addr, nat).map(Hub::Switch)
    } else {
        WirelessBusHub::bind(&addr).map(Hub::Radio)
    }
    .map_err(|e| AppError::Runtime(e.to_string()))?;
    let result = hub.serve(kind, listen);
    if let Err(cleanup) = hub.shutdown() {
        let reason = match result {
            Err(e) => format!("{e}, shutdown: {cleanup}"),
            Ok(()) => cleanup.to_string(),
        };
        return Err(AppError::Runtime(reason));
    }
    result.map_err(|e| AppError::Runtime(e.to_string()))?;
    Ok(ExitCode::SUCCESS)
}
