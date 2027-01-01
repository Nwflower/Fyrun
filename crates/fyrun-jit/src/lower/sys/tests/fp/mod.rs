use super::machine;
use crate::fast_traps::tests::{check, pair};
use crate::ir::Ir;
use crate::lower::mem::StoreGuard;
use fyrun_arm64::{ExitReasonBucket, PauthPolicy::FullQarma5};
use fyrun_types::VmmError;

const MRS_FPCR: u32 = 0xd53b_4400;
const MRS_FPSR: u32 = 0xd53b_4420;
const MSR_FPCR: u32 = 0xd51b_4400;
const MSR_FPSR: u32 = 0xd51b_4420;
const CMP: u32 = 0xf100_041f; // CMP X0, #1
const B_EQ: u32 = 0x5400_0040; // B.EQ +8
const FDIV: u32 = 0x1e62_1820; // FDIV D0, D1, D2

#[test]
fn fp_sysregs_mask_zero_extend_and_clear() -> Result<(), VmmError> {
    let code = [
        MRS_FPCR,
        MRS_FPSR | 1,
        MSR_FPSR | 2,
        MRS_FPSR | 3,
        MRS_FPCR | 31,
        MRS_FPSR | 31,
        MSR_FPSR | 31,
        MRS_FPSR | 4,
    ];
    let m = machine(&code, 1)?;
    for (el, fpen) in [(0, 3), (1, 3), (1, 1)] {
        let mut s = m.initial_cpu_state();
        (s.pstate.el, s.pstate.spsel) = (el, el == 1);
        s.sys.cpacr_el1 = fpen << 20;
        (s.fpcr, s.fpsr) = (0x0300_0000, 0x8000_0081);
        s.x[..5].fill(u64::MAX);
        let (mut j, mut v) = pair(&m, s, FullQarma5)?;
        assert_eq!(check(&mut j, &mut v, code.len() as u64)?, 0);
        let s = j.state();
        assert_eq!(
            s.x[..5],
            [0x0300_0000, 0x8000_0081, u64::MAX, 0xf800_009f, 0]
        );
        assert_eq!((s.fpcr, s.fpsr), (0x0300_0000, 0));
    }
    Ok(())
}

#[test]
fn fp_access_preserves_cmp_flags_and_traps_before_effects() -> Result<(), VmmError> {
    for op in [MRS_FPCR, MRS_FPSR, MSR_FPSR] {
        for rt in [1, 31] {
            let m = machine(&[CMP, op | rt, B_EQ], 1)?;
            for el in [0, 1] {
                for fpen in 0..=3 {
                    let mut s = m.initial_cpu_state();
                    let pc = s.pc;
                    (s.pstate.el, s.pstate.spsel) = (el, el == 1);
                    s.sys.cpacr_el1 = fpen << 20;
                    (s.fpcr, s.fpsr) = (0x0300_0000, 0x0800_0000);
                    (s.x[0], s.x[1]) = (1, u64::MAX);
                    let (mut j, mut v) = pair(&m, s, FullQarma5)?;
                    j.set_exit_profiling(true);
                    if fpen == 3 || (fpen == 1 && el == 1) {
                        assert_eq!(check(&mut j, &mut v, 3)?, 0);
                        assert_eq!((j.state().pc, j.state().pstate.nzcv), (pc + 16, 6));
                    } else {
                        assert_eq!(check(&mut j, &mut v, 2)?, 1);
                        let s = j.state();
                        assert_eq!((s.sys.elr_el1, s.sys.esr_el1 >> 26), (pc + 4, 7));
                        assert_eq!(s.sys.spsr_el1 >> 28 & 15, 6);
                        assert_eq!((s.x[1], s.fpsr), (u64::MAX, 0x0800_0000));
                        assert_eq!(
                            j.exit_profile().count(ExitReasonBucket::FpFpenOrFpcrBail),
                            1
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn fpsr_write_after_a_prior_guard_preserves_flags_and_commits() -> Result<(), VmmError> {
    let code = [MRS_FPCR | 31, CMP, MSR_FPSR | 1, B_EQ];
    let m = machine(&code, 1)?;
    let mut s = m.initial_cpu_state();
    let pc = s.pc;
    s.sys.cpacr_el1 = 3 << 20;
    (s.x[0], s.x[1]) = (1, 0xdead_beef_87ff_ff61);
    let (mut j, mut v) = pair(&m, s, FullQarma5)?;
    assert_eq!(check(&mut j, &mut v, code.len() as u64)?, 0);
    let s = j.state();
    assert_eq!((s.pc, s.pstate.nzcv, s.fpsr), (pc + 20, 6, 0x8000_0001));
    Ok(())
}

#[test]
fn native_arithmetic_and_sysregs_share_sticky_status() -> Result<(), VmmError> {
    let code = [FDIV, MRS_FPSR, MSR_FPSR | 31, MRS_FPSR | 1, FDIV];
    let m = machine(&code, 1)?;
    let mut s = m.initial_cpu_state();
    s.sys.cpacr_el1 = 3 << 20;
    s.fpsr = 1 << 27; // QC
    (s.v[1], s.v[2]) = (1.0f64.to_bits().into(), 3.0f64.to_bits().into());
    let (mut j, mut v) = pair(&m, s, FullQarma5)?;
    j.enable_telemetry();
    assert_eq!(check(&mut j, &mut v, code.len() as u64)?, 0);
    assert_eq!(j.stats().native_entries, 1);
    let s = j.state();
    assert_eq!((s.x[0], s.x[1], s.fpsr), (0x0800_0010, 0, 0x10));
    Ok(())
}

#[test]
fn fpcr_write_stays_slow_and_refreshes_native_reads() -> Result<(), VmmError> {
    let m = machine(&[MRS_FPCR, MSR_FPCR | 1, MRS_FPCR | 2], 1)?;
    let mut s = m.initial_cpu_state();
    s.sys.cpacr_el1 = 3 << 20;
    s.x[1] = 0x0300_0000;
    let (mut j, mut v) = pair(&m, s, FullQarma5)?;
    assert_eq!(check(&mut j, &mut v, 3)?, 1);
    assert_eq!((j.state().x[0], j.state().x[2]), (0, 0x0300_0000));
    Ok(())
}

#[test]
fn local_fp_accesses_are_independent_of_smp_store_mode() {
    let mut ir = Ir::default();
    ir.build(0, &[MRS_FPCR, MSR_FPSR, MRS_FPSR], None, StoreGuard::Smp);
    assert!(crate::probe::store_mode_independent(&ir));
    ir.build(0, &[MSR_FPCR], None, StoreGuard::Smp);
    assert!(!crate::probe::store_mode_independent(&ir));
}
