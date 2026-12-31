//! CPUID exit list and the backend's own answer for a CPUID exit the handler lets `Continue`.

use vmm_contracts::CpuidEntry;

const ECX1_X2APIC: u32 = 1 << 21;
const ECX1_TSC_DEADLINE: u32 = 1 << 24;
const ECX1_OSXSAVE: u32 = 1 << 27;
const ECX7_OSPKE: u32 = 1 << 4;

/// Leaves that exit even without a policy entry: feature bits this backend has to correct,
/// topology and PMU leaves the machine model owns, and the hypervisor identity range.
const STANDARD_LEAVES: [u32; 8] = [0x1, 0x6, 0x7, 0xA, 0xB, 0x1F, 0x4000_0000, 0x4000_0001];

pub(crate) const EXTRA_LEAVES: [u32; 5] = [4, 0xD, 0x1A, 0x4000_0010, 0x8000_0021];

/// Leaves whose result depends on ECX. Any other leaf ignores ECX, so its entry matches always.
const INDEXED_LEAVES: [u32; 18] = [
    0x4,
    0x7,
    0xB,
    0xD,
    0xF,
    0x10,
    0x12,
    0x14,
    0x17,
    0x18,
    0x1D,
    0x1E,
    0x1F,
    0x20,
    0x23,
    0x24,
    0x8000_001D,
    0x8000_0026,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CpuidRegs {
    pub(crate) eax: u32,
    pub(crate) ebx: u32,
    pub(crate) ecx: u32,
    pub(crate) edx: u32,
}

/// Static CPUID table of one VM plus the feature bits this host cannot honour.
pub(crate) struct CpuidPolicy {
    entries: Vec<CpuidEntry>,
    x2apic: bool,
    tsc_deadline: bool,
}

impl CpuidPolicy {
    pub(crate) fn new(entries: Vec<CpuidEntry>, x2apic: bool, tsc_deadline: bool) -> Self {
        Self {
            entries,
            x2apic,
            tsc_deadline,
        }
    }

    pub(crate) fn exit_leaves(&self, extra: &[u32]) -> Vec<u32> {
        let mut leaves: Vec<u32> = self.entries.iter().map(|e| e.leaf).collect();
        leaves.extend(STANDARD_LEAVES);
        leaves.extend_from_slice(extra);
        leaves.sort_unstable();
        leaves.dedup();
        leaves
    }

    /// Restrict both answer paths to the configured APIC mode.
    /// Clears TSC-deadline whenever the host refuses `WHvX64RegisterTscDeadline`: a guest
    /// that sees the bit arms a timer that never fires. This applies to handler answers too.
    pub(crate) fn enforce_partition_caps(&self, leaf: u32, mut regs: CpuidRegs) -> CpuidRegs {
        if leaf == 1 && !self.x2apic {
            regs.ecx &= !ECX1_X2APIC;
        }
        if leaf == 1 && !self.tsc_deadline {
            regs.ecx &= !ECX1_TSC_DEADLINE;
        }
        regs
    }

    /// Answers from the policy table, or from the hypervisor's own result for unlisted leaves.
    pub(crate) fn answer(
        &self,
        vcpu_id: u32,
        leaf: u32,
        subleaf: u32,
        host: CpuidRegs,
    ) -> CpuidRegs {
        let mut listed = self.entries.iter().filter(|e| e.leaf == leaf).peekable();
        let is_listed = listed.peek().is_some();
        let found = listed.find(|e| e.subleaf == subleaf || !INDEXED_LEAVES.contains(&leaf));
        let regs = match found {
            Some(e) => per_vcpu(vcpu_id, leaf, subleaf, e, host),
            // The policy owns this leaf, so a missing index is invalid rather than host-defined.
            None if is_listed => CpuidRegs {
                eax: 0,
                ebx: 0,
                ecx: if matches!(leaf, 0xB | 0x1F) {
                    subleaf & 0xFF
                } else {
                    0
                },
                edx: if matches!(leaf, 0xB | 0x1F) {
                    vcpu_id
                } else {
                    0
                },
            },
            // A machine policy hiding hybrid topology must also hide the core type.
            None if leaf == 0x1a
                && self
                    .entries
                    .iter()
                    .any(|e| e.leaf == 7 && e.subleaf == 0 && e.edx & (1 << 15) == 0) =>
            {
                CpuidRegs {
                    eax: 0,
                    ebx: 0,
                    ecx: 0,
                    edx: 0,
                }
            }
            None => host,
        };
        self.enforce_partition_caps(leaf, regs)
    }
}

/// Fills the fields a static table cannot hold: the APIC ID, and the bits mirroring CR4 and XCR0.
fn per_vcpu(
    vcpu_id: u32,
    leaf: u32,
    subleaf: u32,
    entry: &CpuidEntry,
    host: CpuidRegs,
) -> CpuidRegs {
    let mut regs = CpuidRegs {
        eax: entry.eax,
        ebx: entry.ebx,
        ecx: entry.ecx,
        edx: entry.edx,
    };
    let mirror = |value: u32, bit: u32| (value & !bit) | (host.ecx & bit);
    match (leaf, subleaf) {
        (0x1, _) => {
            regs.ebx = (regs.ebx & 0x00FF_FFFF) | vcpu_id << 24;
            regs.ecx = mirror(regs.ecx, ECX1_OSXSAVE);
        }
        (0x7, 0) => regs.ecx = mirror(regs.ecx, ECX7_OSPKE),
        (0xB | 0x1F, _) => regs.edx = vcpu_id,
        (0xD, 0 | 1) => regs.ebx = host.ebx,
        (0x8000_001E, _) => regs.eax = vcpu_id,
        _ => {}
    }
    regs
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: CpuidRegs = CpuidRegs {
        eax: 0x11,
        ebx: 0x22,
        ecx: ECX1_X2APIC | ECX1_TSC_DEADLINE | ECX1_OSXSAVE,
        edx: 0x44,
    };

    fn entry(leaf: u32, subleaf: u32, value: u32) -> CpuidEntry {
        CpuidEntry {
            leaf,
            subleaf,
            eax: value,
            ebx: value,
            ecx: value,
            edx: value,
        }
    }

    #[test]
    fn exit_list_merges_policy_and_standard_leaves_without_duplicates() {
        let policy = CpuidPolicy::new(vec![entry(0x1, 0, 0), entry(0xD, 0, 0)], false, true);
        assert_eq!(
            policy.exit_leaves(&EXTRA_LEAVES),
            [
                1,
                4,
                6,
                7,
                0xa,
                0xb,
                0xd,
                0x1a,
                0x1f,
                0x4000_0000,
                0x4000_0001,
                0x4000_0010,
                0x8000_0021
            ]
        );
    }

    #[test]
    fn unlisted_leaf_keeps_the_host_result_minus_unsupported_bits() {
        let policy = CpuidPolicy::new(Vec::new(), false, false);
        assert_eq!(policy.answer(0, 1, 0, HOST).ecx, ECX1_OSXSAVE);
        assert_eq!(policy.answer(0, 6, 0, HOST), HOST);
        let capable = CpuidPolicy::new(Vec::new(), true, true);
        assert_eq!(capable.answer(0, 1, 0, HOST), HOST);
    }

    #[test]
    fn handler_and_default_filter_only_unavailable_leaf_one_bits() {
        for x2 in [false, true] {
            for deadline in [false, true] {
                let policy = CpuidPolicy::new(Vec::new(), x2, deadline);
                let forced = policy.enforce_partition_caps(1, HOST);
                assert_eq!(forced, policy.answer(0, 1, 0, HOST));
                assert_eq!(forced.ecx & ECX1_X2APIC != 0, x2);
                assert_eq!(forced.ecx & ECX1_TSC_DEADLINE != 0, deadline);
                assert_eq!(forced.ecx & ECX1_OSXSAVE, ECX1_OSXSAVE);
                assert_eq!(policy.enforce_partition_caps(7, HOST), HOST);
            }
        }
    }

    #[test]
    fn homogeneous_policy_hides_hybrid_core_type() {
        let policy = CpuidPolicy::new(vec![entry(7, 0, 0)], false, true);
        assert_eq!(
            policy.answer(0, 0x1a, 0, HOST),
            CpuidRegs {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            }
        );
        let visible = CpuidPolicy::new(vec![entry(7, 0, 1 << 15)], false, true);
        assert_eq!(visible.answer(0, 0x1a, 0, HOST), HOST);
    }

    #[test]
    fn leaf1_policy_ignores_ecx_and_gets_apic_id_and_osxsave() {
        let policy = CpuidPolicy::new(vec![entry(1, 0, u32::MAX)], true, false);
        let regs = policy.answer(3, 1, 0xDEAD, HOST);
        assert_eq!(regs.ebx, 0x03FF_FFFF);
        assert_eq!(regs.ecx, !ECX1_TSC_DEADLINE);
        let off = CpuidRegs { ecx: 0, ..HOST };
        assert_eq!(policy.answer(3, 1, 0, off).ecx & ECX1_OSXSAVE, 0);
    }

    #[test]
    fn missing_index_of_a_listed_leaf_is_not_filled_from_the_host() {
        let policy = CpuidPolicy::new(vec![entry(0xB, 0, 7), entry(4, 1, 9)], true, true);
        assert_eq!(policy.answer(2, 0xB, 0, HOST).edx, 2);
        let past_end = policy.answer(2, 0xB, 5, HOST);
        assert_eq!((past_end.eax, past_end.ecx, past_end.edx), (0, 5, 2));
        assert_eq!(policy.answer(2, 4, 1, HOST).eax, 9);
        assert_eq!(policy.answer(2, 4, 0, HOST).eax, 0);
    }
}
