use super::*;
use fyrun_types::HostSimdCap;

const WARM: u32 = 0xf83f_029f; // LDADD XZR,XZR,[X20]

fn check(word: u32, mut cpu: CpuState, initial: u128) {
    cpu.x[20] = DATA;
    // Make the pin and cached operands differ from the backing context.
    for r in [0, 2, 3, 4, 5, 8] {
        cpu.x[r] = cpu.x[r].wrapping_sub(1);
    }
    let mut bus = Bus::new(8192);
    bus.ram[4096..4112].copy_from_slice(&initial.to_le_bytes());
    let words = [
        WARM,
        VADD,
        INC,
        INC | (2 << 5) | 2,
        INC | (3 << 5) | 3,
        INC | (4 << 5) | 4,
        INC | (5 << 5) | 5,
        INC | (8 << 5) | 8,
        0xf100_029f, // CMP X20,#0
        word,
        0x9a90_100f, // CSEL X15,X0,X16,NE
        VADD,
    ];
    put(&mut bus, 0, &words);
    put(&mut bus, 64, &[LDXR, STXR]);
    let n = words.len() as u64;
    let up = diff(&bus, cpu.clone(), n);
    assert_eq!(
        (up.stats().slow_steps, up.stats().fast_hits),
        (1, 1),
        "{word:#x}"
    );
    // Compare lock-free SMP, a busy line and an idle line in guarded SMP
    // against the same reference result, including the entire RAM image.
    for offset in [None, Some(0), Some(8), Some(64)] {
        let shared = Shared::new(&bus);
        shared.monitor.try_attach_tlbi(shared.hub.clone()).unwrap();
        let mut jit = shared.jit(0, cpu.clone());
        jit.enable_telemetry();
        assert_eq!(jit.run(1).unwrap().retired, 1);
        let peer = offset.map(|off| {
            let mut s = state();
            s.pc = 64;
            s.x[1] += off;
            let mut peer = shared.jit(1, s);
            assert_eq!(peer.run(1).unwrap().retired, 1);
            assert_eq!(shared.monitor.excl_reservations(), 1);
            peer
        });
        let before = jit.stats();
        assert_eq!(jit.run(n - 1).unwrap().retired, n - 1);
        let after = jit.stats();
        assert_eq!(after.slow_steps, before.slow_steps, "{word:#x} {offset:?}");
        assert_eq!(after.fast_hits, before.fast_hits + 1);
        assert_eq!(after.native_entries, before.native_entries + 1);
        assert_eq!(
            after.smp_guarded_entries - before.smp_guarded_entries,
            u64::from(peer.is_some())
        );
        assert_eq!(jit.state(), up.state(), "{word:#x} {offset:?}");
        assert_eq!(
            shared.bus.to_bytes(),
            up.platform().to_bytes(),
            "{word:#x} {offset:?}"
        );
        if let Some(mut peer) = peer {
            let overlap = offset == Some(0)
                || (offset == Some(8)
                    && matches!(
                        decode(word),
                        Ok(Instruction::AtomicPair(Pair { bytes: 16, .. }))
                    ));
            assert_eq!(shared.monitor.excl_reservations(), u32::from(!overlap));
            assert_eq!(peer.run(1).unwrap().retired, 1);
            assert_eq!(peer.state().x[3], u64::from(overlap));
        }
    }
}

#[test]
fn subword_rmw_zero_extends_wraps_and_handles_aliases() {
    for size in [0, 1 << 30] {
        for op in [0x08e0_fc00, 0x38e0_8000, 0x38a0_0000] {
            // CASAL, SWPAL, LDADDA
            for (rs, rt, rn) in [
                (0, 3, 1),
                (2, 0, 1),
                (31, 0, 1),
                (0, 31, 1),
                (2, 0, 2),
                (0, 3, 3),
            ] {
                let mut cpu = state();
                cpu.put(rs, false, 0xface_0000_ffff_ffff);
                cpu.put(rt, false, 0x1234_5678_9abc_def0);
                cpu.put(rn, true, DATA);
                let word = size | op | u32::from(rs) << 16 | u32::from(rn) << 5 | u32::from(rt);
                let low = if op == 0x08e0_fc00 {
                    cpu.reg(rs, false)
                } else {
                    0xbabe_0123_4567_fedc
                };
                let old = 0x1234_5678_9876_5432_0000_0000_0000_0000 | u128::from(low);
                check(word, cpu.clone(), old);
                if op == 0x08e0_fc00 {
                    check(word, cpu, old ^ 1);
                }
            }
        }
    }
}

#[test]
fn subword_sequence_reuses_the_address_after_cas() {
    for size in [0, 1 << 30] {
        let mut cpu = state();
        cpu.x[20] = DATA;
        cpu.x[4] = 0xdead_beef_0000_0000;
        cpu.x[5] = 1;
        let mut bus = Bus::new(8192);
        bus.ram[4096..4104].fill(0xff);
        put(
            &mut bus,
            0,
            &[
                WARM,
                size | 0x3825_0020, // LDADD W5,W0,[X1] wraps to zero
                size | 0x08a4_7c22, // CAS W4,W2,[X1] succeeds
                size | 0x08e5_7c23, // CASA W5,W3,[X1] fails
                size | 0x3823_8027, // SWP W3,W7,[X1]
                size | 0x383f_0028, // LDADD WZR,W8,[X1]
            ],
        );
        let jit = diff(&bus, cpu, 6);
        assert_eq!((jit.stats().slow_steps, jit.stats().fast_hits), (1, 5));
        let x = jit.state().x;
        let mask = if size == 0 { 0xff } else { 0xffff };
        assert_eq!(
            (x[0], x[4], x[5], x[7], x[8]),
            (mask, 0, x[2] & mask, x[2] & mask, 99)
        );
    }
}

#[test]
fn cas_loops_stay_native_with_peer_reservations() {
    for size in 0..4 {
        for op in [
            0x38a0_3000, // LDSETA
            0x3860_1000, // LDCLRL
            0x3820_2000, // LDEOR
            0x3820_4000,
            0x3820_5000,
            0x3820_6000,
            0x3820_7000,
        ] {
            let mut cpu = state();
            cpu.x[0] = DATA;
            cpu.x[8] = 0x5555_5555_5555_5555;
            let word = size << 30 | op | 8 << 16 | 9; // Rs=8, Rt=9, [X0]
            check(word, cpu, 0xabab_abab_abab_abab);
        }
    }
}

#[test]
fn pair_cas_ordering_aliases_and_zero_registers() {
    for wide in [false, true] {
        if wide && !is_x86_feature_detected!("cmpxchg16b") {
            continue;
        }
        for order in [0, 1 << 22, 1 << 15, (1 << 22) | (1 << 15)] {
            for (rs, rt, rn) in [
                (0, 4, 8),
                (2, 0, 8),
                (30, 4, 8),
                (2, 30, 8),
                (2, 4, 2),
                (2, 4, 4),
                (2, 2, 31),
            ] {
                let mut cpu = state();
                cpu.put(rt, false, 0xfedc_ba98_7654_3210);
                cpu.put(rt + 1, false, 0x1234_5678_89ab_cdef);
                cpu.put(rs, false, 0xabba_dcba_aa55_55aa);
                cpu.put(rs + 1, false, 0x4321_8765_abcd_ef01);
                cpu.put(rn, true, DATA);
                let word = 0x0820_7c00
                    | u32::from(wide) << 30
                    | order
                    | u32::from(rs) << 16
                    | u32::from(rn) << 5
                    | u32::from(rt);
                let lo = cpu.reg(rs, false);
                let hi = cpu.reg(rs + 1, false);
                let old = if wide {
                    u128::from(lo) | u128::from(hi) << 64
                } else {
                    u128::from(lo as u32) | u128::from(hi as u32) << 32
                };
                check(word, cpu.clone(), old);
                check(word, cpu, old ^ (1 << if wide { 127 } else { 63 }));
            }
        }
    }
}

#[test]
fn warm_misaligned_atomics_abort_before_writeback() {
    for (word, offset) in [
        (0x48a2_7c24, 1),
        (0x7822_8024, 1),
        (0x7822_0024, 1),
        (0x0822_7c24, 4),
        (0x4822_7c24, 8),
    ] {
        let mut bus = Bus::new(8192);
        put(&mut bus, 0, &[WARM, word]);
        let mut cpu = state();
        cpu.x[20] = DATA;
        cpu.x[1] += offset;
        let jit = diff(&bus, cpu, 2);
        assert_eq!(jit.state().sys.esr_el1 & 63, 0x21);
        assert_eq!(jit.state().sys.elr_el1, 4);
        assert_eq!(jit.state().sys.far_el1, DATA + offset);
        assert_eq!(jit.stats().slow_steps, 2);
    }
}

#[test]
fn cold_pair_refills_and_baseline_falls_back_only_for_128_bits() {
    for word in [0x0822_7c24, 0x4822_7c24] {
        let mut bus = Bus::new(8192);
        put(&mut bus, 0, &[word, word]);
        for cap in [HostSimdCap::Auto, HostSimdCap::Sse2] {
            let cfg = default_macos_config();
            let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
            let mut jit =
                Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
            jit.set_host_simd_cap(cap);
            let mut cpu = state();
            cpu.x[4] = 0x1234_5678_9abc_def0;
            cpu.x[5] = 0xfedc_ba98_7654_3210;
            vm.replace_state(cpu.clone()).unwrap();
            jit.replace_state(cpu).unwrap();
            assert_eq!(jit.run(2).unwrap(), vm.run(2).unwrap());
            assert_eq!(jit.state(), vm.state());
            assert_eq!(jit.platform().to_bytes(), vm.platform().ram);
            let fallback = word >> 30 != 0
                && (cap == HostSimdCap::Sse2 || !is_x86_feature_detected!("cmpxchg16b"));
            assert_eq!(jit.stats().slow_steps, 1 + u64::from(fallback));
            assert_eq!(jit.stats().fast_misses, 1);
        }
    }
}
