// SPDX-License-Identifier: GPL-3.0-only
// FyRun Rootstock Monitor host wiring (adapted from project-owned lab commit
// be8b8eec21cbe3b808b4ed57fe3445874d5d7dcc, originally marked AGPL-3.0-only;
// lab prototype consulted GPL-2.0-or-later accel/rootstock reference files without copying QEMU source).

//! Isolated `GPL-3.0-only` Rootstock Monitor backend for FyRun ARM64 on Windows x86-64 WHP.

#[cfg(any(all(windows, target_arch = "x86_64"), test))]
mod abi;
#[cfg(all(windows, target_arch = "x86_64"))]
mod boot;
#[cfg(any(all(windows, target_arch = "x86_64"), test))]
mod inhibit;
#[cfg(all(windows, target_arch = "x86_64"))]
mod irq;
#[cfg(all(windows, target_arch = "x86_64"))]
mod mapping;
#[cfg(any(all(windows, target_arch = "x86_64"), test))]
mod mov;
#[cfg(any(all(windows, target_arch = "x86_64"), test))]
mod stats;
#[cfg(all(windows, target_arch = "x86_64"))]
mod vcpu;
#[cfg(all(windows, target_arch = "x86_64"))]
mod whp;

use fyrun_machine_arm64::platform::Arm64Machine;
use fyrun_types::VmmError;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

/// Validated Rootstock Monitor image and host physical-address capabilities.
pub struct Monitor {
    #[cfg(all(windows, target_arch = "x86_64"))]
    image: Vec<u8>,
    #[cfg(all(windows, target_arch = "x86_64"))]
    image_memory: u64,
    #[cfg(all(windows, target_arch = "x86_64"))]
    pa_bits: u32,
    #[cfg(all(windows, target_arch = "x86_64"))]
    tsc_hz: u64,
    #[cfg(all(windows, target_arch = "x86_64"))]
    apic_hz: u64,
}

/// Per-attempt execution options passed to [`Monitor::run`].
pub struct RunOptions {
    pub entry_pc: u64,
    pub x0: u64,
    pub low_memory_bytes: u64,
    pub wide: bool,
    pub deadline: Option<Instant>,
    pub stop: Arc<AtomicBool>,
}

/// Clean stop reasons returned by [`Monitor::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    PowerOff,
    Reset,
    Stopped,
    WiderAddress,
}

impl Monitor {
    /// Loads and validates a trusted ABI v8 monitor binary and probes WHP capabilities.
    pub fn open(path: &Path) -> Result<Self, VmmError> {
        Self::open_verified(path, |_| Ok(()))
    }

    /// Reads the monitor image once, runs `verify` on those exact bytes, validates ABI v8, and
    /// probes WHP capabilities so digest verification and loading operate on one byte buffer.
    pub fn open_verified(
        path: &Path,
        verify: impl FnOnce(&[u8]) -> Result<(), VmmError>,
    ) -> Result<Self, VmmError> {
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            let _ = (path, verify);
            Err(VmmError::Unsupported(
                "Rootstock Monitor backend requires Windows x86-64",
            ))
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            use std::io::Read;
            use windows_sys::Win32::System::Hypervisor::{
                WHvCapabilityCodeInterruptClockFrequency, WHvCapabilityCodeProcessorClockFrequency,
            };

            let file = std::fs::File::open(path)
                .map_err(|e| VmmError::InvalidConfig(format!("monitor {}: {e}", path.display())))?;
            let meta = file
                .metadata()
                .map_err(|e| VmmError::InvalidConfig(format!("monitor {}: {e}", path.display())))?;
            if !meta.is_file() {
                return Err(VmmError::InvalidConfig(format!(
                    "monitor {} is not a regular file",
                    path.display()
                )));
            }
            if meta.len() > abi::MAX_IMAGE_BYTES {
                return Err(VmmError::InvalidConfig(format!(
                    "monitor {} size {} exceeds maximum {} bytes",
                    path.display(),
                    meta.len(),
                    abi::MAX_IMAGE_BYTES
                )));
            }
            let mut image = Vec::new();
            file.take(abi::MAX_IMAGE_BYTES + 1)
                .read_to_end(&mut image)
                .map_err(|e| VmmError::InvalidConfig(format!("monitor {}: {e}", path.display())))?;
            if (image.len() as u64) > abi::MAX_IMAGE_BYTES {
                return Err(VmmError::InvalidConfig(format!(
                    "monitor {} size exceeds maximum {} bytes",
                    path.display(),
                    abi::MAX_IMAGE_BYTES
                )));
            }
            verify(&image)?;
            let header = abi::validate_image(&image)?;
            whp::check_present()?;
            let pa_bits = boot::host_pa_bits()?;
            let tsc_hz = whp::capability_u64(WHvCapabilityCodeProcessorClockFrequency)?;
            let apic_hz = whp::capability_u64(WHvCapabilityCodeInterruptClockFrequency)?;
            Ok(Self {
                image,
                image_memory: header.memory,
                pa_bits,
                tsc_hz,
                apic_hz,
            })
        }
    }

    /// Exclusive guest physical address ceiling supported by this host (`1 << pa_bits`).
    pub fn pa_limit(&self) -> u64 {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            1u64 << self.pa_bits
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            0
        }
    }

    /// Runs `machine` under a fresh WHP partition until power-off, reset, stop, or wide-mode request.
    pub fn run(
        &self,
        machine: Arc<Arm64Machine>,
        options: RunOptions,
    ) -> Result<Outcome, VmmError> {
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            let _ = (machine, options);
            Err(VmmError::Unsupported(
                "Rootstock Monitor backend requires Windows x86-64",
            ))
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            let cfg = machine.config();
            if !(1..=64).contains(&cfg.vcpu_count) {
                return Err(VmmError::InvalidConfig(format!(
                    "monitor requires 1..=64 vCPUs, got {}",
                    cfg.vcpu_count
                )));
            }
            let ram_end = cfg
                .platform
                .ram_base
                .0
                .checked_add(cfg.platform.ram_size)
                .ok_or_else(|| VmmError::InvalidConfig("guest RAM range overflow".into()))?;
            if ram_end > self.pa_limit() {
                return Err(VmmError::InvalidConfig(format!(
                    "guest RAM end {ram_end:#x} exceeds monitor PA limit {:#x}",
                    self.pa_limit()
                )));
            }
            let low_size = boot::validate_low_memory(options.low_memory_bytes)?;
            let low = Arc::new(whp::allocate_low(low_size)?);
            let boot_block = boot::build_boot_block(
                &machine,
                self.image_memory,
                low_size,
                self.pa_bits,
                self.tsc_hz,
                self.apic_hz,
                options.entry_pc,
                options.x0,
                options.wide,
            );
            boot::install(&low, &self.image, &boot_block)?;

            let cpus = u32::from(cfg.vcpu_count);
            let partition = whp::Partition::new(cpus)?;
            let mapper = Arc::new(mapping::Mapper::new(
                partition,
                Arc::clone(&low),
                self.pa_limit(),
                cpus,
                boot::firmware_span(&machine),
            ));
            run_with_mapper(&mapper, || {
                mapper.map_low(low_size)?;
                boot::init_vcpus(&mapper.partition, cpus)?;
                machine.memory().set_mapping_observer(
                    Arc::clone(&mapper) as Arc<dyn fyrun_memory::MappingObserver>
                )?;

                let host = Arc::new(vcpu::Host::new(
                    Arc::clone(&machine),
                    Arc::clone(&mapper),
                    low,
                    low_size,
                    options.wide,
                ));
                irq::install_spi_sink(&machine, Arc::downgrade(&host))?;
                vcpu::run_host(host, &options)
            })
        }
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn run_with_mapper<T>(
    mapper: &mapping::Mapper,
    body: impl FnOnce() -> Result<T, VmmError>,
) -> Result<T, VmmError> {
    let run_res = body();
    let close_res = mapper.close();
    match (run_res, close_res) {
        (Ok(val), Ok(())) => Ok(val),
        (Err(run_err), Ok(())) => Err(run_err),
        (Ok(_), Err(close_err)) => Err(close_err),
        (Err(run_err), Err(close_err)) => Err(VmmError::HypervisorOp {
            op: "WHvDeletePartition",
            detail: format!("{run_err}; partition close also failed: {close_err}"),
        }),
    }
}
