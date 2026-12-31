use super::*;
use crate::common::{ENTRY_PA, RAM_BASE, TEST_RAM_MIB, build_machine, write_words};
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};

fn mapped(words: &[u32]) -> (Bus, CpuState) {
    let mut bus = Bus::new(0x9000);
    let mut s = cpu();
    s.sys.sctlr_el1 = 1;
    s.sys.tcr_el1 = (2 << 30) | (25 << 16) | 25;
    s.sys.ttbr0_el1 = 0x1000;
    s.sys.ttbr1_el1 = 0x4000;
    s.sys.mair_el1 = 255;
    for (off, val) in [
        (0x1000, 0x2003),
        (0x2000, 0x3003),
        (0x3000, 0x7483),
        (0x3008, 0x8443),
        (0x4000, 0x5003),
        (0x5000, 0x6003),
        (0x6008, 0x8443),
        (0x8000, 77),
    ] {
        put_data(&mut bus, off, val);
    }
    s.x[1] = 0x1000;
    code(&mut bus, 0x7000, words);
    (bus, s)
}

const PAN_ON: u32 = 0xd500419f;
const PAN_OFF: u32 = 0xd500409f;
const MRS_PAN: u32 = 0xd5384260;
const LDR: u32 = 0xf9400020;
const STR: u32 = 0xf9000020;

#[test]
fn toggling_pan_flushes_hot_native_permissions_and_ldtr_sttr_use_el0() {
    for access in [LDR, STR] {
        let words = [
            LDR,
            LDR,
            PAN_ON,
            MRS_PAN | 2,
            0xf8400823,
            0xf8000823,
            access,
        ];
        let (bus, s) = mapped(&words);
        let (r, _, stats) = compare(bus, s, NullCompat, words.len() as u64);
        assert!(stats.fast_hits > 0);
        assert_eq!(r.x[2], 1 << 22);
        assert_eq!(r.x[3], 77);
        assert_eq!(r.sys.esr_el1 >> 26, 0x25);
        assert_eq!(r.sys.esr_el1 & 127, if access == STR { 79 } else { 15 });
        assert_eq!(r.sys.elr_el1, 24);
        assert_ne!(r.sys.spsr_el1 & (1 << 22), 0);
    }
    let (bus, s) = mapped(&[PAN_ON, PAN_OFF, LDR]);
    assert_eq!(compare(bus, s, NullCompat, 3).0.x[0], 77);
}

#[test]
fn pan_exception_entry_restore_and_replacement() {
    for span in [0, 1 << 23] {
        let mut s = cpu();
        s.sys.sctlr_el1 |= span;
        let mut bus = Bus::new(8192);
        code(&mut bus, 0, &[0xd4000001, MRS_PAN | 1]);
        code(&mut bus, 0x200, &[MRS_PAN, PAN_ON, 0xd69f03e0]);
        let r = compare(bus, s, NullCompat, 5).0;
        assert_eq!(r.x[0], u64::from(span == 0) << 22);
        assert_eq!(r.x[1], 0);
        assert_eq!(r.sys.spsr_el1 & (1 << 22), 0);
    }
    let mut bus = Bus::new(8192);
    code(&mut bus, 0, &[0xd5184261, MRS_PAN]);
    let mut s = cpu();
    s.x[1] = 1 << 22;
    let mut vm =
        Interpreter::new(default_macos_config(), TranslationMode::Uncached, bus, 0).unwrap();
    vm.replace_state(s.clone()).unwrap();
    vm.run(2).unwrap();
    assert_eq!(vm.state().x[0], 1 << 22);
    s.pc = 4;
    vm.replace_state(s).unwrap();
    vm.step().unwrap();
    assert_eq!(vm.state().x[0], 0);
}

#[test]
fn at_checks_pan_selectively_and_hpd_is_half_specific() {
    for op in [
        0xd5087801, 0xd5087821, 0xd5087841, 0xd5087861, 0xd5087881, 0xd50878a1, 0xd5087901,
        0xd5087921,
    ] {
        let (bus, s) = mapped(&[PAN_ON, op]);
        let r = compare(bus, s, NullCompat, 2).0;
        assert_eq!(r.pc, 8);
        assert_eq!(r.system_state.par_el1 & 1, u64::from(op >= 0xd5087881));
    }
    for upper in [false, true] {
        for hpd in [41, 42] {
            let (mut bus, mut s) = mapped(&[STR]);
            if upper {
                s.x[1] |= 0xffff_ff80_0000_0000;
                put_data(&mut bus, 0x4000, 0x5003 | (1 << 62));
            } else {
                put_data(&mut bus, 0x1000, 0x2003 | (1 << 62));
            }
            s.sys.tcr_el1 |= 1 << hpd;
            let r = compare(bus, s, NullCompat, 1).0;
            assert_eq!(r.pc == 4, upper == (hpd == 42));
        }
    }
}

#[test]
fn cache_privilege_and_raz_wi() {
    let mut s = cpu();
    s.x[0] = u64::MAX;
    let ops = [0xd5087640, 0xd5087a40, 0xd5087e40];
    assert_eq!(run(&ops, s.clone(), NullCompat).pc, 12);
    assert_eq!(
        run(&[0xd50b7c20], s.clone(), NullCompat).sys.esr_el1 >> 26,
        0x25
    );
    for id in [
        0xdce0, 0xdce1, 0xdce2, 0xdce3, 0xdcf3, 0xdce5, 0xdce6, 0xdce7, 0xdce8, 0xdcf0, 0xc4f1,
        0xc4f2, 0x83c6, 0x83ce, 0x83f6, 0x8010, 0x9808, 0xc018, 0xc019, 0xc01a, 0xc807,
    ] {
        let msr = 0xd5000000 | (id << 5);
        let r = run(&[msr, msr | (1 << 21)], s.clone(), NullCompat);
        assert_eq!((r.pc, r.x[0]), (8, 0), "{id:x}");
    }
    s.pstate.el = 0;
    s.pstate.spsel = false;
    for op in ops
        .into_iter()
        .chain([PAN_ON, MRS_PAN, 0xd53b9c00, 0xd53078c0, 0xd69f0bff])
    {
        let r = run(&[op], s.clone(), NullCompat);
        assert_eq!((r.pc, r.sys.esr_el1 >> 26), (0x400, 0));
    }
}

#[test]
fn vmapple_ids_and_affinity() {
    let ids = [
        0xc028, 0xc030, 0xc031, 0xc038, 0xc039, 0xc020, 0xc021, 0xc03a, 0xc005,
    ];
    let words: Vec<_> = ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| 0xd5200000 | (id << 5) | i as u32)
        .collect();
    for p in POLICIES {
        let mut bus = Bus::new(8192);
        code(&mut bus, 0, &words);
        let mut vm = Interpreter::new_with_pauth(config(p), TranslationMode::SoftTlb, bus, 16)
            .unwrap()
            .with_cpu_profile(Arm64CpuProfile::Vmapple);
        let machine = build_machine(TEST_RAM_MIB, 17);
        machine
            .tlbi_broadcast_hub()
            .set_cpu_profile(Arm64CpuProfile::Vmapple)
            .unwrap();
        write_words(machine.memory(), ENTRY_PA, &words);
        let mut jit = Tier1JitEngine::with_arena(config(p), machine, 16, 65536).unwrap();
        let mut s = cpu();
        s.pc = ENTRY_PA;
        jit.replace_state(s).unwrap();
        let n = words.len() as u64;
        assert_eq!(vm.run(n).unwrap(), jit.run(n).unwrap());
        let isar1 = if p == FullQarma5 {
            0x1001200011
        } else {
            0x1010200101
        };
        assert_eq!(
            &vm.state().x[..9],
            &[
                0xf000000006,
                0x211120,
                isar1,
                0x0f100022,
                0x201000,
                0x01110011,
                0,
                0,
                0x80000100
            ]
        );
        assert_eq!(vm.state().x, jit.state().x);
    }
    assert_eq!(run(&words, cpu(), NullCompat).x[8], 0x80000100);
}

#[test]
fn secondary_inherits_all_five_keys_before_wakeup() {
    for kind in [SmpEngineKind::Interpreter, SmpEngineKind::Jit] {
        for (op, id) in [(0xd4000002, 0xc4000003), (0xd4000003, 0x84000003)] {
            let m = build_machine(TEST_RAM_MIB, 2);
            let mut s = m.initial_cpu_state();
            s.keys = cpu().keys;
            s.keys.ia |= 0xabcd << 64;
            s.x[0] = id;
            s.x[1] = 1;
            s.x[2] = RAM_BASE + 0x4000;
            s.x[3] = 0x84000008;
            write_words(m.memory(), ENTRY_PA, &[op, 0x14000000]);
            write_words(m.memory(), s.x[2], &[0xd4000002]);
            let result = Arm64SmpRunner::new(&m, kind)
                .run(s.clone(), 2_000_000)
                .unwrap();
            let ap = &result.vcpus[1];
            assert!(ap.started);
            assert_eq!(ap.reason, ExitReason::SystemOff);
            assert_eq!(ap.state.keys, s.keys);
        }
    }
}

struct Pending<P>(P);
use fyrun_types::{BusAccessResult, Gpa, VmmError};
impl<P: Platform> Platform for Pending<P> {
    fn pending_irq(&mut self, _: u16) -> Result<Option<u32>, VmmError> {
        Ok(Some(32))
    }
    fn read(&mut self, pa: Gpa, data: &mut [u8]) -> Result<BusAccessResult, VmmError> {
        self.0.read(pa, data)
    }
    fn write(&mut self, pa: Gpa, data: &[u8]) -> Result<BusAccessResult, VmmError> {
        self.0.write(pa, data)
    }
}
impl JitPlatform for Pending<LeaseBus> {
    fn ram(&self) -> Option<Ram<'_>> {
        self.0.ram()
    }
}
#[test]
fn irq_saves_pan_and_applies_span() {
    for (initial, span) in [(false, false), (false, true), (true, true)] {
        let mut bus = Bus::new(8192);
        code(
            &mut bus,
            0,
            &[if initial { PAN_ON } else { PAN_OFF }, 0xd50342ff],
        );
        code(&mut bus, 0x280, &[MRS_PAN]);
        let mut s = cpu();
        s.sys.sctlr_el1 |= u64::from(span) << 23;
        let cfg = default_macos_config();
        let mut jit =
            Tier1JitEngine::with_arena(cfg, Pending(LeaseBus::from_bus(&bus)), 0, 65536).unwrap();
        let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, Pending(bus), 0).unwrap();
        jit.replace_state(s.clone()).unwrap();
        vm.replace_state(s).unwrap();
        assert_eq!(vm.run(4).unwrap(), jit.run(4).unwrap());
        assert_eq!(vm.state(), jit.state());
        let r = vm.state();
        assert_eq!(r.pc, 0x284);
        assert_eq!(r.sys.spsr_el1 & (1 << 22), u64::from(initial) << 22);
        assert_eq!(r.x[0], u64::from(initial || !span) << 22);
    }
}

#[test]
fn fetch_refills_cannot_grant_data_permissions_or_relax_wxn() {
    let (mut bus, mut s) = mapped(&[PAN_ON, LDR]);
    s.x[1] = 0;
    // User read-only code permits fetch but PAN must still deny the following LDR.
    put_data(&mut bus, 0x3000, 0x74c3);
    let r = compare(bus, s, NullCompat, 2).0;
    assert_eq!((r.sys.esr_el1 >> 26, r.sys.elr_el1), (0x25, 4));
    let (mut bus, mut s) = mapped(&[PAN_ON, 0x140003ff]);
    s.sys.sctlr_el1 |= 1 << 19;
    put_data(&mut bus, 0x3008, 0x8403);
    let r = compare(bus, s, NullCompat, 3).0;
    assert_eq!((r.sys.esr_el1 >> 26, r.sys.far_el1), (0x21, 4096));
}

#[test]
fn el0_debug_channel_trap_and_pmu_enable_probe() {
    let mut s = cpu();
    s.pstate.el = 0;
    s.pstate.spsel = false;
    s.x[0] = 1;
    s.x[1] = 2;
    let r = run(&[0xd5330100, 0xd53b9e01], s.clone(), NullCompat);
    assert_eq!((r.pc, r.x[0], r.x[1]), (8, 0, 0));
    s.system_state.mdscr_el1 = 1 << 12;
    assert_eq!(run(&[0xd5330100], s, NullCompat).sys.esr_el1 >> 26, 0x18);
}
