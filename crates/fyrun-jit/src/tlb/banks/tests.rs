use crate::Tier1JitEngine;
use fyrun_arm64::{CpuState, Interpreter, Invalidate, TranslationMode};
use fyrun_machine_arm64::platform::{RAM_BASE, machine::Arm64VcpuPlatform};
use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
use fyrun_types::{Gpa, GuestMemory, VmmError};

type Pair = (
    Tier1JitEngine<Arm64VcpuPlatform>,
    Interpreter<Arm64VcpuPlatform>,
);
const KBASE: u64 = 0xffff_ff80_0000_0000;
const STEP: u64 = 0x1000;

fn step_both((jit, vm): &mut Pair, n: u64) -> Result<(), VmmError> {
    assert_eq!(jit.run(n)?.retired, n);
    assert_eq!(vm.run(n)?.retired, n);
    Ok(())
}

fn write_words(m: &Arm64Machine, pa: u64, words: &[u32]) -> Result<(), VmmError> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.memory().write_gpa(Gpa(pa), &bytes)
}

fn boot_pair(m: &Arm64Machine, mut s: CpuState) -> Result<Pair, VmmError> {
    (s.sys.sctlr_el1, s.sys.mair_el1) = (1, 0xff);
    let cfg = m.config().exec_config;
    let mut jit = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m.vcpu_platform(0)?, 0)?;
    jit.replace_state(s.clone())?;
    vm.replace_state(s)?;
    Ok((jit, vm))
}

/// Regression 2a: Targeted local & remote `TLBI ASIDE1` preserves other ASIDs + global `TTBR1`,
/// and targeted `TLBI VAE1` on a 4K granule preserves unrelated slots.
#[test]
fn targeted_local_and_remote_tlbi_aside1_and_vae1_4k() -> Result<(), VmmError> {
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
    let base = RAM_BASE + 0x4_0000;
    let pa = |n: u64| base + n * STEP;
    let put = |p: u64, v: u64| m.memory().write_gpa(Gpa(p), &v.to_le_bytes());
    for r in [0, 8, 16] {
        put(pa(r), pa(r + 1) | 3)?;
        put(pa(r + 1), pa(r + 2) | 3)?;
    }
    // TTBR1: code at pa(3) (KBASE+0), kernel data at pa(4) (KBASE+0x1000)
    // ASID 1 (pa(8)): VA 0x4000 -> pa(11), VA 0x5000 -> pa(12); ASID 2 (pa(16)): VA 0x4000 -> pa(19)
    for (p, v) in [
        (pa(2), pa(3) | 0x703),
        (pa(2) + 8, pa(4) | 0x703),
        (pa(4), 0xaaaa),
        (pa(10) + 32, pa(11) | 0xf03),
        (pa(10) + 40, pa(12) | 0xf03),
        (pa(11), 0x1111),
        (pa(12), 0x1222),
        (pa(18) + 32, pa(19) | 0xf03),
        (pa(19), 0x2222),
        (pa(20), 0x2999),
        (pa(21), 0x1999),
    ] {
        put(p, v)?;
    }
    let (t1, t2) = ((1u64 << 48) | pa(8), (2u64 << 48) | pa(16));
    // Code: LDR X5,[X10]; LDR X6,[X11]; LDR X7,[X12]; B -12
    write_words(
        &m,
        pa(3),
        &[0xf940_0145, 0xf940_0166, 0xf940_0187, 0x17ff_fffd],
    )?;
    let mut s = CpuState {
        pc: KBASE,
        ..Default::default()
    };
    s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
    (s.sys.ttbr1_el1, s.sys.ttbr0_el1) = (pa(0), t1);
    (s.x[10], s.x[11], s.x[12]) = (0x4000, 0x5000, KBASE + 0x1000);
    let mut pair = boot_pair(&m, s)?;
    // Warm ASID 1 (0x4000, 0x5000, KBASE+0x1000) and switch to ASID 2 via MSR TTBR0.
    step_both(&mut pair, 4)?;
    // Switch to ASID 2, warm ASID 2, then remap ASID 2's VA 0x4000 -> pa(20) and broadcast ASIDE1 for ASID 2.
    write_words(
        &m,
        pa(3) + 16,
        &[0xd518_2001, 0xf940_0145, 0xd508_8742, 0xd518_2003],
    )?;
    // Run MSR TTBR0(t2); LDR X5,[0x4000]
    for cpu in [pair.0.vm.native_entry().cpu, pair.1.native_entry().cpu] {
        cpu.pc = KBASE + 16;
        (cpu.x[1], cpu.x[2], cpu.x[3]) = (t2, 2 << 48, t1);
    }
    step_both(&mut pair, 2)?;
    assert_eq!(pair.0.state().x[5], 0x2222);
    put(pa(18) + 32, pa(20) | 0xf03)?;
    // Local TLBI ASIDE1 for ASID 2, then MSR TTBR0 back to ASID 1.
    let (inv0, miss0) = (
        pair.0.stats().fast_invalidations,
        pair.0.stats().fast_misses,
    );
    step_both(&mut pair, 2)?;
    assert_eq!(pair.0.stats().fast_invalidations, inv0);
    // Return to KBASE loop in ASID 1: ALL 3 loads (0x4000, 0x5000, kernel) MUST hit with 0 misses!
    (
        pair.0.vm.native_entry().cpu.pc,
        pair.1.native_entry().cpu.pc,
    ) = (KBASE, KBASE);
    step_both(&mut pair, 4)?;
    assert_eq!(
        (
            pair.0.state().x[5],
            pair.0.state().x[6],
            pair.0.state().x[7]
        ),
        (0x1111, 0x1222, 0xaaaa)
    );
    assert_eq!(pair.0.stats().fast_misses, miss0);
    // Remote TLBI VAE1 for ASID 1 VA 0x4000 after remapping 0x4000 -> pa(21):
    // VA 0x4000 sees 0x1999 (1 miss), while VA 0x5000 & kernel STILL hit!
    put(pa(10) + 32, pa(21) | 0xf03)?;
    m.tlbi_broadcast_hub()
        .broadcast_tlbi(Invalidate::Va, (1 << 48) | (0x4000 >> 12));
    let miss1 = pair.0.stats().fast_misses;
    step_both(&mut pair, 4)?;
    assert_eq!(
        (
            pair.0.state().x[5],
            pair.0.state().x[6],
            pair.0.state().x[7]
        ),
        (0x1999, 0x1222, 0xaaaa)
    );
    assert_eq!(pair.0.stats().fast_misses, miss1 + 1);
    assert_eq!(pair.0.stats().fast_invalidations, inv0);
    assert_eq!(pair.0.state(), pair.1.state());
    Ok(())
}

#[test]
fn rvale1is_remaps_user_pages_and_keeps_other_translations_warm() -> Result<(), VmmError> {
    for (shift, tg, tcr) in [(12, 1u64, 2u64 << 30), (14, 2, (1 << 30) | (2 << 14))] {
        for (count, fields) in [(4u64, 1u64 << 39), (64, 1 << 44)] {
            let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
            let step = 1u64 << shift;
            let pa = |n: u64| RAM_BASE + 0x4_0000 + n * step;
            let put = |p: u64, v: u64| m.memory().write_gpa(Gpa(p), &v.to_le_bytes());
            for r in [0, 8, 16] {
                put(pa(r), pa(r + 1) | 3)?;
                put(pa(r + 1), pa(r + 2) | 3)?;
            }
            put(pa(2), pa(3) | 0x703)?;
            put(pa(2) + 8, pa(4) | 0x703)?;
            put(pa(4), 0xaaaa)?;
            let first = 8;
            let leaf = |i: u64| pa(10) + 8 * (first + i);
            for i in 0..=count {
                put(leaf(i), pa(24 + i) | 0xf03)?;
                put(pa(24 + i), 100 + i)?;
                put(pa(96 + i), 200 + i)?;
            }
            put(pa(18) + 8 * first, pa(19) | 0xf03)?;
            put(pa(19), 0x2222)?;
            // LDR X5, [X10], branch back. Separate entries switch TTBR0 and issue RVALE1IS X2.
            write_words(
                &m,
                pa(3),
                &[0xf940_0145, 0x17ff_ffff, 0xd518_2001, 0xd508_82a2],
            )?;
            let (t1, t2) = ((1u64 << 48) | pa(8), (2u64 << 48) | pa(16));
            let mut s = CpuState {
                pc: KBASE,
                ..Default::default()
            };
            s.sys.tcr_el1 = (2 << 32) | tcr | (25 << 16) | 25;
            (s.sys.ttbr1_el1, s.sys.ttbr0_el1) = (pa(0), t2);
            s.x[2] = (1 << 48) | (tg << 46) | fields | first;
            let mut pair = boot_pair(&m, s)?;
            let load = |pair: &mut Pair, va, expected| -> Result<(), VmmError> {
                for cpu in [pair.0.vm.native_entry().cpu, pair.1.native_entry().cpu] {
                    (cpu.pc, cpu.x[10]) = (KBASE, va);
                }
                step_both(pair, 2)?;
                assert_eq!(pair.0.state(), pair.1.state());
                assert_eq!(pair.0.state().x[5], expected);
                Ok(())
            };
            let switch = |pair: &mut Pair, ttbr| {
                for cpu in [pair.0.vm.native_entry().cpu, pair.1.native_entry().cpu] {
                    (cpu.pc, cpu.x[1]) = (KBASE + 8, ttbr);
                }
                step_both(pair, 1)
            };
            load(&mut pair, first * step, 0x2222)?;
            switch(&mut pair, t1)?;
            load(&mut pair, KBASE + step, 0xaaaa)?;
            for i in 0..=count {
                load(&mut pair, (first + i) * step, 100 + i)?;
            }
            for i in 0..count {
                put(leaf(i), pa(96 + i) | 0xf03)?;
            }
            let misses = pair.0.stats().fast_misses;
            let clears = pair.0.stats().fast_invalidations;
            for cpu in [pair.0.vm.native_entry().cpu, pair.1.native_entry().cpu] {
                cpu.pc = KBASE + 12;
            }
            step_both(&mut pair, 1)?;
            load(&mut pair, (first + count) * step, 100 + count)?;
            load(&mut pair, KBASE + step, 0xaaaa)?;
            switch(&mut pair, t2)?;
            load(&mut pair, first * step, 0x2222)?;
            assert_eq!(pair.0.stats().fast_misses, misses);
            switch(&mut pair, t1)?;
            for i in 0..count {
                load(&mut pair, (first + i) * step, 200 + i)?;
            }
            assert_eq!(pair.0.stats().fast_misses, misses + count);
            assert_eq!(pair.0.stats().fast_invalidations, clears);
        }
    }
    Ok(())
}
