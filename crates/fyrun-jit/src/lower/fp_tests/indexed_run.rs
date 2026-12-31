//! Indexed FP arithmetic must preserve both the guest FPSR and the host MXCSR.
use super::*;

#[test]
#[allow(unsafe_code)]
fn indexed_float_restores_host_on_completion_retry_and_load_miss() -> Result<(), VmmError> {
    use core::arch::asm;
    use fyrun_arm64::default_macos_config;
    for second in [0x4f88_9010, 0x4f89_9031, 0xacc1_0600] {
        // Normal FMUL, FMUL with a quiet NaN, or LDP Q0,Q1 through a cold TLB.
        let words = [0x4f88_9010, second, 0x4f88_9010];
        let mut cpu = indexed_cpu();
        cpu.x[16] = 0x100;
        cpu.v[8] = u128::from(2f32.to_bits());
        cpu.v[9] = 0x7fc0_1234;
        let mut jit =
            crate::Tier1JitEngine::with_arena(default_macos_config(), fp_ram(&words)?, 0, 65536)?;
        jit.replace_state(cpu)?;
        let mut saved = 0u32;
        let mut after = 0u32;
        // SAFETY: All operands refer to live u32 slots. Set only the host's
        // sticky IE bit and restore the original value before checking the run.
        let result = unsafe {
            asm!("stmxcsr [{}]", in(reg) &mut saved);
            let marker = saved | 1;
            asm!("ldmxcsr [{}]", in(reg) &marker);
            let result = jit.run(3);
            asm!("stmxcsr [{}]", "ldmxcsr [{}]", in(reg) &mut after, in(reg) &saved);
            result
        };
        result?;
        assert_eq!(after & 1, 1, "second={second:x}");
        assert_eq!(jit.stats().slow_steps, u64::from(second != words[0]));
    }
    Ok(())
}

#[test]
fn indexed_float_run_shares_mxcsr_until_a_boundary() -> Result<(), VmmError> {
    use crate::{compile::compile, tlb::Layout};
    let mul = 0x4f88_9010; // FMUL V16.4S, V0.4S, V8.S[0]
    let load = 0xacc1_0600; // LDP Q0, Q1, [X16], #32
    let mut save = Encoder::default();
    save.mem(false, &[0x0f, 0xae], 3, CTX, SAVED, false);
    for (separator, saves) in [
        (mul, 1),
        (load, 1),
        (0xf985_0200, 1), // PRFM PLDL1KEEP, [X16, #2560]
        (0x9100_0421, 2), // ADD X1, X1, #1
    ] {
        let block = compile(
            0,
            &[mul, separator, mul],
            Layout::new(&CpuState::default(), 1024),
            PauthPolicy::FullQarma5,
            false,
            Default::default(),
        )?;
        assert_eq!(block.lowered_insns, 3);
        let count = block.code.bytes[..block.hot_len]
            .windows(save.bytes.len())
            .filter(|w| *w == save.bytes)
            .count();
        assert_eq!(count, saves, "separator={separator:x}");
    }
    Ok(())
}

#[test]
fn indexed_float_run_preserves_each_result_and_exception() -> Result<(), VmmError> {
    // FMUL V16.4S,V0.4S,V8.S[0], FMLA V17.4S,V1.4S,V9.S[0],
    // FMLA V16.4S,V17.4S,V8.S[0]. The last op reads both earlier results.
    let ops = [0x4f88_9010, 0x4f89_1031, 0x4f88_1230];
    for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
        for fpcr in [0, 1 << 22, 2 << 22, 3 << 22] {
            for bits in [0u32, 0x8000_0000, 0x7fc0_1234, 0x7f80_0001, 1, 0x7f7f_ffff] {
                let mut cpu = indexed_cpu();
                cpu.fpcr = fpcr;
                cpu.v[0] = u128::from(1.1f32.to_bits());
                cpu.v[8] = u128::from(3.3f32.to_bits());
                cpu.v[1] = u128::from(bits) << 96;
                cpu.v[9] = u128::from(2f32.to_bits());
                cpu.v[17] = 0x8000_0000 << 96;
                let (out, stats) = fp_parity(&ops, cpu, cap)?;
                assert_eq!(out.fpsr & ((1 << 27) | 16), (1 << 27) | 16);
                if fpcr == 0 && Simd::detect(cap).fma && bits == 0x8000_0000 {
                    assert_eq!(out.v[17] >> 96, 0x8000_0000);
                    assert_eq!(stats.slow_steps, 0);
                }
            }
        }
        let mut cpu = indexed_cpu();
        cpu.x[16] = 0x100;
        cpu.v[8] = u128::from(0.5f32.to_bits());
        fp_parity(&[ops[0], 0xacc1_0600, ops[0]], cpu, cap)?;
    }
    Ok(())
}
