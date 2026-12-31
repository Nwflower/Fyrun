#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
//! Exercise TTBR0 transitions through the native trap path on a built-in machine.
use crate::common::{Asm, RAM_BASE, build_machine, read_u32, write_words};
use fyrun_arm64::{CpuState, Interpreter, TranslationMode};
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::Arm64Machine;
use fyrun_types::{Gpa, GuestMemory};

const KBASE: u64 = 0xffff_ff80_0000_0000;
const KROOT: u64 = RAM_BASE + 0x4_0000;
const CODE: u64 = KROOT + 0x3000;
const SHARED: u64 = KROOT + 0x4000;
const VA: u64 = 0x4000;
const LOAD: u32 = 0xf940_0145; // LDR X5,[X10]
const ADD1: u32 = 0x9100_0400;
const ADD7: u32 = 0x9100_1c00;
const BLR9: u32 = 0xd63f_0120;

fn root(i: u64) -> u64 {
    RAM_BASE + ((8 + i) << 16)
}
fn leaf(i: u64) -> u64 {
    root(i) + 0x3000 + (VA >> 12) * 8
}
fn data(i: u64) -> u64 {
    root(i) + 0x4000
}
fn put(m: &Arm64Machine, pa: u64, word: u64) {
    m.memory().write_gpa(Gpa(pa), &word.to_le_bytes()).unwrap();
}

fn machine(code: &[u32], n: u64) -> Arm64Machine {
    let m = build_machine(4, 1);
    put(&m, KROOT, (KROOT + 0x1000) | 3);
    put(&m, KROOT + 0x1000, (KROOT + 0x2000) | 3);
    put(&m, KROOT + 0x2000, CODE | 0x703);
    put(&m, KROOT + 0x2008, SHARED | 0x703);
    write_words(m.memory(), CODE, code);
    write_words(m.memory(), SHARED, &[ADD1, 0xd65f_03c0]); // ADD; RET
    for i in 1..=n {
        for level in 0..3 {
            let table = root(i) + level * 4096;
            put(&m, table, (table + 4096) | 3);
        }
        put(&m, leaf(i), data(i) | 0xf03);
        put(&m, leaf(i) + 8, SHARED | 0xf03);
        put(&m, data(i), i);
    }
    m
}

// Exactly four instructions, even for a different root with the same ASID.
fn switch(a: &mut Asm, asid: u16, i: u64) {
    a.movz64(1, (root(i) >> 16) as u16, 16);
    a.movk64(1, (root(i) >> 32) as u16, 32);
    a.movk64(1, asid, 48);
    a.msr(0xc100, 1);
}

fn load(a: &mut Asm, i: u64) {
    switch(a, i as u16, i);
    a.emit(LOAD);
}

struct Pair {
    vm: Interpreter<Arm64Machine>,
    jit: Tier1JitEngine<Arm64Machine>,
}

impl Pair {
    fn new(a: Asm, n: u64, a1: bool) -> Self {
        let code = a.finish();
        assert!(code.len() <= 1024);
        let m = machine(&code, n);
        let cfg = m.config().exec_config;
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, m, 0).unwrap();
        let mut jit = Tier1JitEngine::new(cfg, machine(&code, n), 0).unwrap();
        let mut s = CpuState {
            pc: KBASE,
            ..Default::default()
        };
        (s.sys.sctlr_el1, s.sys.mair_el1) = (1, 0xff);
        s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (u64::from(a1) << 22) | (25 << 16) | 16;
        (s.sys.ttbr1_el1, s.sys.ttbr0_el1) = (KROOT, (1 << 48) | root(1));
        (s.x[9], s.x[10], s.x[11]) = (KBASE + 4096, VA, VA + 4096);
        (s.x[12], s.x[13]) = (ADD1.into(), ADD7.into());
        jit.replace_state(s.clone()).unwrap();
        vm.replace_state(s).unwrap();
        Self { vm, jit }
    }

    fn run(&mut self, n: u64) -> u64 {
        let before = self.jit.stats().fast_misses;
        let outcome = self.vm.run(n).unwrap();
        assert_eq!(outcome.retired, n);
        assert_eq!(self.jit.run(n).unwrap(), outcome);
        assert_eq!(self.jit.state(), self.vm.state());
        self.jit.stats().fast_misses - before
    }
}

#[test]
fn rotating_same_va_stays_resident_after_one_pass() {
    for n in [2, 16, 32] {
        let mut a = Asm::new();
        a.label("loop");
        for i in 1..=n {
            load(&mut a, i);
            a.emit(0x8b05_0000); // ADD X0,X0,X5
        }
        a.b("loop");
        let mut pair = Pair::new(a, n, false);
        let lap = 6 * n + 1;
        assert_eq!(pair.run(lap), n);
        let cold = pair.jit.stats();
        let rounds = 64;
        assert_eq!(pair.run(lap * rounds), 0);
        let hot = pair.jit.stats();
        let soft = pair.vm.stats();
        assert_eq!(pair.jit.state().x[0], (rounds + 1) * n * (n + 1) / 2);
        assert_eq!(
            (soft.tlb_refills, soft.data_refills, soft.data_hits),
            (n + 1, n, n * rounds)
        );
        assert_eq!(hot.fast_invalidations, cold.fast_invalidations);
        assert_eq!(hot.slow_steps, cold.slow_steps);
        #[cfg(any(debug_assertions, feature = "jit-stats"))]
        assert_eq!(hot.fast_hits - cold.fast_hits, rounds * n);
        println!(
            "ASIDs={n} refills={} warm_hits={} warm_slow={}",
            soft.tlb_refills,
            hot.fast_hits - cold.fast_hits,
            hot.slow_steps - cold.slow_steps
        );
    }
}

#[test]
fn thirty_third_asid_evicts_the_least_recently_used_way() {
    let mut a = Asm::new();
    for i in (1..=32).chain([1, 33, 1, 3, 2]) {
        load(&mut a, i);
    }
    let mut pair = Pair::new(a, 33, false);
    assert_eq!(pair.run(32 * 5), 32);
    for (i, misses) in [(1, 0), (33, 1), (1, 0), (3, 0), (2, 1)] {
        assert_eq!(pair.run(5), misses, "ASID {i}");
        assert_eq!(pair.vm.state().x[5], i);
    }
}

#[test]
fn replacing_ttbr0_refreshes_the_same_way_and_unbanked_a1() {
    for a1 in [false, true] {
        let mut a = Asm::new();
        load(&mut a, 1);
        for i in [1, 2, 1] {
            // PAN transitions flush the interpreter translations while preserving
            // the PAN=0 FastTLB bank. TLBI here would hide a stale native hit.
            a.emit(0xd500_419f);
            a.emit(0xd500_409f);
            switch(&mut a, if a1 { i as u16 } else { 1 }, i);
            a.emit(LOAD);
        }
        let mut pair = Pair::new(a, 2, a1);
        assert_eq!(pair.run(5), 1);
        assert_eq!(
            pair.run(7),
            0,
            "PAN round-trip alone retains the fast entry"
        );
        for i in [2, 1] {
            assert_eq!(pair.run(7), 1);
            assert_eq!(pair.vm.state().x[5], i);
        }
    }
}

#[test]
fn targeted_tlbi_remaps_inactive_ways_without_flushing_neighbors() {
    const N: u64 = 20;
    const TARGET: u64 = 17;
    let sweep = |a: &mut Asm| {
        for i in 1..=N {
            // Overwrite the target's hint before invalidating the inactive way.
            let asid = if i == N { TARGET + 64 } else { i };
            switch(a, asid as u16, i);
            a.emit(LOAD);
        }
    };
    for (op, asid, page) in [
        (0xd508_8742, TARGET, 0),        // ASIDE1 X2
        (0xd508_8722, TARGET, VA >> 12), // VAE1 X2
        (0xd508_8762, 0, VA >> 12),      // VAAE1 X2
    ] {
        let all = asid == 0;
        let mut a = Asm::new();
        sweep(&mut a);
        a.movz64(2, page as u16, 0);
        a.movk64(2, asid as u16, 48);
        a.emit(op);
        sweep(&mut a);
        let mut pair = Pair::new(a, N + 1, false);
        assert_eq!(pair.run(5 * N), N);
        for i in 1..=N {
            if all || i == TARGET {
                for m in [pair.vm.platform(), pair.jit.platform()] {
                    put(m, leaf(i), data(N + 1) | 0xf03);
                }
            }
        }
        pair.run(3);
        assert_eq!(pair.vm.stats().tlb_invalidations, if all { N } else { 1 });
        for i in 1..=N {
            let remapped = all || i == TARGET;
            assert_eq!(pair.run(5), u64::from(remapped), "op={op:x}, ASID {i}");
            assert_eq!(pair.vm.state().x[5], if remapped { N + 1 } else { i });
        }
    }
}

#[test]
fn aside1_finds_the_untagged_a1_context() {
    let mut a = Asm::new();
    load(&mut a, 1);
    a.emit(0xd508_875f); // ASIDE1 XZR, ASID zero comes from TTBR1.
    a.emit(LOAD);
    let mut pair = Pair::new(a, 2, true);
    assert_eq!(pair.run(5), 1);
    for m in [pair.vm.platform(), pair.jit.platform()] {
        put(m, leaf(1), data(2) | 0xf03);
    }
    assert_eq!(pair.run(2), 1);
    assert_eq!(pair.jit.state().x[5], 2);
}

#[test]
fn publishing_code_strips_inactive_writable_aliases_before_self_modification() {
    for target in [1, 17] {
        let mut a = Asm::new();
        for i in 1..=20 {
            switch(&mut a, i, i.into());
            a.str32(12, 11, 0);
        }
        a.emit(BLR9); // Publish the shared PA through its global TTBR1 alias.
        switch(&mut a, target, target.into());
        a.str32(13, 11, 0);
        a.emit(BLR9);
        let mut pair = Pair::new(a, 20, false);
        assert_eq!(pair.run(100), 20);
        pair.run(3);
        assert_eq!(pair.jit.state().x[0], 1);
        let before = pair.jit.stats();
        assert_eq!(pair.run(5), 1);
        assert_eq!(read_u32(pair.jit.platform().memory(), SHARED), ADD7);
        assert_eq!(pair.jit.stats().cache_flushes, before.cache_flushes + 1);
        pair.run(3);
        assert_eq!(pair.jit.state().x[0], 8);
    }
}
