//! Host-side, offline differential against actual uncached fetches and
//! LDR/STR/LDTR/STTR. Code and data have independent leaf descriptors.
#![cfg(test)]

#[path = "../../../monitor/walk.rs"]
mod walk;
use fyrun_arm64::{CpuState, Interpreter, StepOutcome, TranslationMode, default_macos_config};
use fyrun_memory::GuestMemoryManager;
use fyrun_types::{Gpa, GuestMemory, MemoryLayout};
use walk::{Access, Fault, Regime};

#[test]
fn permissions_against_uncached_interpreter() {
    const ROOT: usize = 0x4000;
    const LAST: usize = 0x8000;
    const TEXT: usize = 0xc000;
    const PAGE: usize = 0x10000;
    let mem = GuestMemoryManager::new_ram(MemoryLayout::linux_default(), 0x20000).unwrap();
    let write = |p: usize, d: u64| mem.write_gpa(Gpa(p as u64), &d.to_le_bytes()).unwrap();
    let mut checked = 0;
    for size in [4096usize, 16384] {
        let bits = if size == 4096 { 30 } else { 36 };
        let tag = 0x42u64 << 48;
        write(ROOT, LAST as u64 | 3);
        for (el, pan, uao, unprivileged) in [
            (0, false, false, false),
            (1, false, false, false),
            (1, true, false, false),
            (1, true, false, true),
            (1, true, true, true),
            (1, false, true, true),
        ] {
            for attrs in [
                0x443,
                0x4c3,
                0x403,
                0x483,
                0x43,
                0,
                0xc43,
                0x443 | (1 << 54),
                0x483 | (1 << 53),
            ] {
                for access in [Access::Read, Access::Write, Access::Fetch] {
                    if unprivileged && access == Access::Fetch {
                        continue;
                    }
                    let fetch = access == Access::Fetch;
                    let pc = if fetch { size } else { size * 2 };
                    let opcode: u32 = match (access, unprivileged) {
                        (Access::Read, false) => 0xf9400020,
                        (Access::Write, false) => 0xf9000020,
                        (Access::Read, true) => 0xf8400820,
                        (Access::Write, true) => 0xf8000820,
                        (Access::Fetch, _) => 0xd503201f,
                    };
                    write(LAST + 8, PAGE as u64 | attrs);
                    write(LAST + 16, TEXT as u64 | 0x4c3);
                    let code = if fetch { PAGE } else { TEXT };
                    mem.write_gpa(Gpa(code as u64), &opcode.to_le_bytes())
                        .unwrap();
                    let mut cpu = CpuState {
                        pc: pc as u64,
                        pan,
                        uao,
                        ..Default::default()
                    };
                    cpu.pstate.el = el;
                    cpu.pstate.spsel = el == 1;
                    cpu.x[1] = size as u64;
                    cpu.sys.sctlr_el1 = 1;
                    cpu.sys.ttbr0_el1 = tag | ROOT as u64;
                    cpu.sys.tcr_el1 =
                        u64::from(64 - bits) | if size == 16384 { 2 << 14 } else { 0 };
                    cpu.sys.mair_el1 = 0xff;
                    let mut vm = Interpreter::new(
                        default_macos_config(),
                        TranslationMode::Uncached,
                        &mem,
                        0,
                    )
                    .unwrap();
                    vm.replace_state(cpu).unwrap();
                    let step = vm.step().unwrap();
                    let regime = Regime {
                        root: tag | ROOT as u64,
                        size,
                        bits,
                        mair: 0xff,
                        el,
                        pan,
                        uao,
                        wxn: false,
                    };
                    let result = regime.walk(size as u64, access, unprivileged, |addr| {
                        let mut b = [0; 8];
                        mem.read_gpa(Gpa(addr as u64), &mut b).ok()?;
                        Some(u64::from_le_bytes(b))
                    });
                    let case = format!(
                        "{size} EL{el} PAN={pan} UAO={uao} unpriv={unprivileged} {attrs:#x} {access:?}"
                    );
                    match result {
                        Ok(m) => {
                            assert_eq!(step, StepOutcome::Retired, "{case}");
                            assert_eq!(m.pa, PAGE as u64);
                            assert_eq!(m.global, attrs & 0x800 == 0);
                            assert_eq!(m.asid, 0x42);
                        }
                        Err(Fault::Abort(fsc)) => {
                            assert_eq!(step, StepOutcome::Exception, "{case}");
                            assert_eq!(vm.state().sys.esr_el1 & 63, u64::from(fsc), "{case}");
                            assert_eq!(vm.state().sys.far_el1, size as u64, "{case}");
                        }
                        other => panic!("{case} {other:?}"),
                    }
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 270);
}

#[test]
fn blocks_table_permissions_and_device_exclusion() {
    for size in [4096usize, 16384] {
        let bits = if size == 4096 { 30 } else { 36 };
        let r = Regime {
            root: 0x4000,
            size,
            bits,
            mair: 0xff,
            el: 0,
            pan: false,
            uao: false,
            wxn: false,
        };
        let va = 0x112348;
        let block = |d| r.walk(va, Access::Read, false, |_| Some(d));
        assert_eq!(block(0x40000441).unwrap().pa, 0x40000000 + va);
        assert_eq!(block(0x40000445), Err(Fault::Device));
        assert_eq!(block(0x40004441), Err(Fault::Abort(6)));
        assert_eq!(block(0x40000041), Err(Fault::Abort(10)));
        assert_eq!(
            r.walk(va, Access::Read, false, |_| None),
            Err(Fault::OutsideRam)
        );
        let table = |restriction, access| {
            r.walk(va, access, false, |p| {
                Some(if p == 0x4000 {
                    0x8003 | restriction
                } else {
                    0x10443
                })
            })
        };
        for (bit, access) in [(62, Access::Write), (61, Access::Read), (60, Access::Fetch)] {
            assert_eq!(table(1u64 << bit, access), Err(Fault::Abort(15)));
        }
    }
}
