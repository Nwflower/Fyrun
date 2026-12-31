//! Live Windows Hypervisor Platform (WHP) capability probe and classified VM-Exit microbenchmark.
//!
//! Probes Win10/Win11 optional `WinHvPlatform.dll` exports, `WHvX64RegisterTscDeadline`,
//! single-slot `WHvRegisterPartitionDoorbellEvent` (avoiding P001 duplicate-tuple FailFast),
//! and per-class VM-Exit latency across `IoPortAccess`, `MemoryAccess`, `X64Cpuid`,
//! `X64MsrAccess`, and `X64Halt`.

use serde::{Deserialize, Serialize};
use vmm_contracts::VmmError;

use crate::SampleSummary;

#[cfg(all(windows, target_arch = "x86_64"))]
use super::whp_win;

/// Decoded `WHvCapabilityCodeFeatures` and `WHvCapabilityCodeExtendedVmExits` bitmasks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhpCapabilitiesReport {
    pub hypervisor_present: bool,
    pub features_raw: u64,
    pub partial_unmap: bool,
    pub local_apic_emulation: bool,
    pub xsave: bool,
    pub dirty_page_tracking: bool,
    pub speculation_control: bool,
    pub apic_remote_read: bool,
    pub idle_suspend: bool,
    pub extended_vm_exits_raw: u64,
    pub cpuid_exit_supported: bool,
    pub msr_exit_supported: bool,
    pub exception_exit_supported: bool,
    pub perfmon_hr: i32,
    pub perfmon_hr_hex: String,
    pub exports: WhpOptionalExports,
}

/// Presence of optional Windows 10/11 exports on `WinHvPlatform.dll`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhpOptionalExports {
    pub advise_gpa_range: bool,
    pub map_gpa_range2: bool,
    pub reset_partition: bool,
    pub register_partition_doorbell_event: bool,
    pub unregister_partition_doorbell_event: bool,
    pub create_notification_port: bool,
}

impl WhpOptionalExports {
    /// Win10 1904x lacks `WHvCreateNotificationPort` and exhibits the P001 doorbell table bug.
    pub fn has_win10_doorbell_unique_match_bug(&self) -> bool {
        self.register_partition_doorbell_event && !self.create_notification_port
    }
}

/// Result of probing `WHvX64RegisterTscDeadline` on a fresh partition vCPU.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TscDeadlineProbe {
    pub lapic_mode: String,
    pub set_hr: i32,
    pub set_hr_hex: String,
    pub get_hr: i32,
    pub get_hr_hex: String,
    pub refused: bool,
}

/// Result of safely registering and unregistering a single WHP doorbell descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoorbellProbe {
    pub unique_match_bug_detected: bool,
    pub register_hr: i32,
    pub register_hr_hex: String,
    pub unregister_hr: i32,
    pub unregister_hr_hex: String,
    pub single_slot_ok: bool,
}

/// Classified VM-Exit latency and throughput metrics for one exit class.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmExitClassMetric {
    pub exit_class: String,
    pub iterations: usize,
    pub total_wall_ms: f64,
    pub exits_per_sec: f64,
    pub latency_us: SampleSummary,
}

/// Complete WHP capability, quirk, and classified VM-Exit benchmark snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WhpBenchReport {
    pub capabilities: WhpCapabilitiesReport,
    pub tsc_deadline: TscDeadlineProbe,
    pub doorbell: DoorbellProbe,
    pub exit_classes: Vec<VmExitClassMetric>,
}

/// Formats a Win32 HRESULT as lowercase 8-digit hex (`0x80370309`).
pub fn format_hr(hr: i32) -> String {
    format!("0x{:08x}", hr as u32)
}

/// Decodes `WHV_CAPABILITY_FEATURES` low bits per Microsoft WHP SDK layout.
pub fn decode_feature_bits(bits: u64) -> (bool, bool, bool, bool, bool, bool, bool) {
    (
        bits & (1 << 0) != 0, // PartialUnmap
        bits & (1 << 1) != 0, // LocalApicEmulation
        bits & (1 << 2) != 0, // Xsave
        bits & (1 << 3) != 0, // DirtyPageTracking
        bits & (1 << 4) != 0, // SpeculationControl
        bits & (1 << 5) != 0, // ApicRemoteRead
        bits & (1 << 6) != 0, // IdleSuspend
    )
}

/// Runs the live WHP probe and classified VM-Exit microbenchmark (`iterations >= 1000` recommended).
pub fn run_whp_benchmark(iterations: usize) -> Result<WhpBenchReport, VmmError> {
    if iterations == 0 {
        return Err(VmmError::InvalidConfig(
            "whp benchmark iterations must be > 0".into(),
        ));
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        whp_win::run_live(iterations)
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = iterations;
        Err(VmmError::Unsupported(
            "WHP microbenchmark requires Windows x86_64 host",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_whp_feature_bits_and_win10_bug_flag() {
        assert_eq!(
            decode_feature_bits(0b0001_1111),
            (true, true, true, true, true, false, false)
        );
        let win10 = WhpOptionalExports {
            advise_gpa_range: false,
            map_gpa_range2: false,
            reset_partition: false,
            register_partition_doorbell_event: true,
            unregister_partition_doorbell_event: true,
            create_notification_port: false,
        };
        assert!(win10.has_win10_doorbell_unique_match_bug());
        assert_eq!(format_hr(-0x7fc8_fcf7_i32), "0x80370309");
    }
}
