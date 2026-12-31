//! Attribute a slow step at the same boundary as JitStats::slow_steps, before
//! the interpreter can change the PC, registers, translation or FP controls.
use super::{JitPlatform, Tier1JitEngine, abi, emit::x64::Encoder, tlb};
#[cfg(test)]
use fyrun_arm64::native::TOP_SLOW;
use fyrun_arm64::{DecodeFault, Instruction, Transfer};
use fyrun_arm64::{ExitProfile, ExitReasonBucket};
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
type Decoded = Option<(u32, Result<Instruction, DecodeFault>)>;

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
impl<P: JitPlatform> Tier1JitEngine<P> {
    /// Pause or resume without clearing counters or invalidating native blocks.
    pub fn set_exit_profiling(&mut self, enabled: bool) {
        if enabled {
            self.profile.get_or_insert_with(Box::default);
        }
        self.profiling = enabled;
    }

    pub fn exit_profile(&self) -> ExitProfile {
        self.profile.as_deref().copied().unwrap_or_default()
    }

    pub fn enabled_exit_profile(&self) -> Option<ExitProfile> {
        self.profiling.then(|| self.exit_profile())
    }

    /// Leave lifetime JitStats and the enabled flag intact.
    pub fn reset_exit_profile(&mut self) {
        if let Some(profile) = self.profile.as_deref_mut() {
            *profile = ExitProfile::default();
        }
    }

    #[inline(never)]
    pub(super) fn record_exit(&mut self, decoded: Decoded, access: Option<(Transfer, u64)>) {
        let bucket = self.classify_exit(decoded, access);
        let Some(profile) = self.profile.as_deref_mut() else {
            return;
        };
        profile.record(bucket, decoded.map(|(word, _)| word));
    }

    fn classify_exit(&self, decoded: Decoded, access: Option<(Transfer, u64)>) -> ExitReasonBucket {
        use ExitReasonBucket::*;
        use Instruction::*;
        let (word, insn) = match decoded {
            None | Some((_, Err(DecodeFault::Undefined))) => return DispatchNoWordOrFault,
            Some((_, Err(DecodeFault::Unimplemented))) => return UnsupportedOtherOpcode,
            Some((word, Ok(insn))) => (word, insn),
        };
        if let Some((t, va)) = access {
            return if t.vector && !abi::fp_enabled(self.vm.state()) {
                FpFpenOrFpcrBail
            } else if self.store_monitor_exit(t, va) {
                AtomicOrExclusiveFallback
            } else if matches!(insn, MemExt(fyrun_arm64::MemExt::Structure { .. })) {
                // Preserve the public C0 structure bucket for LD1/ST1 refills.
                UnsupportedMemExt
            } else if t.vector {
                MemFastMissVector
            } else {
                MemFastMissScalar
            };
        }
        match insn {
            IntExt(_) => UnsupportedIntExt,
            MemExt(fyrun_arm64::MemExt::IsaExt(fyrun_arm64::IsaExt::AtomicExtrema { .. })) => {
                AtomicOrExclusiveFallback
            }
            MemExt(fyrun_arm64::MemExt::IsaExt(fyrun_arm64::IsaExt::VectorExt { .. }))
                if !abi::fp_enabled(self.vm.state()) =>
            {
                FpFpenOrFpcrBail
            }
            MemExt(_) => UnsupportedMemExt,
            Memory(_) => DispatchNoWordOrFault,
            Float(i) => {
                // Use the compiler's capability predicate, including negotiated SIMD caps.
                let code = Encoder {
                    simd: self.simd,
                    ..Encoder::default()
                };
                if code.supports_float(i, word) {
                    FpFpenOrFpcrBail
                } else {
                    UnsupportedOtherOpcode
                }
            }
            Vector { .. } | Crypto { .. } => FpFpenOrFpcrBail,
            System { .. }
            | Tlbi { .. }
            | Ic { .. }
            | Dc { .. }
            | CacheZero { .. }
            | AtTranslate { .. }
            | SelectSp(_)
            | Daif { .. }
            | Barrier
            | Wfi
            | Eret
            | Svc(_)
            | Hvc(_)
            | Smc(_) => SysregOrBarrier,
            Exclusive(_) | Atomic(_) | AtomicPair(_) | Clrex => AtomicOrExclusiveFallback,
            Integer { .. } | Branch { .. } | Nop | Pauth { .. } => UnsupportedOtherOpcode,
        }
    }

    // lower_mem::fast_address checks the monitor and SMP line boundary only
    // after all address guards. Reproduce those stable guards, never resample
    // a racing reservation or gate, and never walk the guest page tables.
    fn store_monitor_exit(&self, t: Transfer, va: u64) -> bool {
        if t.load || !va.is_multiple_of(u64::from(t.bytes)) {
            return false;
        }
        let layout = self.layout();
        let cpu = self.vm.state();
        if t.rn == 31 && layout.check_sp && cpu.sp() & 15 != 0 {
            return false;
        }
        let entry = self.fast[layout.index(va)];
        let sys = &cpu.sys;
        let asid = if sys.sctlr_el1 & 1 == 0 {
            0
        } else if sys.tcr_el1 & (1 << 22) != 0 {
            sys.asid(sys.ttbr1_el1)
        } else {
            sys.asid(sys.ttbr0_el1)
        };
        entry.asid == u32::from(asid)
            && entry.flags & tlb::WRITE != 0
            && va & entry.mask == entry.tag
            && (t.second.is_none() || va.wrapping_add(u64::from(t.bytes)) & entry.mask == entry.tag)
    }
}

#[cfg(all(test, target_arch = "x86_64", any(windows, target_os = "linux")))]
mod tests {
    use super::{ExitProfile, ExitReasonBucket::*, TOP_SLOW, Tier1JitEngine};
    use fyrun_machine_arm64::platform::{Arm64Machine, Arm64MachineConfig, RAM_BASE};
    use fyrun_types::VmmError;

    #[test]
    fn slow_words_follow_decode_and_bucket_precedence() -> Result<(), VmmError> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20))?;
        let mut jit = Tier1JitEngine::new(m.config().exec_config, m.vcpu_platform(0)?, 0)?;
        let mut cpu = m.initial_cpu_state();
        cpu.sys.cpacr_el1 = 3 << 20;
        jit.replace_state(cpu.clone())?;
        jit.set_exit_profiling(true);
        let fmul = 0x4f99_935a;
        let mrs = 0xd538_1000;
        let sve = 0x04a0_0000;
        for word in [fmul, mrs, sve, fmul, mrs, fmul, 0] {
            jit.profile_slow_exit(Some(word));
        }
        cpu.sys.cpacr_el1 = 0;
        jit.replace_state(cpu)?;
        jit.profile_slow_exit(Some(fmul));
        jit.profile_slow_exit(None);
        let p = jit.exit_profile();
        assert_eq!(p.total(), 9);
        assert_eq!(p.count(DispatchNoWordOrFault), 2);
        assert_eq!(p.top_other_opcodes(), [(sve, 1)]);
        assert_eq!(
            p.top_slow_opcodes(),
            [
                (UnsupportedMemExt, fmul, 3),
                (SysregOrBarrier, mrs, 2),
                (UnsupportedOtherOpcode, sve, 1),
                (FpFpenOrFpcrBail, fmul, 1),
                (DispatchNoWordOrFault, 0, 1),
            ]
        );
        Ok(())
    }

    fn worker(words: impl IntoIterator<Item = u32>) -> ExitProfile {
        let mut profile = ExitProfile::default();
        for word in words {
            profile.record(UnsupportedOtherOpcode, Some(word));
        }
        profile
    }

    #[test]
    fn merge_keeps_exact_counts_and_marks_union_overflow() {
        let mut a = worker([9, 2, 9]);
        a.merge(&worker([7, 2, 7, 2]));
        assert_eq!(a.top_other_opcodes(), [(2, 3), (7, 2), (9, 2)]);
        assert!(!a.other_opcodes_truncated());
        assert_eq!(
            a.top_slow_opcodes(),
            [
                (UnsupportedOtherOpcode, 2, 3),
                (UnsupportedOtherOpcode, 7, 2),
                (UnsupportedOtherOpcode, 9, 2),
            ]
        );
        assert!(!a.slow_opcodes_truncated());
        a.merge(&worker(10..26));
        assert!(a.other_opcodes_truncated());
        assert!(!a.slow_opcodes_truncated());
        a.merge(&worker(26..42));
        assert!(a.slow_opcodes_truncated());
        assert_eq!(a.count(UnsupportedOtherOpcode), 39);
        assert_eq!(a.top_slow_opcodes()[0], (UnsupportedOtherOpcode, 2, 3));
    }

    #[test]
    fn merged_evictions_never_credit_the_replacement_or_absent_key() {
        let hot = TOP_SLOW as u32;
        let evicted = worker((0..=hot).chain([hot; 5]));
        let mut single = ExitProfile::default();
        single.merge(&evicted);
        single.merge(&ExitProfile::default());
        assert_eq!(single, evicted);
        let mut a = worker([0; 10]);
        a.merge(&evicted);
        let mut b = evicted;
        b.merge(&worker([0; 10]));
        assert_eq!(a, b);
        assert!(a.other_opcodes_truncated() && a.slow_opcodes_truncated());
        a.merge(&evicted);
        assert_eq!(a.total(), 86);
        assert_eq!(a.top_other_opcodes()[..2], [(hot, 12), (0, 10)]);
        assert_eq!(
            a.top_slow_opcodes()[..2],
            [
                (UnsupportedOtherOpcode, hot, 12),
                (UnsupportedOtherOpcode, 0, 10),
            ]
        );
    }
}
