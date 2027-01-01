use super::*;

const MSR_UAO: u32 = 0xd518_4280; // MSR UAO, X0
const UAO0: u32 = 0xd500_407f;
const UAO1: u32 = 0xd500_417f;

impl Pair {
    // Resume the same machines without replace_state flushing the warmed banks.
    fn resume(&mut self, pc: u64, x0: u64) {
        for cpu in [self.j.vm.native_entry().cpu, self.v.native_entry().cpu] {
            (cpu.pc, cpu.x[0]) = (pc, x0);
        }
    }
}

#[test]
fn unchanged_uao_keeps_both_asids_warm() -> Result {
    let check_loop = |p: &mut Pair, ttbr| -> Result {
        assert_eq!(p.j.state().sys.ttbr0_el1, ttbr);
        let entries = p.j.stats().native_entries;
        p.resume(K + 4, U);
        assert_eq!(p.run(120)?, (0, 80));
        // One entry into run, no redispatch for any of the 40 indirect branches.
        assert_eq!(p.j.stats().native_entries - entries, 1);
        Ok(())
    };
    let (first, second) = ((1 << 48) | ROOT, (2 << 48) | ALT);
    for write in [MSR_UAO, UAO0] {
        let mut p = Pair::simple(&[
            write,
            0xd61f_0120, // BR X9
            0xf940_0025, // LDR X5, [X1] (EL1 only)
            0xf900_0022, // STR X2, [X1]
            LD,
            ST,          // EL0 permissions despite PAN
            0xd61f_0140, // BR X10
            0xd518_2006, // MSR TTBR0_EL1, X6
            0xd518_2007, // MSR TTBR0_EL1, X7
            UAO1,
            UAO0,
        ])?;
        let mut c = p.j.state().clone();
        (c.x[1], c.x[6], c.x[7]) = (U + 8192, second, first);
        (c.x[9], c.x[10]) = (K + 8, K + 4);
        c.pc = K + 4;
        p.start(c)?;
        p.j.enable_telemetry();
        p.run(120)?;
        p.resume(K + 28, U);
        p.run(1)?;
        p.resume(K + 4, U);
        p.run(120)?;

        let before = p.j.stats();
        p.resume(K, U); // X0 has bit 23 clear.
        assert_eq!(p.run(1)?, (1, 0));
        assert!(!p.j.state().uao);
        check_loop(&mut p, second)?;
        p.resume(K + 32, U);
        p.run(1)?;
        check_loop(&mut p, first)?;

        // A real toggle in ASID 1 must also leave ASID 2's IBTC intact.
        p.resume(K + 36, U);
        assert_eq!(p.run(2)?, (2, 0));
        p.resume(K + 28, U);
        p.run(1)?;
        check_loop(&mut p, second)?;
        assert_eq!(p.j.stats().fast_invalidations, before.fast_invalidations);
        assert_eq!(p.j.stats().fast_misses, before.fast_misses);
    }
    Ok(())
}

#[test]
fn uao_toggles_reselect_warm_ldtr_sttr_permissions_under_pan() -> Result {
    let (user, private) = (U + 4096, U + 8192); // Different backing pages for STTR.
    for (set, clear) in [(MSR_UAO, UAO0), (UAO1, MSR_UAO)] {
        for op in [LD, ST] {
            let mut p = Pair::simple(&[
                0xd61f_0120, // BR X9 to the same LDTR/STTR in both modes
                op,
                0xd61f_0140, // BR X10 back to the start
                0xf940_0005, // LDR X5, [X0] to warm the EL1-only page
                set,
                clear,
            ])?;
            let mut c = p.j.state().clone();
            (c.x[0], c.x[9], c.x[10]) = (user, K + 4, K);
            p.start(c)?;
            p.j.enable_telemetry();
            p.run(120)?; // Warm FAST_EL0 and the UAO=0 indirect target.
            p.resume(K + 12, private);
            p.run(1)?;
            let invalidations = p.j.stats().fast_invalidations;
            let has_target = |p: &Pair| p.j.fast.active_ibtc().iter().any(|e| e.pc == K + 4);
            let fault = |p: &mut Pair, va| -> Result {
                p.resume(K, va);
                assert_eq!(p.run(2)?, (1, 0));
                let s = &p.j.state().sys;
                assert_eq!((s.elr_el1, s.far_el1), (K + 4, va));
                assert_eq!(s.esr_el1, 0x9600_000f | (u64::from(op == ST) << 6));
                Ok(())
            };
            fault(&mut p, private)?;
            assert!(has_target(&p));
            p.resume(K + 16, 1 << 23);
            assert_eq!(p.run(1)?, (1, 0));
            assert!(p.j.state().uao && p.j.state().pan);
            assert!(has_target(&p));
            p.resume(K, private);
            let misses = p.j.stats().fast_misses;
            p.run(1)?;
            assert!(!has_target(&p)); // Only dispatch clears the old IBTC.
            assert_eq!(p.run(119)?, (0, 40));
            assert_eq!(p.j.stats().fast_misses, misses);
            assert!(has_target(&p));

            // Rewriting one is also a no-op, including for the privileged target.
            p.resume(K + 16, 1 << 23);
            assert_eq!(p.run(1)?, (1, 0));
            assert!(has_target(&p));
            p.resume(K, private);
            let entries = p.j.stats().native_entries;
            assert_eq!(p.run(120)?, (0, 40));
            assert_eq!(p.j.stats().native_entries - entries, 1);

            p.resume(K + 20, 0);
            assert_eq!(p.run(1)?, (1, 0));
            assert!(!p.j.state().uao);
            assert!(has_target(&p));
            fault(&mut p, private)?;
            p.resume(K, user);
            assert_eq!(p.run(120)?, (0, 40)); // FAST_EL0 also survived both writes.
            p.resume(K + 16, 1 << 23);
            p.run(1)?;
            fault(&mut p, user)?; // UAO=1 makes PAN deny the user page.
            assert_eq!(p.j.stats().fast_invalidations, invalidations);
        }
    }
    Ok(())
}

#[test]
fn el0_uao_writes_are_undefined() -> Result {
    for write in [MSR_UAO, UAO0, UAO1] {
        let (m, mut s) = traps::setup(&[write], &[])?;
        s.x[0] = 1 << 23;
        let pc = s.pc;
        let (mut j, mut v) = traps::pair(&m, s, PauthPolicy::FullQarma5)?;
        let invalidations = j.stats().fast_invalidations;
        assert_eq!(traps::check(&mut j, &mut v, 1)?, 1);
        let c = j.state();
        assert_eq!(
            (c.pc, c.sys.elr_el1, c.sys.esr_el1),
            (K + 0x400, pc, 1 << 25)
        );
        assert!(!c.uao);
        assert_eq!(j.stats().fast_invalidations, invalidations);
    }
    Ok(())
}
