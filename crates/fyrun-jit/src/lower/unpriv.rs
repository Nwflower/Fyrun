//! Unit tests for unprivileged LDTR/STTR translation and EL0 bank isolation.

#[cfg(test)]
mod tests {
    use crate::{Tier1JitEngine, fast_traps::tests as traps};
    use fyrun_arm64::{CpuState, Interpreter, PauthPolicy, TranslationMode};
    use fyrun_machine_arm64::platform::{RAM_BASE, machine::Arm64VcpuPlatform};
    use fyrun_machine_arm64::{Arm64Machine, Arm64MachineConfig};
    use fyrun_types::{Gpa, GuestMemory, VmmError};

    mod uao;

    type Result<T = ()> = std::result::Result<T, VmmError>;
    type Jit = Tier1JitEngine<Arm64VcpuPlatform>;
    type Vm = Interpreter<Arm64VcpuPlatform>;
    const K: u64 = 0xffff_ff80_0000_0000;
    const U: u64 = 0x10000;
    const ROOT: u64 = RAM_BASE + 0x10000;
    const ALT: u64 = ROOT + 0x10000;
    const CODE: u64 = RAM_BASE + 0x40000;
    const DATA: u64 = CODE + 0x4000;
    const OTHER: u64 = DATA + 0x8000;
    const USER: u64 = 0xf43;
    const LD: u32 = 0xf840_0803; // LDTR X3, [X0]
    const ST: u32 = 0xf800_0802; // STTR X2, [X0]

    fn put(m: &Arm64Machine, pa: u64, val: u64) -> Result {
        m.memory().write_gpa(Gpa(pa), &val.to_le_bytes())
    }

    fn program(m: &Arm64Machine, pa: u64, words: &[u32]) -> Result {
        let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        m.memory().write_gpa(Gpa(pa), &bytes)
    }

    fn machine(lo: u8, hi: u8, cores: u16, words: &[u32]) -> Result<Arm64Machine> {
        let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 2 << 20).with_vcpus(cores))?;
        for (root, shift, data) in [(ROOT, lo, DATA), (ALT, lo, OTHER), (RAM_BASE, hi, DATA)] {
            let page = 1 << shift;
            let leaf = root + 0x8000;
            if shift == 12 {
                put(&m, root, (root + page) | 3)?;
                put(&m, root + page, leaf | 3)?;
            } else {
                put(&m, root, leaf | 3)?;
            }
            let pte = leaf + (U >> shift) * 8;
            put(
                &m,
                leaf,
                if root == RAM_BASE {
                    CODE | 0x703
                } else {
                    OTHER | USER
                },
            )?;
            for (i, desc) in [
                data | USER,
                OTHER | USER,
                DATA | 0x703,
                DATA | 0xfc3,
                DATA | 0xf47,
                DATA | 0xfc7,
                CODE | USER,
            ]
            .into_iter()
            .enumerate()
            {
                put(&m, pte + 8 * i as u64, desc)?;
            }
        }
        if hi == 12 {
            put(&m, RAM_BASE + 4088, (RAM_BASE + 0x3000) | 3)?;
            put(&m, RAM_BASE + 0x3ff8, (RAM_BASE + 0x4000) | 3)?;
            put(&m, RAM_BASE + 0x4ff8, DATA | USER)?;
        }
        program(&m, CODE, words)?;
        put(&m, DATA, 0x8123_4567_89ab_cdef)?;
        put(&m, OTHER, 0x1234_5678)?;
        Ok(m)
    }

    struct Pair {
        j: Jit,
        v: Vm,
        machines: [Arm64Machine; 2],
    }

    impl Pair {
        fn new(lo: u8, hi: u8, cores: u16, words: &[u32]) -> Result<Self> {
            let a = machine(lo, hi, cores, words)?;
            let b = machine(lo, hi, cores, words)?;
            let cfg = a.config().exec_config;
            let j = Jit::new(cfg, a.vcpu_platform(0)?, 0)?;
            let v = Vm::new(cfg, TranslationMode::SoftTlb, b.vcpu_platform(0)?, 0)?;
            let mut pair = Self {
                j,
                v,
                machines: [a, b],
            };
            let mut cpu = CpuState {
                pc: if hi == 12 { K } else { 0xffff_fff0_0000_0000 },
                pan: true,
                ..Default::default()
            };
            (cpu.x[0], cpu.x[2]) = (U, 0xabcd_ef01_89ab_cdef);
            let s = &mut cpu.sys;
            (s.ttbr0_el1, s.ttbr1_el1) = ((1 << 48) | ROOT, RAM_BASE);
            (s.sctlr_el1, s.mair_el1) = (1, 0xff);
            let lower = if lo == 12 { 25 } else { (2 << 14) | 28 };
            let upper = if hi == 12 {
                (2 << 30) | (25 << 16)
            } else {
                (1 << 30) | (28 << 16)
            };
            s.tcr_el1 = (3 << 37) | (2 << 32) | lower | upper;
            pair.start(cpu)?;
            Ok(pair)
        }

        fn simple(words: &[u32]) -> Result<Self> {
            Self::new(12, 12, 1, words)
        }

        fn start(&mut self, cpu: CpuState) -> Result {
            self.j.replace_state(cpu.clone())?;
            self.v.replace_state(cpu)
        }

        fn run(&mut self, n: u64) -> Result<(u64, u64)> {
            let before = self.j.stats();
            assert_eq!(self.j.run(n)?, self.v.run(n)?);
            assert_eq!(self.j.state(), self.v.state());
            let snapshot = |m: &Arm64Machine| -> Result<Vec<u8>> {
                let mut bytes = vec![0; 0x10000];
                m.memory().read_gpa(Gpa(CODE), &mut bytes)?;
                Ok(bytes)
            };
            assert!(snapshot(&self.machines[0])? == snapshot(&self.machines[1])?);
            let after = self.j.stats();
            Ok((
                after.slow_steps - before.slow_steps,
                after.fast_hits - before.fast_hits,
            ))
        }

        fn fault(&mut self, ec: u64, dfsc: u64) -> Result {
            assert_eq!(self.run(1)?, (1, 0));
            let esr = self.j.state().sys.esr_el1;
            assert_eq!((esr >> 26, esr & 63), (ec, dfsc));
            Ok(())
        }
    }

    #[test]
    fn pan_user_widths_sign_extension_offsets_zero_and_mixed_tbi() -> Result {
        let words = [
            LD,
            ST,
            LD,
            0x3840_0804,
            0x7840_0805,
            0xb840_0806,
            0x38c0_0807,
            0x3880_0808,
            0x78c0_0809,
            0x7880_080a,
            0xb880_080b,
            0x3801_0802,
            0x7801_8802,
            0xb81f_8802, // STTRB/H/W +16, +24, -8
            0xf800_081f,
            0xf840_081f,
            0xf840_080f, // STTR/LDTR XZR, LDTR X15
        ];
        for (lo, hi) in [(12, 12), (14, 14), (12, 14), (14, 12)] {
            let mut p = Pair::new(lo, hi, 1, &words)?;
            let initial = p.j.state().clone();
            let upper = (initial.pc & 0x00ff_ffff_ffff_ffff) | (0x5a << 56);
            for base in [0xab00_0000_0000_0000, upper] {
                for offset in [64, 65] {
                    let mut c = initial.clone();
                    c.x[0] = base + U + offset;
                    p.start(c)?;
                    assert_eq!(p.run(1)?, (1, 0));
                    let n = words.len() as u64 - 1;
                    assert_eq!(p.run(n)?, (0, n));
                    let x = &p.j.state().x;
                    assert_eq!((x[7], x[8], x[15]), (0xffff_ffef, !16, 0));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn warm_pan_isolation_permissions_and_uao() -> Result {
        for ordinary in [0xf940_0003, 0xf900_0002] {
            let mut p = Pair::simple(&[LD, ST, LD, ordinary])?;
            p.run(1)?;
            assert_eq!(p.run(2)?, (0, 2));
            p.fault(0x25, 15)?;
        }
        for op in [LD, ST] {
            let mut p = Pair::simple(&[op])?;
            let initial = p.j.state().clone();
            for (va, uao, pan) in [(U + 8192, false, false), (U, true, true)] {
                let mut c = initial.clone();
                (c.x[0], c.uao, c.pan) = (va, uao, pan);
                p.start(c)?;
                p.fault(0x25, 15)?;
            }
        }
        let mut p = Pair::simple(&[LD, ST])?;
        let mut c = p.j.state().clone();
        c.x[0] = U + 3 * 4096;
        p.start(c)?;
        p.run(1)?;
        p.fault(0x25, 15)?;
        let mut p = Pair::simple(&[0xd500_417f, LD, ST, LD, 0xd500_407f, LD])?;
        let mut c = p.j.state().clone();
        (c.pan, c.x[0]) = (false, U + 8192);
        p.start(c)?;
        p.run(2)?;
        assert_eq!(p.run(2)?, (0, 2));
        p.run(1)?;
        p.fault(0x25, 15)
    }

    #[test]
    fn crossing_wrap_alignment_device_priority_and_sp() -> Result {
        for op in [LD, ST] {
            let mut p = Pair::simple(&[LD | 0x20, op])?;
            let initial = p.j.state().clone();
            for base in [U, !4095] {
                let mut c = initial.clone();
                (c.x[1], c.x[0]) = (base, base + 4093);
                p.start(c)?;
                p.run(1)?;
                assert_eq!(p.run(1)?, (1, 0));
                assert_eq!(p.j.state().pc, K + 8);
            }
            for (sctlr, va) in [(3, U), (0, DATA), (1, U + 16384), (1, U + 20480)] {
                let mut c = initial.clone();
                c.sys.sctlr_el1 = sctlr;
                if sctlr == 0 {
                    c.pc = CODE;
                }
                (c.x[1], c.x[0]) = (va, va + 1);
                p.start(c)?;
                p.run(1)?;
                p.fault(0x25, 0x21)?;
            }
            let mut p = Pair::simple(&[LD, op | 0x3e0])?;
            let mut c = p.j.state().clone();
            (c.sys.sctlr_el1, c.sp_el1) = (9, U + 4);
            p.start(c)?;
            p.run(1)?;
            p.fault(0x26, 0)?;
        }
        Ok(())
    }

    #[test]
    fn warm_ttbr_pan_and_syscall_transitions() -> Result {
        let words = [
            LD,
            0xd518_2001,
            LD + 1,
            0xd500_409f,
            LD + 2,
            0xd518_2006,
            0xd500_419f,
            LD + 4,
            0x17ff_fff8,
        ];
        let mut p = Pair::simple(&words)?;
        let mut c = p.j.state().clone();
        (c.x[1], c.x[6]) = ((2 << 48) | ALT, c.sys.ttbr0_el1);
        p.start(c)?;
        p.run(36)?;
        assert_eq!(p.run(90)?, (0, 40));
        let x = &p.j.state().x;
        assert_eq!((x[3], x[4]), (0x8123_4567_89ab_cdef, 0x1234_5678));
        assert_eq!((x[5], x[7]), (x[4], x[3]));

        let (m, mut s) = traps::setup(&[LD, 0xd400_0001, 0x17ff_fffe], &[LD, 0xd69f_03e0])?;
        (s.x[0], s.uao) = (0x5000, true);
        let (mut j, mut v) = traps::pair(&m, s, PauthPolicy::FullQarma5)?;
        traps::check(&mut j, &mut v, 20)?;
        let hits = j.stats().fast_hits;
        assert_eq!(traps::check(&mut j, &mut v, 100)?, 0);
        assert_eq!(j.stats().fast_hits - hits, 40);
        Ok(())
    }

    #[test]
    fn targeted_tlbi_and_ttbr_reuse() -> Result {
        for tlbi in [0xd508_8721, 0xd508_8741] {
            let mut p = Pair::simple(&[LD, LD, tlbi, LD, LD])?;
            let mut c = p.j.state().clone();
            c.x[1] = (1 << 48) | (U >> 12);
            p.start(c)?;
            assert_eq!(p.run(2)?, (1, 1));
            for m in &p.machines {
                put(m, ROOT + 0x8080, OTHER | USER)?;
            }
            p.run(1)?;
            assert_eq!(p.run(2)?, (1, 1));
            assert_eq!(p.j.state().x[3], 0x1234_5678);
        }
        for a1 in [0, 1 << 22] {
            let mut p = Pair::simple(&[LD, 0xd518_2001, LD, LD])?;
            let mut c = p.j.state().clone();
            c.sys.tcr_el1 |= a1;
            c.x[1] = (1 << 48) | ALT;
            p.start(c)?;
            p.run(1)?;
            // Reusing an ASID requires retiring the old soft translation too.
            p.j.vm.invalidate_all();
            p.v.invalidate_all();
            p.run(1)?;
            assert_eq!(p.run(2)?, (1, 1));
            assert_eq!(p.j.state().x[3], 0x1234_5678);
        }
        Ok(())
    }

    #[test]
    fn cold_store_lru_eviction_and_mismatched_backing() -> Result {
        use crate::JitPlatform;
        let mut p = Pair::simple(&[ST, LD, 0xd518_2001, LD, 0x17ff_fffe])?;
        assert_eq!(p.run(2)?, (1, 1));
        let fast = &mut p.j.fast;
        let el0_ptr = fast.el0_tlb().entries_ptr();
        assert_eq!(fast.el0_entries_ptr(), el0_ptr);
        // The active bank switched its backing before EL0 caught up.
        let cpu = p.j.vm.state().clone();
        {
            let mut ram =
                p.v.platform()
                    .ram()
                    .ok_or(VmmError::Unsupported("test RAM"))?;
            fast.active_tlb_mut()
                .bind(&cpu, false, &mut ram, &mut p.j.stats);
            assert_ne!(fast.el0_entries_ptr(), el0_ptr);
        }
        for asid in (2..=crate::tlb::asid_banks::ASID_WAYS as u64 + 1).chain([1]) {
            let root = if asid == 1 { ROOT } else { ALT };
            let ttbr = (asid << 48) | root;
            (p.j.vm.native_entry().cpu.x[1], p.v.native_entry().cpu.x[1]) = (ttbr, ttbr);
            let misses = p.j.stats().fast_misses;
            p.run(3)?;
            assert_eq!(p.j.stats().fast_misses - misses, 1);
            assert_eq!(
                p.j.state().x[3],
                if asid == 1 { cpu.x[2] } else { 0x1234_5678 }
            );
        }
        Ok(())
    }

    #[test]
    fn el0_ignores_uao_and_uses_sa0() -> Result {
        for sa in [8, 16] {
            let (m, mut s) = traps::setup(&[LD, LD | 0x3e0, LD + 1], &[])?;
            (s.x[0], s.sp_el0, s.uao, s.sys.sctlr_el1) = (0x5000, 0x5008, true, 1 | sa);
            let (mut j, mut v) = traps::pair(&m, s, PauthPolicy::FullQarma5)?;
            traps::check(&mut j, &mut v, 1)?;
            if sa == 16 {
                assert_eq!(traps::check(&mut j, &mut v, 1)?, 1);
                assert_eq!(j.state().sys.esr_el1 >> 26, 0x26);
            } else {
                assert_eq!(traps::check(&mut j, &mut v, 2)?, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn sttr_code_alias_invalidates_compiled_page() -> Result {
        let mut p = Pair::simple(&[0x9100_04a5, LD, 0xb800_0802, 0xd503_3fdf, 0x17ff_fffc])?;
        let mut c = p.j.state().clone();
        (c.x[0], c.x[2]) = (U + 6 * 4096, 0x9100_1ca5);
        p.start(c)?;
        p.run(2)?;
        assert_eq!(p.run(1)?, (1, 0));
        p.run(3)?;
        assert_eq!(p.j.state().x[5], 8);
        Ok(())
    }

    #[test]
    fn publishing_code_revokes_warm_user_write_tag() -> Result {
        // Warm the writable EL0 alias first. Fetching through the kernel alias must
        // then revoke it before STTR can modify an already compiled instruction.
        let mut p = Pair::simple(&[LD, 0xd61f_0020])?;
        for m in &p.machines {
            program(
                m,
                DATA,
                &[0x9100_04a5, 0xb800_0802, 0xd503_3fdf, 0x17ff_fffd],
            )?;
        }
        let mut c = p.j.state().clone();
        (c.x[1], c.x[2]) = (K + U + 8192, 0x9100_1ca5);
        p.start(c)?;
        p.run(2)?;
        let i = p.j.layout().slot_base(U);
        assert_eq!(p.j.fast.el0_tlb().entry(i).wr_tag, U);
        p.run(1)?;
        assert_eq!(p.j.fast.el0_tlb().entry(i).wr_tag, u64::MAX);
        assert_eq!(p.run(1)?, (1, 0));
        p.run(3)?;
        assert_eq!(p.j.state().x[5], 8);
        Ok(())
    }

    // Reuse the independent JIT/interpreter memories and both translation
    // regimes. X10, X11 and X12 name different pages in the same FastTLB set.
    fn colliding_pages(lo: u8, hi: u8, upper: bool, words: &[u32]) -> Result<Pair> {
        let mut p = Pair::new(lo, hi, 1, words)?;
        let mut cpu = p.j.state().clone();
        let (root, base, shift) = if upper {
            (RAM_BASE, cpu.pc, hi)
        } else {
            (ROOT, 0, lo)
        };
        cpu.pan = false;
        cpu.sys.cpacr_el1 = 3 << 20;
        cpu.x[2] = 1;
        cpu.x[5] = 11; // First CAS succeeds after LDADD.
        for (i, pa) in [DATA, OTHER, OTHER + 0x4000].into_iter().enumerate() {
            let offset = U + ((i as u64 * 512) << shift);
            cpu.x[10 + i] = base + offset;
            for m in &p.machines {
                let leaf = if shift == 12 {
                    let leaf = root + 0x8000 + i as u64 * 4096;
                    put(m, root + 4096 + 8 * i as u64, leaf | 3)?;
                    leaf + (U >> shift) * 8
                } else {
                    root + 0x8000 + (offset >> shift) * 8
                };
                put(m, leaf, pa | USER)?;
                put(m, pa, 10 + i as u64)?;
            }
        }
        p.start(cpu)?;
        let l = p.j.layout();
        assert_eq!(l.mask, 511);
        assert_eq!(
            l.set_index(p.j.state().x[10]),
            l.set_index(p.j.state().x[11])
        );
        Ok(p)
    }

    #[test]
    fn alternating_collisions_stay_native_in_both_banks() -> Result {
        for (lo, hi, upper) in [
            (12, 12, false),
            (14, 14, false),
            (12, 14, false),
            (14, 12, false),
            (12, 14, true),
            (14, 12, true),
        ] {
            for el0 in [false, true] {
                // Warm each bank independently. One loop iteration visits
                // both ways for every operation, including the pair tail.
                let mut words = if el0 {
                    // LDTR X3,[X10] / X4,[X11], then STTR swaps them.
                    vec![0xf840_0943, 0xf840_0964, 0xf800_0944, 0xf800_0963]
                } else {
                    let mut words = Vec::new();
                    for op in [
                        0xf940_0003, // LDR X3
                        0xf900_0403, // STR X3, [Xn,#8]
                        0xad40_0400, // LDP Q0,Q1
                        0xad01_0400, // STP Q0,Q1, [Xn,#32]
                        0xf822_0004, // LDADD X2,X4
                        0xc8a5_7c02, // CAS X5,X2
                    ] {
                        words.extend([op | 10 << 5, op | 11 << 5]);
                    }
                    words.extend([0xd50b_752a, 0xd50b_752b]); // IC IVAU X10 / X11
                    for r in [10, 11] {
                        words.push(0xc85f_fc06 | r << 5); // LDAXR X6
                        words.push(0xc807_fc06 | r << 5); // STLXR W7,X6
                    }
                    words
                };
                words.push(0x1400_0000 | (0u32.wrapping_sub(words.len() as u32) & 0x03ff_ffff));
                let mut p = colliding_pages(lo, hi, upper, &words)?;
                assert_eq!(p.run(2)?.0, 2);
                let warm = p.j.stats();
                assert_eq!(warm.fast_misses, 2);
                assert_eq!(
                    p.run(500 * words.len() as u64)?.0,
                    0,
                    "{lo}/{hi} upper={upper} el0={el0}"
                );
                assert_eq!(p.j.stats().fast_misses, warm.fast_misses);
                assert_eq!(p.j.state().x[7], 0);
            }
        }
        Ok(())
    }

    #[test]
    fn store_upgrade_promotes_once_then_third_page_evicts_the_other_way() -> Result {
        use crate::tlb::{READ, Slot};
        let mut p = colliding_pages(
            12,
            12,
            false,
            &[
                0xf940_0143,
                0xf940_0164, // load A and B
                0xf900_0142,
                0xf940_0185, // upgrade A, load C
                0xf940_0146,
                0xf940_0167, // A hits, B misses
            ],
        )?;
        let l = p.j.layout();
        let [a, b, c] = std::array::from_fn(|i| p.j.state().x[10 + i]);
        let tags = |p: &Pair| {
            let bank = p.j.fast.active_tlb();
            let first = l.slot_base(a);
            [bank.entry(first).rd_tag, bank.entry(first + 1).rd_tag]
        };
        assert_eq!(p.run(1)?.0, 1);
        // Model a read-only fast tag over writable guest RAM.
        assert!(p.j.fast.active_tlb_mut().install(
            l,
            Slot {
                tag: a,
                mask: !4095,
                pa: DATA,
                flags: READ,
                asid: 1,
            }
        ));
        assert_eq!(p.run(1)?.0, 1);
        assert_eq!(tags(&p), [b, a]);
        assert_eq!(p.run(1)?.0, 1);
        assert_eq!(tags(&p), [a, b]);
        assert_eq!(p.j.fast.active_tlb().entry(l.slot_base(a)).wr_tag, a);
        assert_eq!(p.run(1)?.0, 1);
        assert_eq!(tags(&p), [c, a]);
        assert_eq!(p.run(1)?.0, 0);
        assert_eq!(tags(&p), [c, a]);
        assert_eq!(p.run(1)?.0, 1);
        assert_eq!(tags(&p), [b, c]);
        assert_eq!(&p.j.state().x[3..8], &[10, 11, 12, 1, 11]);
        Ok(())
    }

    #[test]
    fn targeted_tlbi_removes_only_the_tagged_nonglobal_collision() -> Result {
        for tlbi in [0xd508_872d, 0xd508_874d] {
            // VAE1 / ASIDE1 X13
            let mut p = colliding_pages(
                12,
                14,
                false,
                &[0xf940_0143, 0xf940_0164, tlbi, 0xf940_0165, 0xf940_0146],
            )?;
            let mut c = p.j.state().clone();
            c.x[10] |= 0xab << 56;
            c.x[13] = (1 << 48) | if tlbi == 0xd508_872d { U >> 12 } else { 0 };
            p.start(c)?;
            let pte = ROOT + 0x8000 + 8 * (U >> 12);
            for m in &p.machines {
                put(m, pte + 4096, OTHER | (USER & !(1 << 11)))?; // B is global.
            }
            assert_eq!(p.run(2)?.0, 2);
            for m in &p.machines {
                put(m, pte, (OTHER + 0x4000) | USER)?;
            }
            p.run(1)?;
            assert_eq!(p.run(1)?.0, 0);
            assert_eq!(p.run(1)?.0, 1);
            assert_eq!(&p.j.state().x[3..7], &[10, 11, 11, 12]);
        }
        Ok(())
    }

    #[test]
    fn rejected_device_and_cross_page_loads_keep_colliding_ram_warm() -> Result {
        for device in [false, true] {
            // Load B, then rejected A, then B again.
            let mut p = colliding_pages(12, 12, false, &[0xf940_0164, 0xf940_0143, 0xf940_0165])?;
            let mut c = p.j.state().clone();
            if device {
                for m in &p.machines {
                    put(m, ROOT + 0x8000 + 8 * (U >> 12), DATA | USER | 4)?;
                }
            } else {
                c.x[10] += 4092;
            }
            p.start(c)?;
            assert_eq!(p.run(1)?.0, 1);
            assert_eq!(p.run(1)?.0, 1);
            assert_eq!(p.run(1)?.0, 0);
            assert_eq!((p.j.state().x[4], p.j.state().x[5]), (11, 11));
        }
        Ok(())
    }

    #[test]
    fn smp_lockfree_and_peer_reservations() -> Result {
        for offset in [64, 62] {
            let mut p = Pair::new(12, 12, 2, &[LD, ST, LD, ST | 0x20, ST])?;
            let mut c = p.j.state().clone();
            (c.x[0], c.x[1]) = (U + offset, U + 256);
            p.start(c.clone())?;
            p.run(1)?;
            assert_eq!(p.run(2)?, (0, 2));
            let [a, b] = &p.machines;
            for m in [a, b] {
                program(m, CODE + 0x100, &[0xc85f_7c04, 0xc805_7c02])?;
            }
            let cfg = a.config().exec_config;
            let mut j = Jit::new(cfg, a.vcpu_platform(1)?, 1)?;
            let mut v = Vm::new(cfg, TranslationMode::SoftTlb, b.vcpu_platform(1)?, 1)?;
            (c.pc, c.pan, c.x[0]) = (K + 0x100, false, U + 64);
            j.replace_state(c.clone())?;
            v.replace_state(c)?;
            assert_eq!(j.run(1)?, v.run(1)?);
            assert_eq!(j.state(), v.state());
            // A disjoint stripe hits. An overlapping reservation forces interpreter cleanup.
            assert_eq!(p.run(1)?, (0, 1));
            assert_eq!(p.run(1)?, (1, 0));
            assert_eq!(j.run(1)?, v.run(1)?);
            assert_eq!(j.state(), v.state());
            assert_eq!(j.state().x[5], 1);
        }
        Ok(())
    }
}
