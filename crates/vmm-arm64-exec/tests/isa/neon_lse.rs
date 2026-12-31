#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::jit::Tier1JitEngine;
use vmm_arm64_exec::{CpuState, ExitReason, Interpreter, TranslationMode, default_macos_config};

fn emit_words(bus: &mut Bus, offset: usize, words: &[u32]) {
    for (slot, w) in bus.ram[offset..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(words)
    {
        slot.copy_from_slice(&w.to_le_bytes());
    }
}

fn diff_run(
    words: &[u32],
    init: CpuState,
    budget: u64,
) -> (Interpreter<Bus>, Tier1JitEngine<LeaseBus>) {
    let mut bus = Bus::new(16384);
    emit_words(&mut bus, 0, words);
    let config = default_macos_config();
    let mut vm = Interpreter::new(config, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(config, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    vm.replace_state(init.clone()).unwrap();
    jit.replace_state(init).unwrap();
    let a = vm.run(budget).unwrap();
    let b = jit.run(budget).unwrap();
    assert_eq!(a, b);
    assert_eq!(vm.state(), jit.state());
    assert_eq!(vm.platform().ram, jit.platform().to_bytes());
    (vm, jit)
}

fn neon_test_sequence() -> Vec<u32> {
    vec![
        // MOVI variants (8b, 16b LSL, 32b LSL, 32b MSL, 64b mask) + MVNI
        0x4f07_e4e0, // movi v0.16b, #0xe7
        0x4f02_8441, // movi v1.8h, #0x42
        0x4f03_2462, // movi v2.4s, #0x63, lsl #8
        0x4f01_c423, // movi v3.4s, #0x21, msl #8
        0x6f05_e4a4, // movi v4.2d, #0x00ff_0000_ff00_00ff (op=1, cmode=14, abc=5, defgh=5)
        0x6f01_0425, // mvni v5.4s, #0x21
        // DUP general (8/16/32/64) and DUP element
        0x4e01_0c06, // dup v6.16b, w0
        0x4e02_0c27, // dup v7.8h, w1
        0x4e04_0c48, // dup v8.4s, w2
        0x4e08_0c69, // dup v9.2d, x3
        0x4e0c_040a, // dup v10.4s, v0.s[1]
        0x0e06_042b, // dup v11.4h, v1.h[1]
        // ADD / SUB (.16B/.8H/.4S/.2D + .8B/.4H/.2S)
        0x4e27_84cc, // add v12.16b, v6.16b, v7.16b
        0x4e68_84ed, // add v13.8h, v7.8h, v8.8h
        0x4ea9_850e, // add v14.4s, v8.4s, v9.4s
        0x4eea_852f, // add v15.2d, v9.2d, v10.2d
        0x6e27_84d0, // sub v16.16b, v6.16b, v7.16b
        0x6e68_84f1, // sub v17.8h, v7.8h, v8.8h
        0x6ea9_8512, // sub v18.4s, v8.4s, v9.4s
        0x6eea_8533, // sub v19.2d, v9.2d, v10.2d
        0x0ea2_8414, // add v20.2s, v0.2s, v2.2s
        // AND / ORR / EOR / BIC (.16B and .8B)
        0x4e21_1c15, // and v21.16b, v0.16b, v1.16b
        0x4ea2_1c36, // orr v22.16b, v1.16b, v2.16b
        0x6e23_1c57, // eor v23.16b, v2.16b, v3.16b
        0x4e64_1c78, // bic v24.16b, v3.16b, v4.16b
        0x0e61_1c19, // bic v25.8b, v0.8b, v1.8b
        // MUL (.16B/.8H/.4S + .2S)
        0x4e27_9cd9, // mul v25.16b, v6.16b, v7.16b
        0x4e68_9cfa, // mul v26.8h, v7.8h, v8.8h
        0x4ea9_9d1b, // mul v27.4s, v8.4s, v9.4s
        0x0ea2_9c1c, // mul v28.2s, v0.2s, v2.2s
        // SHL / USHR / SSHR (8/16/32/64-bit)
        0x4f0b_559c, // shl v28.16b, v12.16b, #3
        0x4f15_55bd, // shl v29.8h, v13.8h, #5
        0x4f27_55de, // shl v30.4s, v14.4s, #7
        0x4f49_55ff, // shl v31.2d, v15.2d, #9
        0x6f0c_079c, // ushr v28.16b, v28.16b, #4
        0x6f1a_07bd, // ushr v29.8h, v29.8h, #6
        0x6f38_07de, // ushr v30.4s, v30.4s, #8
        0x6f70_07ff, // ushr v31.2d, v31.2d, #16
        0x4f0e_079c, // sshr v28.16b, v28.16b, #2
        0x4f1b_07bd, // sshr v29.8h, v29.8h, #5
        0x4f35_07de, // sshr v30.4s, v30.4s, #11
        0x4f71_07ff, // sshr v31.2d, v31.2d, #15
        // EXT (.16B and .8B)
        0x6e1c_2b74, // ext v20.16b, v27.16b, v28.16b, #5
        0x2e15_1a95, // ext v21.8b, v20.8b, v21.8b, #3
        // INS / UMOV (8/16/32/64)
        0x4e03_1c10, // ins v16.b[1], w0
        0x4e06_1c30, // ins v16.h[1], w1
        0x4e0c_1c50, // ins v16.s[1], w2
        0x4e18_1c70, // ins v16.d[1], x3
        0x0e03_3e04, // umov w4, v16.b[1]
        0x0e06_3e05, // umov w5, v16.h[1]
        0x0e0c_3e06, // umov w6, v16.s[1]
        0x4e18_3e07, // umov x7, v16.d[1]
        // STR/LDR Q and STP/LDP Q
        0x3d80_0110, // str q16, [x8, #0]
        0x3dc0_0111, // ldr q17, [x8, #0]
        0x3d81_0d12, // str q18, [x8, #16]!
        0x3cc1_0513, // ldr q19, [x8], #16
        0xad00_4910, // stp q16, q18, [x8, #0]
        0xad40_5514, // ldp q20, q21, [x8, #0]
        0xad81_5d16, // stp q22, q23, [x8, #32]!
        0xacc1_6518, // ldp q24, q25, [x8], #32
    ]
}

fn neon_init_state() -> CpuState {
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.x[0] = 0x8192_a3b4_c5d6_e7f8;
    s.x[1] = 0xf0e1_d2c3_b4a5_9687;
    s.x[2] = 0x1357_9bdf_2468_ace0;
    s.x[3] = 0xfedc_ba98_7654_3210;
    s.x[8] = 0x2000;
    s
}

#[test]
fn neon_128_diff_interp_vs_jit_zero_slow_exits() {
    let words = neon_test_sequence();
    let count = words.len() as u64;
    let (_vm, jit) = diff_run(&words, neon_init_state(), count);
    // Only the very first cold data-page STR Q16 refills the Fast-TLB; all other
    // 59 ops (including every NEON ALU/shift/lane op and subsequent LDR/STR/LDP/STP Q) run native.
    assert_eq!(jit.stats().native_retired, count - 1);
    assert_eq!(jit.stats().slow_steps, 1);
}

#[test]
fn neon_fpcr_fpsr_and_cpacr_trap_parity() {
    let words = [
        0xd51b_4400, // msr fpcr, x0
        0xd51b_4421, // msr fpsr, x1
        0xd53b_4402, // mrs x2, fpcr
        0xd53b_4423, // mrs x3, fpsr
    ];
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.x[0] = 0x0340_0000;
    s.x[1] = 0x0800_001f;
    let (vm, _) = diff_run(&words, s, words.len() as u64);
    assert_eq!(vm.state().fpcr, 0x0340_0000);
    assert_eq!(vm.state().fpsr, 0x0800_001f);
    assert_eq!(vm.state().x[2], 0x0340_0000);
    assert_eq!(vm.state().x[3], 0x0800_001f);

    // FP disabled via CPACR_EL1 must trap with EC=0x07 identically on Interpreter and JIT.
    let mut trapped = CpuState::default();
    trapped.sys.vbar_el1 = 0x1000;
    let (vm, jit) = diff_run(&[0x4e04_0c00], trapped, 1);
    assert_eq!(vm.state().sys.esr_el1 >> 26, 0x07);
    assert_eq!(jit.state().sys.esr_el1 >> 26, 0x07);
    assert_eq!(vm.state().pc, 0x1200);
}

#[test]
fn win64_xmm6_to_xmm15_preserved_across_neon_jit() {
    let mut bus = Bus::new(16384);
    let words = neon_test_sequence();
    emit_words(&mut bus, 0, &words);
    let mut jit =
        Tier1JitEngine::with_arena(default_macos_config(), LeaseBus::from_bus(&bus), 0, 65536)
            .unwrap();
    jit.replace_state(neon_init_state()).unwrap();
    let (retired, preserved) = jit.run_one_block_checking_xmm(16).unwrap();
    assert_eq!(retired, 16);
    assert!(preserved, "callee-saved XMM6..XMM15 clobbered!");
}

#[test]
fn csel_csinc_csinv_csneg_diff_parity() {
    for wide in [false, true] {
        for op in [0u32, 0x400, 0x4000_0000, 0x4000_0400] {
            for nzcv in 0..16u8 {
                for cond in [0u32, 1, 2, 10, 11, 12, 13, 14] {
                    let word = 0x1a82_0020 | op | (cond << 12) | (u32::from(wide) << 31);
                    let mut s = CpuState::default();
                    s.pstate.nzcv = nzcv;
                    s.x[1] = 0x1_2345_6789;
                    s.x[2] = 0x0_0000_0005;
                    let (_vm, jit) = diff_run(&[word], s, 1);
                    assert_eq!(jit.stats().native_retired, 1);
                }
            }
        }
    }
}

#[test]
fn exclusive_and_lse_atomics_diff_parity() {
    // LDXR / STXR / CLREX (64-bit & 32-bit)
    let excl_words = [
        0xc85f_7c20, // ldxr x0, [x1]
        0xc803_7c22, // stxr w3, x2, [x1]  (succeeds -> w3=0)
        0xc85f_fc24, // ldaxr x4, [x1]
        0xd503_3f5f, // clrex
        0xc805_fc22, // stlxr w5, x2, [x1] (fails -> w5=1)
        0x885f_7c26, // ldxr w6, [x1]
        0xf900_0027, // str x7, [x1]       (clears reservation)
        0x8808_7c22, // stxr w8, w2, [x1]  (fails -> w8=1)
    ];
    let mut s = CpuState::default();
    s.x[1] = 0x2000;
    s.x[2] = 0x1234_5678_9abc_def0;
    s.x[7] = 0xdead_beef_cafe_babe;
    let (vm, _) = diff_run(&excl_words, s, excl_words.len() as u64);
    assert_eq!(vm.state().x[3], 0);
    assert_eq!(vm.state().x[4], 0x1234_5678_9abc_def0);
    assert_eq!(vm.state().x[5], 1);
    assert_eq!(vm.state().x[8], 1);

    // LSE: LDADDAL, LDCLRAL, LDSETAL, LDEORAL, SWPAL, CASAL (hit & miss), 32-bit & 64-bit
    let lse_words = [
        0xf8e2_0023, // ldaddal x2, x3, [x1]
        0xf8e4_1025, // ldclral x4, x5, [x1]
        0xf8e6_3027, // ldsetal x6, x7, [x1]
        0xf8e8_2029, // ldeoral x8, x9, [x1]
        0xf8ea_802b, // swpal   x10, x11, [x1]
        0xc8ec_fc2d, // casal   x12, x13, [x1] (miss: [x1]==x10 != x12)
        0xc8ea_fc2d, // casal   x10, x13, [x1] (hit: [x1]==x10 -> writes x13)
        0xb8ee_002f, // ldaddal w14, w15, [x1]
        0xb8f0_8031, // swpal   w16, w17, [x1]
        0x88f0_fc32, // casal   w16, w18, [x1]
    ];
    let mut ls = CpuState::default();
    ls.x[1] = 0x2000;
    ls.x[2] = 10;
    ls.x[4] = 2;
    ls.x[6] = 0x100;
    ls.x[8] = 0x55;
    ls.x[10] = 0x7777;
    ls.x[12] = 0x9999;
    ls.x[13] = 0xabcd;
    ls.x[14] = 5;
    ls.x[16] = 0x4242;
    ls.x[18] = 0x5656;
    let (vm, _) = diff_run(&lse_words, ls, lse_words.len() as u64);
    assert_eq!(vm.state().x[3], 0);
    assert_eq!(vm.state().x[5], 10);
    assert_eq!(vm.state().x[7], 8);
    assert_eq!(vm.state().x[9], 0x108);
    assert_eq!(vm.state().x[11], 0x108 ^ 0x55);
    assert_eq!(vm.state().x[12], 0x7777);
    assert_eq!(vm.state().x[10], 0x7777);
    assert_eq!(vm.state().x[15], 0xabcd);
    assert_eq!(vm.state().x[17], 0xabcd + 5);
    assert_eq!(vm.state().x[16], 0x4242);
    let final_word = u32::from_le_bytes(vm.platform().ram[0x2000..0x2004].try_into().unwrap());
    assert_eq!(final_word, 0x5656);
    assert_ne!(ExitReason::Budget, ExitReason::SystemOff);
}
