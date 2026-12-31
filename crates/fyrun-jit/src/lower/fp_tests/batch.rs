use super::{HostSimdCap, Simd, fp_parity, fp_ram};
use crate::Tier1JitEngine;
use crate::abi::{CTX, JitContext, SAVED, STATUS};
use crate::compile::{Block, compile};
use crate::emit::x64::Encoder;
use crate::tlb::Layout;
use fyrun_arm64::{CpuState, Interpreter, PauthPolicy, TranslationMode, default_macos_config};
use fyrun_types::VmmError;

const QC: u32 = 1 << 27;
const PRFM: u32 = 0xf985_2200;
const SGEMM: [u32; 8] = [
    0x4f8a_1018,
    0x4f8a_1039,
    PRFM,
    0x4f8a_105a,
    0x4f8a_107b,
    0xf985_0200,
    0x4f8b_101c,
    0x4f8b_103d,
]; // OpenBLAS sgemm_kernel, 0x20be4c through 0x20be68.

fn splat(bits: u32) -> u128 {
    u128::from(bits) * 0x00000001_00000001_00000001_00000001
}

fn finite_cpu() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.fpsr = QC | 2;
    cpu.v = std::array::from_fn(|r| splat((r as f32 + 1.0).to_bits()));
    cpu
}

fn independent_fmla(k: u32) -> u32 {
    0x4f80_1000 | ((8 + k) << 16) | (k << 5) | (16 + k)
}

fn fault_run() -> [u32; 7] {
    [
        independent_fmla(0),
        PRFM,
        independent_fmla(1),
        independent_fmla(2),
        independent_fmla(3),
        independent_fmla(4),
        independent_fmla(5),
    ]
}

fn stmxcsr_count(code: &[u8]) -> usize {
    [SAVED, STATUS]
        .into_iter()
        .map(|offset| {
            let mut stmxcsr = Encoder::default();
            stmxcsr.mem(false, &[0x0f, 0xae], 3, CTX, offset, false);
            code.windows(stmxcsr.bytes.len())
                .filter(|bytes| *bytes == stmxcsr.bytes)
                .count()
        })
        .sum()
}

fn block(words: &[u32], cap: HostSimdCap, smp: bool) -> Result<Block, VmmError> {
    compile(
        0x20be4c,
        words,
        Layout::new(&finite_cpu(), 1024),
        PauthPolicy::NullCompat,
        smp,
        (Simd::detect(cap), Default::default()),
    )
}

#[test]
fn sgemm_six_op_code_size_and_native_parity() -> Result<(), VmmError> {
    let cap = HostSimdCap::Auto;
    if !Simd::detect(cap).fma {
        return Ok(());
    }
    let b = block(&SGEMM, cap, false)?;
    let stmxcsr = stmxcsr_count(&b.code.bytes[..b.hot_len]);
    println!(
        "sgemm six-op run: total={} B, hot={} B, cold={} B, STMXCSR={stmxcsr}",
        b.code.bytes.len(),
        b.hot_len,
        b.code.bytes.len() - b.hot_len,
    );
    assert_eq!(stmxcsr, 2);
    assert!(b.code.bytes.len() < 1391); // Same block with per-instruction validation.
    assert_eq!(b.lowered_insns, SGEMM.len() as u32);
    // FP enable, FPCR and one validation exit for the entire batch.
    assert_eq!(
        b.code
            .pc_leave_sites
            .iter()
            .filter(|(_, retry)| *retry)
            .count(),
        3
    );
    let (state, stats) = fp_parity(&SGEMM, finite_cpu(), cap)?;
    assert_eq!(state.pc, (SGEMM.len() * 4) as u64);
    assert_eq!(state.fpsr, QC | 2);
    assert_eq!((stats.native_retired, stats.slow_steps), (8, 0));
    Ok(())
}

#[test]
fn six_op_batch_exceptions_at_each_position() -> Result<(), VmmError> {
    let cap = HostSimdCap::Auto;
    if !Simd::detect(cap).fma {
        return Ok(());
    }
    let words = fault_run();
    for k in 0..6 {
        for (name, input, multiplier, flags, retry) in [
            ("qNaN", 0x7fc0_0123, 2.0, 0, true),
            ("sNaN", 0xff80_0456, 2.0, 1, true),
            ("infinity", f32::INFINITY.to_bits(), 2.0, 0, false),
            ("invalid", 0, f32::INFINITY, 1, true),
            ("overflow", f32::MAX.to_bits(), 2.0, 20, true),
            ("underflow", 1, 0.5, 24, true),
            ("exact negative min normal", 0x8080_0000, 1.0, 0, true),
            (
                "rounded min normal",
                0x1fff_ffff,
                f32::from_bits(0x2000_0000),
                24,
                true,
            ),
            ("inexact", 1.1f32.to_bits(), 3.3, 16, false),
        ] {
            let mut cpu = finite_cpu();
            let shift = 32 * (k % 4);
            cpu.v[k] = (cpu.v[k] & !(u128::from(u32::MAX) << shift)) | (u128::from(input) << shift);
            cpu.v[8 + k] = u128::from(multiplier.to_bits());
            cpu.v[16 + k] = 0;
            let (state, stats) = fp_parity(&words, cpu, cap)?;
            assert_eq!(state.fpsr, QC | 2 | flags, "{name} at FP op {k}");
            assert_eq!(stats.slow_steps != 0, retry, "{name} at FP op {k}");
            assert_eq!(stats.native_retired + stats.slow_steps, words.len() as u64);
        }
    }
    Ok(())
}

#[test]
#[allow(unsafe_code)]
fn rollback_preserves_dirty_vectors_flags_and_retirement() -> Result<(), VmmError> {
    let cap = HostSimdCap::Auto;
    if !Simd::detect(cap).fma {
        return Ok(());
    }
    // Fill all 13 cache slots, including dirty batch destinations and dirty
    // values that will be evicted to borrow scratch or hold speculative results.
    let dirty = [16, 18, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31];
    let prefix = dirty
        .map(|rd| 0x4eaf_1de0 | rd) // MOV Vd.16B,V15.16B
        .into_iter()
        .chain([0xb100_0422]) // ADDS X2,X1,#1, leaving pending NZCV.
        .collect::<Vec<_>>();
    let words = [&prefix, fault_run().as_slice()].concat();
    let budget = words.len() as u64;
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, fp_ram(&words)?, 0, 65536)?;
    let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, fp_ram(&words)?, 0)?;
    let mut input = finite_cpu();
    input.x[1] = u64::MAX;
    jit.replace_state(input.clone())?;
    vm.replace_state(input.clone())?;
    assert_eq!(jit.run(budget)?, vm.run(budget)?);
    assert_eq!(jit.state(), vm.state());
    assert_eq!(jit.stats().slow_steps, 0);

    // An inexact early result must leave no FPSR bits before the full retry.
    input.v[0] = splat(1.1f32.to_bits());
    input.v[8] = u128::from(3.3f32.to_bits());
    input.v[3] = 0x7fc0_0123 << 96;
    vm.replace_state(input.clone())?;
    assert_eq!(vm.run(prefix.len() as u64)?.retired, prefix.len() as u64);
    let before_retry = vm.state().clone();
    assert_ne!(before_retry.v[16], input.v[16]);
    assert_eq!(before_retry.v[16], input.v[15]);

    let mut ctx = JitContext::empty();
    ctx.entry = jit.jit_ctx.entry;
    ctx.budget_remaining = budget;
    ctx.pc = input.pc;
    ctx.nzcv = std::array::from_fn(|i| (input.pstate.nzcv >> i) & 1);
    ctx.x = input.x;
    ctx.v = input.v;
    ctx.fpsr = input.fpsr;
    ctx.fp_enabled = 1;
    {
        let cache = jit.cache.read()?;
        let entry = cache.arena.rx_ptr().wrapping_add(cache.shared_enter);
        // SAFETY: The read guard pins the live entry compiled above. This
        // FP-only block uses context fields and leaves before any guest retry.
        unsafe {
            let native: unsafe extern "C" fn(*mut JitContext) = std::mem::transmute(entry);
            native(&mut ctx);
        }
    }
    assert_eq!(budget - ctx.budget_remaining, prefix.len() as u64);
    assert_eq!(ctx.pc, before_retry.pc);
    assert_eq!(ctx.slow, u64::from(words[prefix.len()]) + 1);
    assert_eq!(ctx.status_mxcsr & 0x20, 0x20); // Host PE accumulated before rollback.
    let mut rolled_back = input.clone();
    ctx.commit_no_v(&mut rolled_back);
    rolled_back.v = ctx.v;
    assert_eq!(
        (
            rolled_back.v,
            rolled_back.x,
            rolled_back.pstate.nzcv,
            rolled_back.fpsr,
        ),
        (
            before_retry.v,
            before_retry.x,
            before_retry.pstate.nzcv,
            before_retry.fpsr
        )
    );
    jit.replace_state(input.clone())?;
    vm.replace_state(input)?;
    assert_eq!(jit.run(budget)?, vm.run(budget)?);
    assert_eq!(jit.state(), vm.state());
    Ok(())
}

#[test]
fn budgets_stop_at_each_boundary_including_prfm() -> Result<(), VmmError> {
    let cap = HostSimdCap::Auto;
    if !Simd::detect(cap).fma {
        return Ok(());
    }
    let cfg = default_macos_config();
    let cpu = finite_cpu();
    let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, fp_ram(&SGEMM)?, 0)?;
    let mut jit = Tier1JitEngine::with_arena(cfg, fp_ram(&SGEMM)?, 0, 65536)?;
    // The first run compiles a short fixed batch; the next distinct budget
    // extends it to a reusable variable prefix with per-instruction guards.
    for budget in [3, 6, 1, 2, 4, 5, 7, 8] {
        *jit.vm.native_entry().cpu = cpu.clone();
        vm.replace_state(cpu.clone())?;
        let result = jit.run(budget)?;
        assert_eq!(result, vm.run(budget)?);
        assert_eq!(result.retired, budget);
        assert_eq!(jit.state(), vm.state());
        assert_eq!(jit.state().pc, budget * 4);
        if budget == 6 {
            assert!(jit.scratch.block.variable);
        }
    }
    assert_eq!(jit.stats().slow_steps, 0);
    Ok(())
}

#[test]
fn batch_limits_and_other_vector_forms() -> Result<(), VmmError> {
    for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
        let mul = 0x4f81_9000; // FMUL Vd.4S,Vn.4S,V1.S[0]
        let head = mul | 16;
        for (tail, smp) in [
            (head, false),                                 // WAW
            (mul | (16 << 5) | 17, false),                 // RAW on Vn
            ((mul & !(1 << 16)) | (16 << 16) | 17, false), // RAW on Vm
            ((mul ^ (1 << 30)) | 17, false),               // Different lane count
            (mul | 0x2000_0000 | 17, false),               // FMULX
            (0xd503_205f, true),                           // WFE
            (0xd503_203f, true),                           // YIELD
        ] {
            let words = if smp {
                vec![head, tail, mul | 17]
            } else {
                vec![head, tail]
            };
            let b = block(&words, cap, smp)?;
            assert_eq!(stmxcsr_count(&b.code.bytes), 4, "{words:x?}");
            fp_parity(&words, finite_cpu(), cap)?;
        }
        // Ten independent writes become an eight-result batch and a two-result batch.
        let words = std::array::from_fn::<_, 10, _>(|k| mul | (16 + k as u32));
        assert_eq!(stmxcsr_count(&block(&words, cap, false)?.code.bytes), 4);
        fp_parity(&words, finite_cpu(), cap)?;

        let mul_2s = 0x0fa1_9800; // Vm.S[3]
        let mul_2d = 0x4fc1_9800; // Vm.D[1]
        for (op, src, elem, expected) in [
            (
                mul_2s,
                0x7f800001_7f800001_40000000_3f800000,
                0x40400000_7f800001_7f800001_7f800001,
                0x40c00000_40400000,
            ),
            (
                mul_2d,
                0x4000000000000000_3ff0000000000000,
                0x4008000000000000_7ff0000000000001,
                0x4018000000000000_4008000000000000,
            ),
        ] {
            let mut cpu = finite_cpu();
            cpu.v[0] = src;
            cpu.v[1] = elem;
            let words = [op | 16, op | 17];
            assert_eq!(stmxcsr_count(&block(&words, cap, false)?.code.bytes), 2);
            let (state, stats) = fp_parity(&words, cpu, cap)?;
            assert_eq!(
                (state.v[16], state.v[17], stats.slow_steps),
                (expected, expected, 0)
            );
        }
    }
    if Simd::detect(HostSimdCap::Auto).fma {
        let words = [independent_fmla(0) ^ 0x4000, independent_fmla(1) ^ 0x8000]; // FMLS, FMUL
        assert_eq!(
            stmxcsr_count(&block(&words, HostSimdCap::Auto, false)?.code.bytes),
            2
        );
        fp_parity(&words, finite_cpu(), HostSimdCap::Auto)?;
    }
    Ok(())
}
