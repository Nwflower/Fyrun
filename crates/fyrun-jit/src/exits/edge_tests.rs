#![cfg(test)]
use super::*;
use crate::abi::{ARG, JitContext};
use crate::lower::lse::CasLoop;
use crate::tlb::{ATOMIC, Entry, Layout};
use fyrun_arm64::{CpuState, Instruction, decode};
use fyrun_host::DualMappedCodeRegion;
use fyrun_types::VmmError;
use std::sync::atomic::{AtomicU32, Ordering};

const LDADD: u32 = 0xf822_0023;
const LDSET: u32 = 0xf822_3023;
const STR: u32 = 0xf900_0022;

fn emit(code: &mut Encoder, word: u32, layout: Layout, guard: StoreGuard) -> Result<(), VmmError> {
    let insn = decode(word).unwrap();
    if let Some(t) = CasLoop::decode(insn) {
        code.cas_loop(0, word, t, layout, guard)?;
    } else if let Instruction::Atomic(t) = insn {
        code.lse(0, &[word], t, layout, guard)?;
    } else {
        code.memory(0, word, Access::decode(insn, 0).unwrap(), layout, guard)?;
    }
    Ok(())
}

#[test]
fn guarded_hot_bytes_match_b22() -> Result<(), VmmError> {
    // Unrelocated B22 encodings, including the original rel32 placeholders.
    let layout = Layout::new(&CpuState::default(), 1024);
    for (word, expected) in [
        (
            LDADD,
            concat!(
                "4d8b6a504c89e84989c049c1e8074981e0e07f00004c89c248c1ea05490392c8010000",
                "f64200040f84000000004d0342204889c14881e107f0ffff493b48080f8500000000",
                "4989c14d0348184489cac1ea034881e2000e00004401ca4881e2c00f00004189d1",
                "490392600100004d038a58010000b901000000874a004885c90f8500000000418b4908",
                "490b49000f8500000000490340104d8b62584d89e1f04c0fc148004c89cec7420000000000",
            ),
        ),
        (
            STR,
            concat!(
                "4d8b6a504c89e84989c049c1e8074981e0e07f00004d0342204889c14881e107f0ffff",
                "493b48080f85000000004c8d48004d0348184489cac1ea034881e2000e00004401ca",
                "4881e2c00f000049039258010000b901000000874a084885c90f850000000048837a00",
                "000f8500000000490340104d8b62584c896000c7420800000000",
            ),
        ),
    ] {
        let mut code = Encoder::default();
        emit(&mut code, word, layout, StoreGuard::Smp)?;
        let hex: String = code.bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, expected);
    }
    Ok(())
}

#[test]
#[allow(unsafe_code)]
fn native_edges_stamp_before_cleanup_and_release_only_owned_slots() -> Result<(), VmmError> {
    use ExitEdge::*;
    use StoreGuard::{Smp, Up};
    let mut layout = Layout::new(&CpuState::default(), 1);
    layout.check_sp = true;
    for (word, guard, edge) in [
        (LDADD | (31 << 5), Smp, SpUnaligned),
        (LDADD, Smp, TlbEligibility),
        (LDADD, Smp, TlbTagOrAlign),
        (LDADD, Smp, ResidentBusy),
        (LDADD, Smp, GateOrReserved),
        (LDSET, Smp, GateOrReserved),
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
        for (site, target) in std::mem::take(&mut code.cold_sites) {
            code.patch(site, target)?;
        }
        let mut arena = DualMappedCodeRegion::new(4096)?;
        let ptr = arena.write_code(0, &code.bytes)?;
        let mut data = [0u64; 2];
        let entry = Entry {
            wr_tag: if edge == TlbTagOrAlign { 4096 } else { 0 },
            host_delta: data.as_mut_ptr() as u64,
            ..Default::default()
        };
        let eligibility = if edge == TlbEligibility {
            0
        } else {
            ATOMIC as u8
        };
        let mut gate = [0u64; 8];
        gate[0] = u64::from(matches!(edge, GateOrReserved | StoreLineReserved));
        gate[1] = u64::from(edge == StoreLineBusy);
        let resident = AtomicU32::new(u32::from(edge == ResidentBusy));
        let mut ctx = JitContext::empty();
        ctx.fast = &entry;
        ctx.eligibility = &eligibility;
        ctx.sp = 8;
        ctx.excl_lines = gate.as_mut_ptr();
        ctx.residents = &resident;
        ctx.excl_active = u32::from(edge == UpExclActive);
        // SAFETY: This standalone C-ABI leaf saves and restores the host pins.
        // All live addresses use slot/stripe zero and point into the private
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
        assert_eq!(gate[1], u64::from(edge == StoreLineBusy));
    }
    Ok(())
}
