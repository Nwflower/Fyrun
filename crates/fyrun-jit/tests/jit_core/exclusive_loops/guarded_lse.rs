use super::*;

const CASL: u32 = 0x88a0_fc00;
const CASA: u32 = 0x88e0_7c00;
const SWP: u32 = 0xb820_8000;
const LDADD: u32 = 0xb820_0000;

#[test]
fn guarded_lse_matches_interpreter_and_invalidates_only_overlaps() {
    for wide in [false, true] {
        for op in [CASL, CASA, SWP, LDADD] {
            for mismatch in [false, true] {
                if mismatch && !matches!(op, CASL | CASA) {
                    continue;
                }
                for (rs, rt, rn) in [(0, 3, 1), (2, 0, 31), (31, 0, 1), (0, 31, 31), (2, 3, 1)] {
                    let word = op | (u32::from(wide) << 30) | rs << 16 | rn << 5 | rt;
                    // Same PA, adjacent word, different line hashing to the
                    // same stripe, and an idle stripe in a guarded entry.
                    for offset in [0, 8, 8 * 4096, 64] {
                        compare_guarded(word, mismatch, offset);
                    }
                }
            }
        }
    }
}

fn compare_guarded(word: u32, mismatch: bool, offset: u64) {
    let Instruction::Atomic(t) = decode(word).unwrap() else {
        unreachable!()
    };
    let mut bus = Bus::new(10 * 4096);
    let original = if t.rs == 31 {
        u64::from(mismatch)
    } else {
        0x9876_5432_ffff_fffe
    };
    bus.ram[4096..4104].copy_from_slice(&original.to_le_bytes());
    let mut s = state();
    s.put(31, true, DATA);
    s.sys.sctlr_el1 |= 8;
    s.x[12] = if t.op == atomic::AtomicOp::Cas {
        original ^ u64::from(mismatch)
    } else {
        0xaabb_ccdd_0000_0007
    };
    s.x[13] = 0x89ab_cdef_0123_4567;
    s.x[14] = 1;
    // Dirty both inputs and a vector. Consume X0 and NZCV after the join.
    let words = [
        0xf83f_003f, // LDADD XZR,XZR,[X1] warms the writable translation
        VADD,
        0xaa0c_03e0 | u32::from(t.rs), // MOV Rs,X12
        0xaa0d_03e0 | u32::from(t.rt), // MOV Rt,X13
        0xf100_05df,                   // CMP X14,#1
        word,
        0x9a90_000f, // CSEL X15,X0,X16,EQ
        VADD,
    ];
    put(&mut bus, 0, &words);
    put(&mut bus, 64, &[LDXR, STXR]);
    let shared = Shared::new(&bus);
    let mut peer = state();
    peer.pc = 64;
    peer.x[1] += offset;
    let mut peer = shared.jit(1, peer);
    let mut jit = shared.jit(0, s.clone());
    jit.enable_telemetry();
    let mut vm =
        Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, bus, 0).unwrap();
    vm.replace_state(s).unwrap();
    assert_eq!(jit.run(1).unwrap(), vm.run(1).unwrap());
    assert_eq!(peer.run(1).unwrap().retired, 1);
    assert_eq!(shared.monitor.excl_reservations(), 1);
    let before = jit.stats();
    let n = words.len() as u64 - 1;
    assert_eq!(jit.run(n).unwrap(), vm.run(n).unwrap());
    let after = jit.stats();
    assert_eq!(after.slow_steps, before.slow_steps, "{t:?} offset={offset}");
    assert_eq!(after.native_entries, before.native_entries + 1);
    assert_eq!(after.smp_guarded_entries, before.smp_guarded_entries + 1);
    assert_eq!(after.fast_hits, before.fast_hits + 1);
    assert_eq!(jit.state().pstate.nzcv, 6);
    assert_eq!(jit.state(), vm.state(), "{t:?}");
    assert_eq!(shared.bus.to_bytes(), vm.platform().ram, "{t:?}");
    assert_eq!(shared.monitor.excl_reservations(), u32::from(offset != 0));
    assert_eq!(peer.run(1).unwrap().retired, 1);
    assert_eq!(
        peer.state().x[3],
        u64::from(offset == 0),
        "{t:?} offset={offset}"
    );
}

#[test]
fn poisoned_monitor_aborts_after_one_rmw_without_retry() {
    let mut bus = Bus::new(8192);
    // Warm, dirty X0, LDADD X2,X0,[X1], then an instruction that must not run.
    put(&mut bus, 0, &[0xf83f_003f, INC, 0xf822_0020, INC]);
    let shared = Shared::new(&bus);
    let mut s = state();
    s.x[2] = 1;
    let mut jit = shared.jit(0, s);
    jit.enable_telemetry();
    jit.run(1).unwrap();
    let before = jit.stats();
    let monitor = &shared.monitor;
    // A live reservation forces guarded mode. Poison another shard so
    // invalidation fails after the hardware update has committed.
    monitor
        .record_with(1, DATA, 8, || Ok::<_, ()>(0))
        .unwrap()
        .unwrap();
    let poisoned = std::panic::catch_unwind(|| {
        let _ = monitor.record_with::<()>(2, DATA + 64, 8, || panic!("poison monitor"));
    });
    assert!(poisoned.is_err());
    assert!(matches!(jit.run(3), Err(VmmError::Device(_))));
    assert_eq!(jit.stats().slow_steps, before.slow_steps);
    assert_eq!(jit.stats().native_entries, before.native_entries + 1);
    assert_eq!((jit.state().pc, jit.state().x[0]), (8, 1));
    assert_eq!(&shared.bus.to_bytes()[4096..4104], &1u64.to_le_bytes());
    monitor.clear_all_recover_poison();
}

#[test]
fn four_cpu_guarded_lse_exact_tickets_and_exclusive_sums() {
    let n = 10_000;
    let mut bus = Bus::new(10 * 4096);
    // Keep a disjoint reservation on the shared ticket stripe across all
    // three RMWs on every iteration, even if one worker runs alone.
    let words = [
        LDXR,
        0x9100_0402, // ADD X2,X0,#1
        0xf825_0086, // LDADD X5,X6,[X4]
        0x8b06_0210, // ADD X16,X16,X6
        0xc8a7_7d45, // CAS X7,X5,[X10]
        0xf83f_8148, // SWP XZR,X8,[X10]
        0x8b08_0231, // ADD X17,X17,X8
        STXR,
        0x8b03_0252, // ADD X18,X18,X3
        0x17ff_fff7, // B -36
    ];
    put(&mut bus, 0, &words);
    let shared = Shared::new(&bus);
    let start = &Barrier::new(4);
    let total = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|id| {
                let mut s = state();
                s.x[1] = DATA * 9 + 8 * u64::from(id);
                s.x[4] = DATA;
                s.x[5] = 1;
                s.x[10] = DATA + 8 * (1 + u64::from(id));
                let mut jit = shared.jit(id, s);
                jit.enable_telemetry();
                scope.spawn(move || {
                    start.wait();
                    let budget = n * words.len() as u64;
                    assert_eq!(jit.run(budget).unwrap().retired, budget);
                    let x = jit.state().x;
                    assert_eq!((x[2], x[7], x[8], x[17], x[18]), (n, 0, 1, n, 0));
                    assert_eq!(jit.stats().slow_steps, 2); // one refill per data page
                    x[16]
                })
            })
            .collect();
        workers.into_iter().map(|t| t.join().unwrap()).sum::<u64>()
    });
    assert_eq!(total, 4 * n * (4 * n - 1) / 2);
    assert_eq!(shared.monitor.excl_reservations(), 0);
    let ram = shared.bus.to_bytes();
    let cell = |addr| u64::from_le_bytes(ram[addr..addr + 8].try_into().unwrap());
    assert_eq!(cell(4096), 4 * n);
    for i in 0..4 {
        assert_eq!(cell(4096 + 8 * (1 + i)), 0);
        assert_eq!(cell(9 * 4096 + 8 * i), n);
    }
}
