//! A disposable real-mode guest. Both OUTs must reach the host in order.
use crate::ffi::{Partition, RegValues, capability, hr_err, hv_err, reg64};
use vmm_contracts::{HypervisorCaps, VmmError};
use windows_sys::Win32::System::Hypervisor::*;

const GPA: u64 = 0x1000;
const PAGE: usize = 4096;
// Real mode: mov al,42; out 0xe9,al; inc ax; out 0xe9,al; hlt.
// Both port writes exit to this process, never to physical hardware.
const CODE: [u8; 8] = [0xb0, 42, 0xe6, 0xe9, 0x40, 0xe6, 0xe9, 0xf4];

#[repr(align(4096))]
struct Memory([u8; PAGE]);

#[derive(Debug, PartialEq, Eq)]
pub enum ProbeExit {
    Halt,
    CanceledAfterIo,
}

#[derive(Debug)]
pub struct ProbeReport {
    pub caps: HypervisorCaps,
    pub features: u64,
    pub xsave: bool,
    /// (bytes written, bank count) or the optional capability query error.
    pub synthetic_features: Result<(u32, u32), VmmError>,
    pub basic: ProbeExit,
    pub xapic: Option<ProbeExit>,
}

/// Call before mapping guest RAM. Win10 allows one mapped partition per process.
pub fn probe() -> Result<ProbeReport, VmmError> {
    let caps = crate::caps::probe_host_caps()?;
    let raw = capability("WHP features", WHvCapabilityCodeFeatures)?;
    // SAFETY: WHvCapabilityCodeFeatures selects the 64-bit Features union member.
    let features = unsafe { raw.Features.AsUINT64 };
    let mut banks = WHV_SYNTHETIC_PROCESSOR_FEATURES_BANKS::default();
    let mut written = 0;
    // SAFETY: The SDK structure and size match the requested capability.
    let query = unsafe {
        WHvGetCapability(
            WHvCapabilityCodeSyntheticProcessorFeaturesBanks,
            (&raw mut banks).cast(),
            size_of_val(&banks) as u32,
            &mut written,
        )
    };
    let synthetic_features =
        hr_err("synthetic features", query).map(|()| (written, banks.BanksCount));
    let basic = Smoke::profile(false)?;
    let xapic = caps
        .local_apic_emulation
        .then(|| Smoke::profile(true))
        .transpose()?;
    Ok(ProbeReport {
        caps,
        features,
        xsave: features & 4 != 0,
        synthetic_features,
        basic,
        xapic,
    })
}

struct Smoke {
    part: Partition,
    page: Box<Memory>,
    mapped: bool,
    cpu: bool,
}
impl Smoke {
    fn profile(apic: bool) -> Result<ProbeExit, VmmError> {
        let part = Partition::create()?;
        part.set_property(
            "probe processor count",
            WHvPartitionPropertyCodeProcessorCount,
            1u32,
        )?;
        if apic {
            part.set_property(
                "probe APIC",
                WHvPartitionPropertyCodeLocalApicEmulationMode,
                WHvX64LocalApicEmulationModeXApic,
            )?;
        }
        hr_err("probe setup", part.setup())?;
        let mut smoke = Self {
            part,
            page: Box::new(Memory([0; PAGE])),
            mapped: false,
            cpu: false,
        };
        smoke.page.0[..CODE.len()].copy_from_slice(&CODE);
        // SAFETY: The aligned page stays pinned until unmap, vCPU 0 is in range.
        unsafe {
            hr_err(
                "probe map",
                WHvMapGpaRange(
                    smoke.part.handle,
                    smoke.page.0.as_ptr().cast(),
                    GPA,
                    PAGE as u64,
                    WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagExecute,
                ),
            )?;
            smoke.mapped = true;
            hr_err(
                "probe create CPU",
                WHvCreateVirtualProcessor(smoke.part.handle, 0, 0),
            )?;
            smoke.cpu = true;
        }
        let result = smoke.execute(apic)?;
        smoke.close()?;
        Ok(result)
    }
    fn run(&self, timeout_ms: u64) -> Result<WHV_RUN_VP_EXIT_CONTEXT, VmmError> {
        use std::sync::mpsc::{RecvTimeoutError, channel};
        use std::time::Duration;
        let mut exit = WHV_RUN_VP_EXIT_CONTEXT::default();
        let handle = self.part.handle;
        let (done, wait) = channel::<()>();
        std::thread::scope(|scope| {
            let watch = std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    let mut result = Ok(());
                    let mut delay = Duration::from_millis(timeout_ms);
                    // Retry if cancellation raced with entry. The scope joins before teardown.
                    while let Err(RecvTimeoutError::Timeout) = wait.recv_timeout(delay) {
                        // SAFETY: WHP allows another thread to cancel a live vCPU.
                        let hr = unsafe { WHvCancelRunVirtualProcessor(handle, 0, 0) };
                        if hr < 0 {
                            result = hr_err("cancel probe", hr);
                        }
                        delay = Duration::from_millis(50);
                    }
                    result
                })
                .map_err(|e| hv_err("watchdog", e.to_string()))?;
            // SAFETY: the exit buffer has WHP's native size and alignment. No concurrent runs.
            let hr = unsafe {
                WHvRunVirtualProcessor(handle, 0, (&raw mut exit).cast(), size_of_val(&exit) as u32)
            };
            drop(done);
            watch
                .join()
                .map_err(|_| hv_err("watchdog", "thread panicked"))??;
            hr_err("run", hr)
        })?;
        Ok(exit)
    }

    fn execute(&self, apic: bool) -> Result<ProbeExit, VmmError> {
        let cs = WHV_X64_SEGMENT_REGISTER {
            Limit: 0xffff,
            Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: 0x9b },
            ..Default::default()
        };
        self.part.set_regs(
            "probe CS/RIP",
            0,
            &[WHvX64RegisterCs, WHvX64RegisterRip, WHvX64RegisterRflags],
            &RegValues([WHV_REGISTER_VALUE { Segment: cs }, reg64(GPA), reg64(2)]),
        )?;
        for (offset, value) in [(2, 42), (5, 43)] {
            let exit = self.run(2000)?;
            if exit.ExitReason != WHvRunVpExitReasonX64IoPortAccess {
                return Err(hv_err("probe OUT", format!("exit={:#x}", exit.ExitReason)));
            }
            // SAFETY: Only read the IO member after checking the exit tag.
            let io = unsafe { exit.Anonymous.IoPortAccess };
            if (exit.VpContext.Rip, io.PortNumber, io.Rax as u8) != (GPA + offset, 0xe9, value) {
                return Err(hv_err(
                    "probe OUT",
                    format!(
                        "expected {value} at +{offset}, got {} on {:#x} at {:#x}",
                        io.Rax as u8, io.PortNumber, exit.VpContext.Rip
                    ),
                ));
            }
            self.part.set_regs(
                "advance probe RIP",
                0,
                &[WHvX64RegisterRip],
                &RegValues::from_u64s([GPA + offset + 2]),
            )?;
        }
        let exit = self.run(if apic { 150 } else { 2000 })?;
        if exit.ExitReason == WHvRunVpExitReasonX64Halt {
            Ok(ProbeExit::Halt)
        } else if apic && exit.ExitReason == WHvRunVpExitReasonCanceled {
            Ok(ProbeExit::CanceledAfterIo)
        } else {
            Err(hv_err("probe HLT", format!("exit={:#x}", exit.ExitReason)))
        }
    }
    fn close(&mut self) -> Result<(), VmmError> {
        // SAFETY: run joined its watchdog and the flags track successful acquisition.
        unsafe {
            if self.cpu {
                hr_err(
                    "delete probe CPU",
                    WHvDeleteVirtualProcessor(self.part.handle, 0),
                )?;
                self.cpu = false;
            }
            if self.mapped {
                hr_err(
                    "unmap probe",
                    WHvUnmapGpaRange(self.part.handle, GPA, PAGE as u64),
                )?;
                self.mapped = false;
            }
        }
        Ok(())
    }
}
impl Drop for Smoke {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            eprintln!("probe teardown: {e}");
            if self.mapped {
                // Never free memory that might still be mapped.
                std::mem::forget(std::mem::replace(
                    &mut self.page,
                    Box::new(Memory([0; PAGE])),
                ));
            }
        }
    }
}
