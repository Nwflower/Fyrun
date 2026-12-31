#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::{Bus, LeaseBus};
use vmm_arm64_exec::{jit::*, *};

fn words(bus: &mut Bus, pc: usize, code: &[u32]) {
    for (out, word) in bus.ram[pc..].as_chunks_mut::<4>().0.iter_mut().zip(code) {
        out.copy_from_slice(&word.to_le_bytes());
    }
}

fn put(bus: &mut Bus, off: usize, n: u64) {
    bus.ram[off..off + 8].copy_from_slice(&n.to_le_bytes());
}

fn mapped(shift: u8) -> CpuState {
    let mut s = CpuState::default();
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25 | if shift == 14 { 2 << 14 } else { 0 };
    s.sys.ttbr0_el1 = (9 << 48) | 0x4000;
    s.sys.mair_el1 = 0xff00;
    s
}

// Same inner and outer instruction streams as E002/E003. Exclude boot, seed,
// cold refills and verification. This is a local diagnostic, not an oracle gate.
#[cfg(not(debug_assertions))]
#[test]
fn release_strided_loops() {
    use std::time::Instant;
    fn tsc() -> u64 {
        // SAFETY: User-mode RDTSC reads the x86-64 timestamp counter only.
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    let start = Instant::now();
    let ticks = tsc();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let hz = (tsc() - ticks) as f64 / start.elapsed().as_secs_f64();
    println!("non-quiet TSC Hz={hz:.0}");
    const SWEEPS: u64 = 20_000;
    for (name, shift, mmu) in [
        ("MemStrided4K", 12, false),
        ("MmuTlbWalk4K", 12, true),
        ("MemStrided16K", 14, false),
        ("MmuTlbWalk16K", 14, true),
    ] {
        let mut bus = Bus::new(0x600000);
        let mut s = if mmu {
            mapped(shift)
        } else {
            CpuState::default()
        };
        s.pc = 0x20000;
        s.x[10] = if mmu { 1 << 36 } else { 0x200000 };
        s.x[11] = SWEEPS * 6 + 1;
        s.x[15] = 1 << shift;
        if mmu {
            let root = 0x4000 + ((s.x[10] >> (3 * shift - 6)) as usize) * 8;
            put(&mut bus, 0x4000, 0x8003);
            put(&mut bus, 0x8000, 0xc003);
            put(
                &mut bus,
                0xc000 + ((s.pc >> shift) as usize) * 8,
                s.pc | 0x487,
            );
            put(&mut bus, root, 0x10003);
            put(&mut bus, 0x10000, 0x14003);
            for i in 0..256 {
                put(
                    &mut bus,
                    0x14000 + i * 8,
                    (0x200000 + ((i as u64) << shift)) | 0x407,
                );
            }
        }
        words(
            &mut bus,
            s.pc as usize,
            &[
                0xaa0a_03ec,
                0xd280_200d,
                0xf940_018e,
                0x9100_05ce,
                0xf900_018e,
                0x8b0f_018c,
                0xf100_05ad,
                0x54ff_ff61,
                0xf100_056b,
                0x54ff_fee1,
            ],
        );
        let mut jit =
            Tier1JitEngine::with_arena(default_macos_config(), LeaseBus::from_bus(&bus), 0, 65536)
                .unwrap();
        jit.replace_state(s).unwrap();
        let n = SWEEPS * 1540;
        assert_eq!(jit.run(n).unwrap().retired, n);
        let mut ms = [0.; 5];
        let before = jit.stats();
        for sample in &mut ms {
            let start = Instant::now();
            let result = jit.run(n).unwrap();
            *sample = start.elapsed().as_secs_f64() * 1e3;
            assert_eq!(result.retired, n);
        }
        ms.sort_by(f64::total_cmp);
        assert_eq!(jit.state().x[11], 1);
        assert_eq!(jit.state().x[14], SWEEPS * 6);
        println!(
            "{name} n={n} ms={ms:?} cpi={:.6} hits={} misses={}",
            ms[2] * hz / 1e3 / n as f64,
            jit.stats().fast_hits - before.fast_hits,
            jit.stats().fast_misses - before.fast_misses
        );
    }
}

use std::{cell::Cell, sync::Arc};
use vmm_arm64_exec::atomic::ExclusiveMonitor;
use vmm_contracts::{BusAccessResult, Gpa, VmmError};

const LDR: u32 = 0xf940_0020;
const STR: u32 = 0xf900_0020;
const ADD: u32 = 0x9100_0400;
const SUBS: u32 = 0xf100_0442;
const BNE: u32 = 0x54ff_ff81;
const HOLD: u32 = 0x1400_0000;
const LDXR: u32 = 0xc85f_7c20;
const STXR: u32 = 0xc803_7c22;

fn engine<P: JitPlatform>(p: P, id: u16, s: CpuState) -> Tier1JitEngine<P> {
    let mut jit = Tier1JitEngine::with_arena(default_macos_config(), p, id, 65536).unwrap();
    jit.replace_state(s).unwrap();
    jit
}

fn diff(b: Bus, s: CpuState, budget: u64) -> Tier1JitEngine<LeaseBus> {
    let mut jit = engine(LeaseBus::from_bus(&b), 0, s.clone());
    let mut vm = Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, b, 0).unwrap();
    vm.replace_state(s).unwrap();
    assert_eq!(vm.run(budget).unwrap(), jit.run(budget).unwrap());
    assert_eq!(vm.state(), jit.state());
    assert!(vm.platform().ram == jit.platform().to_bytes());
    jit
}

fn image(shift: u8, code: &[u32]) -> (Bus, CpuState) {
    let mut b = Bus::new(0x60000);
    let mut s = mapped(shift);
    s.pc = 0x20000;
    s.sys.vbar_el1 = s.pc;
    put(&mut b, 0x4000, 0x8003);
    put(&mut b, 0x8000, 0xc003);
    put(
        &mut b,
        0xc000 + ((s.pc >> shift) as usize) * 8,
        s.pc | 0x487,
    );
    put(&mut b, 0xc000, 0x407);
    put(&mut b, 0, 41);
    words(&mut b, 0x20000, code);
    words(&mut b, 0x20200, &[HOLD]);
    (b, s)
}

#[test]
fn zero_page_cold_hit_and_unmapped() {
    for mmu in [true, false] {
        let (b, mut s) = image(12, &[LDR, LDR, ADD, STR]);
        s.sys.sctlr_el1 = u64::from(mmu);
        let jit = diff(b, s, 4);
        assert_eq!(jit.state().x[0], 42);
        assert_eq!((jit.stats().fast_hits, jit.stats().fast_misses), (2, 1));
    }
    let (mut b, s) = image(12, &[LDR]);
    put(&mut b, 0xc000, 0);
    let jit = diff(b, s, 1);
    assert_eq!(jit.stats().fast_hits, 0);
    assert_eq!(jit.state().sys.elr_el1, 0x20000);
}

#[test]
fn same_va_new_asid_el_and_mmu() {
    // MSR TTBR0_EL1,X2 selects another non-global page under the same code.
    let (mut b, mut s) = image(12, &[LDR, LDR, 0xd518_2002, LDR, LDR]);
    put(&mut b, 0xc000, 0xc07);
    put(&mut b, 0x10000, 0x11003);
    put(&mut b, 0x11000, 0x12003);
    put(&mut b, 0x12100, 0x20487);
    put(&mut b, 0x12000, 0x30c07);
    put(&mut b, 0x30000, 91);
    s.x[2] = (17 << 48) | 0x10000;
    let jit = diff(b, s, 5);
    assert_eq!(jit.state().x[0], 91);
    assert_eq!(jit.stats().fast_misses, 2);

    // Disable translation with the same VA and code PA.
    let (mut b, s) = image(12, &[LDR, LDR, 0xd518_101f, LDR, LDR]);
    put(&mut b, 0xc000, 0x30407);
    put(&mut b, 0x30000, 91);
    let jit = diff(b, s, 5);
    assert_eq!(jit.state().x[0], 41);
    assert_eq!(jit.stats().fast_misses, 2);

    // ERET into an EL0 executable page. EL1-only data must fault at EL0.
    let (mut b, mut s) = image(12, &[LDR, LDR, 0xd69f_03e0]);
    s.sys.elr_el1 = 0x21000;
    s.sys.spsr_el1 = 0;
    put(&mut b, 0xc108, 0x214c7);
    words(&mut b, 0x21000, &[LDR]);
    let jit = diff(b, s, 4);
    assert_eq!(jit.state().sys.elr_el1, 0x21000);
    assert_eq!(jit.state().sys.esr_el1 >> 26, 0x24);
    assert_eq!(jit.stats().fast_hits, 1);
}

#[test]
fn readonly_rmw_fault_commits_load_and_alu_only() {
    // Warm before branching to the actual unrolled body at +8.
    let (mut b, mut s) = image(12, &[LDR, 0x1400_0001, LDR, ADD, STR, SUBS, BNE]);
    put(&mut b, 0xc000, 0x487);
    s.pstate.nzcv = 9;
    s.x[2] = 77;
    let jit = diff(b, s, 64);
    assert_eq!((jit.state().x[0], jit.state().x[2]), (42, 77));
    assert_eq!(jit.state().sys.elr_el1, 0x20010);
    assert_eq!(jit.state().sys.esr_el1 & 0xff, 79);
    assert_eq!(jit.state().sys.spsr_el1 >> 28 & 15, 9);
    assert_eq!(jit.stats().fast_hits, 1);
}

#[test]
fn next_copy_abort_captures_previous_subs() {
    for k in 1..=4 {
        let (b, mut s) = image(12, &[LDR, 0x1400_0001, LDR, ADD, 0x9100_2021, SUBS, BNE]);
        s.x[1] = 4096 - k * 8;
        s.x[2] = k - 1;
        // For k>1 use a nonzero counter throughout and overflow on copy k.
        s.x[2] += 1 << 63;
        s.pstate.nzcv = 4;
        let jit = diff(b, s, 64);
        assert_eq!(jit.state().sys.far_el1, 4096);
        assert_eq!(jit.state().sys.elr_el1, 0x20008);
        assert_eq!(jit.state().sys.spsr_el1 >> 28 & 15, 3);
        assert_eq!(jit.stats().fast_hits, k);
    }
}

#[test]
fn pair_unaligned_and_vector_boundary() {
    for op in [
        0xa940_0c22,
        0xa900_0c22,
        0x3dc0_0020,
        0x3d80_0020,
        0xf840_1020,
    ] {
        for mapped_next in [false, true] {
            let (mut b, mut s) = image(12, &[LDR, op]);
            s.x[1] = 0xff8;
            s.x[2] = 42;
            s.x[3] = 43;
            s.sys.cpacr_el1 = 3 << 20;
            s.v[0] = u128::MAX;
            if mapped_next {
                put(&mut b, 0xc008, 0x30407);
                put(&mut b, 0x30000, 92);
            }
            let jit = diff(b, s, 2);
            assert_eq!(jit.stats().fast_hits, 0);
            assert_eq!(jit.stats().fast_misses, 2);
        }
    }
}

#[test]
fn mixed_granules_tagged_upper_and_lower_subpages() {
    let (mut b, mut s) = image(14, &[LDR, 0xf958_0020, 0xf940_0043, 0xf940_0044, LDR]);
    s.sys.ttbr1_el1 = 0x10000;
    s.sys.tcr_el1 |= 1 << 38;
    s.x[2] = 0xabff_ff80_0000_1000;
    put(&mut b, 0x10000, 0x14003);
    put(&mut b, 0x14000, 0x18003);
    put(&mut b, 0x18008, 0x30407);
    put(&mut b, 0x30000, 77);
    put(&mut b, 0x3000, 71);
    let jit = diff(b, s, 5);
    assert_eq!((jit.state().x[0], jit.state().x[4]), (41, 77));
    assert_eq!(jit.stats().fast_hits, 3);
}

#[test]
fn up_native_reservation_and_code_write() {
    let mut b = Bus::new(8192);
    // Warm native exclusives, CLREX, LDXR, STR of the unchanged word, STXR.
    words(&mut b, 0, &[LDXR, 0xd503_3f5f, LDXR, STR, STXR]);
    let mut s = CpuState::default();
    s.x[1] = 4096;
    s.x[2] = 42;
    let jit = diff(b, s, 5);
    assert_eq!(jit.state().x[3], 1);
    assert_eq!(jit.stats().fast_hits, 1);

    let mut b = Bus::new(4096);
    words(
        &mut b,
        0,
        &[ADD, 0x1400_0001, LDR | 4, LDR | 4, STR | 2, 0x17ff_fffb],
    );
    let mut s = CpuState::default();
    s.x[2] = 0x1400_0001_9100_1c00;
    assert_eq!(diff(b, s, 7).state().x[0], 8);
}

#[derive(Clone)]
struct Banks {
    banks: [LeaseBus; 2],
    selected: Cell<usize>,
    flip: Cell<usize>,
    monitor: Arc<ExclusiveMonitor>,
    hub: Arc<TlbiBroadcast>,
    smp: bool,
}

impl Banks {
    fn new(mut b: Bus, smp: bool) -> Self {
        Self {
            banks: std::array::from_fn(|i| {
                put(&mut b, 4096, 41 + i as u64);
                LeaseBus::from_bus(&b)
            }),
            selected: Cell::new(0),
            flip: Cell::new(0),
            monitor: ExclusiveMonitor::shared(2),
            hub: TlbiBroadcast::shared(),
            smp,
        }
    }
}
impl Platform for Banks {
    fn read(&mut self, pa: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.banks[self.selected.get()].read(pa, data)
    }
    fn write(&mut self, pa: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.banks[self.selected.get()].write(pa, data)
    }
    fn is_ram_pa(&self, pa: Gpa, len: usize) -> bool {
        self.banks[self.selected.get()].is_ram_pa(pa, len)
    }
    fn exclusive_monitor(&self) -> Option<&Arc<ExclusiveMonitor>> {
        Some(&self.monitor)
    }
    fn tlbi_sync(&self) -> Option<&Arc<TlbiBroadcast>> {
        Some(&self.hub)
    }
    fn is_smp(&self) -> bool {
        self.smp
    }
}
impl JitPlatform for Banks {
    fn ram(&self) -> Option<Ram<'_>> {
        if self.flip.get() != 0 {
            self.flip.set(self.flip.get() - 1);
            if self.flip.get() == 0 {
                self.selected.set(1);
            }
        }
        self.banks[self.selected.get()].ram()
    }
}

#[test]
fn last_borrow_rebinds_host_delta_for_dispatch_and_probe() {
    for probe in [false, true] {
        let mut b = Bus::new(8192);
        words(&mut b, 0, &[LDR, 0x17ff_ffff]);
        let mut s = CpuState::default();
        s.x[1] = 4096;
        let mut jit = engine(Banks::new(b, false), 0, s);
        jit.run(4).unwrap();
        assert_eq!(jit.state().x[0], 41);
        let before = jit.stats();
        jit.platform().flip.set(if probe { 2 } else { 1 });
        if probe {
            assert_eq!(jit.run_one_block_checking_xmm(2).unwrap(), (2, true));
        } else {
            jit.run(2).unwrap();
        }
        assert_eq!(jit.state().x[0], 42);
        assert!(jit.stats().fast_invalidations > before.fast_invalidations);
    }
}

#[test]
fn smp_reused_store_invalidates_another_cpu() {
    let mut b = Bus::new(8192);
    words(&mut b, 0, &[LDXR, STXR]);
    words(
        &mut b,
        64,
        &[LDR, 0x1400_0001, LDR, ADD, STR, SUBS, BNE, HOLD],
    );
    let mut s = CpuState::default();
    s.x[1] = 4096;
    s.x[2] = 1;
    let bus = Banks::new(b, true);
    let mut a = engine(bus.clone(), 0, s.clone());
    let mut w = engine(bus, 1, CpuState { pc: 64, ..s });
    w.run(2).unwrap();
    a.run(1).unwrap();
    w.run(64).unwrap();
    assert_eq!(w.stats().fast_hits, 1);
    assert_eq!(w.stats().fast_misses, 2);
    assert_eq!(
        w.platform()
            .monitor
            .active_flag()
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    a.run(1).unwrap();
    assert_eq!(a.state().x[3], 1);
}

#[test]
fn native_loop_base_clobber() {
    // Keep the load result, redirect ADD to scratch, or overwrite the address itself.
    for (alu, store) in [
        (ADD, STR),
        (0x9100_0403, STR),
        (0x9100_0403, STR | 3),
        (0x9100_2021, STR),
    ] {
        let (b, mut s) = image(12, &[LDR, alu, store, SUBS, BNE, HOLD]);
        s.x[2] = 9;
        let jit = diff(b.clone(), s.clone(), 64);
        assert_eq!(jit.state().pstate.nzcv, 6);
        assert_eq!(jit.stats().fast_hits, 17);
        let mut shared = engine(Banks::new(b, true), 0, s);
        shared.run(64).unwrap();
        assert_eq!(shared.state(), jit.state());
        // Banks seeds a sentinel at 4096, outside the mapped data page.
        assert_eq!(
            &shared.platform().banks[0].to_bytes()[..4096],
            &jit.platform().to_bytes()[..4096]
        );
        assert!(shared.stats().fast_hits > 0);
    }
}

#[test]
fn w_subs_and_non_countdown_flags_on_second_copy_miss() {
    for (flags, value, expected) in [
        (0x7100_0442, 0x8000_0000, 3), // SUBS W2,W2,#1 overflows
        (0x7100_0442, 0, 8),           // unsigned borrow
        (0xea02_005f, 1, 0),           // ANDS XZR,X2,X2
    ] {
        let (b, mut s) = image(12, &[LDR, 0x1400_0001, LDR, ADD, 0x9100_2021, flags, BNE]);
        s.x[1] = 0xff8;
        s.x[2] = value;
        s.pstate.nzcv = 4;
        let jit = diff(b, s, 64);
        assert_eq!(jit.stats().fast_hits, 1);
        assert_eq!(jit.state().sys.spsr_el1 >> 28 & 15, expected);
    }
}

#[test]
fn polling_backedges_observe_a_changed_word() {
    for smp in [false, true] {
        for code in [
            &[LDR, 0xb4ff_ffe0][..],
            &[LDR, 0xd28c_01a3, 0xeb03_001f, 0x54ff_ffa1],
        ] {
            let mut b = Bus::new(8192);
            words(&mut b, 0, code);
            let mut s = CpuState::default();
            s.x[1] = 4096;
            let mut jit = engine(Banks::new(b.clone(), smp), 0, s.clone());
            let mut vm =
                Interpreter::new(default_macos_config(), TranslationMode::SoftTlb, b, 0).unwrap();
            vm.replace_state(s).unwrap();
            let n = code.len() as u64;
            for (value, budget) in [(0u64, n * 32), (0x600d, n)] {
                let bytes = value.to_le_bytes();
                for bus in [jit.platform_mut() as &mut dyn Platform, vm.platform_mut()] {
                    assert_eq!(
                        bus.write(Gpa(4096), &bytes).unwrap(),
                        BusAccessResult::Handled
                    );
                }
                assert_eq!(jit.run(budget).unwrap(), vm.run(budget).unwrap());
                assert_eq!(jit.state(), vm.state());
            }
            assert_eq!(jit.state().pc, n * 4);
            assert!(jit.stats().fast_hits > 0);
        }
    }
}
