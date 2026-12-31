//! Windows x86_64 WHP partition wrapper and classified VM-Exit microbenchmark loop.

use std::mem::size_of_val;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use vmm_contracts::VmmError;
use windows_sys::Win32::System::Hypervisor::*;

use super::whp_bench::{VmExitClassMetric, WhpBenchReport, format_hr};
use super::whp_probe::{probe_capabilities, probe_doorbell, probe_tsc_deadline};
use crate::SampleSummary;

const GPA_CODE: u64 = 0x1000;
const GPA_MMIO_TRAP: u64 = 0x2_0000;
const PAGE_SIZE: usize = 4096;
const WARMUP_ITERS: usize = 64;
const WATCHDOG_TIMEOUT_MS: u64 = 5_000;

#[repr(align(4096))]
struct GuestPage([u8; PAGE_SIZE]);

struct ExitBenchSpec<'a> {
    name: &'a str,
    code: &'a [u8],
    ds_base: u64,
    ext_exits: u64,
    msr_bitmap: u64,
    cpuid_leaves: &'a [u32],
    expected_reason: WHV_RUN_VP_EXIT_REASON,
    insn_len: u64,
}

impl<'a> ExitBenchSpec<'a> {
    const fn basic(
        name: &'a str,
        code: &'a [u8],
        expected_reason: WHV_RUN_VP_EXIT_REASON,
        insn_len: u64,
    ) -> Self {
        Self {
            name,
            code,
            ds_base: 0,
            ext_exits: 0,
            msr_bitmap: 0,
            cpuid_leaves: &[],
            expected_reason,
            insn_len,
        }
    }
}

pub(super) fn check_hr(op: &'static str, hr: i32) -> Result<(), VmmError> {
    if hr < 0 {
        return Err(VmmError::HypervisorOp {
            op,
            detail: format!("HRESULT={}", format_hr(hr)),
        });
    }
    Ok(())
}

pub(super) struct BenchPartition {
    handle: WHV_PARTITION_HANDLE,
    page: Option<Box<GuestPage>>,
    mapped: bool,
    vcpu: bool,
}

impl BenchPartition {
    pub(super) fn create() -> Result<Self, VmmError> {
        let mut handle: WHV_PARTITION_HANDLE = 0;
        // SAFETY: WHvCreatePartition initializes `handle` on success.
        check_hr("WHvCreatePartition", unsafe {
            WHvCreatePartition(&mut handle)
        })?;
        let part = Self {
            handle,
            page: None,
            mapped: false,
            vcpu: false,
        };
        part.set_prop(WHvPartitionPropertyCodeProcessorCount, &1u32)?;
        Ok(part)
    }

    pub(super) fn handle(&self) -> WHV_PARTITION_HANDLE {
        self.handle
    }

    pub(super) fn set_prop<T: ?Sized>(
        &self,
        code: WHV_PARTITION_PROPERTY_CODE,
        val: &T,
    ) -> Result<(), VmmError> {
        // SAFETY: `val` is a live value or slice matching the requested WHP property code.
        check_hr("WHvSetPartitionProperty", unsafe {
            WHvSetPartitionProperty(
                self.handle,
                code,
                (&raw const *val).cast(),
                size_of_val(val) as u32,
            )
        })
    }

    pub(super) fn setup_and_map(&mut self, code: &[u8]) -> Result<(), VmmError> {
        // SAFETY: partition handle is valid and configured prior to setup.
        check_hr("WHvSetupPartition", unsafe {
            WHvSetupPartition(self.handle)
        })?;
        let mut page = Box::new(GuestPage([0u8; PAGE_SIZE]));
        page.0[..code.len()].copy_from_slice(code);
        let ptr = page.0.as_ptr();
        self.page = Some(page);
        let flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagExecute;
        // SAFETY: `ptr` points to a 4096-byte aligned Box kept alive until `WHvUnmapGpaRange`.
        check_hr("WHvMapGpaRange", unsafe {
            WHvMapGpaRange(self.handle, ptr.cast(), GPA_CODE, PAGE_SIZE as u64, flags)
        })?;
        self.mapped = true;
        // SAFETY: partition is set up with 1 processor; creating vCPU 0 once.
        check_hr("WHvCreateVirtualProcessor", unsafe {
            WHvCreateVirtualProcessor(self.handle, 0, 0)
        })?;
        self.vcpu = true;
        Ok(())
    }

    fn set_regs<const N: usize>(
        &self,
        names: [WHV_REGISTER_NAME; N],
        values: [WHV_REGISTER_VALUE; N],
    ) -> Result<(), VmmError> {
        // SAFETY: `names` and `values` have identical compile-time length `N`.
        check_hr("WHvSetVirtualProcessorRegisters", unsafe {
            WHvSetVirtualProcessorRegisters(
                self.handle,
                0,
                names.as_ptr(),
                N as u32,
                values.as_ptr(),
            )
        })
    }

    fn init_real_mode(&self, ds_base: u64) -> Result<(), VmmError> {
        let seg = |base: u64, attr: u16| WHV_REGISTER_VALUE {
            Segment: WHV_X64_SEGMENT_REGISTER {
                Base: base,
                Limit: 0xffff,
                Selector: (base >> 4) as u16,
                Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: attr },
            },
        };
        self.set_regs(
            [
                WHvX64RegisterCs,
                WHvX64RegisterDs,
                WHvX64RegisterRip,
                WHvX64RegisterRflags,
            ],
            [
                seg(0, 0x9b),
                seg(ds_base, 0x93),
                WHV_REGISTER_VALUE { Reg64: GPA_CODE },
                WHV_REGISTER_VALUE { Reg64: 2 },
            ],
        )
    }

    fn run_once(&self) -> Result<WHV_RUN_VP_EXIT_CONTEXT, VmmError> {
        let mut exit = WHV_RUN_VP_EXIT_CONTEXT::default();
        // SAFETY: `exit` is a valid stack buffer of native `WHV_RUN_VP_EXIT_CONTEXT` size.
        check_hr("WHvRunVirtualProcessor", unsafe {
            WHvRunVirtualProcessor(
                self.handle,
                0,
                (&raw mut exit).cast(),
                size_of_val(&exit) as u32,
            )
        })?;
        Ok(exit)
    }
}

impl Drop for BenchPartition {
    fn drop(&mut self) {
        // SAFETY: teardown runs in reverse dependency order (vCPU -> GPA map -> partition).
        unsafe {
            if self.vcpu {
                let _ = WHvDeleteVirtualProcessor(self.handle, 0);
                self.vcpu = false;
            }
            if self.mapped {
                let hr = WHvUnmapGpaRange(self.handle, GPA_CODE, PAGE_SIZE as u64);
                self.mapped = false;
                if hr < 0 {
                    std::mem::forget(self.page.take());
                }
            }
            if self.handle != 0 {
                let _ = WHvDeletePartition(self.handle);
                self.handle = 0;
            }
        }
    }
}

fn bench_exit_class(
    spec: &ExitBenchSpec<'_>,
    iterations: usize,
) -> Result<VmExitClassMetric, VmmError> {
    let mut part = BenchPartition::create()?;
    if spec.ext_exits != 0 {
        let ext = WHV_EXTENDED_VM_EXITS {
            AsUINT64: spec.ext_exits,
        };
        part.set_prop(WHvPartitionPropertyCodeExtendedVmExits, &ext)?;
    }
    if spec.msr_bitmap != 0 {
        let bmp = WHV_X64_MSR_EXIT_BITMAP {
            AsUINT64: spec.msr_bitmap,
        };
        part.set_prop(WHvPartitionPropertyCodeX64MsrExitBitmap, &bmp)?;
    }
    if !spec.cpuid_leaves.is_empty() {
        part.set_prop(WHvPartitionPropertyCodeCpuidExitList, spec.cpuid_leaves)?;
    }
    part.setup_and_map(spec.code)?;
    part.init_real_mode(spec.ds_base)?;

    let handle = part.handle;
    let (done_tx, done_rx) = channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut delay = Duration::from_millis(WATCHDOG_TIMEOUT_MS);
            while let Err(RecvTimeoutError::Timeout) = done_rx.recv_timeout(delay) {
                // SAFETY: `handle` stays alive until this scoped thread joins before `part` drops.
                unsafe {
                    let _ = WHvCancelRunVirtualProcessor(handle, 0, 0);
                }
                delay = Duration::from_millis(50);
            }
        });
        let mut samples_us = Vec::with_capacity(iterations);
        let mut wall_start = Instant::now();
        for idx in 0..(WARMUP_ITERS + iterations) {
            if idx == WARMUP_ITERS {
                wall_start = Instant::now();
            }
            let t0 = Instant::now();
            let exit = part.run_once()?;
            if exit.ExitReason != spec.expected_reason {
                drop(done_tx);
                return Err(VmmError::HypervisorOp {
                    op: "bench_exit_class",
                    detail: format!(
                        "{}: expected {}, got {} at rip={:#x}",
                        spec.name, spec.expected_reason, exit.ExitReason, exit.VpContext.Rip
                    ),
                });
            }
            if spec.expected_reason == WHvRunVpExitReasonMemoryAccess {
                // SAFETY: `ExitReason` was verified as `WHvRunVpExitReasonMemoryAccess`.
                let gpa = unsafe { exit.Anonymous.MemoryAccess.Gpa };
                if gpa != GPA_MMIO_TRAP {
                    drop(done_tx);
                    return Err(VmmError::HypervisorOp {
                        op: "bench_exit_class",
                        detail: format!("unexpected MMIO GPA {gpa:#x}"),
                    });
                }
            }
            if spec.insn_len != 0 {
                let next_rip = exit.VpContext.Rip.wrapping_add(spec.insn_len);
                part.set_regs(
                    [WHvX64RegisterRip],
                    [WHV_REGISTER_VALUE { Reg64: next_rip }],
                )?;
            }
            if idx >= WARMUP_ITERS {
                samples_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            }
        }
        let total_wall_s = wall_start.elapsed().as_secs_f64();
        drop(done_tx);
        let summary = SampleSummary::from_samples(&samples_us)
            .ok_or_else(|| VmmError::Device(format!("{}: empty latency samples", spec.name)))?;
        Ok(VmExitClassMetric {
            exit_class: spec.name.to_owned(),
            iterations,
            total_wall_ms: total_wall_s * 1000.0,
            exits_per_sec: (iterations as f64) / total_wall_s.max(1e-9),
            latency_us: summary,
        })
    })
}

pub fn run_live(iterations: usize) -> Result<WhpBenchReport, VmmError> {
    let capabilities = probe_capabilities()?;
    let tsc_deadline = probe_tsc_deadline()?;
    let doorbell = probe_doorbell(&capabilities.exports)?;
    let mut mmio = ExitBenchSpec::basic(
        "MemoryAccess",
        &[0xa2, 0x00, 0x00, 0xeb, 0xfb],
        WHvRunVpExitReasonMemoryAccess,
        3,
    );
    mmio.ds_base = GPA_MMIO_TRAP;
    let mut cpuid = ExitBenchSpec::basic(
        "X64Cpuid",
        &[0x66, 0xb8, 0x00, 0x00, 0x00, 0x40, 0x0f, 0xa2, 0xeb, 0xf6],
        WHvRunVpExitReasonX64Cpuid,
        2,
    );
    cpuid.ext_exits = 1 << 0;
    cpuid.cpuid_leaves = &[0x4000_0000];
    let mut msr = ExitBenchSpec::basic(
        "X64MsrAccess",
        &[0x66, 0xb9, 0x10, 0x00, 0x00, 0x00, 0x0f, 0x32, 0xeb, 0xfc],
        WHvRunVpExitReasonX64MsrAccess,
        2,
    );
    msr.ext_exits = 1 << 1;
    msr.msr_bitmap = 0b0101;
    let specs = [
        ExitBenchSpec::basic(
            "IoPortAccess",
            &[0xb0, 0x2a, 0xe6, 0xe9, 0xeb, 0xfc],
            WHvRunVpExitReasonX64IoPortAccess,
            2,
        ),
        mmio,
        cpuid,
        msr,
        ExitBenchSpec::basic("X64Halt", &[0xf4, 0xeb, 0xfd], WHvRunVpExitReasonX64Halt, 0),
    ];
    let exit_classes = specs
        .iter()
        .map(|s| bench_exit_class(s, iterations))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(WhpBenchReport {
        capabilities,
        tsc_deadline,
        doorbell,
        exit_classes,
    })
}
