use super::*;

const STR: u32 = 0xf900_0082; // STR X2,[X4]
const STUR: u32 = 0xf81f_81d0; // STUR X16,[X14,#-8]
const STP: u32 = 0xa900_1482; // STP X2,X5,[X4]
const ZVA: u32 = 0xd50b_7424; // DC ZVA,X4
const ST1: u32 = 0x4c9f_2080; // ST1 {V0.16B-V3.16B},[X4],#64
const LDADD: u32 = 0xf822_0085; // LDADD X2,X5,[X4]
const A: u64 = 128;

fn check(stores: &[u32], offset: u64, iterations: u32, exits: u64, status: u64) {
    let mut bus = Bus::new(8192);
    bus.ram[4096..].fill(0x55);
    // Warm the exclusive translation first, then execute a native LDXR.
    let mut words = vec![LDXR, CLREX, LDXR];
    words.extend_from_slice(stores);
    if iterations > 1 {
        words.push(0xf100_04c6); // SUBS X6,X6,#1
        let back = -(stores.len() as i32 + 1);
        words.push(0x5400_0001 | ((back as u32 & 0x7ffff) << 5)); // B.NE
    }
    words.extend([STXR, 0x1400_0000]); // B . keeps full-block grouping enabled
    put(&mut bus, 0, &words);
    let mut cpu = state();
    cpu.x[1] = DATA + A;
    cpu.x[4] = DATA + offset;
    cpu.x[6] = iterations.into();
    cpu.x[14] = cpu.x[4] + 8;
    cpu.x[16] = 0x1234;
    let cfg = default_macos_config();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, bus, 0).unwrap();
    jit.replace_state(cpu.clone()).unwrap();
    vm.replace_state(cpu).unwrap();
    // Enter loops at their head for unrolling and host-pointer reuse.
    // Single-pass cases exercise LDXR's flag refresh in the store block.
    let prefix = if iterations > 1 { 3 } else { 2 };
    assert_eq!(jit.run(prefix).unwrap(), vm.run(prefix).unwrap());
    let warm = jit.stats().slow_steps;
    jit.set_exit_profiling(true);
    let n = 64 + u64::from(iterations) * (stores.len() as u64 + 2);
    assert_eq!(jit.run(n).unwrap(), vm.run(n).unwrap());
    assert_eq!(jit.state(), vm.state());
    assert_eq!(jit.platform().to_bytes(), vm.platform().ram);
    assert_eq!(jit.state().x[3], status, "{stores:x?} at {offset}");
    assert_eq!(
        jit.exit_profile().edge_counts[ExitEdge::UpExclActive as usize],
        exits,
        "{stores:x?} at {offset}"
    );
    if exits == 0 {
        assert_eq!(jit.stats().slow_steps, warm, "{stores:x?} at {offset}");
    }
}

#[test]
fn disjoint_stores_stay_native() {
    check(&[STR, STUR, STP, STR | (1 << 10), ZVA, LDADD], 0, 16, 0, 0);
    check(&[STP, STUR], 56, 16, 0, 0);
    check(&[ST1], 56, 1, 0, 0);
}

#[test]
fn unrolled_loop_reuses_host_pointer() {
    let reuse = [0xf940_0085, 0x9100_04a5, 0xf900_0085];
    check(&reuse, 56, 16, 0, 0);
    check(&reuse, A, 16, 1, 1);
}

#[test]
fn reservation_hits_match_exact_interpreter_overlap() {
    for word in [STR, STUR, STP, LDADD] {
        check(&[word], A, 1, 1, 1);
        check(&[word], A + 16, 1, 1, 0);
    }
    check(&[ZVA], A + 16, 1, 1, 1);
    check(&[STP], A - 8, 1, 1, 1);
    check(&[ST1], A - 56, 1, 1, 1);
}

#[test]
fn grouped_guard_covers_lower_offsets_and_interior_lines() {
    let plus = |bytes: u32| STR | ((bytes / 8) << 10);
    check(&[plus(8), STR], 0, 1, 0, 0);
    check(&[STR, plus(8)], A, 1, 1, 1);
    check(&[STR, plus(8)], A + 16, 1, 2, 0);
    // The first store bails for the group, the second for its own stripe.
    check(&[plus(64), STR], A, 1, 2, 1);
    check(&[STR, plus(64), plus(128)], A - 64, 1, 2, 1);
}
