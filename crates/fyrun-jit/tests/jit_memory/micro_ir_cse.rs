#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{atomic::ExclusiveMonitor, *};
use fyrun_jit::*;
use fyrun_types::{BusAccessResult, Gpa, VmmError};
use std::sync::Arc;

const PAGE: u64 = 4096;
const DMB: u32 = 0xd503_3bbf;
const ADD: u32 = 0x9100_0401; // ADD X1,X0,#1
const BUMP: u32 = 0x9101_0273; // ADD X19,X19,#64

fn ldr(rt: u32, rn: u32, scaled: u32) -> u32 {
    0xf940_0000 | scaled << 10 | rn << 5 | rt
}

fn str_x(rt: u32, rn: u32, scaled: u32) -> u32 {
    ldr(rt, rn, scaled) & !(1 << 22)
}

fn put(b: &mut Bus, offset: usize, value: u64) {
    b.ram[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn image(words: &[u32]) -> (Bus, CpuState) {
    let mut ram = Bus::new(0x10000);
    for (dst, w) in ram.ram.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        dst.copy_from_slice(&w.to_le_bytes());
    }
    let mut cpu = CpuState {
        sp_el1: 3 * PAGE,
        ..Default::default()
    };
    cpu.x[19] = PAGE;
    cpu.x[20] = 2 * PAGE;
    cpu.pstate.nzcv = 9;
    for k in 1..=3 {
        put(&mut ram, k * 4096, 37 + k as u64);
    }
    (ram, cpu)
}

#[derive(Clone, Copy)]
enum Mode {
    Up,
    Lockfree,
    Reserved,
}

struct PlatformRam {
    ram: LeaseBus,
    monitor: Arc<ExclusiveMonitor>,
    hub: Option<Arc<TlbiBroadcast>>,
}

impl PlatformRam {
    fn new(b: &Bus, mode: Mode) -> Self {
        let monitor = ExclusiveMonitor::shared(2);
        let hub = (!matches!(mode, Mode::Up)).then(TlbiBroadcast::shared);
        if let Some(sync) = &hub {
            // try_enter_fast_native requires a wake target even with no reservations.
            monitor.attach_tlbi(sync.clone());
        }
        if matches!(mode, Mode::Reserved) {
            monitor
                .record_with(1, PAGE + 8, 8, || Ok::<_, ()>(0))
                .unwrap()
                .unwrap();
        }
        Self {
            ram: LeaseBus::from_bus(b),
            monitor,
            hub,
        }
    }
}

impl Platform for PlatformRam {
    fn read(&mut self, addr: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.ram.read(addr, data)
    }
    fn write(&mut self, addr: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.ram.write(addr, data)
    }
    fn is_ram_pa(&self, addr: Gpa, len: usize) -> bool {
        self.ram.is_ram_pa(addr, len)
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        Some(&self.monitor)
    }
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        self.hub.as_ref()
    }
    fn is_smp(&self) -> bool {
        self.hub.is_some()
    }
}

impl JitPlatform for PlatformRam {
    fn ram(&self) -> Option<Ram<'_>> {
        self.ram.ram()
    }
}

// Separate backing and reservation monitors. Compare at every budget cut,
// including the cold prefix and the precise PC of a faulting store.
fn parity((b, cpu): (Bus, CpuState), mode: Mode, budgets: &[u64]) -> (CpuState, JitStats) {
    let cfg = default_macos_config();
    let bus = || PlatformRam::new(&b, mode);
    let mut vm = Interpreter::new_with_pauth(cfg, TranslationMode::SoftTlb, bus(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, bus(), 0, 65536).unwrap();
    vm.replace_state(cpu.clone()).unwrap();
    jit.replace_state(cpu).unwrap();
    let mut before = jit.stats();
    for &n in budgets {
        before = jit.stats();
        assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap());
        assert_eq!(vm.state(), jit.state());
        assert_eq!(vm.platform().ram.to_bytes(), jit.platform().ram.to_bytes());
        assert_eq!(
            vm.platform().monitor.excl_reservations(),
            jit.platform().monitor.excl_reservations()
        );
    }
    if matches!(mode, Mode::Reserved) {
        for monitor in [&jit.platform().monitor, &vm.platform().monitor] {
            assert!(
                !monitor
                    .try_store(1, PAGE + 8, 8, |_| Ok::<_, ()>(true))
                    .unwrap()
                    .unwrap()
            );
        }
    }
    let mut delta = jit.stats();
    delta.compiled_blocks -= before.compiled_blocks;
    delta.native_retired -= before.native_retired;
    delta.fast_hits -= before.fast_hits;
    delta.fast_misses -= before.fast_misses;
    delta.slow_steps -= before.slow_steps;
    (jit.state().clone(), delta)
}

#[test]
fn interleaved_stack_struct_and_peer_reservation() {
    let words = [
        ldr(31, 19, 0),
        ldr(31, 20, 0),
        ldr(31, 31, 0), // warm all three
        ldr(0, 19, 0),
        ADD,
        ldr(2, 20, 0),
        ldr(3, 31, 0),
        0xca02_0024, // EOR X4,X1,X2
        str_x(1, 19, 1),
        0xaa03_0085, // ORR X5,X4,X3
        str_x(5, 31, 2),
        0xd37f_f8a6, // LSL X6,X5,#1
        str_x(6, 20, 3),
        ldr(7, 31, 2),
        ldr(8, 19, 1),
        ldr(9, 20, 3),
    ];
    for mode in [Mode::Up, Mode::Lockfree, Mode::Reserved] {
        let (s, stats) = parity(image(&words), mode, &[3, words.len() as u64 - 3]);
        assert_eq!(&s.x[7..10], &[40, 39, 80]);
        if matches!(mode, Mode::Reserved) {
            assert_eq!(stats.fast_misses, 1); // peer's stripe forced the first store slow
        } else {
            assert_eq!((stats.fast_hits, stats.slow_steps), (9, 0));
        }
    }
}

fn normal_ram(code: &[u32], data_pte: u64) -> (Bus, CpuState) {
    let (mut b, mut s) = image(code);
    (s.sys.sctlr_el1, s.sys.mair_el1, s.sys.tcr_el1) = (1, 0xff, (2 << 32) | 25);
    s.sys.ttbr0_el1 = 0x4000;
    for (at, value) in [
        (0x4000, 0x5003),
        (0x5000, 0x6003),
        (0x6000, 0x703),
        (0x6008, data_pte),
    ] {
        put(&mut b, at, value);
    }
    (b, s)
}

#[test]
fn readonly_write_fault_follows_successful_load_and_alu() {
    let code = [ldr(31, 19, 0), ldr(0, 19, 0), ADD, str_x(1, 19, 1)];
    let (s, stats) = parity(normal_ram(&code, 0x1783), Mode::Up, &[1, 3]);
    assert_eq!((s.x[0], s.x[1]), (38, 39));
    assert_eq!((s.sys.elr_el1, s.sys.far_el1), (12, PAGE + 8));
    assert_eq!((s.sys.esr_el1 >> 26, s.sys.esr_el1 & 0x7f), (0x25, 0x4f));
    assert_eq!((stats.native_retired, stats.fast_hits), (2, 1)); // LDR and ADD
    assert_eq!((stats.fast_misses, stats.slow_steps), (1, 1)); // only the faulting STR
}

#[test]
fn cross_page_proof_restarts_at_first_load() {
    for cold in [false, true] {
        let mut code = vec![ldr(31, 19, 0)];
        if !cold {
            code.push(ldr(31, 20, 0));
        }
        let warmup = code.len() as u64;
        code.extend([ldr(0, 19, 0), ADD, ldr(2, 19, 1)]);
        let (mut b, mut s) = image(&code);
        s.x[19] = 2 * PAGE - 8;
        put(&mut b, s.x[19] as usize, 123);
        let (s, stats) = parity((b, s), Mode::Up, &[warmup, 3]);
        assert_eq!(&s.x[..3], &[123, 124, 39]);
        assert_eq!(s.pc, (warmup + 3) * 4);
        // FirstOnly retires the first LDR. Only a cold second page needs a slow refill.
        let misses = u64::from(cold);
        assert_eq!((stats.fast_misses, stats.slow_steps), (misses, misses));
        assert_eq!(
            (stats.native_retired, stats.fast_hits),
            (3 - misses, 2 - misses)
        );
        assert_eq!(stats.compiled_blocks, 2); // redispatch at ADD
    }
}

#[test]
fn adjacent_pair_inside_stacked_group_preserves_outer_scratch() {
    let mut code = vec![ldr(31, 19, 0), ldr(31, 20, 0), ldr(31, 31, 0)];
    code.extend([
        ldr(10, 19, 0),
        ldr(11, 20, 0),
        ldr(12, 20, 1),
        ldr(13, 19, 1),
    ]);
    // Keep five inputs live so the outer X19 group owns stack scratch.
    code.extend((1..=5).map(|r| 0x8b00_01ce | (r << 16))); // ADD X14,X14,Xr
    for crosses in [false, true] {
        let (mut b, mut s) = image(&code);
        if crosses {
            s.x[20] = 3 * PAGE - 8;
        }
        put(&mut b, s.x[20] as usize, 123);
        put(&mut b, s.x[20] as usize + 8, 456);
        put(&mut b, PAGE as usize + 8, 789);
        let (s, stats) = parity((b, s), Mode::Up, &[3, code.len() as u64 - 3]);
        assert_eq!(&s.x[10..14], &[38, 123, 456, 789]);
        assert_eq!((stats.fast_hits, stats.slow_steps), (4, 0));
        assert_eq!(stats.compiled_blocks, 1 + u64::from(crosses));
    }
}

#[test]
fn unaligned_normal_ram_groups_finish_in_one_native_block() {
    let code = [
        str_x(31, 20, 0),
        str_x(1, 19, 1),
        str_x(2, 19, 0),
        ldr(0, 19, 0),
        ADD,
        ldr(3, 19, 1),
    ];
    for mode in [Mode::Up, Mode::Lockfree] {
        let (ram, mut s) = normal_ram(&code, 0x1703);
        s.x[20] = PAGE;
        s.x[19] += 3;
        let (a, b) = (0x1234_5678_9abc_def0, 0xfedc_ba98_7654_3210);
        (s.x[1], s.x[2]) = (a, b);
        let (s, stats) = parity((ram, s), mode, &[1, 5]);
        assert_eq!(&s.x[..4], &[b, b + 1, b, a]);
        assert_eq!((stats.fast_misses, stats.slow_steps), (0, 0), "{stats:?}");
        assert_eq!((stats.native_retired, stats.fast_hits), (5, 4));
        assert_eq!(stats.compiled_blocks, 1); // no FirstOnly redispatch
    }
}

#[test]
fn straddling_first_load_faults_before_group_retirement() {
    let code = [ldr(31, 20, 0), ldr(0, 19, 0), ADD, ldr(2, 19, 1)];
    let (mut b, mut s) = normal_ram(&code, 0x1703);
    put(&mut b, 0x200, 0xd503_201f_d503_201f); // two NOPs at the exception vector
    s.x[20] = PAGE;
    s.x[19] = 2 * PAGE - 3;
    let (s, stats) = parity((b, s), Mode::Up, &[1, 3]);
    assert_eq!((s.sys.elr_el1, s.pc), (4, 0x208));
    assert_eq!((stats.native_retired, stats.fast_hits), (2, 0));
    assert_eq!((stats.fast_misses, stats.slow_steps), (1, 1));
}

#[test]
fn base_and_sp_changes_break_groups_and_barrier_rechecks() {
    let (mut b, s) = image(&[
        ldr(31, 19, 0),
        ldr(0, 19, 0),
        BUMP,
        ldr(1, 19, 0),
        DMB,
        ldr(2, 19, 1),
        ldr(3, 31, 0),
        0x9101_03ff,
        ldr(4, 31, 0), // ADD SP,SP,#64
    ]);
    put(&mut b, 4096 + 64, 91);
    put(&mut b, 4096 + 72, 92);
    put(&mut b, 3 * 4096 + 64, 93);
    let (s, _) = parity((b, s), Mode::Up, &[1, 8]);
    assert_eq!(&s.x[..5], &[38, 91, 92, 40, 93]);
}

#[test]
fn pressure_dirty_exits_and_live_flags_across_stack_scratch() {
    let mut code = vec![ldr(31, 19, 0)];
    for _ in 0..3 {
        code.push(BUMP);
        code.extend((0..9).map(|r| 0xd280_0000 | ((r + 1) << 5) | r));
    }
    code.extend([0xf100_0400, ldr(10, 19, 0), ldr(11, 20, 0), ldr(12, 19, 1)]);
    code.extend((0..9).map(|r| 0x8b00_01ad | (r << 16))); // ADD X13,X13,Xr
    code.push(0x9a1f_03ee); // ADC X14,XZR,XZR
    let (s, stats) = parity(image(&code), Mode::Up, &[1, code.len() as u64 - 1]);
    assert_eq!((s.x[13], s.x[14], s.x[19]), (44, 1, PAGE + 192));
    assert_eq!(stats.fast_misses, 1); // cold X20 exit inside stacked X19 group
    code.insert(1, ldr(31, 20, 0));
    let (s, stats) = parity(image(&code), Mode::Up, &[2, code.len() as u64 - 2]);
    assert_eq!((s.x[13], s.x[14], s.x[19]), (44, 1, PAGE + 192));
    assert_eq!((stats.fast_hits, stats.slow_steps), (3, 0));
}

#[test]
fn pinned_call_stack_across_direct_and_ibtc_edges() {
    for call in [0xd63f_0120, 0x9400_03f7] {
        // BLR X9 or BL from 36 to 4096
        let (mut b, mut s) = image(&[0xd100_43ff, 0x9100_0400, 0x1400_0006]);
        s.x[9] = PAGE;
        for (at, words) in [
            (32, &[str_x(0, 31, 0), call, 0x9100_43ff, 0x17ff_fff5][..]),
            (4096, &[ldr(0, 31, 0), 0x9100_0800, 0xd65f_03c0]),
        ] {
            for (i, w) in words.iter().enumerate() {
                let pos = at + 4 * i;
                b.ram[pos..pos + 4].copy_from_slice(&w.to_le_bytes());
            }
        }
        // Cold store, warm chains, then budget cuts inside successive blocks.
        let (s, stats) = parity((b, s), Mode::Up, &[100, 1, 2, 2, 3, 2, 1000]);
        assert_eq!((s.pc, s.x[0], s.sp_el1, s.x[30]), (0, 333, 3 * PAGE, 40));
        assert_eq!((stats.fast_hits, stats.slow_steps), (200, 0));
        assert!(stats.chained_transitions >= 300);
    }
}

#[test]
fn exclusive_helpers_observe_pinned_address_data_and_status() {
    let words = [
        ldr(31, 31, 0), // warm SP page
        0xc85f_7fe0,    // LDXR X0,[SP]
        0x9100_0400,    // ADD X0,X0,#1
        0xc803_7fe0,    // STXR W3,X0,[SP]
        0x9100_03e0,    // MOV X0,SP
        0xc85f_7c02,    // LDXR X2,[X0]
        0xc800_7fe2,    // STXR W0,X2,[SP]
        ADD,            // read returned status
    ];
    let (s, stats) = parity(image(&words), Mode::Up, &[1, 7]);
    assert_eq!(&s.x[..4], &[0, 1, 41, 0]);
    assert_eq!((stats.fast_hits, stats.slow_steps), (4, 0));
}

#[test]
fn pressure_boundary_and_full_width_nzcv_match_interpreter() {
    for extra in [0, 6] {
        let mut words = [0xf100_0400; 64];
        for (i, word) in words[..5].iter_mut().enumerate() {
            *word = 0xf100_07e1 + i as u32;
        }
        words[0] = 0xd282_0001; // MOV X1,#4096
        words[5] |= extra;
        words[6] = str_x(0, 1, 1); // Invalidate the peer reservation in Reserved mode.
        words[61] = 0x9a1f_03e1; // ADC observes NZCV
        words[62] = ADD;
        for mode in [Mode::Up, Mode::Lockfree, Mode::Reserved] {
            parity(image(&words), mode, &[64]);
            parity(image(&words), mode, &[5, 57, 2]);
        }
    }
}
