use crate::common::Bus;
use vmm_arm64_exec::*;

fn state() -> CpuState {
    let mut s = CpuState {
        sp_el1: 0x41000000,
        ..Default::default()
    };
    s.sys.tcr_el1 = 25 | (16 << 16);
    s.sys.sctlr_el1 = (3 << 30) | (1 << 27) | (1 << 13);
    s.keys = PauthKeys {
        ia: 1,
        ib: 2,
        da: 3,
        db: 4,
        ga: 5,
    };
    s.x[0] = 0x1234abcd;
    s.x[1] = 0x12345;
    s.x[30] = s.x[0];
    s
}

fn one(s: &CpuState, word: u32, policy: PauthPolicy) -> CpuState {
    let mut bus = Bus::new(4);
    bus.ram.copy_from_slice(&word.to_le_bytes());
    let cfg = Arm64ExecConfig {
        pauth_policy: policy,
        ..default_macos_config()
    };
    let mut vm = Interpreter::new(cfg, TranslationMode::Uncached, bus, 0).unwrap();
    vm.replace_state(CpuState { pc: 0, ..s.clone() }).unwrap();
    assert_eq!(vm.step().unwrap(), StepOutcome::Retired);
    vm.state().clone()
}

#[test]
fn four_key_classes_and_error_codes() {
    let full = PauthPolicy::FullQarma5;
    let s = state();
    let mut signatures = std::collections::BTreeSet::new();
    for op in 0..4 {
        let pac = 0xdac10020 | (op << 10);
        let aut = pac | 0x1000;
        let mut signed = one(&s, pac, full);
        assert_ne!(signed.x[0], s.x[0]);
        assert!(signatures.insert(signed.x[0]));
        assert_eq!(one(&signed, aut, full).x, s.x);
        let xpac = if op < 2 { 0xdac143e0 } else { 0xdac147e0 };
        assert_eq!(one(&signed, xpac, full).x, s.x);
        signed.x[0] ^= 1 << 48;
        assert_eq!(
            one(&signed, aut, full).x[0],
            s.x[0] | ((1 + u64::from(op & 1)) << 61)
        );
    }
}

#[test]
fn key_modifier_and_enable_are_live() {
    let full = PauthPolicy::FullQarma5;
    let s = state();
    let mut signed = one(&s, 0xdac10020, full);
    signed.keys.ia ^= 1 << 100;
    assert_eq!(one(&signed, 0xdac11020, full).x[0], s.x[0] | 1 << 61);
    signed.keys.ia = s.keys.ia;
    signed.x[1] += 1;
    assert_eq!(one(&signed, 0xdac11020, full).x[0], s.x[0] | 1 << 61);
    signed.sys.sctlr_el1 = 0;
    assert_eq!(one(&signed, 0xdac11020, full).x, signed.x);
}

#[test]
fn sp_hints_match_explicit_instructions() {
    let full = PauthPolicy::FullQarma5;
    let s = state();
    for (pac, aut, explicit) in [
        (0xd503233f, 0xd50323bf, 0xdac103fe),
        (0xd503237f, 0xd50323ff, 0xdac107fe),
    ] {
        let signed = one(&s, pac, full);
        assert_ne!(signed.x[30], s.x[30]);
        assert_eq!(one(&s, explicit, full), signed);
        assert_eq!(one(&signed, aut, full).x, s.x);
        assert_eq!(one(&signed, explicit | 0x1000, full).x, s.x);
    }
}

#[test]
fn null_compat_no_op_and_explicit_strip() {
    let null = PauthPolicy::NullCompat;
    let mut s = state();
    s.x[0] |= 0x5400_0000_0000_0000;
    for word in [0xdac10020, 0xdac11020, 0xd503233f, 0xd50323bf] {
        assert_eq!(one(&s, word, null).x, s.x);
    }
    assert_eq!(one(&s, 0xdac143e0, null).x, state().x);
}

#[test]
fn upper_address_and_top_byte_preservation() {
    let full = PauthPolicy::FullQarma5;
    let mut s = state();
    s.x[0] = 0xffff_abcd_0123_4567;
    let upper = one(&s, 0xdac10020, full);
    assert_eq!(one(&upper, 0xdac11020, full).x, s.x);
    s.sys.tcr_el1 |= 1 << 37;
    s.x[0] = 0xfe00_0000_0123_4567;
    let mut tagged = one(&s, 0xdac10020, full);
    assert_eq!(tagged.x[0] >> 56, 0xfe);
    assert_eq!(one(&tagged, 0xdac11020, full).x, s.x);
    tagged.x[0] ^= 1 << 50;
    assert_eq!(one(&tagged, 0xdac11020, full).x[0], s.x[0] | (1 << 53));
}

#[test]
fn pacia_bit55_selects_t1sz_without_tbi() {
    let full = PauthPolicy::FullQarma5;
    let mut s = state();
    s.sys.sctlr_el1 = 1 << 31;
    s.x[0] = (1 << 55) | (1 << 40);
    s.x[1] = s.sp();
    let signed = one(&s, 0xdac10020, full); // PACIA X0, X1
    let sp = one(&s, 0xdac103e0, full); // PACIA X0, SP
    assert_eq!(signed.x[0], 0x707f_0100_0000_0000);
    assert_eq!(signed, sp);
    // Signing preserved bit 40 using T1SZ, but the untagged extension came
    // from bit 63 (zero). AUT and XPAC now select the 39-bit lower range.
    assert_eq!(one(&signed, 0xdac11020, full).x[0], 1 << 61);
    assert_eq!(one(&sp, 0xdac113e0, full).x[0], 1 << 61);
    assert_eq!(one(&sp, 0xdac143e0, full).x[0], 0);

    s.x[1] = 0;
    assert_eq!(one(&s, 0xdac10020, full).x[0], 0x0e31_0100_0000_0000);
    assert_eq!(one(&s, 0xdac103e0, full).x[0], sp.x[0]);
}

#[test]
fn pacia_bit55_clear_selects_t0sz_and_corrupts_bad_extension() {
    let full = PauthPolicy::FullQarma5;
    let mut s = state();
    s.x[0] = (1 << 63) | (1 << 40) | 0x1234;
    let signed = one(&s, 0xdac10020, full);
    assert_eq!(one(&s, 0xdac143e0, full).x[0], 0x1234);
    // Compare with the well-formed upper pointer of the same width. The
    // malformed extension must invert precisely PAC bit 62.
    let mut canonical = s.clone();
    canonical.sys.tcr_el1 = 25 | (25 << 16);
    canonical.x[0] = 0xffff_ff80_0000_1234;
    assert_eq!(
        signed.x[0] ^ one(&canonical, 0xdac10020, full).x[0],
        1 << 62
    );
    let stripped = 0xffff_0000_0000_0000 | (signed.x[0] & 0xffff_ffff_ffff);
    assert_eq!(one(&signed, 0xdac143e0, full).x[0], stripped);
    assert_eq!(one(&signed, 0xdac11020, full).x[0], stripped & !(1 << 62));
}

#[test]
fn pacia_tagged_ranges_preserve_top_byte_and_corrupt_only_bit54() {
    let full = PauthPolicy::FullQarma5;
    for (tbi, malformed, original) in [
        (37, 0xab00_0100_0000_1234, 0xab00_0000_0000_1234),
        (38, 0x3480_0100_0000_1234, 0x34ff_0100_0000_1234),
    ] {
        let mut s = state();
        s.sys.tcr_el1 |= 1 << tbi;
        s.x[0] = original;
        let valid = one(&s, 0xdac10020, full);
        assert_eq!(one(&valid, 0xdac11020, full).x[0], original);
        s.x[0] = malformed;
        let signed = one(&s, 0xdac10020, full);
        assert_eq!(signed.x[0] >> 56, original >> 56);
        assert_eq!(signed.x[0] ^ valid.x[0], 1 << 54);
        assert_eq!(one(&signed, 0xdac143e0, full).x[0], original);
        assert_eq!(
            one(&signed, 0xdac11020, full).x[0],
            (original & !(3 << 53)) | (1 << 53)
        );
    }
}
