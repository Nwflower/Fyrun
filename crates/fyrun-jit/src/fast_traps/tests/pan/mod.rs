use super::*;
use fyrun_arm64::AccessKind;
use fyrun_arm64::native::Tag;

const VA: u64 = 0x5000;
const LEAF: u64 = RAM_BASE + 6 * 4096 + 40;
const DATA: u64 = RAM_BASE + 11 * 4096;
const REMAPPED: u64 = RAM_BASE + 12 * 4096;
const USER_RW_NG: u64 = 0xf43;
const LDR: u32 = 0xf940_0020; // LDR X0, [X1]
const STR: u32 = 0xf900_0025; // STR X5, [X1]
const LDTR: u32 = 0xf840_0823; // LDTR X3, [X1]
const STTR: u32 = 0xf800_0822; // STTR X2, [X1]
const UAO1: u32 = 0xd500_417f;
const NOP: u32 = 0xd503_201f;
const ASID: u16 = 1;
const REGIMES: [u8; 3] = [Tag::EL0, Tag::EL1_PAN0, Tag::EL1_PAN1];

struct Engines {
    machines: [Arm64Machine; 3],
    jit: Jit,
    cached: Vm,
    walk: Vm,
}

impl Engines {
    fn new(user: &[u32], kernel: &[u32], abort_vector: &[u32]) -> Result<Self, VmmError> {
        let (a, mut state) = setup(user, kernel)?;
        let (b, _) = setup(user, kernel)?;
        let (c, _) = setup(user, kernel)?;
        let cfg = a.config().exec_config;
        let mut jit = Jit::new(cfg, a.vcpu_platform(0)?, 0)?;
        let mut cached = Vm::new(cfg, TranslationMode::SoftTlb, b.vcpu_platform(0)?, 0)?;
        let mut walk = Vm::new(cfg, TranslationMode::Uncached, c.vcpu_platform(0)?, 0)?;
        (state.x[1], state.x[2], state.x[5]) = (VA, 99, 123);
        state.x[6] = (u64::from(ASID) << 48) | (VA >> 12);
        jit.replace_state(state.clone())?;
        cached.replace_state(state.clone())?;
        walk.replace_state(state)?;
        let e = Self {
            machines: [a, b, c],
            jit,
            cached,
            walk,
        };
        e.write(DATA, &77u64.to_le_bytes())?;
        e.write(
            RAM_BASE + 3 * 4096 + 0x200,
            &abort_vector
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect::<Vec<_>>(),
        )?;
        Ok(e)
    }

    fn write(&self, pa: u64, bytes: &[u8]) -> Result<(), VmmError> {
        for machine in &self.machines {
            machine.memory().write_gpa(Gpa(pa), bytes)?;
        }
        Ok(())
    }

    fn run(&mut self, n: u64) -> Result<(), VmmError> {
        let expected = self.walk.run(n)?;
        assert_eq!(self.cached.run(n)?, expected);
        assert_eq!(self.jit.run(n)?, expected);
        assert_eq!(self.cached.state(), self.walk.state());
        assert_eq!(self.jit.state(), self.walk.state());
        Ok(())
    }

    fn assert_data(&self, expected: u64) -> Result<(), VmmError> {
        for machine in &self.machines {
            let mut bytes = [0; 8];
            machine.memory().read_gpa(Gpa(DATA), &mut bytes)?;
            assert_eq!(u64::from_le_bytes(bytes), expected);
        }
        Ok(())
    }

    fn assert_fault(&self, pc: u64, write: bool) {
        let state = self.cached.state();
        assert_eq!(state.sys.esr_el1, 0x9600_000f | (u64::from(write) << 6));
        assert_eq!((state.sys.far_el1, state.sys.elr_el1), (VA, pc));
        assert_eq!(state.pc, K + 0x200);
    }

    fn assert_cached_data(&self, base: Option<u64>) {
        for vm in [&self.cached, &self.jit.vm] {
            for regime in REGIMES {
                let tag = Tag {
                    page: VA,
                    shift: 12,
                    asid: ASID,
                    regime,
                };
                let mapping = vm.soft_tlb().unwrap().lookup(
                    tag,
                    AccessKind::Read,
                    &mut ExecutionStats::default(),
                );
                assert_eq!(mapping.map(|m| m.base), base, "regime {regime}");
                if let Some(mapping) = mapping {
                    let allowed = regime != Tag::EL1_PAN1;
                    assert_eq!((mapping.read, mapping.write), (allowed, allowed));
                }
            }
        }
    }

    fn warm_data_then_abort(abort_vector: &[u32]) -> Result<Self, VmmError> {
        let mut e = Self::new(&[LDR, SVC], &[PAN0, LDR, PAN1, LDR], abort_vector)?;
        e.run(6)?;
        e.assert_fault(K + 0x40c, false);
        e.assert_cached_data(Some(DATA));
        assert_eq!(e.cached.stats().tlb_invalidations, 0);
        assert_eq!(e.jit.vm.stats().tlb_invalidations, 0);
        Ok(e)
    }
}

#[test]
fn warm_svc_copy_and_eret_preserve_entries_and_pan_permissions() -> Result<(), VmmError> {
    for (fault, uao, write) in [
        (LDR, NOP, false),
        (STR, NOP, true),
        (LDTR, UAO1, false),
        (STTR + 3, UAO1, true), // STTR X5
    ] {
        let kernel = [
            LDTR,
            STTR,
            PAN0,
            LDR,
            STR,
            PAN1,
            0xb400_00e9, // CBZ X9, ERET
            uao,
            PAN0,
            LDTR,
            STTR,
            PAN1,
            fault,
            ERET,
        ];
        let mut e = Engines::new(&[LDR + 4, SVC, 0x17ff_fffe], &kernel, &[])?;
        e.run(2)?;
        assert!(e.cached.state().pan);
        assert_eq!(e.cached.state().pstate.el, 1);
        e.run(9 + 11 * 3)?;
        let (refills, slow) = (e.cached.stats().tlb_refills, e.jit.stats().slow_steps);
        e.run(11 * 16)?;
        assert_eq!(e.cached.stats().tlb_refills, refills);
        assert_eq!(e.jit.stats().slow_steps, slow);
        let state = e.cached.state();
        assert_eq!((state.pc, state.pstate.el, state.pan), (U, 0, false));
        assert_eq!((state.x[0], state.x[3], state.x[4]), (99, 123, 123));
        e.assert_data(123)?;

        for vm in [&mut e.cached, &mut e.jit.vm, &mut e.walk] {
            vm.native_entry().cpu.x[9] = 1;
        }
        e.run(15)?;
        e.assert_fault(K + 0x430, write);
        assert_eq!(e.cached.state().x[3], 123);
        e.assert_data(99)?;
        assert_eq!(e.cached.stats().tlb_invalidations, 0);
        assert_eq!(e.jit.vm.stats().tlb_invalidations, 0);
    }
    Ok(())
}

#[test]
fn tlbi_evicts_the_address_in_all_three_regimes() -> Result<(), VmmError> {
    for tlbi in [0xd508_8726, 0xd508_8746, 0xd508_871f] {
        // TLBI VAE1/ASIDE1, X6 and TLBI VMALLE1
        let mut e = Engines::warm_data_then_abort(&[tlbi, PAN0, LDR, LDTR])?;
        e.write(LEAF, &(REMAPPED | USER_RW_NG).to_le_bytes())?;
        e.write(REMAPPED, &88u64.to_le_bytes())?;
        e.run(1)?;
        e.assert_cached_data(None);
        if tlbi == 0xd508_8726 {
            assert_eq!(e.cached.stats().tlb_invalidations, 3);
            assert_eq!(e.jit.vm.stats().tlb_invalidations, 3);
        }
        e.run(3)?;
        assert_eq!((e.cached.state().x[0], e.cached.state().x[3]), (88, 88));
    }
    Ok(())
}

#[test]
fn mmu_register_writes_evict_all_three_regimes() -> Result<(), VmmError> {
    // MSR SCTLR_EL1/TCR_EL1/MAIR_EL1, X2
    for msr in [0xd518_1002, 0xd518_2042, 0xd518_a202] {
        let mut e = Engines::warm_data_then_abort(&[msr])?;
        if msr == 0xd518_1002 {
            for vm in [&mut e.cached, &mut e.jit.vm, &mut e.walk] {
                let cpu = vm.native_entry().cpu;
                cpu.x[2] = cpu.sys.sctlr_el1 | (1 << 19); // WXN changes cached execute permission.
            }
        }
        e.run(1)?;
        e.assert_cached_data(None);
    }
    Ok(())
}

#[test]
fn at_walks_past_warm_entries_and_applies_pan_only_to_rp_wp() -> Result<(), VmmError> {
    // S1E1R/W, S1E0R/W, S1E1RP/WP, all using X1.
    let ops = [
        0xd508_7801,
        0xd508_7821,
        0xd508_7841,
        0xd508_7861,
        0xd508_7881,
        0xd508_78a1,
    ];
    let vector = [ops.as_slice(), &[PAN0], &ops].concat();
    let mut e = Engines::warm_data_then_abort(&vector)?;
    e.write(LEAF, &(REMAPPED | USER_RW_NG).to_le_bytes())?;
    for pan in [true, false] {
        if !pan {
            e.run(1)?;
        }
        for (i, op) in ops.into_iter().enumerate() {
            e.run(1)?;
            let par = if pan && i >= 4 {
                0x1f
            } else {
                0xff00_0000_0000_0b80 | REMAPPED
            };
            assert_eq!(e.cached.state().system_state.par_el1, par, "AT {op:x}");
        }
    }
    e.assert_cached_data(Some(DATA));
    Ok(())
}
