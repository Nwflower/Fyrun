//! Live host NVMe 4K random read, 4K random write, and 4K durable `fsync` microbenchmark.
//!
//! Operates strictly on a temporary file inside `.debug/oracle/amd64/` (or caller-provided
//! scratch directory) and cleans up the temporary file unconditionally via an RAII guard.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use vmm_contracts::VmmError;

use crate::SampleSummary;

const BLOCK_SIZE: usize = 4096;

/// Configuration for the host 4K storage microbenchmark.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoBenchConfig {
    pub file_size_mib: usize,
    pub rand_read_ops: usize,
    pub rand_write_ops: usize,
    pub durable_fsync_ops: usize,
    pub direct_read_ops: usize,
}

impl Default for IoBenchConfig {
    fn default() -> Self {
        Self {
            file_size_mib: 32,
            rand_read_ops: 4000,
            rand_write_ops: 4000,
            durable_fsync_ops: 200,
            direct_read_ops: 1000,
        }
    }
}

/// Throughput and latency percentiles for one 4K I/O workload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IoWorkloadMetric {
    pub name: String,
    pub ops: usize,
    pub total_wall_ms: f64,
    pub iops: f64,
    pub throughput_mib_s: f64,
    pub latency_us: SampleSummary,
}

/// Complete host 4K NVMe storage baseline snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IoBenchReport {
    pub scratch_dir: String,
    pub file_size_mib: usize,
    pub rand_read_4k_cached: IoWorkloadMetric,
    pub rand_write_4k_cached: IoWorkloadMetric,
    pub rand_write_4k_fsync: IoWorkloadMetric,
    pub rand_read_4k_direct: Option<IoWorkloadMetric>,
}

struct TempFileGuard {
    path: PathBuf,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn block_offset(&mut self, num_blocks: u64) -> u64 {
        (self.next() % num_blocks) * (BLOCK_SIZE as u64)
    }
}

fn storage_err(ctx: &str, err: std::io::Error) -> VmmError {
    VmmError::Storage(format!("{ctx}: {err}"))
}

fn summarize_workload(
    name: &str,
    samples_us: &[f64],
    wall_s: f64,
) -> Result<IoWorkloadMetric, VmmError> {
    let summary = SampleSummary::from_samples(samples_us)
        .ok_or_else(|| VmmError::Storage(format!("{name}: empty samples")))?;
    let ops = samples_us.len();
    let iops = (ops as f64) / wall_s.max(1e-9);
    let throughput_mib_s = (iops * (BLOCK_SIZE as f64)) / (1024.0 * 1024.0);
    Ok(IoWorkloadMetric {
        name: name.to_owned(),
        ops,
        total_wall_ms: wall_s * 1000.0,
        iops,
        throughput_mib_s,
        latency_us: summary,
    })
}

fn populate_file(file: &mut File, num_blocks: usize) -> Result<(), VmmError> {
    let chunk_blocks = 256usize; // 1 MiB chunks
    let mut chunk = vec![0u8; chunk_blocks * BLOCK_SIZE];
    for (i, byte) in chunk.iter_mut().enumerate() {
        *byte = ((i.wrapping_mul(31) ^ (i >> 8)) & 0xff) as u8;
    }
    let mut remaining = num_blocks;
    while remaining > 0 {
        let write_blocks = remaining.min(chunk_blocks);
        file.write_all(&chunk[..write_blocks * BLOCK_SIZE])
            .map_err(|e| storage_err("populate scratch file", e))?;
        remaining -= write_blocks;
    }
    file.sync_all()
        .map_err(|e| storage_err("sync populated scratch file", e))
}

fn bench_rand_read(
    file: &mut File,
    num_blocks: u64,
    ops: usize,
) -> Result<IoWorkloadMetric, VmmError> {
    let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);
    let mut buf = [0u8; BLOCK_SIZE];
    let mut samples = Vec::with_capacity(ops);
    let wall_start = Instant::now();
    for _ in 0..ops {
        let off = rng.block_offset(num_blocks);
        let t0 = Instant::now();
        file.seek(SeekFrom::Start(off))
            .map_err(|e| storage_err("seek rand_read", e))?;
        file.read_exact(&mut buf)
            .map_err(|e| storage_err("read rand_read", e))?;
        samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    summarize_workload(
        "rand_read_4k_cached",
        &samples,
        wall_start.elapsed().as_secs_f64(),
    )
}

fn bench_rand_write(
    file: &mut File,
    num_blocks: u64,
    ops: usize,
    sync_each: bool,
) -> Result<IoWorkloadMetric, VmmError> {
    let mut rng = XorShift64(if sync_each {
        0xd1b5_4a32_d192_ed03
    } else {
        0xbf58_476d_1ce4_e5b9
    });
    let mut buf = [0x5au8; BLOCK_SIZE];
    let mut samples = Vec::with_capacity(ops);
    let wall_start = Instant::now();
    for iter in 0..ops {
        let off = rng.block_offset(num_blocks);
        buf[0..8].copy_from_slice(&(iter as u64).to_le_bytes());
        let t0 = Instant::now();
        file.seek(SeekFrom::Start(off))
            .map_err(|e| storage_err("seek rand_write", e))?;
        file.write_all(&buf)
            .map_err(|e| storage_err("write rand_write", e))?;
        if sync_each {
            file.sync_data()
                .map_err(|e| storage_err("sync_data rand_write_fsync", e))?;
        }
        samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    if !sync_each {
        file.sync_data()
            .map_err(|e| storage_err("final sync_data", e))?;
    }
    let label = if sync_each {
        "rand_write_4k_fsync"
    } else {
        "rand_write_4k_cached"
    };
    summarize_workload(label, &samples, wall_start.elapsed().as_secs_f64())
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn bench_direct_read_4k(
    path: &Path,
    num_blocks: u64,
    ops: usize,
) -> Result<Option<IoWorkloadMetric>, VmmError> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BEGIN, FILE_FLAG_NO_BUFFERING, FILE_FLAG_RANDOM_ACCESS, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, SetFilePointerEx,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: HANDLE,
        ) -> HANDLE;
    }

    if ops == 0 {
        return Ok(None);
    }

    #[repr(align(4096))]
    struct AlignedBlock([u8; BLOCK_SIZE]);

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 path; returned handle is checked and closed.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0x8000_0000, // GENERIC_READ
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_NO_BUFFERING | FILE_FLAG_RANDOM_ACCESS,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Ok(None);
    }

    let mut buf = Box::new(AlignedBlock([0u8; BLOCK_SIZE]));
    let mut rng = XorShift64(0x94d0_49bb_1331_11eb);
    let mut samples = Vec::with_capacity(ops);
    let wall_start = Instant::now();
    let mut failed = false;

    for _ in 0..ops {
        let off = rng.block_offset(num_blocks) as i64;
        let t0 = Instant::now();
        let mut read_bytes = 0u32;
        // SAFETY: `handle` is valid; `buf` is 4096-byte aligned and 4096 bytes long.
        let seek_ok = unsafe { SetFilePointerEx(handle, off, null_mut(), FILE_BEGIN) };
        // SAFETY: `handle` is valid and `buf.0` is writable 4096-byte aligned storage.
        let read_ok = if seek_ok != 0 {
            unsafe {
                ReadFile(
                    handle,
                    buf.0.as_mut_ptr(),
                    BLOCK_SIZE as u32,
                    &mut read_bytes,
                    null_mut(),
                )
            }
        } else {
            0
        };
        if seek_ok == 0 || read_ok == 0 || read_bytes != BLOCK_SIZE as u32 {
            failed = true;
            break;
        }
        samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    // SAFETY: `handle` is valid and closed once after the loop completes.
    unsafe {
        let _ = CloseHandle(handle);
    }
    if failed {
        return Ok(None);
    }
    Ok(Some(summarize_workload(
        "rand_read_4k_direct",
        &samples,
        wall_start.elapsed().as_secs_f64(),
    )?))
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn bench_direct_read_4k(
    _path: &Path,
    _num_blocks: u64,
    _ops: usize,
) -> Result<Option<IoWorkloadMetric>, VmmError> {
    Ok(None)
}

/// Runs the host 4K random I/O and `fsync` microbenchmark inside `scratch_dir`.
pub fn run_io_benchmark(
    scratch_dir: &Path,
    cfg: &IoBenchConfig,
) -> Result<IoBenchReport, VmmError> {
    if cfg.file_size_mib == 0
        || cfg.rand_read_ops == 0
        || cfg.rand_write_ops == 0
        || cfg.durable_fsync_ops == 0
    {
        return Err(VmmError::InvalidConfig(
            "io benchmark size and op counts must be > 0".into(),
        ));
    }
    std::fs::create_dir_all(scratch_dir).map_err(|e| storage_err("create io scratch dir", e))?;

    let filename = format!("io_bench_{}.tmp", std::process::id());
    let file_path = scratch_dir.join(filename);
    let _guard = TempFileGuard {
        path: file_path.clone(),
    };

    let num_blocks = (cfg.file_size_mib * 1024 * 1024) / BLOCK_SIZE;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&file_path)
        .map_err(|e| storage_err("open io bench scratch file", e))?;

    populate_file(&mut file, num_blocks)?;
    let rand_read_4k_cached = bench_rand_read(&mut file, num_blocks as u64, cfg.rand_read_ops)?;
    let rand_write_4k_cached =
        bench_rand_write(&mut file, num_blocks as u64, cfg.rand_write_ops, false)?;
    let rand_write_4k_fsync =
        bench_rand_write(&mut file, num_blocks as u64, cfg.durable_fsync_ops, true)?;
    drop(file);

    let rand_read_4k_direct =
        bench_direct_read_4k(&file_path, num_blocks as u64, cfg.direct_read_ops)?;

    Ok(IoBenchReport {
        scratch_dir: scratch_dir.to_string_lossy().replace('\\', "/"),
        file_size_mib: cfg.file_size_mib,
        rand_read_4k_cached,
        rand_write_4k_cached,
        rand_write_4k_fsync,
        rand_read_4k_direct,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_bench_runs_and_cleans_up_temp_file() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.debug/oracle/amd64/unit_io_test");
        let cfg = IoBenchConfig {
            file_size_mib: 1,
            rand_read_ops: 32,
            rand_write_ops: 32,
            durable_fsync_ops: 4,
            direct_read_ops: 16,
        };
        let report = run_io_benchmark(&dir, &cfg).expect("io bench");
        assert_eq!(report.rand_read_4k_cached.ops, 32);
        assert_eq!(report.rand_write_4k_fsync.ops, 4);
        assert!(report.rand_read_4k_cached.iops > 0.0);
        let scratch_file = dir.join(format!("io_bench_{}.tmp", std::process::id()));
        assert!(!scratch_file.exists(), "temp file must be removed on drop");
        let _ = std::fs::remove_dir(&dir);
    }
}
