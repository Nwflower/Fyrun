//! Atomic output staging, target safety validation, and `RVMMAR64` snapshot I/O.
use super::codec::{Codec, Phase, restore_once, save_manager};
use super::radio::Fence;
use crate::CpuState;
use crate::platform::Arm64Machine;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicUsize, Ordering};
use vmm_contracts::{Gpa, GuestMemory, VmmError};

const SNAP_MAGIC: &[u8; 8] = b"RVMMAR64";
const SNAP_VERSION: u32 = 1;
pub const PAGE: usize = 4096;
/// Shared VMState payload cap across both save and restore (covers 4K GPU resource + device state).
pub const MAX_ARM64_VMSTATE_BYTES: u64 = 128 << 20;
const CHUNK_PAGES: usize = 16;

type Result<T> = std::result::Result<T, VmmError>;

fn err(msg: impl ToString) -> VmmError {
    VmmError::Device(msg.to_string())
}

fn io_err(ctx: &str) -> impl Fn(io::Error) -> VmmError + '_ {
    move |e| err(format!("{ctx}: {e}"))
}

pub fn combine<T>(res: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (res, cleanup) {
        (Err(e), Err(other)) => Err(err(format!("{e}, cleanup: {other}"))),
        (Ok(_), Err(e)) => Err(e),
        (r, Ok(())) => r,
    }
}

pub fn validate_vmstate_len(len: u64, cap: u64) -> Result<usize> {
    if len == 0 || len > cap {
        return Err(err(format!(
            "snapshot vmstate length {len} outside 1..={cap}"
        )));
    }
    usize::try_from(len).map_err(|_| err("snapshot vmstate length exceeds host usize"))
}

fn is_dos_device(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim_end();
    let up = base.to_ascii_uppercase();
    matches!(
        up.as_str(),
        "NUL" | "CON" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
    ) || up
        .strip_prefix("COM")
        .or_else(|| up.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

pub fn validate_new_target(label: &str, target: &Path) -> Result<()> {
    let raw = target.as_os_str().as_encoded_bytes();
    if raw.len() > 4096 || raw.contains(&0) || target.file_name().is_none() {
        return Err(err(format!("invalid {label} filename")));
    }
    for part in target.components() {
        match part {
            Component::ParentDir => return Err(err(format!("{label} forbids '..' traversal"))),
            Component::Prefix(p) if !matches!(p.kind(), Prefix::Disk(_)) => {
                return Err(err(format!("expected local {label} path")));
            }
            Component::Normal(name) => {
                let s = name.to_string_lossy();
                if s.contains(':') || is_dos_device(&s) {
                    return Err(err(format!("disallowed {label} path component")));
                }
            }
            _ => {}
        }
    }
    if target.try_exists().map_err(err)? {
        return Err(err(format!(
            "expected new {label} file: {}",
            target.display()
        )));
    }
    Ok(())
}

fn stage_file(target: &Path, tag: &str) -> Result<(PathBuf, File)> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for _ in 0..64 {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp =
            target.with_file_name(format!(".arm64-{tag}-{}-{seq}.partial", std::process::id()));
        match File::create_new(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(err(e)),
        }
    }
    Err(err(format!("no free {tag} staging name")))
}

pub fn publish_with<F: FnOnce(&mut BufWriter<File>) -> Result<()>>(
    target: &Path,
    tag: &str,
    f: F,
) -> Result<()> {
    let (temp, file) = stage_file(target, tag)?;
    let saved = (|| {
        let mut out = BufWriter::new(file);
        f(&mut out)?;
        out.flush().map_err(err)?;
        out.get_ref().sync_all().map_err(err)?;
        drop(out);
        fs::hard_link(&temp, target).map_err(io_err("publish"))
    })();
    combine(saved, fs::remove_file(&temp).map_err(err))
}

fn read_exact_arr<const N: usize>(r: &mut impl Read, label: &str) -> Result<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b).map_err(io_err(label))?;
    Ok(b)
}

fn read_u64(r: &mut impl Read, label: &str) -> Result<u64> {
    Ok(u64::from_le_bytes(read_exact_arr::<8>(r, label)?))
}

pub fn save_snapshot(machine: &Arm64Machine, states: &[CpuState], target: &Path) -> Result<()> {
    save_snapshot_with_cap(machine, states, target, MAX_ARM64_VMSTATE_BYTES)
}

pub fn save_snapshot_with_cap(
    machine: &Arm64Machine,
    states: &[CpuState],
    target: &Path,
    cap: u64,
) -> Result<()> {
    validate_new_target("snapshot", target)?;
    super::codec::save_smp_with(machine, states, |vmstate| {
        write_snapshot(machine, target, cap, &vmstate)
    })
}

fn write_snapshot(machine: &Arm64Machine, target: &Path, cap: u64, vmstate: &[u8]) -> Result<()> {
    validate_vmstate_len(vmstate.len() as u64, cap)?;
    let (ram_base, ram_size) = (
        machine.config().platform.ram_base.0,
        machine.config().platform.ram_size,
    );
    let mut buf = vec![0u8; CHUNK_PAGES * PAGE];
    let mut dirty = Vec::new();
    let total = ram_size / PAGE as u64;
    let mut idx = 0u64;
    while idx < total {
        let count = (total - idx).min(CHUNK_PAGES as u64) as usize;
        let off = idx * PAGE as u64;
        machine
            .memory()
            .read_gpa(Gpa(ram_base + off), &mut buf[..count * PAGE])?;
        for i in 0..count {
            if buf[i * PAGE..(i + 1) * PAGE].iter().any(|&b| b != 0) {
                dirty.push(off + (i as u64) * PAGE as u64);
            }
        }
        idx += count as u64;
    }
    publish_with(target, "exit", |out| {
        let w = io_err("write snapshot");
        out.write_all(SNAP_MAGIC).map_err(&w)?;
        out.write_all(&SNAP_VERSION.to_le_bytes()).map_err(&w)?;
        for val in [ram_base, ram_size, vmstate.len() as u64] {
            out.write_all(&val.to_le_bytes()).map_err(&w)?;
        }
        out.write_all(vmstate).map_err(&w)?;
        out.write_all(&(dirty.len() as u64).to_le_bytes())
            .map_err(&w)?;
        for off in &dirty {
            machine
                .memory()
                .read_gpa(Gpa(ram_base + off), &mut buf[..PAGE])?;
            out.write_all(&off.to_le_bytes()).map_err(&w)?;
            out.write_all(&buf[..PAGE]).map_err(&w)?;
        }
        Ok(())
    })
}

pub fn load_snapshot(
    machine: &Arm64Machine,
    path: &Path,
    zero_ranges: &[(u64, usize)],
) -> Result<Vec<CpuState>> {
    load_snapshot_with_cap(machine, path, zero_ranges, MAX_ARM64_VMSTATE_BYTES)
}

fn allocation_error(e: std::collections::TryReserveError) -> VmmError {
    VmmError::VmState(format!("snapshot buffer allocation: {e}"))
}

fn read_buffer(r: &mut impl Read, len: usize, label: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(allocation_error)?;
    bytes.resize(len, 0);
    r.read_exact(&mut bytes).map_err(io_err(label))?;
    Ok(bytes)
}

pub fn load_snapshot_with_cap(
    machine: &Arm64Machine,
    path: &Path,
    zero_ranges: &[(u64, usize)],
    cap: u64,
) -> Result<Vec<CpuState>> {
    let mut r = BufReader::new(File::open(path).map_err(io_err("open snapshot"))?);
    if &read_exact_arr::<8>(&mut r, "snapshot magic")? != SNAP_MAGIC {
        return Err(err("invalid ARM64 snapshot magic"));
    }
    if u32::from_le_bytes(read_exact_arr::<4>(&mut r, "snapshot version")?) != SNAP_VERSION {
        return Err(err("unsupported ARM64 snapshot version"));
    }
    let (ram_base, ram_size) = (read_u64(&mut r, "ram_base")?, read_u64(&mut r, "ram_size")?);
    let cfg = machine.config();
    if ram_base != cfg.platform.ram_base.0 || ram_size != cfg.platform.ram_size {
        return Err(err("snapshot RAM layout mismatch"));
    }
    let vmlen = validate_vmstate_len(read_u64(&mut r, "vmstate_len")?, cap)?;
    let vmstate = read_buffer(&mut r, vmlen, "snapshot vmstate")?;
    let page_count = read_u64(&mut r, "page_count")?;
    if page_count > ram_size / PAGE as u64 {
        return Err(err("snapshot page count exceeds RAM"));
    }
    let mut pages = Vec::new();
    pages
        .try_reserve_exact(usize::try_from(page_count).map_err(|_| err("too many pages"))?)
        .map_err(allocation_error)?;
    let mut prev: Option<u64> = None;
    for _ in 0..page_count {
        let off = read_u64(&mut r, "page offset")?;
        if !off.is_multiple_of(PAGE as u64)
            || off.checked_add(PAGE as u64).is_none_or(|e| e > ram_size)
        {
            return Err(err("snapshot page offset invalid"));
        }
        if prev.is_some_and(|p| off <= p) {
            return Err(err("snapshot page offsets not strictly increasing"));
        }
        prev = Some(off);
        let data = read_buffer(&mut r, PAGE, "snapshot page data")?;
        pages.push((off, data));
    }
    if r.read(&mut [0u8; 1]).map_err(io_err("snapshot tail"))? != 0 {
        return Err(err("trailing bytes in ARM64 snapshot"));
    }
    let ram = machine
        .memory()
        .acquire_lease(Gpa(ram_base), ram_size as usize)?;
    if !ram.prot().read || !ram.prot().write {
        return Err(err("snapshot RAM must be readable and writable"));
    }
    let mut zeros = Vec::new();
    zeros
        .try_reserve_exact(zero_ranges.len())
        .map_err(allocation_error)?;
    for &(gpa, len) in zero_ranges {
        let start = gpa
            .checked_sub(ram_base)
            .filter(|&off| {
                off.checked_add(len as u64)
                    .is_some_and(|end| end <= ram_size)
            })
            .ok_or_else(|| err("snapshot zero range outside RAM"))?;
        zeros.push(start as usize..start as usize + len);
    }
    let restore = RamRestore {
        ram,
        zeros,
        pages,
        undo: Vec::new(),
    };
    restore_with_rollback(
        machine,
        &vmstate,
        usize::from(cfg.vcpu_count),
        Some(restore),
    )
}

// Pin the complete, contiguous machine RAM throughout device load and rollback.
// A journal entry precedes each changed write. Reverse replay handles overlaps.
pub(super) struct RamRestore {
    ram: vmm_core::memory::RegionLease,
    zeros: Vec<std::ops::Range<usize>>,
    pages: Vec<(u64, Vec<u8>)>,
    undo: Vec<(usize, Vec<u8>)>,
}

impl RamRestore {
    fn apply(&mut self) -> Result<()> {
        let mut scratch = [0; PAGE];
        let zeros = [0; PAGE];
        for range in &self.zeros {
            for offset in range.clone().step_by(PAGE) {
                let len = (range.end - offset).min(PAGE);
                self.ram.read(offset, &mut scratch[..len])?;
                if scratch[..len] == zeros[..len] {
                    continue;
                }
                self.undo.try_reserve(1).map_err(allocation_error)?;
                let mut saved = Vec::new();
                saved.try_reserve_exact(len).map_err(allocation_error)?;
                saved.extend_from_slice(&scratch[..len]);
                self.undo.push((offset, saved));
                self.ram.write(offset, &zeros[..len])?;
            }
        }
        // Reuse each incoming page's allocation for its preimage, even when
        // restoring a dense snapshot over a previously empty machine.
        self.undo
            .try_reserve_exact(self.pages.len())
            .map_err(allocation_error)?;
        for (offset, mut page) in self.pages.drain(..) {
            let offset = offset as usize;
            scratch.copy_from_slice(&page);
            self.ram.read(offset, &mut page)?;
            self.undo.push((offset, page));
            self.ram.write(offset, &scratch)?;
        }
        Ok(())
    }

    fn rollback(&self) -> Result<()> {
        let mut result = Ok(());
        for (offset, data) in self.undo.iter().rev() {
            if let Err(e) = self.ram.write(*offset, data)
                && result.is_ok()
            {
                result = Err(err(format!("RAM rollback at offset {offset:#x}: {e}")));
            }
        }
        result
    }
}

// Match the manager's key order and unwind only the successfully stopped prefix.
// Once mutations can begin, only a committed device image is safe to resume.
struct RestorePause {
    devices: Vec<Codec>,
    paused: usize,
    preparing: bool,
}

impl RestorePause {
    fn quiesce(&mut self) -> Result<()> {
        for codec in &self.devices {
            codec.quiesce()?;
            self.paused += 1;
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        let prefix = std::mem::take(&mut self.paused);
        let mut result = Ok(());
        for codec in self.devices[..prefix].iter().rev() {
            result = combine(result, codec.resume());
        }
        result
    }
}

impl Drop for RestorePause {
    fn drop(&mut self) {
        if self.preparing
            && let Err(e) = self.resume()
        {
            eprintln!("restore preparation unwind failed: {e}");
        }
    }
}

pub(super) fn restore_with_rollback(
    machine: &Arm64Machine,
    bytes: &[u8],
    cpu_count: usize,
    mut ram: Option<RamRestore>,
) -> Result<Vec<CpuState>> {
    let mut zeros = Vec::new();
    zeros
        .try_reserve_exact(cpu_count)
        .map_err(allocation_error)?;
    zeros.resize_with(cpu_count, CpuState::default);
    let radio = machine.devices().radio.as_ref();
    let (manager, mut devices) = save_manager(machine, &zeros, Phase::Capture)?;
    devices.sort_by_cached_key(|c| (c.device_kind(), c.instance_id()));
    let fence = Fence::acquire(radio)?;
    let mut pause = RestorePause {
        devices,
        paused: 0,
        preparing: true,
    };
    let prepare = (|| {
        for codec in &pause.devices {
            codec.check_save_ready()?;
        }
        pause.quiesce()?;
        let mut rollback = io::Cursor::new(Vec::new());
        manager.save(&mut rollback)?;
        let staged = radio.map(|r| r.peer.stage()).transpose()?;
        Ok((rollback.into_inner(), staged))
    })();
    let (rollback, mut staged) = match prepare {
        Ok(pair) => pair,
        Err(e) => {
            let cleanup = combine(pause.resume(), fence.release());
            return combine(
                Err(e),
                cleanup.map_err(|e| {
                    VmmError::VmState(format!(
                        "unrecoverable restore preparation cleanup failure: {e}"
                    ))
                }),
            );
        }
    };
    pause.preparing = false;
    let mut resume_started = false;
    let result = (|| {
        if let Some(ram) = &mut ram {
            ram.apply()?;
        }
        let cpus = restore_once(machine, bytes, cpu_count, Phase::Restore)?;
        machine.clear_exclusive()?;
        resume_started = true;
        pause.resume()?;
        fence.release()?;
        if let Some(tx) = staged.take() {
            tx.publish()?;
        }
        Ok::<_, VmmError>(cpus)
    })();
    let err = match result {
        Ok(cpus) => return Ok(cpus),
        Err(err) => err,
    };
    if resume_started && let Err(e) = pause.quiesce() {
        let failure = VmmError::VmState(format!(
            "restore failed: {err}; unrecoverable: cannot stop DMA for rollback: {e}"
        ));
        return combine(Err(failure), fence.release());
    }
    // Restore RAM before resuming old devices. Attempt every cleanup even if
    // one fails, and never report a clean rollback after any such failure.
    let memory = ram.as_ref().map_or(Ok(()), RamRestore::rollback);
    let mut devices = machine
        .pci()
        .clear_staged()
        .and_then(|()| restore_once(machine, &rollback, cpu_count, Phase::Rollback))
        .and_then(|_| pause.resume());
    if devices.is_err() {
        devices = combine(devices, machine.pci().restore_vacated_bars());
    }
    let mut rb = combine(memory, devices);
    rb = combine(rb, machine.clear_exclusive());
    // Device DMA after the resume boundary may escape the sparse RAM log.
    Err(match combine(rb, fence.release()) {
        Ok(()) if resume_started => VmmError::VmState(format!(
            "restore failed: {err}; unrecoverable: DMA may have started after PCI commit"
        )),
        Ok(()) => VmmError::VmState(format!(
            "restore failed: {err}; rolled back to pre-restore state"
        )),
        Err(e) => VmmError::VmState(format!(
            "restore failed: {err}; unrecoverable rollback failed: {e}"
        )),
    })
}
