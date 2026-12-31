//! Direct emitter fixtures and interpreter/JIT differential tests.
use crate::jit::abi::*;
use crate::jit::emit::x64::Encoder;
use crate::jit::probe::Simd;
use crate::{CpuState, FloatInsn, FloatOp, PauthPolicy};
use vmm_contracts::{HostSimdCap, VmmError};
use vmm_host::DualMappedCodeRegion;

#[test]
#[allow(unsafe_code)]
fn f16c_scalar_fixtures() -> Result<(), vmm_contracts::VmmError> {
    let live = Simd::detect(HostSimdCap::Auto);
    for (word, bits, src, expected, nan) in [
        (0x1ee2_4020, 16, 0x3e00, 0x3fc0_0000, 0x7e11),
        (0x1e23_c020, 32, 0x3fc0_0000, 0x3e00, 0x7fc0_0001),
    ] {
        let insn = FloatInsn {
            op: FloatOp::Convert,
            rd: 0,
            rn: 1,
            rm: 0,
            bits,
            lanes: 1,
            int_bits: 32,
        };
        let mut code = Encoder {
            simd: Simd::detect(HostSimdCap::Sse2),
            ..Default::default()
        };
        assert!(!code.supports_float(insn, word));
        code.simd = live;
        if !live.f16c {
            assert!(!code.supports_float(insn, word));
            continue;
        }
        assert!(code.supports_float(insn, word));
        code.mov(CTX, ARG, true);
        code.save_host();
        code.float(0x104, word, insn)?;
        code.flush_vectors();
        code.leave();
        code.emit_exits();
        // This standalone ABI fixture places the two sections back to back.
        for (site, target) in std::mem::take(&mut code.cold_sites) {
            code.patch(site, target)?;
        }
        let mut arena = DualMappedCodeRegion::new(4096)?;
        let ptr = arena.write_code(0, &code.bytes)?;
        for (input, fpcr, enabled, slow) in [
            (src, 0, true, false),
            (nan, 0, true, true),
            (src, 1 << 19, true, true),
            (src, 0, false, true),
        ] {
            let mut cpu = CpuState::default();
            cpu.sys.cpacr_el1 = if enabled { 3 << 20 } else { 0 };
            cpu.fpcr = fpcr;
            cpu.v[0] = 42;
            cpu.v[1] = (u128::MAX << bits) | input;
            let ibtc = [IbtcEntry::default(); IBTC_LEN];
            let mut ctx = JitContext::new(
                &cpu,
                1,
                &[],
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                PauthPolicy::NullCompat,
                std::ptr::null(),
                std::ptr::null(),
                &ibtc,
            );
            let after: u32;
            let context = &mut ctx as *mut JitContext;
            // SAFETY: The live arena holds only the above C-ABI leaf accessing
            // fixed fields of this exclusive context. Preserve stack alignment,
            // reserve Win64 shadow space, and restore MXCSR before leaving asm.
            unsafe {
                core::arch::asm!(
                    "sub rsp, 48",
                    "stmxcsr [rsp+32]",
                    "mov dword ptr [rsp+36], 0xbfa1",
                    "ldmxcsr [rsp+36]",
                    "call {entry}",
                    "stmxcsr [rsp+36]",
                    "ldmxcsr [rsp+32]",
                    "mov eax, [rsp+36]",
                    "add rsp, 48",
                    entry = in(reg) ptr,
                    in("rcx") context,
                    in("rdi") context,
                    lateout("eax") after,
                    clobber_abi("C"),
                );
            }
            assert_eq!(after, 0xbfa1);
            assert_eq!(ctx.slow, if slow { u64::from(word) + 1 } else { 0 });
            assert_eq!(ctx.v[0], if slow { 42 } else { expected });
            assert_eq!(ctx.fpsr, 0);
        }
    }
    Ok(())
}

fn fp_ram(words: &[u32]) -> Result<crate::jit::LeasedRam, VmmError> {
    use std::sync::Arc;
    use vmm_contracts::{AddressRangeKind, Gpa, MemoryLayout, MemoryProt};
    use vmm_core::memory::{AlignedBacking, GuestMemoryManager};

    let mem = GuestMemoryManager::empty(MemoryLayout::linux_default())?;
    let backing = Arc::new(AlignedBacking::allocate(0x1000)?);
    mem.map_region_slice(
        Gpa(0),
        backing,
        0,
        0x1000,
        AddressRangeKind::Ram,
        MemoryProt::RWX,
        false,
    )?;
    let lease = mem.acquire_lease(Gpa(0), 0x1000)?;
    for (index, word) in words.iter().enumerate() {
        lease.write(index * 4, &word.to_le_bytes())?;
    }
    crate::jit::LeasedRam::new(&mem, Gpa(0), 0x1000)
}

fn run_fnmul_parity(
    word: u32,
    rn: u128,
    rm: u128,
    fpcr: u32,
    fp_enabled: bool,
    cap: HostSimdCap,
) -> Result<(CpuState, crate::jit::JitStats), vmm_contracts::VmmError> {
    let mut cpu = CpuState::default();
    cpu.sys.cpacr_el1 = if fp_enabled { 3 << 20 } else { 0 };
    cpu.fpcr = fpcr;
    cpu.fpsr = 1 << 27; // Sticky QC bit must be preserved across native and slow paths.
    cpu.v[7] = u128::MAX;
    cpu.v[4] = rn;
    cpu.v[1] = rm;
    fp_parity(&[word], cpu, cap)
}

fn fp_parity(
    words: &[u32],
    cpu: CpuState,
    cap: HostSimdCap,
) -> Result<(CpuState, crate::jit::JitStats), VmmError> {
    use crate::{Interpreter, TranslationMode, default_macos_config};
    let budget = words.len() as u64;
    let cfg = default_macos_config();
    let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, fp_ram(words)?, 0)?;
    let mut jit = crate::jit::Tier1JitEngine::with_arena(cfg, fp_ram(words)?, 0, 65536)?;
    jit.set_host_simd_cap(cap);
    vm.replace_state(cpu.clone())?;
    jit.replace_state(cpu.clone())?;
    assert_eq!(vm.run(budget)?, jit.run(budget)?, "{words:x?} {cap:?}");
    assert_eq!(vm.state(), jit.state(), "{words:x?} {cap:?} input={cpu:x?}");
    Ok((jit.state().clone(), jit.stats()))
}

#[test]
fn fnmul_scalar_jit_parity_and_native_retirement() -> Result<(), vmm_contracts::VmmError> {
    // 0x1e618887 = FNMUL D7, D4, D1; 0x1e218887 = FNMUL S7, S4, S1.
    let d_word = 0x1e61_8887u32;
    let s_word = 0x1e21_8887u32;
    let hi64 = 0xdead_beef_cafe_babe_u128 << 64;
    let hi32 = 0x1234_5678_9abc_def0_ffff_ffff_u128 << 32;

    for cap in [HostSimdCap::Sse2, HostSimdCap::Auto] {
        // Finite normal, inexact, signed zero, and Inf cases execute natively (slow_steps == 0).
        let d_native = [
            (
                (3.5f64.to_bits() as u128) | hi64,
                ((-2.25f64).to_bits() as u128) | hi64,
                (7.875f64.to_bits() as u128),
                1 << 27,
            ),
            (
                (1.1f64.to_bits() as u128) | hi64,
                (3.3f64.to_bits() as u128) | hi64,
                ((-(1.1f64 * 3.3f64)).to_bits() as u128),
                (1 << 27) | 16, // IXC
            ),
            (
                (0.0f64.to_bits() as u128) | hi64,
                (5.0f64.to_bits() as u128) | hi64,
                (-0.0f64).to_bits() as u128,
                1 << 27,
            ),
            (
                (-0.0f64).to_bits() as u128,
                5.0f64.to_bits() as u128,
                0.0f64.to_bits() as u128,
                1 << 27,
            ),
            (
                (-0.0f64).to_bits() as u128,
                (-5.0f64).to_bits() as u128,
                (-0.0f64).to_bits() as u128,
                1 << 27,
            ),
            (
                f64::INFINITY.to_bits() as u128,
                2.0f64.to_bits() as u128,
                f64::NEG_INFINITY.to_bits() as u128,
                1 << 27,
            ),
            (
                f64::NEG_INFINITY.to_bits() as u128,
                2.0f64.to_bits() as u128,
                f64::INFINITY.to_bits() as u128,
                1 << 27,
            ),
        ];
        for (rn, rm, want_v7, want_fpsr) in d_native {
            let (st, stats) = run_fnmul_parity(d_word, rn, rm, 0, true, cap)?;
            assert_eq!(st.v[7], want_v7);
            assert_eq!(st.fpsr, want_fpsr);
            assert_eq!(stats.native_retired, 1);
            assert_eq!(stats.slow_steps, 0);
        }

        let s_native = [
            (
                (3.5f32.to_bits() as u128) | hi32,
                ((-2.25f32).to_bits() as u128) | hi32,
                (7.875f32.to_bits() as u128),
                1 << 27,
            ),
            (
                (1.1f32.to_bits() as u128) | hi32,
                (3.3f32.to_bits() as u128) | hi32,
                ((-(1.1f32 * 3.3f32)).to_bits() as u128),
                (1 << 27) | 16,
            ),
            (
                (0.0f32.to_bits() as u128) | hi32,
                5.0f32.to_bits() as u128,
                (-0.0f32).to_bits() as u128,
                1 << 27,
            ),
            (
                (-0.0f32).to_bits() as u128,
                5.0f32.to_bits() as u128,
                0.0f32.to_bits() as u128,
                1 << 27,
            ),
            (
                f32::INFINITY.to_bits() as u128,
                (-2.0f32).to_bits() as u128,
                f32::INFINITY.to_bits() as u128,
                1 << 27,
            ),
        ];
        for (rn, rm, want_v7, want_fpsr) in s_native {
            let (st, stats) = run_fnmul_parity(s_word, rn, rm, 0, true, cap)?;
            assert_eq!(st.v[7], want_v7);
            assert_eq!(st.fpsr, want_fpsr);
            assert_eq!(stats.native_retired, 1);
            assert_eq!(stats.slow_steps, 0);
        }

        // Bailout / architectural edge cases: tininess-before-rounding MIN_NORMAL boundary,
        // exact MIN_NORMAL, overflow, underflow, 0*Inf, +/-qNaN, +/-sNaN, non-zero FPCR, FP trap.
        // D: (2^-511 * (1 - 2^-53)) * 2^-511 = 2^-1022 - 2^-1075 -> rounds up to -MIN_NORMAL with UFC|IXC.
        let (st_tiny_d, stats_tiny_d) = run_fnmul_parity(
            d_word,
            0x1fff_ffff_ffff_ffffu128,
            0x2000_0000_0000_0000u128,
            0,
            true,
            cap,
        )?;
        assert_eq!(st_tiny_d.v[7], 0x8010_0000_0000_0000u128);
        assert_eq!(st_tiny_d.fpsr, (1 << 27) | 24); // UFC | IXC
        assert_eq!(stats_tiny_d.slow_steps, 1);

        // S: (2^-63 * (1 - 2^-24)) * 2^-63 = 2^-126 - 2^-150 -> rounds up to -MIN_NORMAL with UFC|IXC.
        let (st_tiny_s, stats_tiny_s) =
            run_fnmul_parity(s_word, 0x1fff_ffffu128, 0x2000_0000u128, 0, true, cap)?;
        assert_eq!(st_tiny_s.v[7], 0x8080_0000u128);
        assert_eq!(st_tiny_s.fpsr, (1 << 27) | 24); // UFC | IXC
        assert_eq!(stats_tiny_s.slow_steps, 1);

        let d_bails = [
            (0x0010_0000_0000_0000u128, 1.0f64.to_bits() as u128, 0, true), // exact MIN_NORMAL
            (
                f64::MAX.to_bits() as u128,
                2.0f64.to_bits() as u128,
                0,
                true,
            ), // overflow
            (1u128, 0.5f64.to_bits() as u128, 0, true),                     // underflow
            (
                0.0f64.to_bits() as u128,
                f64::INFINITY.to_bits() as u128,
                0,
                true,
            ), // 0 * Inf
            (0x7ff8_0000_0000_0042u128, 2.0f64.to_bits() as u128, 0, true), // +qNaN
            (0xfff8_0000_0000_0042u128, 2.0f64.to_bits() as u128, 0, true), // -qNaN
            (0x7ff0_0000_0000_0099u128, 2.0f64.to_bits() as u128, 0, true), // +sNaN
            (0xfff0_0000_0000_0099u128, 2.0f64.to_bits() as u128, 0, true), // -sNaN
            (
                0x3ff0_0000_0000_0001u128,
                0x3ff0_0000_0000_0001u128,
                1 << 22,
                true,
            ), // RP
            (
                0x3ff0_0000_0000_0001u128,
                0x3ff0_0000_0000_0001u128,
                2 << 22,
                true,
            ), // RM
            (
                0x3ff0_0000_0000_0001u128,
                0x3ff0_0000_0000_0001u128,
                3 << 22,
                true,
            ), // RZ
            (
                0xfff8_0000_0000_0042u128,
                2.0f64.to_bits() as u128,
                1 << 25,
                true,
            ), // DN=1
            (1u128, 2.0f64.to_bits() as u128, 1 << 24, true),               // FZ=1
            (2.0f64.to_bits() as u128, 3.0f64.to_bits() as u128, 0, false), // FP trap
        ];
        for (rn, rm, fpcr, enabled) in d_bails {
            let (st, stats) = run_fnmul_parity(d_word, rn, rm, fpcr, enabled, cap)?;
            assert_eq!(stats.slow_steps, 1);
            // Spot-check FPNeg(FPMul(op1, op2)) bit results on NaN, 0*Inf, DN, and RP/RM.
            if enabled && rn == 0x7ff8_0000_0000_0042 && fpcr == 0 {
                assert_eq!(st.v[7], 0xfff8_0000_0000_0042);
            } else if enabled && rn == 0 && rm == f64::INFINITY.to_bits() as u128 {
                assert_eq!(st.v[7], 0xfff8_0000_0000_0000);
                assert_eq!(st.fpsr, (1 << 27) | 1); // IOC
            } else if enabled && fpcr == 1 << 25 {
                assert_eq!(st.v[7], 0xfff8_0000_0000_0000);
            } else if enabled && rn == 0x3ff0_0000_0000_0001 && fpcr == 1 << 22 {
                assert_eq!(st.v[7], 0xbff0_0000_0000_0003); // RP on FPMul then FPNeg
            } else if enabled && rn == 0x3ff0_0000_0000_0001 && fpcr == 2 << 22 {
                assert_eq!(st.v[7], 0xbff0_0000_0000_0002); // RM on FPMul then FPNeg
            }
        }

        let s_bails = [
            (0x0080_0000u128, 1.0f32.to_bits() as u128, 0, true),
            (
                f32::MAX.to_bits() as u128,
                2.0f32.to_bits() as u128,
                0,
                true,
            ),
            (1u128, 0.5f32.to_bits() as u128, 0, true),
            (
                0.0f32.to_bits() as u128,
                f32::INFINITY.to_bits() as u128,
                0,
                true,
            ),
            (0xffc0_0042u128, 2.0f32.to_bits() as u128, 0, true),
            (0xff80_0099u128, 2.0f32.to_bits() as u128, 0, true),
            (0x3f80_0001u128, 0x3f80_0001u128, 2 << 22, true), // RM
            (0x3f80_0001u128, 0x3f80_0001u128, 1 << 22, true), // RP
        ];
        for (rn, rm, fpcr, enabled) in s_bails {
            let (_, stats) = run_fnmul_parity(s_word, rn, rm, fpcr, enabled, cap)?;
            assert_eq!(stats.slow_steps, 1);
        }
    }
    Ok(())
}

#[test]
fn feat_fp16_scalar_and_vector_jit_parity() -> Result<(), vmm_contracts::VmmError> {
    let mut base = CpuState::default();
    base.sys.cpacr_el1 = 3 << 20;
    base.fpsr = 1 << 27;
    base.pstate.nzcv = 4; // EQ=1 for FCSEL / FCCMP
    base.x[1] = (-6i32) as u32 as u64;
    base.v[0] = 0x3c00_3c00_3c00_3c00_3c00_3c00_3c00_3c00;
    base.v[1] = 0x4500_bc00_4700_3800_4400_4200_4000_3e00;
    base.v[2] = 0x3c00_4000_4200_4400_4000_3c00_4000_4000;
    base.v[3] = 0x4400_4400_4400_4400_4400_4400_4400_4400;

    // Every FEAT_FP16 FloatInsn (bits == 16, non-Convert) must report supports_float == false.
    let enc = Encoder {
        simd: Simd::detect(HostSimdCap::Auto),
        ..Default::default()
    };
    let words: &[(u32, bool)] = &[
        (0x1eee_1000, true),  // FMOV H0, #1.0 (live 26B131 blocker)
        (0x1ee2_2820, true),  // FADD H0, H1, H2
        (0x1ee2_3820, true),  // FSUB H0, H1, H2
        (0x1ee2_0820, true),  // FMUL H0, H1, H2
        (0x1ee2_1820, true),  // FDIV H0, H1, H2
        (0x1ee2_8820, true),  // FNMUL H0, H1, H2
        (0x1ee2_4820, true),  // FMAX H0, H1, H2
        (0x1ee2_5820, true),  // FMIN H0, H1, H2
        (0x1ee2_6820, true),  // FMAXNM H0, H1, H2
        (0x1ee2_7820, true),  // FMINNM H0, H1, H2
        (0x1fc2_0c20, true),  // FMADD H0, H1, H2, H3
        (0x1fc2_8c20, true),  // FMSUB H0, H1, H2, H3
        (0x1fe2_0c20, true),  // FNMADD H0, H1, H2, H3
        (0x1fe2_8c20, true),  // FNMSUB H0, H1, H2, H3
        (0x1ee0_4020, true),  // FMOV H0, H1
        (0x1ee0_c020, true),  // FABS H0, H1
        (0x1ee1_4020, true),  // FNEG H0, H1
        (0x1ee1_c020, true),  // FSQRT H0, H1
        (0x1ee4_4020, true),  // FRINTN H0, H1
        (0x1ee2_2020, true),  // FCMP H1, H2
        (0x1ee0_2028, true),  // FCMP H1, #0.0
        (0x1ee2_0425, false), // FCCMP H1, H2, #5, EQ
        (0x1ee2_0c20, true),  // FCSEL H0, H1, H2, EQ
        (0x1ee2_0020, true),  // SCVTF H0, W1
        (0x1ef8_0020, true),  // FCVTZS W0, H1
        (0x9ef9_0020, true),  // FCVTZU X0, H1
        (0x0f03_fe00, false), // FMOV V0.4H, #1.0
        (0x4f03_fe00, false), // FMOV V0.8H, #1.0
        (0x0e42_1420, false), // FADD V0.4H, V1.4H, V2.4H
        (0x4e42_1420, false), // FADD V0.8H, V1.8H, V2.8H
        (0x2e42_1c20, false), // FMUL V0.4H, V1.4H, V2.4H
        (0x6e42_3c20, false), // FDIV V0.8H, V1.8H, V2.8H
        (0x4e42_0c20, false), // FMLA V0.8H, V1.8H, V2.8H
        (0x4f02_9020, false), // FMUL V0.8H, V1.8H, V2.H[0]
        (0x0ef8_f820, false), // FABS V0.4H, V1.4H
        (0x6ef9_f820, false), // FSQRT V0.8H, V1.8H
        (0x4e30_f820, false), // FMAXV H0, V1.8H
        (0x4eb0_c820, false), // FMINNMV H0, V1.8H
        (0x5e30_d820, false), // FADDP H0, V1.2H
        (0x5ef9_f820, false), // FRECPX H0, H1
    ];
    for &(word, is_float) in words {
        if is_float {
            let decoded = crate::decode(word);
            assert!(
                matches!(decoded, Ok(crate::Instruction::Float(fi)) if fi.bits == 16 && !enc.supports_float(fi, word)),
                "expected non-JIT FP16 FloatInsn for {word:#010x}: {decoded:?}"
            );
        }
        for cap in [HostSimdCap::Sse2, HostSimdCap::Auto] {
            let (_, stats) = fp_parity(&[word], base.clone(), cap)?;
            assert_eq!(stats.native_retired, 0, "word={word:#010x}");
            assert_eq!(stats.slow_steps, 1, "word={word:#010x}");
        }
    }
    Ok(())
}

fn indexed_cpu() -> CpuState {
    let mut cpu = CpuState::default();
    cpu.sys.cpacr_el1 = 3 << 20;
    cpu.fpsr = 1 << 27;
    cpu.v[1] = 0x40000000_bf000000_40400000_40800000;
    cpu.v[25] = 0x40a00000_40800000_c0000000_3fc00000;
    cpu.v[26] = 0xc0000000_40800000_40000000_3f000000;
    cpu.v[31] = cpu.v[1];
    cpu
}

#[test]
fn indexed_matrix_and_three_same_pipeline() -> Result<(), VmmError> {
    // FMUL V26.4S,V26.4S,V25.S[0] then FADD V1.4S,V1.4S,V26.4S.
    let pair = [0x4f99_935a, 0x4e3a_d421];
    for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
        let (_, stats) = fp_parity(&pair.repeat(4), indexed_cpu(), cap)?;
        assert_eq!((stats.native_retired, stats.slow_steps), (8, 0));

        // Three-same FSUB, FMUL, FMLA, FMLS with a live accumulator.
        let ops = [0x4eba_d421, 0x6e39_dc21, 0x4e39_cf41, 0x4eb9_cf41];
        let (_, stats) = fp_parity(&ops, indexed_cpu(), cap)?;
        assert_eq!(stats.slow_steps, if Simd::detect(cap).fma { 0 } else { 2 });
    }
    Ok(())
}

const MUL: u32 = 0x9000;
const MULX: u32 = 0x2000_9000;
const MLA: u32 = 0x1000;
const MLS: u32 = 0x5000;

#[test]
fn indexed_all_forms_and_lanes() -> Result<(), VmmError> {
    // Each list encodes the legal indices in ascending order, independently
    // of the emitter's shuffle. Unused lanes carry signaling NaNs and infinity.
    let s = &[0, 0x20_0000, 0x800, 0x20_0800][..];
    let d = &[0, 0x800][..];
    for (form, indices, width) in [
        (0x0f80_0000, s, 64),
        (0x4f80_0000, s, 128),
        (0x5f80_0000, s, 32),
        (0x4fc0_0000, d, 128),
        (0x5fc0_0000, d, 64),
    ] {
        let mut cpu = indexed_cpu();
        if indices.len() == 2 {
            cpu.v[25] = 0x4008000000000000_bff8000000000000;
            cpu.v[26] = 0xc008000000000000_4010000000000000;
            cpu.v[31] = 0x4000000000000000_3ff0000000000000;
        }
        if width < 128 {
            for r in [26, 31] {
                cpu.v[r] =
                    (cpu.v[r] & ((1u128 << width) - 1)) | 0x7ff00001_7f800000_00000000_00000000;
                if width == 32 {
                    cpu.v[r] |= 0x7f80_0001 << 32;
                }
            }
        }
        for &lane in indices {
            for op in [MUL, MULX, MLA, MLS] {
                let word = form | op | lane | (25 << 16) | (26 << 5) | 31;
                for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
                    let fallback = matches!(op, MLA | MLS) && !Simd::detect(cap).fma;
                    let (out, stats) = fp_parity(&[word], cpu.clone(), cap)?;
                    assert_eq!(stats.slow_steps, u64::from(fallback), "{word:x} {cap:?}");
                    if width < 128 {
                        assert_eq!(out.v[31] >> width, 0);
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn indexed_cached_aliases_and_single_rounding() -> Result<(), VmmError> {
    let cap = HostSimdCap::Auto;
    for op in [MUL, MULX, MLA, MLS] {
        let fallback = matches!(op, MLA | MLS) && !Simd::detect(cap).fma;
        for (rd, rn, rm) in [(31, 31, 25), (31, 26, 31), (31, 26, 26), (31, 31, 31)] {
            let word = 0x4fa0_0800 | op | (rm << 16) | (rn << 5) | rd;
            // The second instruction must see the first one's cached V31.
            let (_, stats) = fp_parity(&[word, word], indexed_cpu(), cap)?;
            assert_eq!(stats.slow_steps, if fallback { 2 } else { 0 });
        }
    }
    // (1 + 2^-23) * (1 - 2^-23) rounds to 1 without fusion.
    for (op, acc) in [(MLA, -1f32), (MLS, 1f32)] {
        let mut cpu = indexed_cpu();
        cpu.v[31] = u128::from(acc.to_bits());
        cpu.v[26] = 0x3f80_0001;
        cpu.v[25] = 0x3f7f_fffe;
        let (out, _) = fp_parity(&[0x5f99_035f | op], cpu, cap)?;
        assert_ne!(out.v[31], 0);
    }
    Ok(())
}

#[test]
fn indexed_exceptions_and_sticky_flags() -> Result<(), VmmError> {
    const QC: u32 = 1 << 27;
    let cap = HostSimdCap::Auto;
    let word = 0x5f99_035f; // S31, S26, V25.S[0]
    for (x, y, flags, slow) in [
        (f32::MAX, 2.0, 20, 1),
        (f32::from_bits(1), 0.5, 24, 1),
        (
            f32::from_bits(0x1fff_ffff),
            f32::from_bits(0x2000_0000),
            24,
            1,
        ),
        (f32::from_bits(1), 2.0, 0, 0),
        (1.1, 3.3, 16, 0),
    ] {
        let mut cpu = indexed_cpu();
        cpu.v[26] = u128::from(x.to_bits());
        cpu.v[25] = u128::from(y.to_bits());
        let (out, stats) = fp_parity(&[word | MUL], cpu, cap)?;
        assert_eq!((out.fpsr, stats.slow_steps), (QC | flags, slow));
    }
    for (op, zero, result, flags) in [
        (MUL, 0, 0x7fc0_0000, 1),
        (MULX, 0, 0xc000_0000, 0),
        (MULX, 0x8000_0000, 0x4000_0000, 0),
    ] {
        let mut cpu = indexed_cpu();
        cpu.v[26] = zero;
        cpu.v[25] = u128::from(f32::NEG_INFINITY.to_bits());
        let (out, stats) = fp_parity(&[word | op], cpu, cap)?;
        assert_eq!(
            (out.v[31], out.fpsr, stats.slow_steps),
            (result, QC | flags, 1)
        );
    }
    // V25.S[3] is infinity. Unselected lanes are sNaNs, and the upper
    // half of V26 is zero. Padding the 2S multiply with zero would bail.
    let mut cpu = indexed_cpu();
    cpu.v[25] = 0x7f800000_7f800001_7f800001_7f800001;
    cpu.v[26] &= u128::from(u64::MAX);
    let (_, stats) = fp_parity(&[0x0fb9_9b5f], cpu, cap)?;
    assert_eq!(stats.slow_steps, 0);
    for fpcr in [0, 1 << 24, 1 << 25, 1 << 22, 2 << 22, 3 << 22] {
        let mut cpu = indexed_cpu();
        cpu.fpcr = fpcr;
        if fpcr == 0 {
            cpu.sys.cpacr_el1 = 0;
        }
        let (_, stats) = fp_parity(&[word | MUL], cpu, cap)?;
        assert_eq!(stats.slow_steps, 1);
    }
    Ok(())
}

#[test]
fn indexed_nan_precedence_and_cached_bailout() -> Result<(), VmmError> {
    let cap = HostSimdCap::Auto;
    for op in [MUL, MULX, MLA, MLS] {
        for (d, n, m) in [
            (0x7fc0_0001, 0xffc0_0002, 0x7fc0_0003),
            (0x7fc0_0001, 0xff80_0002, 0x7f80_0003),
            (0x3f80_0000, 0x4000_0000, 0x7fc0_0003),
            (0x3f80_0000, 0xffc0_0002, 0x4000_0000),
            (0x7fc0_0001, 0x3f80_0000, 0x4000_0000),
        ] {
            let mut cpu = indexed_cpu();
            cpu.v[31] = d << 96;
            cpu.v[26] = n << 96;
            cpu.v[25] = m << 96;
            let (_, stats) = fp_parity(&[0x4fb9_0b5f | op], cpu, cap)?;
            let unused_nan = d == 0x7fc0_0001 && n == 0x3f80_0000 && matches!(op, MUL | MULX);
            assert_eq!(stats.slow_steps, u64::from(!unused_nan));
        }
    }
    // Cache a dirty V31, then retry FMLS D31,D26,V25.D[1] with a NaN.
    let mut cpu = indexed_cpu();
    cpu.v[25] = 0x7ff8_0000_0000_0011_3ff0_0000_0000_0000;
    cpu.fpsr |= 16;
    let (out, stats) = fp_parity(&[0x5fd9_935f, 0x5fd9_5b5f], cpu, cap)?;
    assert_eq!((stats.native_retired, stats.slow_steps), (1, 1));
    assert_eq!(out.fpsr, (1 << 27) | 16);
    Ok(())
}
