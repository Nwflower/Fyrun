#![cfg(test)]
use super::*;
use crate::abi::{ARG, JitContext};
use crate::compile::{BlockInput, CompileConfig, CompileScratch, compile_until};
use crate::lower::lse::CasLoop;
use crate::tlb::{ATOMIC, Entry, Layout, TlbSet};
use fyrun_arm64::{CpuState, Instruction, PauthPolicy, decode};
use fyrun_host::DualMappedCodeRegion;
use fyrun_types::VmmError;
use std::sync::atomic::{AtomicU32, Ordering};

const LDADD: u32 = 0xf822_0023;
const LDSET: u32 = 0xf822_3023;
const CASP: u32 = 0x4822_7c24;
const STR: u32 = 0xf900_0022;

fn emit(code: &mut Encoder, word: u32, layout: Layout, guard: StoreGuard) -> Result<(), VmmError> {
    let insn = decode(word).unwrap();
    if let Some(t) = CasLoop::decode(insn) {
        code.cas_loop(0, word, t, layout, guard)?;
    } else if let Instruction::Atomic(t) = insn {
        code.lse(0, &[word], t, layout, guard)?;
    } else if let Instruction::AtomicPair(p) = insn {
        code.casp(0, word, p, layout, guard)?;
    } else {
        code.memory(0, word, Access::decode(insn, 0).unwrap(), layout, guard)?;
    }
    Ok(())
}

#[test]
fn guarded_hot_bytes_match_expected_paths() -> Result<(), VmmError> {
    // Check LDADD through the jump over the ABI-specific helper and all of STR.
    let layout = Layout::new(&CpuState::default(), 1024);
    for (word, expected) in [
        (
            LDADD,
            concat!(
                "4d8b6a504c89e84989c049c1e8064981e0c07f00004d0342204889c14881e107f0ffff",
                "493b48080f85000000004c89c248c1ea05490392c8010000f64200040f8400000000",
                "4989c14d0348184489cac1ea034881e2000e00004401ca4881e2c00f00004189d1",
                "490392600100004d038a58010000b901000000874a004885c90f8500000000418b4908",
                "490b49000f8524000000490340104d8b62584d89e1f04c0fc148004c89cec7420000000000",
                "49897260e9",
            ),
        ),
        (
            STR,
            concat!(
                "4d8b6a504c89e84989c049c1e8064981e0c07f00004d0342204889c14881e107f0ffff",
                "493b48080f85000000004c8d48004d0348184489cac1ea034881e2000e00004401ca",
                "4881e2c00f000049039258010000b901000000874a084885c90f850000000048837a00",
                "000f8500000000490340104d8b62584c896000c7420800000000",
            ),
        ),
    ] {
        let mut code = Encoder::default();
        emit(&mut code, word, layout, StoreGuard::Smp)?;
        let hex: String = code.bytes.iter().map(|b| format!("{b:02x}")).collect();
        if word == LDADD {
            assert_eq!(&hex[..expected.len()], expected);
        } else {
            assert_eq!(hex, expected);
        }
    }
    Ok(())
}

#[test]
#[allow(unsafe_code)]
fn native_edges_stamp_before_cleanup_and_release_only_owned_slots() -> Result<(), VmmError> {
    use ExitEdge::*;
    use StoreGuard::{Smp, Up};
    let mut layout = Layout::new(&CpuState::default(), 2);
    layout.check_sp = true;
    for (word, guard, edge) in [
        (LDADD | (31 << 5), Smp, SpUnaligned),
        (LDADD, Smp, TlbEligibility),
        (LDADD, Smp, TlbTagOrAlign),
        (LDADD, Smp, ResidentBusy),
        (LDADD, Smp, DirectSlow),
        (LDSET, Smp, DirectSlow),
        (CASP, Smp, TlbEligibility),
        (CASP, Up, TlbEligibility),
        (LDSET, Smp, CasExhausted),
        (LDSET, StoreGuard::None, CasExhausted),
        (STR, Smp, StoreLineBusy),
        (STR, Smp, StoreLineReserved),
        (STR, Up, UpExclActive),
    ] {
        let mut code = Encoder::default();
        code.mov(CTX, ARG, true);
        code.save_host();
        emit(&mut code, word, layout, guard)?;
        if edge == CasExhausted {
            // LDSET of zero always succeeds on this private word. Invert only
            // its JE to drive all 16 iterations and the real exhaustion branch.
            let je = code
                .bytes
                .windows(2)
                .rposition(|b| b == [0x0f, 0x84])
                .unwrap();
            assert_eq!(&code.bytes[je - 4..je], &[0x0f, 0xb1, 0x4b, 0]);
            code.bytes[je + 1] = 0x85;
        }
        code.leave();
        code.emit_exits();
        if !code.up_probe_sites.is_empty() {
            let probe = code.label();
            code.up_probe_leaf()?;
            for site in std::mem::take(&mut code.up_probe_sites) {
                code.patch(site, probe)?;
            }
        }
        for (site, target) in std::mem::take(&mut code.cold_sites) {
            code.patch(site, target)?;
        }
        let mut arena = DualMappedCodeRegion::new(4096)?;
        let ptr = arena.write_code(0, &code.bytes)?;
        let mut data = [0u128; 2];
        // CASP sees an aligned guest address but only 8-byte host alignment.
        let host_delta = data.as_mut_ptr() as u64 + if word == CASP { 8 } else { 0 };
        let entry = Entry {
            wr_tag: if edge == TlbTagOrAlign { 4096 } else { 0 },
            host_delta,
            ..Default::default()
        };
        let eligibility = if edge == TlbEligibility && word != CASP {
            0
        } else {
            ATOMIC as u8
        };
        let mut gate = [0u64; 8];
        gate[0] = u64::from(matches!(edge, StoreLineReserved | UpExclActive));
        gate[1] = u64::from(edge == StoreLineBusy);
        let resident = AtomicU32::new(u32::from(edge == ResidentBusy));
        let mut ctx = JitContext::empty();
        let mut set = TlbSet::default();
        set.ways[1] = entry;
        let flags = [ATOMIC as u8, eligibility];
        ctx.bind_entries(set.ways.as_ptr(), flags.as_ptr());
        ctx.sp = 8;
        ctx.excl_lines = gate.as_mut_ptr();
        ctx.residents = &resident;
        ctx.excl_active = u32::from(edge == UpExclActive);
        if edge == DirectSlow {
            // Simulate a monitor error with the lock (not a reservation) set.
            extern "C" fn fail(_: *mut JitContext, _: u64, _: u32) -> u32 {
                1
            }
            gate[1] = 1;
            ctx.lse_fn = fail;
        }
        // SAFETY: This standalone C-ABI leaf saves and restores the host pins.
        // All live addresses use set/stripe zero and point into the private
        // buffers above. The arena and context live through the call.
        unsafe {
            let native: unsafe extern "C" fn(*mut JitContext) = std::mem::transmute(ptr);
            native(&mut ctx);
        }
        assert_eq!(ctx.slow, u64::from(word) + 1, "{edge:?}");
        assert_eq!(ctx.exit_edge, edge as u8, "{edge:?}");
        assert_eq!(
            resident.load(Ordering::Relaxed),
            u32::from(edge == ResidentBusy)
        );
        assert_eq!(
            gate[1],
            u64::from(matches!(edge, StoreLineBusy | DirectSlow))
        );
    }
    Ok(())
}

fn count_edge(code: &Encoder, edge: ExitEdge) -> usize {
    let mut stamp = Encoder::default();
    stamp.stamp(edge);
    code.cold_sites
        .iter()
        .filter(|&&(_, target)| code.bytes[target..].starts_with(&stamp.bytes))
        .count()
}

fn stack_layout() -> Layout {
    Layout {
        lower: 12,
        upper: 12,
        mask: 511,
        check_sp: true,
        check_alignment: false,
    }
}

fn stack_config() -> CompileConfig {
    CompileConfig {
        layout: stack_layout(),
        chain_shift: 12,
        policy: PauthPolicy::NullCompat,
        simd: Default::default(),
        sys: Default::default(),
        physical_page: u64::MAX,
    }
}

#[test]
fn stack_frame_guards() -> Result<(), VmmError> {
    let words = [
        0xa9bd_7bfd, // STP X29,X30,[SP,#-48]!
        0x9100_03fd, // MOV X29,SP
        0xa901_53f3, // STP X19,X20,[SP,#16]
        0xf900_13f5, // STR X21,[SP,#32]
        0xf940_13f5, // LDR X21,[SP,#32]
        0xa941_53f3, // LDP X19,X20,[SP,#16]
        0xa8c3_7bfd, // LDP X29,X30,[SP],#48
    ];
    let mut scratch = CompileScratch::default();
    for variable in [false, true] {
        compile_until(
            &mut scratch,
            BlockInput {
                pc: 0,
                words: &words,
                trace: None,
                page: None,
                variable,
            },
            stack_config(),
            false,
        )?;
        let block = &scratch.block;
        let code = &block.code;
        let sp = count_edge(code, ExitEdge::SpUnaligned);
        let tails = count_edge(code, ExitEdge::TlbSpanEnd);
        println!(
            "variable={variable} hot={} total={} sp={sp} tails={tails} tags={}",
            block.hot_len,
            code.bytes.len(),
            count_edge(code, ExitEdge::TlbTagOrAlign)
        );
        assert_eq!(code.hits, 6);
        assert_eq!((sp, tails), (1, 0));
        assert_eq!(
            count_edge(code, ExitEdge::TlbTagOrAlign),
            if variable { 6 } else { 4 }
        );
        // Pre-B26 debug sizes, with grouped and independent lookups respectively.
        let (hot, total) = if variable { (719, 1312) } else { (515, 879) };
        assert!(block.hot_len < hot && code.bytes.len() < total);
    }
    Ok(())
}

fn guards(pc: u64, words: &[u32], layout: Layout) -> Result<(usize, usize), VmmError> {
    let block = crate::compile::compile(
        pc,
        words,
        layout,
        PauthPolicy::NullCompat,
        false,
        Default::default(),
    )?;
    assert_eq!(block.lowered_insns as usize, words.len());
    assert!(count_edge(&block.code, ExitEdge::TlbTagOrAlign) > 0);
    Ok((
        count_edge(&block.code, ExitEdge::SpUnaligned),
        count_edge(&block.code, ExitEdge::TlbSpanEnd),
    ))
}

#[test]
fn sp_proof_is_path_local() -> Result<(), VmmError> {
    let l = stack_layout();
    let load = 0xf940_03e0; // LDR X0,[SP]
    let post = 0xf841_07e0; // LDR X0,[SP],#16
    for (op, checks) in [
        (0xd100_43ff, 1), // SUB SP,SP,#16
        (0x9100_83ff, 1), // ADD SP,SP,#32
        (0xf100_23ff, 1), // CMP SP,#8 writes XZR
        (0xd100_23ff, 2), // SUB SP,SP,#8
        (0x1100_43ff, 2), // ADD WSP,WSP,#16
        (0x9100_003f, 2), // MOV SP,X1
        (0x8b21_63ff, 2), // ADD SP,SP,X1
        (0xd500_419f, 2), // MSR PAN,#1 (trap helper)
    ] {
        assert_eq!(guards(0, &[post, op, load], l)?, (checks, 0), "{op:#x}");
    }
    assert_eq!(guards(0, &[0xf840_87e0, load], l)?, (2, 0)); // post #8
    assert_eq!(guards(0, &[0xf840_8fe0, load], l)?, (2, 0)); // pre #8
    // The batch and the ordinary short-budget tail are independent entries.
    assert_eq!(guards(0, &[load, 0x17ff_ffff], l)?, (2, 0));
    // Even an aligned SP must be checked again at an inlined branch target.
    let page = [post, 0x1400_0002, 0, load];
    let mut scratch = CompileScratch::default();
    compile_until(
        &mut scratch,
        BlockInput {
            pc: 0,
            words: &page,
            trace: None,
            page: Some(&page),
            variable: false,
        },
        stack_config(),
        false,
    )?;
    assert_eq!(count_edge(&scratch.block.code, ExitEdge::SpUnaligned), 2);
    Ok(())
}

#[test]
fn aligned_stack_pair_keeps_smp_line_guard() -> Result<(), VmmError> {
    let block = crate::compile::compile(
        0,
        &[0xa900_07e0],
        stack_layout(),
        PauthPolicy::NullCompat,
        true,
        Default::default(),
    )?;
    assert_eq!(count_edge(&block.code, ExitEdge::TlbSpanEnd), 0);
    assert_eq!(count_edge(&block.code, ExitEdge::DirectSlow), 1);
    assert_eq!(count_edge(&block.code, ExitEdge::StoreLineBusy), 1);
    Ok(())
}

#[test]
fn stack_and_literal_span_guards_follow_the_selected_granule() -> Result<(), VmmError> {
    for (lower, upper) in [(12, 12), (14, 14), (12, 14), (14, 12)] {
        let l = Layout {
            lower,
            upper,
            ..stack_layout()
        };
        for word in [
            0xf840_43e0, // LDUR X0,[SP,#4]
            0xf840_c3e0, // LDUR X0,[SP,#12]
            0xf861_6be0, // LDR X0,[SP,X1]
            0xad40_07e0, // LDP Q0,Q1,[SP]
            0x4cdf_8be0, // LD2 {V0.4S,V1.4S},[SP],#32
        ] {
            assert_eq!(guards(0, &[word], l)?, (1, 1), "{word:#x}");
        }
        for word in [
            0x7940_03e0, // LDRH W0,[SP]
            0xb940_03e0, // LDR W0,[SP]
            0x3dc0_03e0, // LDR Q0,[SP]
            0x4c40_73e0, // LD1 {V0.16B},[SP]
            0x0cdf_8be0, // LD2 {V0.2S,V1.2S},[SP],#16
        ] {
            assert_eq!(guards(0, &[word], l)?, (1, 0), "{word:#x}");
        }
        assert_eq!(
            guards(
                0,
                &[0xa940_07e0],
                Layout {
                    check_sp: false,
                    ..l
                }
            )?,
            (0, 1)
        );
        // A grouped pair at +8 is only element-aligned, so still needs its tail.
        assert_eq!(guards(0, &[0xa940_87e0, 0xf940_0fe2], l)?, (1, 1));
        for (base, shift) in [(0, lower), (0xffff_ffff_ffff_0000, upper)] {
            // LDR X0, literal with a zero PC-relative displacement.
            let literal = [0x5800_0000];
            assert_eq!(guards(base + 0x1000, &literal, l)?, (0, 0));
            assert_eq!(
                guards(base + 0x1ffc, &literal, l)?,
                (0, usize::from(shift == 12))
            );
            assert_eq!(guards(base + 0x3ffc, &literal, l)?, (0, 1));
        }
        assert_eq!(guards(u64::MAX - 3, &[0x5800_0000], l)?, (0, 1));
    }
    Ok(())
}
