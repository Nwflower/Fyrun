use super::{SEC_ENTRY_PA, SharedLease};
use crate::common::*;
use fyrun_arm64::{CpuState, Interpreter, TranslationMode};
use fyrun_jit::{LeasedRam, Tier1JitEngine};
use fyrun_machine_arm64::Arm64Machine;
use fyrun_machine_arm64::platform::machine::Arm64VcpuPlatform;
use fyrun_types::Gpa;
use std::sync::Barrier;

fn jit_at(m: &Arm64Machine, id: u16, cpu: CpuState) -> Tier1JitEngine<Arm64VcpuPlatform> {
    let mut jit = Tier1JitEngine::with_arena(
        m.config().exec_config,
        m.vcpu_platform(id).unwrap(),
        id,
        1 << 16,
    )
    .unwrap();
    jit.enable_telemetry();
    jit.replace_state(cpu).unwrap();
    jit
}

#[test]
fn warm_four_vcpu_unfair_lock_and_cas_loop_stay_native() {
    let m = build_machine(TEST_RAM_MIB, 4);
    let mut a = Asm::new();
    a.label("lock");
    a.mov_imm32(11, 0);
    a.emit(0x88eb_7d0a); // CASA W11,W10,[X8]
    a.cbnz(11, "lock", false);
    a.add_imm(12, 12, 1);
    a.mov_imm32(14, 1);
    a.emit(0x88ae_fd2d); // CASL W14,W13,[X9]
    a.emit(0xb83f_321f); // LDSET WZR,WZR,[X16]
    a.b("lock");
    let words = a.finish();
    write_words(m.memory(), ENTRY_PA, &words);
    let hub = m.tlbi_broadcast_hub();
    let epoch = hub.epoch();
    let jit: Vec<_> = (0..4)
        .map(|id| {
            let mut cpu = m.initial_cpu_state();
            cpu.pc = ENTRY_PA;
            cpu.x[8] = DATA_PA;
            cpu.x[9] = DATA_PA;
            cpu.x[10] = 1;
            cpu.x[16] = DATA_PA + 8 + u64::from(id) * 4;
            let mut jit = jit_at(&m, id, cpu);
            assert_eq!(
                jit.run(words.len() as u64).unwrap().retired,
                words.len() as u64
            );
            let warm = jit.stats();
            assert_eq!((warm.slow_steps, warm.fast_misses), (1, 1));
            assert_eq!(jit.state().x[12], 1);
            (jit, warm)
        })
        .collect();
    assert_eq!(
        hub.epoch(),
        epoch,
        "cold LSE refills must leave the epoch alone"
    );

    let start = Barrier::new(5);
    let (finished, wait_finished) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let (monitor, start) = (m.monitor(), &start);
        let holder = scope.spawn(move || {
            let mut finished_while_held = false;
            monitor
                .with_store(DATA_PA, 4, || {
                    start.wait();
                    finished_while_held = wait_finished
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .is_ok();
                    Ok::<_, ()>(())
                })
                .unwrap()
                .unwrap();
            finished_while_held
        });
        let mut workers = Vec::new();
        for (mut jit, warm) in jit {
            workers.push(scope.spawn(move || {
                start.wait();
                assert_eq!(jit.run(40_000).unwrap().retired, 40_000);
                let after = jit.stats();
                assert_eq!(after.slow_steps, warm.slow_steps);
                assert_eq!(after.fast_misses, warm.fast_misses);
                assert_eq!(after.smp_guarded_entries, 0);
                assert!(after.native_entries > warm.native_entries);
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        let _ = finished.send(());
        assert!(holder.join().unwrap(), "warm LSE waited on a busy stripe");
    });
    assert_eq!(hub.epoch(), epoch);
    assert_eq!(m.monitor().excl_reservations(), 0);
}

#[test]
fn warmed_lse_invalidates_stxr_in_one_guarded_entry() {
    let m = build_machine(TEST_RAM_MIB, 2);
    let hub = m.tlbi_broadcast_hub();
    write_words(
        m.memory(),
        ENTRY_PA,
        &[0xf8e2_8020, 0xf83f_8020, 0x17ff_fffe], // SWPAL 0 -> 1; SWP 1 -> 0; B
    );
    write_words(m.memory(), SEC_ENTRY_PA, &[0xc85f_7c20, 0xc803_7c22]); // LDXR; STXR
    let mut cpu = m.initial_cpu_state();
    cpu.pc = ENTRY_PA;
    cpu.x[1] = DATA_PA;
    cpu.x[2] = 1;
    let mut writer = jit_at(&m, 0, cpu.clone());
    assert_eq!(writer.run(3).unwrap().retired, 3);

    let mut exclusive = jit_at(
        &m,
        1,
        CpuState {
            pc: SEC_ENTRY_PA,
            ..cpu
        },
    );
    assert_eq!(exclusive.run(1).unwrap().retired, 1);
    assert_eq!(exclusive.state().x[0], 0);
    let before = writer.stats();
    let epoch = hub.epoch();
    assert_eq!(writer.run(3).unwrap().retired, 3);
    let after = writer.stats();
    assert_eq!(after.slow_steps, before.slow_steps);
    assert_eq!(after.fast_misses, before.fast_misses);
    assert_eq!(after.fast_hits, before.fast_hits + 2);
    assert_eq!(after.native_entries, before.native_entries + 1);
    assert_eq!(after.smp_guarded_entries, before.smp_guarded_entries + 1);
    assert_eq!(writer.state().x[0], 1);
    assert_eq!(hub.epoch(), epoch);
    assert_eq!(read_u64(m.memory(), DATA_PA), 0);
    assert_eq!(exclusive.run(1).unwrap().retired, 1);
    assert_eq!(exclusive.state().x[3], 1, "ABA must invalidate STXR");
}

#[test]
fn hardware_lse_and_exclusives_account_for_every_increment() {
    const N: u64 = 6_000;
    let m = build_machine(TEST_RAM_MIB, 4);
    let mut cas = Asm::new();
    cas.label("loop");
    cas.ldr64(7, 1, 0);
    cas.add_imm(8, 7, 1);
    cas.mov_reg(0, 7);
    cas.emit(0xc8a0_7c28); // CAS X0,X8,[X1]
    cas.cmp_reg(0, 7);
    cas.emit(0x9a84_1484); // CINC X4,X4,EQ
    cas.b("loop");
    let programs = [
        cas.finish(),
        // LDXR, increment, STXR, accumulate store failures, retry.
        vec![
            0xc85f_7c20,
            0x9100_0402,
            0xc803_7c22,
            0x8b03_0084,
            0x17ff_fffc,
        ],
        vec![0xf822_003f, 0x17ff_ffff], // LDADD X2,XZR,[X1]; B
        vec![0xf83f_8020, 0x8b00_0084, 0x17ff_fffe], // SWP XZR,X0,[X1]; ADD X4,X4,X0; B
    ];
    let start = Barrier::new(4);
    let counts = std::thread::scope(|scope| {
        let threads: [_; 4] = std::array::from_fn(|id| {
            let words = &programs[id];
            let id = id as u16;
            let mut cpu = m.initial_cpu_state();
            cpu.pc = ENTRY_PA + u64::from(id) * 4096;
            cpu.x[1] = DATA_PA;
            cpu.x[2] = 1;
            write_words(m.memory(), cpu.pc, words);
            let budget = N * words.len() as u64;
            let (m, start) = (&m, &start);
            scope.spawn(move || {
                if id == 0 {
                    let mut vm = Interpreter::new(
                        m.config().exec_config,
                        TranslationMode::SoftTlb,
                        m.vcpu_platform(id).unwrap(),
                        id,
                    )
                    .unwrap();
                    vm.replace_state(cpu).unwrap();
                    start.wait();
                    assert_eq!(vm.run(budget).unwrap().retired, budget);
                    vm.state().x[4]
                } else {
                    let mut jit = jit_at(m, id, cpu);
                    start.wait();
                    assert_eq!(jit.run(budget).unwrap().retired, budget);
                    assert!(jit.stats().native_retired > 0);
                    jit.state().x[4]
                }
            })
        });
        threads.map(|t| t.join().unwrap())
    });
    let [cas_commits, stxr_failures, _, swapped_out] = counts;
    assert_eq!(
        read_u64(m.memory(), DATA_PA) + swapped_out,
        cas_commits + (N - stxr_failures) + N
    );
    assert_eq!(m.monitor().excl_reservations(), 0);
}

#[test]
fn four_vcpus_mix_subword_lse_ldseta_and_pair_cas_on_one_line() {
    const N: u64 = 6_000;
    for wide in [false, true] {
        if wide && !is_x86_feature_detected!("cmpxchg16b") {
            continue;
        }
        let m = build_machine(TEST_RAM_MIB, 4);
        let mut a = Asm::new();
        let casp = 0x082a_7c6c | u32::from(wide) << 30; // CASP 10:11,12:13,[X3]
        a.emit(casp); // Cold refill with both pairs zero.
        a.label("loop");
        a.emit(0x3824_003f); // LDADDB W4,WZR,[X1]
        a.emit(0x7824_005f); // LDADDH W4,WZR,[X2]
        a.emit(0xb8a8_3009); // LDSETA W8,W9,[X0]
        // Remove one only when the counter is exactly one. Count successes
        // so the final value is known modulo each operand width.
        for (op, count) in [(0x08a5_7c3f, 17), (0x48a5_7c5f, 18)] {
            a.mov_reg(5, 4);
            a.emit(op); // CASB/CASH W5,WZR,[X1/X2]
            a.cmp_reg(5, 4);
            a.emit(0x9a80_1400 | count << 16 | count << 5 | count); // CINC count,count,EQ
        }
        // Both halves must always agree, including on failed comparisons.
        a.mov_reg(14, 10);
        a.add_imm(12, 10, 1);
        a.mov_reg(13, 12);
        a.emit(casp);
        a.cmp_reg(10, 14);
        a.emit(0x9a90_1610); // CINC X16,X16,EQ
        a.eor_reg(14, 10, 11);
        a.orr_reg(15, 15, 14);
        a.b("loop");
        let words = a.finish();
        write_words(m.memory(), ENTRY_PA, &words);
        let workers: [_; 4] = std::array::from_fn(|id| {
            let mut cpu = m.initial_cpu_state();
            cpu.pc = ENTRY_PA;
            cpu.x[..19].fill(0);
            cpu.x[0] = DATA_PA + 4;
            cpu.x[1] = DATA_PA;
            cpu.x[2] = DATA_PA + 2;
            cpu.x[3] = DATA_PA + 16;
            cpu.x[4] = 1;
            cpu.x[8] = 1 << id;
            let mut jit = jit_at(&m, id as u16, cpu);
            assert_eq!(jit.run(1).unwrap().retired, 1);
            assert_eq!((jit.stats().slow_steps, jit.stats().fast_misses), (1, 1));
            jit
        });
        let start = &Barrier::new(4);
        let budget = N * (words.len() as u64 - 1);
        let results = std::thread::scope(|scope| {
            let threads = workers.map(|mut jit| {
                scope.spawn(move || {
                    start.wait();
                    assert_eq!(jit.run(budget).unwrap().retired, budget);
                    assert_eq!(jit.stats().slow_steps, 1);
                    assert_eq!(jit.stats().fast_hits, 6 * N);
                    assert_eq!(jit.state().x[15], 0, "torn pair");
                    jit.state().x
                })
            });
            threads.map(|t| t.join().unwrap())
        });
        let sum = |r: usize| results.iter().map(|x| x[r]).sum::<u64>();
        let byte = (4 * N - sum(17)) & 0xff;
        let half = (4 * N - sum(18)) & 0xffff;
        assert_eq!(read_u64(m.memory(), DATA_PA), byte | half << 16 | 15 << 32);
        let commits = sum(16);
        assert!(commits > 0);
        if wide {
            assert_eq!(read_u64(m.memory(), DATA_PA + 16), commits);
            assert_eq!(read_u64(m.memory(), DATA_PA + 24), commits);
        } else {
            assert_eq!(read_u64(m.memory(), DATA_PA + 16), commits | commits << 32);
        }
    }
}

#[test]
fn software_pair_cas_and_native_ldadd_preserve_the_exact_sum() {
    const N: u64 = 6_000;
    let m = build_machine(TEST_RAM_MIB, 2);
    let hub = m.tlbi_broadcast_hub();
    let epoch = hub.epoch();
    write_words(m.memory(), ENTRY_PA, &[0xf822_003f, 0x17ff_ffff]); // LDADD X2,XZR,[X1]; B
    let mut a = Asm::new();
    a.label("loop");
    a.ldr32(5, 1, 0);
    a.mov_reg(2, 5);
    a.emit(0x0822_7c28); // CASP W2,W3,W8,W9,[X1], expected high and desired pair are zero
    a.cmp_reg(2, 5);
    a.emit(0x9a9f_00a5); // CSEL X5,X5,XZR,EQ
    a.emit(0x8b05_0084); // ADD X4,X4,X5
    a.b("loop");
    let words = a.finish();
    write_words(m.memory(), SEC_ENTRY_PA, &words);
    let mut cpu = m.initial_cpu_state();
    cpu.pc = ENTRY_PA;
    cpu.x[1] = DATA_PA;
    cpu.x[2] = 1;
    let mut native = jit_at(&m, 0, cpu.clone());
    cpu.pc = SEC_ENTRY_PA;
    cpu.x[3] = 0;
    cpu.x[8] = 0;
    cpu.x[9] = 0;
    let plat = SharedLease {
        lease: LeasedRam::new(m.memory(), Gpa(RAM_BASE), TEST_RAM_MIB << 20).unwrap(),
        monitor: m.monitor().clone(),
    };
    // SharedLease uses the default cas_pair_ram implementation, forcing the software RMW.
    let mut software =
        Interpreter::new(m.config().exec_config, TranslationMode::SoftTlb, plat, 1).unwrap();
    software.replace_state(cpu).unwrap();
    let start = Barrier::new(2);
    let sum = std::thread::scope(|scope| {
        let swaps = scope.spawn(|| {
            start.wait();
            let budget = N * words.len() as u64;
            assert_eq!(software.run(budget).unwrap().retired, budget);
            software.state().x[4]
        });
        start.wait();
        assert_eq!(native.run(N * 2).unwrap().retired, N * 2);
        swaps.join().unwrap()
    });
    assert_eq!(read_u64(m.memory(), DATA_PA) + sum, N);
    assert!(hub.epoch() > epoch);
    assert_eq!(m.monitor().excl_reservations(), 0);
}
