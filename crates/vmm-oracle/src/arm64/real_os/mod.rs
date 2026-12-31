//! ARM64 Tier A bare-metal kernel image builder and deterministic JIT self-tests.
//!
//! Execution orchestration, Alpine staging, and A/B/B/A reporting live exclusively in
//! `tools/reims-bench/`.

mod baremetal;
mod payloads;

use serde::{Deserialize, Serialize};
use vmm_contracts::VmmError;

pub use payloads::{checksum, image, verify};

pub type Result<T> = std::result::Result<T, VmmError>;

fn require(ok: bool, why: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(VmmError::Device(format!("tier-a: {why}")))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Reims,
    Qemu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Workload {
    ZeroPage,
    CrossPageCall,
    SamePageCall,
    MmuContextSwitch,
    SyscallReturn,
    SmpStoreTax,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Variant {
    DcZva,
    Stp,
    Chain,
    Granule4k,
    Granule16k,
    Pac,
    PacMmuOn,
    Asid16,
    Single,
    ApParked,
    IndependentWrites,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Case {
    pub workload: Workload,
    pub variant: Variant,
    pub cores: u16,
}

impl Case {
    pub const fn new(workload: Workload, variant: Variant, cores: u16) -> Self {
        Self {
            workload,
            variant,
            cores,
        }
    }

    pub fn expected(self) -> String {
        format!("{:016x}", payloads::checksum(self, self.iterations()))
    }

    pub fn iterations(self) -> u64 {
        use Workload::*;
        match self.workload {
            // 1024 x 1 MiB sweeps (~40-80ms on FyRun, <1.5s on QEMU TCG) keeps
            // net work well above Windows process-launch jitter without weakening
            // positive-delta calibration validation.
            ZeroPage => 1024,
            CrossPageCall | SamePageCall => 100_000,
            MmuContextSwitch => 300_000,
            SyscallReturn => 200_000,
            SmpStoreTax => 24_000_000,
        }
    }
}

pub const TIER_A_CASES: [Case; 12] = {
    use Variant::*;
    use Workload::*;
    [
        Case::new(ZeroPage, DcZva, 1),
        Case::new(ZeroPage, Stp, 1),
        Case::new(CrossPageCall, Chain, 1),
        Case::new(SamePageCall, Chain, 1),
        Case::new(MmuContextSwitch, Granule4k, 1),
        Case::new(MmuContextSwitch, Granule16k, 1),
        Case::new(SyscallReturn, Pac, 1),
        Case::new(SmpStoreTax, Single, 1),
        Case::new(SmpStoreTax, ApParked, 2),
        Case::new(SmpStoreTax, IndependentWrites, 2),
        Case::new(SyscallReturn, PacMmuOn, 1),
        Case::new(MmuContextSwitch, Asid16, 1),
    ]
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_page_calibration_iterations_stay_above_launch_jitter() {
        for variant in [Variant::DcZva, Variant::Stp] {
            let case = Case::new(Workload::ZeroPage, variant, 1);
            assert_eq!(case.iterations(), 1024);
            assert_eq!(case.expected(), "0000000000000000");
        }
    }
}
