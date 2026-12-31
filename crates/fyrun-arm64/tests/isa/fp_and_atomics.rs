#![cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]

use crate::common::*;
use crate::common::{Bus, LeaseBus};
use fyrun_arm64::{CpuState, Interpreter, TranslationMode, default_macos_config};
use fyrun_hypervisor::HypervisorVm;
use fyrun_jit::Tier1JitEngine;
use fyrun_machine_arm64::platform::{Arm64HypervisorVm, GITS_TRANSLATER_GPA, pci_requester_id};
use fyrun_types::{Gpa, GuestMemory, MsiMessage};

fn put_words(bus: &mut Bus, offset: usize, words: &[u32]) {
    for (slot, w) in bus.ram[offset..]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(words)
    {
        slot.copy_from_slice(&w.to_le_bytes());
    }
}

fn diff(
    words: &[u32],
    init: CpuState,
    budget: u64,
) -> (Interpreter<Bus>, Tier1JitEngine<LeaseBus>) {
    let mut bus = Bus::new(16384);
    put_words(&mut bus, 0, words);
    let cfg = default_macos_config();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    vm.replace_state(init.clone()).unwrap();
    jit.replace_state(init).unwrap();
    assert_eq!(vm.run(budget).unwrap(), jit.run(budget).unwrap());
    assert_eq!(vm.state(), jit.state());
    assert_eq!(vm.platform().ram, jit.platform().to_bytes());
    (vm, jit)
}

#[test]
fn b10_fpcr_fpsr_cpacr_fpen_matrix_and_masks() {
    for el in [0u8, 1] {
        for fpen in 0u64..4 {
            let allowed = fpen == 3 || (fpen == 1 && el == 1);
            for word in [0xd53b_4400u32, 0xd51b_4400, 0xd53b_4420, 0xd51b_4420] {
                let mut s = CpuState::default();
                s.pstate.el = el;
                s.pstate.spsel = el == 1;
                s.sys.cpacr_el1 = fpen << 20;
                s.sys.vbar_el1 = 0x1000;
                s.x[0] = 0xffff_ffff_ffff_ffff;
                let (vm, jit) = diff(&[word], s, 1);
                if allowed {
                    assert_eq!(vm.state().pc, 4);
                    assert_eq!(jit.state().pc, 4);
                    if word == 0xd51b_4400 {
                        assert_eq!(vm.state().fpcr, 0x07c8_9f00);
                    } else if word == 0xd51b_4420 {
                        assert_eq!(vm.state().fpsr, 0xf800_009f);
                    }
                } else {
                    assert_eq!(vm.state().sys.esr_el1 >> 26, 0x07);
                    assert_eq!(jit.state().sys.esr_el1 >> 26, 0x07);
                }
            }
        }
    }
}

#[test]
fn b12_neon_compare_minmax_sat_tbl_smov_and_astra_probes() {
    let words = [
        // Exact Astra probes:
        0xfd40_0020, // ldr d0, [x1]
        0xbd40_0022, // ldr s2, [x1]
        0x0e02_0020, // tbl v0.8b, {v1.16b}, v2.8b
        0x0e01_2c23, // smov w3, v1.b[0]
        // Scalar B/H loads/stores and LDP/STP S/D:
        0x7d40_0024, // ldr h4, [x1]
        0x3d40_0025, // ldr b5, [x1]
        0xfd00_0420, // str d0, [x1, #8]
        0xbd00_0822, // str s2, [x1, #8]
        0x2d00_0822, // stp s2, s4, [x1, #0] -> wait check offsets below!
        0x6d40_1426, // ldp d6, d5, [x1, #0]
        // Compare: CMEQ, CMGT, CMGE, CMHI, CMHS
        0x6e68_8d09, // cmeq v9.8h, v8.8h, v8.8h (all 1s)
        0x4e2b_354c, // cmgt v12.16b, v10.16b, v11.16b
        0x4e6b_3d4d, // cmge v13.8h, v10.8h, v11.8h
        0x6eab_354e, // cmhi v14.4s, v10.4s, v11.4s
        0x6eeb_3d4f, // cmhs v15.2d, v10.2d, v11.2d
        // Min/Max: SMIN, SMAX, UMIN, UMAX
        0x4e2b_6d50, // smin v16.16b, v10.16b, v11.16b
        0x4e6b_6551, // smax v17.8h, v10.8h, v11.8h
        0x6e2b_6d52, // umin v18.16b, v10.16b, v11.16b
        0x6eab_6553, // umax v19.4s, v10.4s, v11.4s
        // Saturating: SQADD, UQADD, SQSUB, UQSUB
        0x4e2b_0d54, // sqadd v20.16b, v10.16b, v11.16b
        0x6e2b_0d55, // uqadd v21.16b, v10.16b, v11.16b
        0x4e6b_2d56, // sqsub v22.8h, v10.8h, v11.8h
        0x6eeb_2d57, // uqsub v23.2d, v10.2d, v11.2d
    ];
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.x[1] = 0x2000;
    s.v[0] = u128::MAX; // verify upper bits zeroed on LDR D / LDR S / LDR H / LDR B
    s.v[1] = 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_01ff; // byte 0 = -1 (0xff) for SMOV!
    s.v[2] = 0x0000_0000_0000_0000_ff03_000f_0107_0200; // indices including OOB 0xff
    s.v[10] = 0x7fff_8000_0001_ffff_0123_4567_89ab_cdef;
    s.v[11] = 0x0002_0002_0002_0002_fedc_ba98_7654_3210;
    let mut bus = Bus::new(16384);
    bus.ram[0x2000..0x2010]
        .copy_from_slice(&0xdead_beef_cafe_babe_1122_3344_5566_7788u128.to_le_bytes());
    put_words(&mut bus, 0, &words);
    let cfg = default_macos_config();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    vm.replace_state(s.clone()).unwrap();
    jit.replace_state(s).unwrap();
    assert_eq!(
        vm.run(words.len() as u64).unwrap(),
        jit.run(words.len() as u64).unwrap()
    );
    assert_eq!(vm.state(), jit.state());
    assert_eq!(vm.platform().ram, jit.platform().to_bytes());
    // SMOV w3, v1.b[0]: sign-extended -1 as 32-bit -> 0xffff_ffff.
    assert_eq!(vm.state().x[3], 0xffff_ffff);
    // CMEQ v9.8h, v8, v8 -> all ones.
    assert_eq!(vm.state().v[9], u128::MAX);
}

#[test]
fn b12_scalar_d_s_width_exact_zero_extend() {
    let mut s = CpuState::default();
    s.sys.cpacr_el1 = 3 << 20;
    s.x[1] = 0x2000;
    s.v[0] = u128::MAX;
    s.v[2] = u128::MAX;
    let mut bus = Bus::new(16384);
    bus.ram[0x2000..0x2010]
        .copy_from_slice(&0x9988_7766_5544_3322_1122_3344_5566_7788u128.to_le_bytes());
    put_words(&mut bus, 0, &[0xfd40_0020, 0xbd40_0022]); // ldr d0, [x1]; ldr s2, [x1]
    let cfg = default_macos_config();
    let mut vm = Interpreter::new(cfg, TranslationMode::SoftTlb, bus.clone(), 0).unwrap();
    let mut jit = Tier1JitEngine::with_arena(cfg, LeaseBus::from_bus(&bus), 0, 65536).unwrap();
    vm.replace_state(s.clone()).unwrap();
    jit.replace_state(s).unwrap();
    vm.run(2).unwrap();
    jit.run(2).unwrap();
    assert_eq!(vm.state().v[0], 0x1122_3344_5566_7788);
    assert_eq!(jit.state().v[0], 0x1122_3344_5566_7788);
    assert_eq!(vm.state().v[2], 0x5566_7788);
    assert_eq!(jit.state().v[2], 0x5566_7788);
}

#[test]
fn b12_byte_and_halfword_lse_and_exclusives() {
    let words = [
        // Exact Astra probes: LDADDB w0, w0, [x1] and LDADDH w0, w0, [x1]
        0x3820_0020, // ldaddb w0, w0, [x1]
        0x7822_0023, // ldaddh w2, w3, [x1]
        0x38e4_8025, // swpab  w4, w5, [x1]
        0x78e4_8026, // swpah  w4, w6, [x1]
        0x08e7_fc28, // casab  w7, w8, [x1]
        0x48e9_fc2a, // casah  w9, w10, [x1]
        0x085f_7c2b, // ldxrb  w11, [x1]
        0x080c_7c2d, // stxrb  w12, w13, [x1]
        0x485f_7c2e, // ldxrh  w14, [x1]
        0x480f_7c2d, // stxrh  w15, w13, [x1]
    ];
    let mut s = CpuState::default();
    s.x[1] = 0x2000;
    s.x[0] = 5;
    s.x[2] = 0x0102;
    s.x[4] = 0x3344;
    s.x[7] = 0x44;
    s.x[8] = 0x55;
    s.x[9] = 0x3355;
    s.x[10] = 0x1234;
    s.x[13] = 0x5678;
    let (vm, _) = diff(&words, s, words.len() as u64);
    assert_eq!(vm.state().x[0], 0);
    assert_eq!(vm.state().x[3], 5);
    assert_eq!(vm.state().x[11], 0x34);
    assert_eq!(vm.state().x[12], 0);
    assert_eq!(vm.state().x[14], 0x1278);
    assert_eq!(vm.state().x[15], 0);
}

#[test]
fn hv_adapter_signal_msi_delivers_its_lpi() {
    let mut machine = build_machine(TEST_RAM_MIB, 1);
    let (lpi_cfg, lpi_pend) = (DATA_PA + 0x1000, DATA_PA + 0x2000);
    machine
        .memory()
        .write_gpa(Gpa(lpi_cfg), &[0xa1; 16])
        .unwrap();
    machine.write_u64(GICR0_PROPBASER, lpi_cfg | 0xf).unwrap();
    machine.write_u64(GICR_BASE + 0x78, lpi_pend).unwrap();
    machine.write_u32(GICD_CTLR, 0x32).unwrap();
    machine.write_u32(GICR0_WAKER, 0).unwrap();
    machine.write_u32(GICR0_CTLR, 1).unwrap();
    machine.write_u32(ITS_CTLR, 1).unwrap();
    machine.gic().sysreg_write(0, ICC_PMR_EL1, 0xf8).unwrap();
    machine.gic().sysreg_write(0, ICC_IGRPEN1_EL1, 1).unwrap();

    let dev_id = pci_requester_id(0x04, 0);
    machine.map_msi_event(dev_id, 3, 8195, 0).unwrap();
    let hv = Arm64HypervisorVm::new(machine.gic().clone(), dev_id);
    hv.signal_msi(MsiMessage {
        address: GITS_TRANSLATER_GPA,
        data: 3,
    })
    .unwrap();
    assert_eq!(machine.gic().pending_irq(0).unwrap(), Some(8195));
}
