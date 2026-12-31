//! Exercise the same runner and vector paths used by the CLI.

use crate::common::*;
use fyrun_arm64::El0TraceEvent::*;
use fyrun_arm64::{El0Trace, El0TraceEvent, El0TraceSummary};
use fyrun_machine_arm64::gic::sysreg::ICC_IGRPEN0_EL1;
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_types::VmmError;
use std::sync::Arc;

const ENGINES: &[SmpEngineKind] = &[
    SmpEngineKind::Interpreter,
    #[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
    SmpEngineKind::Jit,
];

#[test]
fn capacity_bounds() {
    for n in [0, 4097, usize::MAX] {
        assert!(matches!(El0Trace::new(n), Err(VmmError::InvalidConfig(_))));
    }
    assert!(El0Trace::new(4096).is_ok());
}

fn boundaries(
    engine: SmpEngineKind,
    cap: usize,
    carry: bool,
) -> (El0TraceSummary, Vec<El0TraceEvent>) {
    let m = build_machine(TEST_RAM_MIB, 1);
    let mut cpu = m.initial_cpu_state();
    cpu.pc = ENTRY_PA;
    cpu.sys.vbar_el1 = VECTOR_PA;
    cpu.sys.elr_el1 = ENTRY_PA + 4;
    cpu.sys.spsr_el1 = u64::from(carry) << 29;
    cpu.sys.far_el1 = 0x123;
    cpu.x[..4].copy_from_slice(&[9, 20, 31, 42]);
    cpu.x[16] = (-31_i64) as u64;
    // ERET to EL0, SVC #0x80, ERET via the EL0 vector, BRK #7.
    write_words(
        m.memory(),
        ENTRY_PA,
        &[0xd69f_03e0, 0xd400_1001, 0xd420_00e0],
    );
    write_words(m.memory(), VECTOR_PA + 0x400, &[0xd69f_03e0]);
    let trace = Arc::new(El0Trace::new(cap).unwrap());
    Arm64SmpRunner::new(&m, engine)
        .with_el0_trace(Some(trace.clone()))
        .run(cpu, 4)
        .unwrap();
    trace.snapshot()
}

#[test]
fn exact_boundaries_and_eviction() {
    for carry in [false, true] {
        let expected = [
            EretToEl0 {
                vcpu: 0,
                elr: ENTRY_PA + 4,
                x0: 9,
                carry,
            },
            Svc {
                vcpu: 0,
                elr: ENTRY_PA + 8,
                imm: 0x80,
                x16: (-31_i64) as u64,
                x0: 9,
                x1: 20,
                x2: 31,
                x3: 42,
            },
            EretToEl0 {
                vcpu: 0,
                elr: ENTRY_PA + 8,
                x0: 9,
                carry,
            },
            El0Sync {
                vcpu: 0,
                elr: ENTRY_PA + 8,
                esr: 0xf200_0007,
                far: 0x123,
            },
        ];
        for &engine in ENGINES {
            for cap in [1, 3, 4] {
                let (summary, events) = boundaries(engine, cap, carry);
                assert_eq!(events, expected[4 - cap..], "{engine:?}");
                assert_eq!(
                    summary,
                    El0TraceSummary {
                        svc_total: 1,
                        eret_el0_total: 2,
                        el0_sync_total: 1,
                        ..Default::default()
                    }
                );
            }
        }
    }
}

#[test]
fn authenticated_returns_record_the_resolved_target() {
    for &engine in ENGINES {
        for word in [0xd69f_0bff, 0xd69f_0fff] {
            let m = build_machine(TEST_RAM_MIB, 1);
            let mut cpu = m.initial_cpu_state();
            cpu.pc = ENTRY_PA;
            cpu.sys.spsr_el1 = 1 << 29;
            cpu.sys.elr_el1 = ENTRY_PA + 4;
            cpu.x[0] = 12;
            write_words(m.memory(), ENTRY_PA, &[word]);
            let trace = Arc::new(El0Trace::new(1).unwrap());
            Arm64SmpRunner::new(&m, engine)
                .with_el0_trace(Some(trace.clone()))
                .run(cpu, 1)
                .unwrap();
            assert_eq!(
                trace.snapshot().1,
                [EretToEl0 {
                    vcpu: 0,
                    elr: ENTRY_PA + 4,
                    x0: 12,
                    carry: true
                }]
            );
        }
    }
}

#[test]
fn waits_and_taken_interrupts_only_increment_counters() {
    for &engine in ENGINES {
        let trace = Arc::new(El0Trace::new(1).unwrap());
        for pending in [0, 1 << 27, 1 << 30] {
            let mut m = build_machine(TEST_RAM_MIB, 1);
            let mut cpu = m.initial_cpu_state();
            cpu.pc = ENTRY_PA;
            cpu.pstate.daif = 0;
            write_words(m.memory(), ENTRY_PA, &[0xd503_207f]);
            m.write_u32(GICD_CTLR, 3).unwrap();
            m.write_u32(GICR0_WAKER, 0).unwrap();
            m.write_u32(GICR0_IGROUPR0, !(1 << 27)).unwrap();
            m.write_u32(GICR0_ISENABLER0, pending).unwrap();
            for (id, value) in [
                (ICC_PMR_EL1, 0xff),
                (ICC_IGRPEN0_EL1, 1),
                (ICC_IGRPEN1_EL1, 1),
            ] {
                assert!(m.gic().sysreg_write(0, id, value).unwrap());
            }
            m.write_u32(GICR_BASE + 0x1_0200, pending).unwrap();
            Arm64SmpRunner::new(&m, engine)
                .with_el0_trace(Some(trace.clone()))
                .run(cpu, 1)
                .unwrap();
        }
        let (summary, events) = trace.snapshot();
        assert!(events.is_empty());
        assert_eq!(
            summary,
            El0TraceSummary {
                wfi_total: 1,
                irq_total: 1,
                fiq_total: 1,
                ..Default::default()
            }
        );
    }
}

#[test]
fn watch_bounds_and_empty_default() {
    assert!(!El0Trace::new(1).unwrap().has_watch_pcs());
    for pcs in [vec![4; 33], vec![4, 6]] {
        assert!(matches!(
            El0Trace::with_watch_pcs(1, pcs),
            Err(VmmError::InvalidConfig(_))
        ));
    }
    let t = El0Trace::with_watch_pcs(1, (0..32).map(|i| i * 4).collect()).unwrap();
    assert!(t.is_watched_pc(124));
    assert!(!t.is_watched_pc(128));
}

#[test]
fn watches_sample_before_execution_even_inside_native_loops() {
    for &engine in ENGINES {
        let m = build_machine(TEST_RAM_MIB, 1);
        let mut cpu = m.initial_cpu_state();
        cpu.pc = ENTRY_PA;
        cpu.x[0] = 10;
        cpu.x[8] = 20;
        // ADD x0,#1; ADD x8,#2; ADD x0,#3; B back three words.
        write_words(
            m.memory(),
            ENTRY_PA,
            &[0x91000400, 0x91000908, 0x91000c00, 0x17fffffd],
        );
        for offsets in [vec![4, 8, 4, 16], vec![0, 4, 8, 16]] {
            let trace = Arc::new(
                El0Trace::with_watch_pcs(1, offsets.iter().map(|i| ENTRY_PA + i).collect())
                    .unwrap(),
            );
            Arm64SmpRunner::new(&m, engine)
                .with_el0_trace(Some(trace.clone()))
                .run(cpu.clone(), 13)
                .unwrap();
            let hits: Vec<_> = trace
                .pc_snapshot()
                .iter()
                .map(|w| (w.pc - ENTRY_PA, w.hits, w.last_x0, w.last_x8))
                .collect();
            let expected = [
                (0, 4, 22, 26),
                (4, 3, 19, 24),
                (8, 3, 19, 26),
                (16, 0, 0, 0),
            ];
            assert_eq!(
                hits,
                &expected[usize::from(offsets[0] != 0)..],
                "{engine:?}"
            );
        }
    }
}

#[test]
fn el1_svc_and_return_to_el1_are_excluded() {
    for &engine in ENGINES {
        let m = build_machine(TEST_RAM_MIB, 1);
        let mut cpu = m.initial_cpu_state();
        cpu.pc = ENTRY_PA;
        cpu.sys.vbar_el1 = VECTOR_PA;
        write_words(m.memory(), ENTRY_PA, &[0xd4001001, 0xd503207f]);
        write_words(m.memory(), VECTOR_PA + 0x200, &[0xd69f03e0]);
        let trace = Arc::new(El0Trace::new(4).unwrap());
        Arm64SmpRunner::new(&m, engine)
            .with_el0_trace(Some(trace.clone()))
            .run(cpu, 3)
            .unwrap();
        assert_eq!(
            trace.snapshot(),
            (
                El0TraceSummary {
                    wfi_total: 1,
                    ..Default::default()
                },
                vec![]
            ),
            "{engine:?}"
        );
    }
}

fn branch_loop(engine: SmpEngineKind, trace: Option<Arc<El0Trace>>) -> fyrun_arm64::CpuState {
    let m = build_machine(TEST_RAM_MIB, 1);
    let mut cpu = m.initial_cpu_state();
    cpu.pc = ENTRY_PA;
    cpu.x[0] = 0;
    cpu.x[8] = 0;
    cpu.x[9] = ENTRY_PA + 8;
    // ADD x0,#1; BR x9; ADD x8,#2; B back to entry. Reuse the indirect target.
    write_words(
        m.memory(),
        ENTRY_PA,
        &[0x9100_0400, 0xd61f_0120, 0x9100_0908, 0x17ff_fffd],
    );
    let out = Arm64SmpRunner::new(&m, engine)
        .with_el0_trace(trace)
        .run(cpu, 16)
        .unwrap();
    assert_eq!(out.vcpus[0].retired, 16);
    out.vcpus.into_iter().next().unwrap().state
}

#[test]
fn indirect_target_samples_before_add_on_every_visit() {
    for &engine in ENGINES {
        let trace = Arc::new(El0Trace::with_watch_pcs(16, vec![ENTRY_PA + 8]).unwrap());
        let state = branch_loop(engine, Some(trace.clone()));
        assert_eq!((state.pc, state.x[0], state.x[8]), (ENTRY_PA, 4, 8));
        let w = trace.pc_snapshot()[0];
        assert_eq!((w.hits, w.last_x0, w.last_x8), (4, 4, 6), "{engine:?}");
    }
}

#[test]
fn empty_watch_list_preserves_full_cpu_state() {
    let reference = branch_loop(SmpEngineKind::Interpreter, None);
    for &engine in ENGINES {
        let trace = Arc::new(El0Trace::new(16).unwrap());
        assert!(!trace.has_watch_pcs());
        assert_eq!(branch_loop(engine, None), reference, "{engine:?}");
        assert_eq!(
            branch_loop(engine, Some(trace.clone())),
            reference,
            "{engine:?}"
        );
        assert!(trace.pc_snapshot().is_empty());
    }
}

#[test]
fn watched_single_instruction_self_loop_counts_every_iteration() {
    for &engine in ENGINES {
        let m = build_machine(TEST_RAM_MIB, 1);
        let mut cpu = m.initial_cpu_state();
        cpu.pc = ENTRY_PA;
        cpu.x[0] = 42;
        cpu.x[8] = 99;
        write_words(m.memory(), ENTRY_PA, &[0x1400_0000]);
        let trace = Arc::new(El0Trace::with_watch_pcs(16, vec![ENTRY_PA]).unwrap());
        let out = Arm64SmpRunner::new(&m, engine)
            .with_el0_trace(Some(trace.clone()))
            .run(cpu, 129)
            .unwrap();
        assert_eq!(out.vcpus[0].retired, 129);
        let w = trace.pc_snapshot()[0];
        assert_eq!((w.hits, w.last_x0, w.last_x8), (129, 42, 99), "{engine:?}");
    }
}
