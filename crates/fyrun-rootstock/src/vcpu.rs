// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from project-owned lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc, originally marked AGPL-3.0-only;
// lab prototype consulted GPL-2.0-or-later accel/rootstock reference files without copying QEMU source).

//! vCPU execution loop, exit dispatch, PCI serialization, pause/resume integration, and teardown.

#![allow(non_upper_case_globals)]

use crate::abi::{self, AT_SHARED, call, shared};
use crate::mapping::Mapper;
use crate::mov;
use crate::stats::Counts;
use crate::whp::{self, Low, reg};
use crate::{Outcome, RunOptions};
use fyrun_machine_arm64::platform::Arm64Machine;
use fyrun_machine_arm64::smp::ExternalRunHandle;
use fyrun_types::{BusAccessResult, Gpa, VmmError};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Hypervisor::*;

const MAX_AGAINS: u32 = 1000;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const TEARDOWN_RETRY: Duration = Duration::from_millis(1);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const FATAL_STDERR_TIMEOUT: Duration = Duration::from_millis(250);

fn write_bounded_with(timeout: Duration, write: impl FnOnce() + Send + 'static) -> bool {
    let done = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let signal = Arc::clone(&done);
    if std::thread::Builder::new()
        .name("arm64-monitor-fatal".into())
        .spawn(move || {
            write();
            *signal.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
            signal.1.notify_all();
        })
        .is_err()
    {
        return false;
    }
    let guard = done.0.lock().unwrap_or_else(|p| p.into_inner());
    let (guard, _) = done
        .1
        .wait_timeout_while(guard, timeout, |finished| !*finished)
        .unwrap_or_else(|p| p.into_inner());
    *guard
}

fn write_stderr_bounded(msg: String, timeout: Duration) {
    let _ = write_bounded_with(timeout, move || {
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(msg.as_bytes());
        let _ = err.flush();
    });
}

#[derive(Debug)]
enum EndState {
    Ok(Outcome),
    Err(VmmError),
}

/// Records terminal run state such that any error overrides any success, keeping the first error.
fn record_end(slot: &mut Option<EndState>, next: EndState) {
    match (&*slot, &next) {
        (None, _) | (Some(EndState::Ok(_)), EndState::Err(_)) => *slot = Some(next),
        (Some(EndState::Ok(_)), EndState::Ok(_)) | (Some(EndState::Err(_)), _) => {}
    }
}

/// Validates a monitor I/O-port hypercall exit (`out dx, eax` to `abi::PORT` with nonzero length).
fn validate_io_port_call(
    port: u16,
    access_info: u32,
    insn_len: u8,
    rip: u64,
) -> Result<u64, VmmError> {
    let is_write = (access_info & 1) != 0;
    let access_size = (access_info >> 1) & 0x7;
    let string_op = (access_info & (1 << 4)) != 0;
    let rep_prefix = (access_info & (1 << 5)) != 0;
    if port != abi::PORT || !is_write || access_size != 4 || string_op || rep_prefix {
        return Err(VmmError::Device(format!(
            "monitor unexpected I/O port access: port={port:#x} info={access_info:#x}"
        )));
    }
    if insn_len == 0 || insn_len > 15 {
        return Err(VmmError::Device(format!(
            "monitor invalid I/O instruction length {insn_len} at rip {rip:#x}"
        )));
    }
    rip.checked_add(u64::from(insn_len)).ok_or_else(|| {
        VmmError::Device(format!(
            "monitor I/O next RIP overflow: rip={rip:#x} len={insn_len}"
        ))
    })
}

enum ReclaimOutcome {
    Joined(Vec<VmmError>),
    TimedOut {
        stuck: Vec<u32>,
        errors: Vec<VmmError>,
        remaining: Vec<(u32, JoinHandle<()>)>,
    },
}

fn reclaim_workers(
    threads: Vec<(u32, JoinHandle<()>)>,
    timeout: Duration,
    mut cancel: impl FnMut(u32) -> Result<(), VmmError>,
    mut on_cancel_err: impl FnMut(u32, &VmmError),
) -> ReclaimOutcome {
    let mut cancel_failed_mask = 0u64;
    let mut errors = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        let mut any_running = false;
        for &(index, ref thread) in &threads {
            if thread.is_finished() {
                continue;
            }
            any_running = true;
            if (cancel_failed_mask & (1u64 << index)) == 0
                && let Err(e) = cancel(index)
            {
                cancel_failed_mask |= 1u64 << index;
                on_cancel_err(index, &e);
                errors.push(e);
            }
        }
        if !any_running || !threads.iter().any(|(_, t)| !t.is_finished()) {
            break;
        }
        if Instant::now() >= deadline {
            let stuck: Vec<u32> = threads
                .iter()
                .filter(|(_, t)| !t.is_finished())
                .map(|(i, _)| *i)
                .collect();
            if !stuck.is_empty() {
                return ReclaimOutcome::TimedOut {
                    stuck,
                    errors,
                    remaining: threads,
                };
            }
            break;
        }
        std::thread::sleep(TEARDOWN_RETRY);
    }

    for (index, thread) in threads {
        if let Err(payload) = thread.join() {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_owned()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic payload".to_owned()
            };
            errors.push(VmmError::Device(format!(
                "monitor vCPU {index} panicked: {msg}"
            )));
        }
    }
    ReclaimOutcome::Joined(errors)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerExitKind {
    InternalStop,
    ExternalStop,
    MapperFailure,
    Unexpected,
}

fn classify_worker_exit(
    internal_stop: bool,
    external_stop: bool,
    wake_stopped: bool,
    deadline_expired: bool,
    mapper_failed: bool,
) -> WorkerExitKind {
    if internal_stop {
        WorkerExitKind::InternalStop
    } else if mapper_failed {
        WorkerExitKind::MapperFailure
    } else if external_stop || wake_stopped || deadline_expired {
        WorkerExitKind::ExternalStop
    } else {
        WorkerExitKind::Unexpected
    }
}

pub(crate) struct Host {
    pub(crate) machine: Arc<Arm64Machine>,
    pub(crate) mapper: Arc<Mapper>,
    pub(crate) low: Arc<Low>,
    low_size: u64,
    wide: bool,
    internal_stop: AtomicBool,
    pci_exit: RwLock<()>,
    log: Mutex<(u64, String)>,
    pub(crate) counts: Arc<Counts>,
    end: Mutex<Option<EndState>>,
}

impl Host {
    pub(crate) fn new(
        machine: Arc<Arm64Machine>,
        mapper: Arc<Mapper>,
        low: Arc<Low>,
        low_size: u64,
        wide: bool,
    ) -> Self {
        Self {
            machine,
            mapper,
            low,
            low_size,
            wide,
            internal_stop: AtomicBool::new(false),
            pci_exit: RwLock::new(()),
            log: Mutex::new((0, String::new())),
            counts: Arc::new(Counts::default()),
            end: Mutex::new(None),
        }
    }

    pub(crate) fn finish_ok(&self, outcome: Outcome) {
        record_end(
            &mut self.end.lock().unwrap_or_else(|p| p.into_inner()),
            EndState::Ok(outcome),
        );
        self.internal_stop.store(true, Release);
        self.mapper.mark_stopped();
        self.machine.wake().request_stop();
    }

    pub(crate) fn finish_err(&self, err: VmmError) {
        record_end(
            &mut self.end.lock().unwrap_or_else(|p| p.into_inner()),
            EndState::Err(err),
        );
        self.internal_stop.store(true, Release);
        self.mapper.mark_stopped();
        self.machine.wake().request_stop();
    }

    fn print_log(&self) {
        let mut log = self.log.lock().unwrap_or_else(|p| p.into_inner());
        let end = self.low.word(shared::LOG_END).load(Acquire);
        log.0 = log.0.max(end.saturating_sub(shared::LOG_LEN));
        while log.0 < end {
            let at = AT_SHARED + shared::LOG + log.0 % shared::LOG_LEN;
            // SAFETY: `at` lies inside `MonitorShared.log`, written by the monitor up to `end`.
            let c = unsafe { self.low.ptr().add(at as usize).read_volatile() };
            log.0 += 1;
            if c == b'\n' {
                let _ = writeln!(
                    std::io::stderr(),
                    "rootstock: {}",
                    std::mem::take(&mut log.1)
                );
            } else {
                log.1.push(if c.is_ascii_graphic() || c == b' ' {
                    c as char
                } else {
                    '?'
                });
            }
        }
    }

    fn device(&self, index: u32, exit: &whp::Exit, again: &mut u32) -> Result<(), VmmError> {
        // SAFETY: Caller only invokes `device` for `WHvRunVpExitReasonMemoryAccess`.
        let access = unsafe { exit.Anonymous.MemoryAccess };
        // SAFETY: `AccessInfo` is a POD bitfield union; bits 0..2 encode `WHV_MEMORY_ACCESS_TYPE`.
        let info_bits = unsafe { access.AccessInfo.AsUINT32 };
        let is_write = (info_bits & 3) == WHvMemoryAccessWrite as u32;
        if access.Gpa < self.low_size {
            return Err(VmmError::MemoryMap(format!(
                "monitor faulted on its own low memory at {:#x}",
                access.Gpa
            )));
        }
        let low_base = self.mapper.low_base();
        let at = Gpa(if access.Gpa >= low_base {
            access.Gpa - low_base
        } else {
            access.Gpa
        });

        // Serialize PCI writes (ECAM/BAR/high-address) against already-exited PCI accesses from
        // classification through dispatch. Acquired only after `leave_whp`.
        let layout = self.machine.memory().layout();
        let pci = at.0.wrapping_sub(layout.pcie_ecam_base) < layout.pcie_ecam_size
            || at.0.wrapping_sub(layout.pci_mmio32_base) < layout.pci_mmio32_size
            || at.0 >= (1 << 32);
        let _write =
            (pci && is_write).then(|| self.pci_exit.write().unwrap_or_else(|p| p.into_inner()));
        let _read =
            (pci && !is_write).then(|| self.pci_exit.read().unwrap_or_else(|p| p.into_inner()));

        if self.mapper.is_memory(access.Gpa, is_write)? {
            *again += 1;
            if *again > MAX_AGAINS {
                return Err(VmmError::MemoryMap(format!(
                    "WHP repeatedly exited on mapped memory at {:#x} (access {info_bits:#x})",
                    access.Gpa
                )));
            }
            self.counts.retries.fetch_add(1, Relaxed);
            return Ok(());
        }
        *again = 0;

        let code = &access.InstructionBytes[..usize::from(access.InstructionByteCount.min(16))];
        let mov = mov::decode_checked(code, is_write, access.Gpa)?;
        let name = WHvX64RegisterRax + mov.reg;
        let [old] = self.mapper.partition.get(index, [name])?;
        let rip = (WHvX64RegisterRip, reg(exit.VpContext.Rip + mov.len));
        let mut data = old.to_le_bytes();
        let bus = self.machine.bus();
        let begin = Instant::now();
        let status = if mov.write {
            bus.mmio_write(at, &data[..mov.bytes])
        } else {
            data = [0; 8];
            bus.mmio_read(at, &mut data[..mov.bytes])
        };
        let dt = begin.elapsed().as_nanos() as u64;
        self.counts.mmio.fetch_add(1, Relaxed);
        self.counts.mmio_ns.fetch_add(dt, Relaxed);
        self.counts.buckets.record(at.0, dt);

        if status == BusAccessResult::Fault {
            return Err(VmmError::Device(format!(
                "device fault at {:#x}, {} bytes, write {}",
                at.0, mov.bytes, mov.write
            )));
        }
        if status == BusAccessResult::Unmapped && self.counts.unmapped.fetch_add(1, Relaxed) < 8 {
            eprintln!(
                "[fyrun] monitor: {status:?} for {} bytes at {:#x}, write {}",
                mov.bytes, at.0, mov.write
            );
        }
        if mov.write {
            self.mapper.partition.set(index, [rip])
        } else {
            let value = mov::merge(old, u64::from_le_bytes(data), mov.bytes);
            self.mapper.partition.set(index, [rip, (name, reg(value))])
        }
    }

    fn call(&self, index: u32, exit: &whp::Exit) -> Result<(), VmmError> {
        // SAFETY: Caller only invokes `call` for `WHvRunVpExitReasonX64IoPortAccess`.
        let io = unsafe { exit.Anonymous.IoPortAccess };
        // SAFETY: `AccessInfo` is a POD bitfield union.
        let info = unsafe { io.AccessInfo.AsUINT32 };
        let length = exit.VpContext._bitfield & 0xf;
        let next_rip = validate_io_port_call(io.PortNumber, info, length, exit.VpContext.Rip)?;
        self.mapper
            .partition
            .set(index, [(WHvX64RegisterRip, reg(next_rip))])?;
        self.counts.calls.fetch_add(1, Relaxed);
        match io.Rax as u32 {
            call::LOG => self.print_log(),
            call::READY => self.mapper.mark_ready(),
            call::OFF => self.finish_ok(Outcome::PowerOff),
            call::RESET => self.finish_ok(Outcome::Reset),
            // No external translation store is attached.
            call::SAVE => {}
            call::CRASH => return Err(VmmError::Device("monitor crashed".into())),
            call::REFUSED => {
                return Err(VmmError::InvalidConfig(
                    "monitor refused to run this host or guest configuration".into(),
                ));
            }
            call::WIDER => {
                if self.wide {
                    return Err(VmmError::Device(
                        "monitor requested wide-address mode more than once".into(),
                    ));
                }
                self.finish_ok(Outcome::WiderAddress);
            }
            other => {
                return Err(VmmError::Device(format!(
                    "monitor issued unexpected hypercall {other:#x}"
                )));
            }
        }
        Ok(())
    }

    fn run_vcpu(
        &self,
        index: u32,
        external: &ExternalRunHandle,
        external_stop: &AtomicBool,
    ) -> Result<(), VmmError> {
        let mut again = 0;
        while !external_stop.load(Acquire) && !self.machine.wake().is_stopped() {
            if external.is_pause_requested() {
                external.checkpoint(index as u16)?;
                continue;
            }
            if !self.mapper.enter_whp(index, &self.internal_stop) {
                break;
            }
            if external.is_pause_requested() || external_stop.load(Acquire) {
                self.mapper.leave_whp(index);
                if external.is_pause_requested() {
                    external.checkpoint(index as u16)?;
                }
                continue;
            }
            let res = self.mapper.partition.run(index);
            self.mapper.leave_whp(index);
            let exit = res?;
            self.counts.exits.fetch_add(1, Relaxed);
            external.add_exits(1);
            match exit.ExitReason {
                WHvRunVpExitReasonNone | WHvRunVpExitReasonCanceled => {}
                WHvRunVpExitReasonMemoryAccess => self.device(index, &exit, &mut again)?,
                WHvRunVpExitReasonX64IoPortAccess => self.call(index, &exit)?,
                other => {
                    return Err(VmmError::HypervisorOp {
                        op: "WHvRunVirtualProcessor",
                        detail: format!(
                            "unexpected exit reason {other:#x} at rip {:#x}",
                            exit.VpContext.Rip
                        ),
                    });
                }
            }
            if external.is_pause_requested() {
                external.checkpoint(index as u16)?;
            }
        }
        Ok(())
    }

    fn check_panic(&self) -> Result<(), VmmError> {
        if let Some(board) = self.machine.vmapple() {
            let events = board.panic.events();
            if events != 0 {
                return Err(VmmError::Device(format!(
                    "guest pvpanic events {events:#x}"
                )));
            }
        }
        Ok(())
    }

    fn poll_devices(&self) -> Result<(), VmmError> {
        self.check_panic()?;
        self.machine.rtc().sync()?;
        self.machine.service_peripherals()?;
        let devices = self.machine.devices();
        if let Some(e) = devices.gpu.transport().fault() {
            return Err(e);
        }
        if let Some(vsock) = &devices.virtio_vsock {
            vsock.poll()?;
        }
        devices.virtio_net.poll()?;
        devices.virtio_sound.poll()?;
        Ok(())
    }
}

pub(crate) fn run_host(host: Arc<Host>, options: &RunOptions) -> Result<Outcome, VmmError> {
    let cpus = u32::from(host.machine.config().vcpu_count);
    let external = host.machine.begin_external_run(true)?;
    let begin = Instant::now();

    let mut threads = Vec::with_capacity(cpus as usize);
    for index in 0..cpus {
        let host_bg = Arc::clone(&host);
        let ext_bg = external.handle();
        let stop_bg = Arc::clone(&options.stop);
        let worker = move || {
            struct FinishGuard(ExternalRunHandle, u16);
            impl Drop for FinishGuard {
                fn drop(&mut self) {
                    let _ = self.0.mark_finished(self.1);
                }
            }
            let _guard = FinishGuard(ext_bg.clone(), index as u16);
            if let Err(e) = host_bg.run_vcpu(index, &ext_bg, &stop_bg) {
                host_bg.finish_err(e);
            }
        };
        match std::thread::Builder::new()
            .name(format!("arm64-monitor-{index}"))
            .spawn(worker)
        {
            Ok(thread) => threads.push((index, thread)),
            Err(e) => {
                host.finish_err(VmmError::Device(format!(
                    "failed to spawn monitor vCPU {index}: {e}"
                )));
                break;
            }
        }
    }

    while !host.internal_stop.load(Acquire) {
        std::thread::sleep(POLL_INTERVAL);
        if host.internal_stop.load(Acquire) {
            break;
        }
        if options.stop.load(Acquire) || host.machine.wake().is_stopped() {
            host.finish_ok(Outcome::Stopped);
            break;
        }
        if options.deadline.is_some_and(|dl| Instant::now() >= dl) {
            host.finish_ok(Outcome::Stopped);
            break;
        }
        if external.is_pause_requested() {
            if !external.is_frozen()
                && let Err(e) = host.mapper.cancel_running()
            {
                host.finish_err(e);
                break;
            }
            if let Err(e) = host.check_panic() {
                host.finish_err(e);
                break;
            }
            if let Some(e) = host.machine.devices().gpu.transport().fault() {
                host.finish_err(e);
                break;
            }
        } else if let Err(e) = host.poll_devices() {
            host.finish_err(e);
            break;
        }
        if let Some(e) = host.mapper.failure() {
            host.finish_err(VmmError::MemoryMap(e.to_owned()));
            break;
        }
        if threads.iter().any(|(_, t)| t.is_finished()) {
            match classify_worker_exit(
                host.internal_stop.load(Acquire),
                options.stop.load(Acquire),
                host.machine.wake().is_stopped(),
                options.deadline.is_some_and(|dl| Instant::now() >= dl),
                host.mapper.failure().is_some(),
            ) {
                WorkerExitKind::InternalStop => break,
                WorkerExitKind::ExternalStop => {
                    host.finish_ok(Outcome::Stopped);
                    break;
                }
                WorkerExitKind::MapperFailure => {
                    if let Some(e) = host.mapper.failure() {
                        host.finish_err(VmmError::MemoryMap(e.to_owned()));
                    }
                    break;
                }
                WorkerExitKind::Unexpected => {
                    host.finish_err(VmmError::Device("unexpected monitor vCPU exit".into()));
                    break;
                }
            }
        }
        host.print_log();
    }

    host.internal_stop.store(true, Release);
    host.mapper.mark_stopped();
    host.machine.wake().request_stop();

    match reclaim_workers(
        threads,
        TEARDOWN_TIMEOUT,
        |cpu| host.mapper.partition.cancel(cpu),
        |cpu, e| {
            host.mapper
                .fail(format!("teardown cancel vCPU {cpu} failed: {e}"));
        },
    ) {
        ReclaimOutcome::Joined(errs) => {
            for e in errs {
                host.finish_err(e);
            }
        }
        ReclaimOutcome::TimedOut {
            stuck,
            errors,
            remaining,
        } => {
            for e in errors {
                host.finish_err(e);
            }
            let mut msg = format!(
                "FATAL [fyrun] monitor: vCPU worker(s) {stuck:?} did not stop within {}s; terminating without freeing guest memory\n",
                TEARDOWN_TIMEOUT.as_secs()
            );
            if let Some(state) = host.end.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                msg.push_str(&format!(
                    "FATAL [fyrun] monitor: terminal state: {state:?}\n"
                ));
            }
            // Bound stderr write so a full unread stderr pipe can never block process exit.
            write_stderr_bounded(msg, FATAL_STDERR_TIMEOUT);
            // Never release guest memory or WHP handles while worker threads may still run.
            std::mem::forget(remaining);
            std::mem::forget(external);
            std::mem::forget(host);
            std::process::exit(1);
        }
    }

    drop(external);
    host.print_log();
    if let Err(e) = host.check_panic() {
        host.finish_err(e);
    }
    if let Some(e) = host.machine.devices().gpu.transport().fault() {
        host.finish_err(e);
    }
    if let Some(e) = host.mapper.failure() {
        host.finish_err(VmmError::MemoryMap(e.to_owned()));
    }

    let n = |c: &AtomicU64| c.load(Relaxed);
    let map = host.machine.config().address_map();
    let is_vmapple = host.machine.vmapple().is_some();
    let outcome = host
        .end
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
        .unwrap_or(EndState::Ok(Outcome::Stopped));
    let label = match &outcome {
        EndState::Ok(o) => format!("{o:?}"),
        EndState::Err(e) => format!("error({e})"),
    };
    eprintln!(
        "[fyrun] monitor: {label} after {} ms; exits {}, mmio {} ({} ms), retries {}, calls {}, irqs {}, maps {}, unmaps {}, plain {}, unmapped {}",
        begin.elapsed().as_millis(),
        n(&host.counts.exits),
        n(&host.counts.mmio),
        n(&host.counts.mmio_ns) / 1_000_000,
        n(&host.counts.retries),
        n(&host.counts.calls),
        n(&host.counts.lines),
        n(&host.mapper.map_ops),
        n(&host.mapper.unmap_ops),
        n(&host.mapper.plain_updates),
        n(&host.counts.unmapped),
    );
    if let Some(summary) = host.counts.buckets.format_summary(&map, is_vmapple) {
        eprintln!("{summary}");
    }
    match outcome {
        EndState::Ok(o) => Ok(o),
        EndState::Err(e) => Err(e),
    }
}

#[cfg(test)]
#[path = "vcpu_tests.rs"]
mod tests;
