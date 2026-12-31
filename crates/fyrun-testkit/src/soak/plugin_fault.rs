//! RDBP fault injection. The worker acknowledges dequeue out of band so
//! termination cannot race either the handshake or an already published reply.
use super::{
    Result, ensure,
    lifecycle_soak::{interpreter, q35, run_q35, vmapple},
    q35_vsock,
};
use crate::process::{ManagedChild, is_pid_alive};
use fyrun_arm64::StepOutcome;
use fyrun_host::{
    IpcAddress, WaitOutcome,
    rdbp::{ChannelState, WorkerEndpoint, sha256_hex},
};
use fyrun_machine_arm64::platform::{Arm64MachineBackends, PL011_BASE, plugin::Plugin};
use fyrun_machine_x86::PluginSpec;
use fyrun_types::{
    Gpa, GuestMemory, RdbpDescriptor, RdbpDeviceKind, RdbpHandshake, VsockOp, rdbp_features,
};
use serde::Serialize;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const PREFIX: &str = "phase7-rdbp-";

fn hello() -> RdbpHandshake {
    RdbpHandshake {
        abi_major: 1,
        abi_minor: 0,
        kind: RdbpDeviceKind::Vsock,
        plugin_id: "oracle.soak".into(),
        plugin_version: "1".into(),
        features: rdbp_features::PRIVATE_SHM_COPY | rdbp_features::STATELESS_RESET,
        queue_count: 1,
        ring_depth: 16,
        arena_bytes: 2 << 20,
        worker_pid: 0,
    }
}

fn marker(name: &str) -> Result<PathBuf> {
    let (pid, index) = name
        .strip_prefix(PREFIX)
        .and_then(|s| s.split_once('-'))
        .ok_or("worker token")?;
    Ok(super::root()
        .join(format!("run-{}", pid.parse::<u32>()?))
        .join(format!("{}.ack", index.parse::<usize>()?)))
}

fn address(name: &str) -> Result<IpcAddress> {
    #[cfg(windows)]
    {
        Ok(IpcAddress::local(name)?)
    }
    #[cfg(target_os = "linux")]
    {
        Ok(IpcAddress::UnixSocket(
            Path::new("../../.debug/oracle/phase7").join(name),
        ))
    }
}

pub(super) fn worker_entry(name: String) -> Result<()> {
    let ack = marker(&name)?;
    // SAFETY: The test supervisor creates exactly the hello() mapping and
    // transfers two distinct, newly owned events to its authenticated child.
    let mut peer = unsafe { WorkerEndpoint::connect(&address(&name)?, hello(), TIMEOUT)? };
    for i in 0..2 {
        ensure(
            peer.wait_submission(TIMEOUT)? == WaitOutcome::Signaled,
            "worker timeout",
        )?;
        let (d, bytes) = peer.try_request()?.ok_or("missing submission")?;
        if i == 0 {
            ensure(bytes == b"ping", "unexpected probe")?;
            peer.write_payload(&d, b"pong")?;
            peer.publish(d)?;
            peer.signal()?;
        } else {
            ensure(
                bytes == b"fault" || (bytes.len() == 44 && d.opcode == VsockOp::Request as u16),
                "unexpected fault request",
            )?;
            let tmp = ack.with_extension("tmp");
            fs::write(&tmp, d.request_id.to_le_bytes())?;
            fs::rename(tmp, &ack)?;
            thread::sleep(TIMEOUT);
        }
    }
    Err("worker was not killed".into())
}

fn wait<T>(mut probe: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let start = Instant::now();
    while start.elapsed() < TIMEOUT {
        if let Some(result) = probe()? {
            return Ok(result);
        }
        thread::sleep(Duration::from_millis(1));
    }
    Err("RDBP probe timeout".into())
}

struct WorkerExit {
    pid: u32,
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
}
impl WorkerExit {
    fn lingering(&self) -> Result<bool> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::{
                Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
                System::Threading::WaitForSingleObject,
            };
            // SAFETY: This handle retains the original process object even if a PID is recycled.
            match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } {
                WAIT_OBJECT_0 => Ok(false),
                WAIT_TIMEOUT => Ok(true),
                _ => Err(io::Error::last_os_error().into()),
            }
        }
        #[cfg(target_os = "linux")]
        {
            Ok(is_pid_alive(self.pid))
        }
    }
}

#[cfg(windows)]
fn kill(pid: u32) -> Result<WorkerExit> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
    };
    // SAFETY: PID comes from the authenticated supervisor, which retains the process handle.
    let h = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
    if h.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: OpenProcess returned a new, non-null, exclusively owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(h) };
    // SAFETY: The owned handle is live and grants PROCESS_TERMINATE.
    if unsafe { TerminateProcess(handle.as_raw_handle(), 93) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(WorkerExit { pid, handle })
}

#[cfg(target_os = "linux")]
fn kill(pid: u32) -> Result<WorkerExit> {
    unsafe extern "C" {
        #[link_name = "kill"]
        fn send_signal(pid: i32, signal: i32) -> i32;
    }
    let target = i32::try_from(pid)?;
    ensure(target > 0, "invalid worker pid")?;
    // SAFETY: Positive PID of our contained, blocked child, SIGKILL takes no pointer.
    if unsafe { send_signal(target, 9) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(WorkerExit { pid })
}

fn inject(
    pid: u32,
    ack: &Path,
    mut health: impl FnMut() -> Result<ChannelState>,
) -> Result<(u64, WorkerExit)> {
    wait(|| {
        ensure(
            health()? == ChannelState::Ready,
            "worker exited before injection",
        )?;
        Ok(ack.try_exists()?.then_some(()))
    })?;
    let id = u64::from_le_bytes(fs::read(ack)?.as_slice().try_into()?);
    // Hash verification and startup overlap, but only one in-flight kill at a time.
    static INJECTION: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = INJECTION.lock().map_err(|_| "injection lock poisoned")?;
    let exit = kill(pid)?;
    wait(|| Ok((health()? == ChannelState::Degraded).then_some(())))?;
    ensure(
        health()? == ChannelState::Degraded && !is_pid_alive(pid),
        "worker survived or channel recovered unexpectedly",
    )?;
    Ok((id, exit))
}

fn x86(spec: PluginSpec, ack: &Path) -> Result<WorkerExit> {
    let mut m = q35()?;
    m.attach_plugin(spec)?;
    run_q35(&mut m, 3)?;
    let p = m.plugin().ok_or("missing Q35 plugin")?;
    let pid = p.pid()?;
    let sent = p.submit(RdbpDescriptor::default(), b"ping")?;
    ensure(
        wait(|| Ok(p.try_complete()?))? == (sent, b"pong".to_vec()),
        "Q35 round trip",
    )?;
    q35_vsock::send(&mut m)?;
    let p = m.plugin().ok_or("missing Q35 vsock plugin")?;
    let (id, exit) = inject(pid, ack, || Ok(p.poll()?))?;
    ensure(
        p.take_failed()? == [id] && p.take_failed()?.is_empty(),
        "wrong Q35 failure IDs",
    )?;
    q35_vsock::reset(&m)?;
    run_q35(&mut m, 6)?;
    m.close()?;
    Ok(exit)
}

fn arm(spec: PluginSpec, ack: &Path) -> Result<WorkerExit> {
    let plugin = Plugin::launch(
        &spec.executable,
        &spec.artifact_sha256,
        &spec.args,
        &spec.address,
        spec.hello,
    )?;
    let m = vmapple(Arm64MachineBackends {
        plugin: Some(plugin),
        ..Default::default()
    })?;
    let p = m.devices().plugin.as_ref().ok_or("missing ARM plugin")?;
    let pid = p.pid()?;
    let sent = p.submit(RdbpDescriptor::default(), b"ping")?;
    ensure(
        wait(|| Ok(p.try_complete()?))? == (sent, b"pong".to_vec()),
        "ARM round trip",
    )?;
    let channel = p.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    m.uart().set_tx_sink(Some(Arc::new(move |data| {
        if data != [1] {
            return Err(fyrun_types::VmmError::Device(
                "unexpected PL011 command".into(),
            ));
        }
        let d = channel.submit(RdbpDescriptor::default(), b"fault")?;
        tx.try_send(d.request_id)
            .map_err(|e| fyrun_types::VmmError::Device(e.to_string()))
    })))?;
    let mut cpu = interpreter(&m)?;
    let mut regs = cpu.state().clone();
    regs.x[1] = PL011_BASE;
    regs.x[2] = 1;
    // STR W2,[X1] dispatches the request. LDR W3,[X1] consumes the error.
    let code = [0xb9000022u32, 0xb9400023].map(u32::to_le_bytes);
    m.memory().write_gpa(Gpa(regs.pc), code.as_flattened())?;
    cpu.replace_state(regs)?;
    ensure(cpu.step()? == StepOutcome::Retired, "ARM guest TX")?;
    let lost = rx.recv_timeout(TIMEOUT)?;
    let (id, exit) = inject(pid, ack, || Ok(p.state()?))?;
    ensure(
        id == lost && p.take_failed()? == [lost] && p.take_failed()?.is_empty(),
        "wrong ARM failure IDs",
    )?;
    ensure(
        p.submit(RdbpDescriptor::default(), b"late").is_err(),
        "degraded ARM submission accepted",
    )?;
    // Oracle serial protocol: a failed request maps to NAK (0x15).
    m.push_rx_bytes(&[0x15])?;
    ensure(
        cpu.step()? == StepOutcome::Retired && cpu.state().x[3] == 0x15,
        "guest missed NAK",
    )?;
    m.reset()?;
    Ok(exit)
}

// Keep the same libtest entry point. Strip debug sections in a private copy
// before pinning: Worker::launch verifies every byte on every spawn.
fn image(dir: &Path) -> Result<PathBuf> {
    let exe = env::current_exe()?;
    if cfg!(target_env = "msvc") || fs::metadata(&exe)?.len() < 16 << 20 {
        return Ok(exe);
    }
    let tool = format!("strip{}", env::consts::EXE_SUFFIX);
    let Some(strip) = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(&tool))
        .find(|p| p.is_file())
    else {
        return Ok(exe);
    };
    let image = dir.join(format!("worker{}", env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(strip);
    cmd.arg("-o").arg(&image).arg(exe);
    let outcome = ManagedChild::spawn(&mut cmd)?.wait_or_terminate(TIMEOUT)?;
    ensure(outcome.succeeded(), "strip worker debug sections failed")?;
    Ok(image)
}

#[derive(Serialize, Default)]
pub(super) struct Faults {
    x86: Vec<u32>,
    arm64: Vec<u32>,
    zombies: usize,
}

pub(super) fn run(dir: &Path) -> Result<Faults> {
    let executable = image(dir)?;
    let hash = sha256_hex(&executable)?;
    let cycle = |index: usize| -> Result<WorkerExit> {
        let name = format!("{PREFIX}{}-{index}", std::process::id());
        let spec = PluginSpec {
            executable: executable.clone(),
            artifact_sha256: hash.clone(),
            address: address(&name)?,
            args: vec![
                "--exact".into(),
                "soak_oracle".into(),
                "--skip".into(),
                name.clone(),
            ],
            hello: hello(),
        };
        let ack = marker(&name)?;
        let exit = if index.is_multiple_of(2) {
            x86(spec, &ack)?
        } else {
            arm(spec, &ack)?
        };
        ensure(!exit.lingering()?, "worker still present after detach")?;
        Ok(exit)
    };
    let mut faults = Faults::default();
    let mut exits = Vec::with_capacity(super::CYCLES);
    for start in (0..super::CYCLES).step_by(4) {
        thread::scope(|s| -> Result<()> {
            let batch: Vec<_> = (start..(start + 4).min(super::CYCLES))
                .map(|i| (i, s.spawn(move || cycle(i))))
                .collect();
            for (i, handle) in batch {
                let exit = handle.join().map_err(|_| "fault probe panicked")??;
                if i.is_multiple_of(2) {
                    faults.x86.push(exit.pid);
                } else {
                    faults.arm64.push(exit.pid);
                }
                exits.push(exit);
            }
            Ok(())
        })?;
    }
    ensure(exits.len() == super::CYCLES, "incomplete injection count")?;
    for exit in exits {
        faults.zombies += usize::from(exit.lingering()?);
    }
    ensure(faults.zombies == 0, "lingering worker PIDs")?;
    Ok(faults)
}
