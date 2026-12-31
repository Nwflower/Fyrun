use super::*;

#[test]
fn whp_rejects_unsupported_configurations_before_restore() {
    let r = Rig::new();
    let mut asm = Asm::default();
    asm.psci(PSCI_SYSTEM_OFF);
    r.write_bin("off.bin", &asm.bytes());
    let run = "arm64 --image off.bin --memory-mib 32 --engine whp";
    for option in ["--cpus 2", "--machine-profile vmapple"] {
        let (_, err) = r.run_line(&format!("{run} {option}"), 1);
        assert!(err.contains("requires linux-virt with one vCPU"), "{err}");
        assert!(err.contains("actual_engine=none"), "{err}");
        assert!(!err.contains("selected_engine="), "{err}");
    }
    let (_, err) = r.run_line(&format!("{run} --cpus 2 --load-state missing.snap"), 1);
    assert!(err.contains("requires linux-virt with one vCPU"), "{err}");
    assert!(err.contains("restore=true"), "{err}");
    if !cfg!(all(windows, target_arch = "x86_64")) {
        let (_, err) = r.run_line(run, 1);
        assert!(err.contains("requires Windows x86-64"), "{err}");
        assert!(err.contains("actual_engine=none"), "{err}");
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
#[ignore = "requires a live Windows Hypervisor Platform partition"]
fn whp_ram_uart_snapshot_and_engine_evidence() {
    use fyrun_machine_arm64::platform::PL011_BASE;

    let r = Rig::new();
    let mut asm = Asm::default();
    asm.mov_imm(1, FLAG_READY);
    asm.mov_imm(2, 64);
    asm.str64(2, 1);
    let split = asm.0.len();
    asm.ldr64(3, 1);
    asm.emit(0x9100_0463); // add x3, x3, #1
    asm.movz(4, (PL011_BASE >> 16) as u16, 1);
    asm.strb(3, 4);
    asm.psci(PSCI_SYSTEM_OFF);
    r.write_bin("boot.bin", &asm.bytes());
    let base = "arm64 --image boot.bin --memory-mib 32 --quiet-serial";
    let run = format!("{base} --engine whp");
    let check = |name: &str, args: &str| {
        let (_, err) = r.run_line(&format!("{args} --budget 32 --serial-log {name}"), 0);
        assert_eq!(fs::read(r.0.join(name)).unwrap(), b"A");
        assert!(err.contains("SystemOff"), "{err}");
        err
    };
    check("ref.log", &format!("{base} --engine interp"));
    let cold = check("cold.log", &run);
    assert!(cold.contains("actual_engine=whp"), "{cold}");
    assert!(
        cold.contains("guest_retired=11 hardware_pct=81.82"),
        "{cold}"
    );
    assert!(
        cold.contains("hardware_retired=9 slow_steps=2 refills=2 loads=1 stores=1"),
        "{cold}"
    );
    let watch = check("watch.log", &format!("{run} --trace-pc {:x}", ENTRY_PA + 4));
    assert!(watch.contains("hardware_retired=8 slow_steps=3"), "{watch}");
    assert!(watch.contains("slow_fetch=1"), "{watch}");
    assert!(
        watch.contains(&format!("PC watch pc={:#x} hits=1", ENTRY_PA + 4)),
        "{watch}"
    );
    let (_, saved) = r.run_line(
        &format!("{run} --budget {split} --save-state-on-exit ram.snap"),
        0,
    );
    assert!(saved.contains("refills=1 loads=0 stores=1"), "{saved}");
    let restored = check("restored.log", &format!("{run} --load-state ram.snap"));
    assert!(restored.contains("actual_engine=whp"), "{restored}");
    assert!(restored.contains("restore=true"), "{restored}");
    assert!(
        restored.contains("hardware_retired=5 slow_steps=2 refills=1 loads=1 stores=0"),
        "{restored}"
    );
    let (_, err) = r.run_line(&format!("{run} --expect ABSENT --budget 32"), 1);
    assert!(
        err.contains("actual_engine=whp") && err.contains("absent"),
        "{err}"
    );
    assert!(!err.contains("actual_engine=none"), "{err}");
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
#[ignore = "requires a live Windows Hypervisor Platform partition"]
fn whp_rejects_entirely_interpreted_execution() {
    let r = Rig::new();
    r.write_bin("branch.bin", &0x1400_0000u32.to_le_bytes());
    let (_, err) = r.run_line(
        "arm64 --engine whp --image branch.bin --memory-mib 32 --budget 3",
        1,
    );
    assert!(
        err.contains("no ARM64 instructions retired in WHP, slow_steps=3"),
        "{err}"
    );
    assert!(err.contains("actual_engine=none"), "{err}");
}
