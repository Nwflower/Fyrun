use crate::common::*;
use fyrun_arm64::CpuState;
use fyrun_machine_arm64::{Arm64SmpRunner, SmpEngineKind};
use fyrun_types::{Gpa, GuestMemory};

#[test]
#[ignore = "requires a live Windows Hypervisor Platform partition"]
fn whp_remaps_after_tlbi_and_preserves_a_precise_permission_fault() {
    let run = |kind| {
        let m = build_machine(TEST_RAM_MIB, 1);
        let put = |pa, v: u64| m.memory().write_gpa(Gpa(pa), &v.to_le_bytes()).unwrap();
        let (l1, l2, l3) = (DATA_PA, DATA_PA + 0x4000, DATA_PA + 0x8000);
        let (old, new) = (DATA_PA + 0x10000, DATA_PA + 0x20000);
        put(l1, l2 | 3);
        put(l2, l3 | 3);
        put(l3 + 8 * 0x20, ENTRY_PA | 0x407);
        put(l3 + 8 * 0x21, l3 | 0x407);
        put(l3 + 8 * 0x22, old | 0x407);
        put(l3 + 8 * 0x23, old | 0x403); // Device attribute on RAM
        put(old, 11);
        put(new, 22);
        let code = [
            0xf940_0024, // ldr x4, [x1]
            0xf900_0043, // str x3, [x2] replaces the leaf with a read-only mapping
            0xd503_3b9f, // dsb ish
            0xd508_831f, // tlbi vmalle1is
            0xd503_3b9f, // dsb ish
            0xd503_3fdf, // isb
            0xf940_0025, // ldr x5, [x1] must now see the new page
            0xf940_00c7, // ldr x7, [x6] Device access stays in the interpreter
            0xf900_0024, // str x4, [x1] faults at this PC without changing RAM
        ];
        write_words(m.memory(), ENTRY_PA, &code);
        let mut s = CpuState {
            pc: 0x20000,
            ..Default::default()
        };
        (s.sys.sctlr_el1, s.sys.ttbr0_el1, s.sys.mair_el1) = (1, l1, 0xff00);
        s.sys.tcr_el1 = (2 << 32) | (2 << 30) | (25 << 16) | 25;
        (s.x[1], s.x[2], s.x[3], s.x[6]) = (0x22000, 0x21000 + 8 * 0x22, new | 0x487, 0x23000);
        let mut outcome = Arm64SmpRunner::new(&m, kind)
            .run(s, code.len() as u64)
            .unwrap();
        let exit = outcome.vcpus.pop().unwrap();
        let cpu = exit.state;
        assert_eq!((cpu.x[4], cpu.x[5], cpu.x[7]), (11, 22, 11));
        assert_eq!((cpu.sys.elr_el1, cpu.sys.far_el1), (0x20020, 0x22000));
        assert_eq!(cpu.sys.esr_el1 & 0x3f, 0xf);
        let mut bytes = [0; 8];
        m.memory().read_gpa(Gpa(new), &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), 22);
        if kind == SmpEngineKind::Whp {
            let stats = exit.whp.unwrap();
            assert_eq!((stats.loads, stats.stores, stats.refills), (2, 1, 3));
            assert_eq!(stats.slow_memory, 2);
            assert_eq!(exit.jit_stats.native_retired, 3);
        }
        (cpu, exit.retired, exit.reason)
    };
    assert_eq!(run(SmpEngineKind::Interpreter), run(SmpEngineKind::Whp));
}
