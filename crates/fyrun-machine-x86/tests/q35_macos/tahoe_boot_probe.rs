//! Synthetic split flash with the installed Tahoe firmware sizes. No host assets.
use fyrun_devices::pc::smbios::{AppleModel, AppleProfile};
use fyrun_hypervisor::MockHypervisorVm;
use fyrun_machine_x86::{Boot, Machine, PlatformOptions, Topology, X86GuestProfile};
use fyrun_types::{Gpa, X86VcpuRunState};
use std::sync::Arc;

#[test]
fn tahoe_split_flash_reset_vector_and_private_vars() {
    let mut code = vec![0xff; 3_653_632];
    let vars = vec![0x5a; 540_672];
    let reset = code.len() - 16;
    code[reset..reset + 2].copy_from_slice(&[0xeb, 0xfe]);
    let mut m = Machine::with_platform(
        Topology::new(
            X86GuestProfile::MacOsQ35.blueprint(2).unwrap(),
            32 << 20,
            None,
        )
        .unwrap(),
        Arc::new(MockHypervisorVm::default()),
        Boot::Ovmf {
            code: &code,
            vars: &vars,
        },
        PlatformOptions {
            apple_profile: Some(AppleProfile::new(AppleModel::MacPro7_1, 17)),
            ..Default::default()
        },
    )
    .unwrap();
    let pc = m
        .with_cpu(0, |cpu| {
            assert_eq!(cpu.get_run_state()?, X86VcpuRunState::Runnable);
            Ok(cpu.get_x86_sregs()?.cs.base + cpu.get_x86_regs()?.rip)
        })
        .unwrap();
    assert_eq!(pc, 0xffff_fff0);
    assert_eq!(
        m.with_cpu(1, |cpu| cpu.get_run_state()).unwrap(),
        X86VcpuRunState::WaitForSipi
    );
    let mut bytes = [0; 2];
    let mem = m.memory();
    mem.read_gpa(Gpa(pc), &mut bytes).unwrap();
    assert_eq!(bytes, [0xeb, 0xfe]);
    assert!(mem.write_gpa(Gpa(pc), &[0]).is_err());
    let last_var = Gpa(0xffc0_0000 + vars.len() as u64 - 1);
    mem.write_gpa(last_var, &[0x12]).unwrap();
    mem.read_gpa(last_var, &mut bytes[..1]).unwrap();
    assert_eq!(bytes[0], 0x12);
    assert_eq!(vars[vars.len() - 1], 0x5a);
    m.close().unwrap();
}
