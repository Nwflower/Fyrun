use crate::common::{fw_trace, kernel, *};
use std::time::{Duration, Instant};
use vmm_contracts::{
    DiskFormat, Gpa, GuestArch, VcpuRunControl, VmConfig, VmmError, X86TableReg, X86VcpuRunState,
};
use vmm_machine_x86::{Boot, Machine};

use crate::WHP_SERIAL as SERIAL;
const APIC_ON: [u8; 11] = [0xbb, 0xf0, 0, 0xe0, 0xfe, 0xc7, 3, 0xff, 1, 0, 0];
const RESET: [u8; 8] = [0xba, 0xf9, 0x0c, 0, 0, 0xb0, 6, 0xee];
fn live(n: u16, program: &[u8]) -> Result<Machine, VmmError> {
    let cfg = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: n,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: vec![],
    };
    Machine::whp(
        topology(n),
        cfg,
        Boot::Linux {
            bzimage: &kernel::image(program),
            initrd: &[],
            cmdline: "",
        },
    )
}
fn gate(m: &mut Machine, vector: u8, body: &[u8]) {
    let mut desc = [0u8; 16];
    desc[2] = 0x10;
    desc[5] = 0x8e;
    desc[6] = 3;
    m.memory()
        .write_gpa(Gpa(0x40000 + 16 * u64::from(vector)), &desc)
        .unwrap();
    m.memory().write_gpa(Gpa(0x30000), body).unwrap();
    m.memory()
        .write_gpa(Gpa(0x30000 + body.len() as u64), &RESET)
        .unwrap();
    m.with_cpu(0, |c| {
        let mut s = c.get_x86_sregs()?;
        assert_ne!(s.xcr0 & 1, 0);
        assert_ne!(s.apic_base & 0x800, 0);
        s.idtr = X86TableReg {
            base: 0x40000,
            limit: 4095,
        };
        c.set_x86_sregs(&s)
    })
    .unwrap()
}
fn completed(m: &mut Machine) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !m.is_stopped() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1))
    }
    assert_eq!(m.pause().unwrap(), VcpuRunControl::Reboot);
}

#[test]
fn p013_reject_duplicate_and_cancel_smp_then_recreate() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut m = live(2, &[0xeb, 0xfe]).unwrap();
    assert!(
        matches!(live(1,&RESET),Err(VmmError::InvalidConfig(reason)) if reason.contains("P013"))
    );
    assert_eq!(
        m.with_cpu(1, |c| c.get_run_state()).unwrap(),
        X86VcpuRunState::WaitForSipi
    );
    for _ in 0..2 {
        m.resume().unwrap();
        std::thread::sleep(Duration::from_millis(12));
        assert!(!m.is_stopped());
        assert_eq!(m.pause().unwrap(), VcpuRunControl::Stop);
    }
    m.close().unwrap();
    let mut m = live(1, &RESET).unwrap();
    m.resume().unwrap();
    completed(&mut m);
    m.close().unwrap();
}

#[test]
fn p014_pic_interrupt_window_wakes_sti_hlt() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut m = live(1, &[0xfb, 0xf4, 0xeb, 0xfd]).unwrap();
    gate(&mut m, 0x21, &[]);
    for (port, v) in [
        (0x20, 0x11),
        (0x21, 0x20),
        (0x21, 4),
        (0x21, 1),
        (0x21, 0xfd),
    ] {
        m.bus().io_write(port, &[v]);
    }
    m.interrupts()
        .source(32)
        .unwrap()
        .set_gsi_level(1, true)
        .unwrap();
    m.resume().unwrap();
    completed(&mut m);
    assert!(!m.interrupts().pending_pic().unwrap());
    m.close().unwrap()
}

#[test]
fn guest_ecam_nvme_identify_and_ioapic() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let disk = Disk::new(false);
    let mut program = APIC_ON.to_vec();
    // Read the ECAM ID and NVMe VS to RAM, then submit the admin SQ.
    for (addr, dest) in [(NVME, 0x50000u32), (BAR + 8, 0x50004)] {
        program.push(0xbb);
        program.extend((addr as u32).to_le_bytes());
        program.extend([0x8b, 3, 0x89, 4, 0x25]);
        program.extend(dest.to_le_bytes());
    }
    program.push(0xbb);
    program.extend((BAR as u32 + 0x1000).to_le_bytes());
    program.extend([0xc7, 3, 1, 0, 0, 0, 0xfb, 0xf4, 0xeb, 0xfd]);
    let mut m = live(1, &program).unwrap();
    disk.attach(&mut m, DiskFormat::RawSparse);
    for (o, v) in [
        (0x24, 0x30003),
        (0x28, 0x1000),
        (0x30, 0x2000),
        (0x14, 0x460001),
    ] {
        write(&m, BAR + o, v)
    }
    let mut cmd = [0u32; 16];
    cmd[0] = 6;
    cmd[6] = 0x5000;
    cmd[10] = 1;
    m.memory()
        .write_gpa(Gpa(0x1000), cmd.map(u32::to_le_bytes).as_flattened())
        .unwrap();
    write(&m, 0xfec00000, 0x36);
    write(&m, 0xfec00010, 0x8051);
    // Advance CQ head (RBX still holds the SQ doorbell), then EOI.
    gate(
        &mut m,
        0x51,
        &[
            0xc7, 0x43, 4, 1, 0, 0, 0, 0xbb, 0xb0, 0, 0xe0, 0xfe, 0xc7, 3, 0, 0, 0, 0,
        ],
    );
    m.resume().unwrap();
    completed(&mut m);
    let mut data = [0; 8];
    m.memory().read_gpa(Gpa(0x50000), &mut data).unwrap();
    assert_eq!(data, [0x36, 0x1b, 0x10, 0, 0, 4, 1, 0]);
    assert_eq!(m.memory().load_u16_atomic(Gpa(0x5000)).unwrap(), 0x1b36);
    assert_eq!(read(&m, 0xfec00010), 0x8051);
    m.close().unwrap()
}

#[test]
fn whp_state_roundtrip_resumes_guest() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut m = live(1, &RESET).unwrap();
    let mut stream = std::io::Cursor::new(Vec::new());
    m.save(&mut stream).unwrap();
    m.memory().write_gpa(Gpa(0x200200), &[0xf4]).unwrap();
    stream.set_position(0);
    m.restore(&mut stream).unwrap();
    m.resume().unwrap();
    completed(&mut m);
    m.close().unwrap()
}

#[test]
fn firmware_reset_fetch_hits_top_page() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cfg = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 1,
        enable_x2apic: false,
        intercept_msr_gp: false,
        cpuid_policy: vec![],
    };
    let mut code = [0xff; 4096];
    // 16-bit mov dx,0xcf9 / mov al,6 / out dx,al
    code[4080..4086].copy_from_slice(&[0xba, 0xf9, 0x0c, 0xb0, 6, 0xee]);
    let mut m = Machine::whp(
        topology(1),
        cfg,
        Boot::Ovmf {
            code: &code,
            vars: &[0; 4096],
        },
    )
    .unwrap();
    m.resume().unwrap();
    completed(&mut m);
    m.close().unwrap()
}

#[test]
fn page_crossing_dword_mmio_is_nonfatal() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let disk = Disk::new(false);
    let mut program = Vec::new();
    for (base, dest) in [(BAR, 0x50000u32), (BAR + 0x10000, 0x50004)] {
        // mov ebx,base+0xffd; mov dword [rbx],0x12345678; mov eax,[rbx]; mov [dest],eax
        program.push(0xbb);
        program.extend((base as u32 + 0xffd).to_le_bytes());
        program.extend([0xc7, 3, 0x78, 0x56, 0x34, 0x12, 0x8b, 3, 0x89, 4, 0x25]);
        program.extend(dest.to_le_bytes());
    }
    program.extend(RESET);
    let mut m = live(1, &program).unwrap();
    disk.attach(&mut m, DiskFormat::RawSparse);
    m.resume().unwrap();
    completed(&mut m);
    let mut data = [0; 8];
    m.memory().read_gpa(Gpa(0x50000), &mut data).unwrap();
    assert_eq!(data, [0xff; 8]);
    assert_eq!(read(&m, BAR + 8), 0x10400);
    m.close().unwrap()
}

#[test]
fn whp_restores_mtrrs() {
    use vmm_contracts::MsrEntry;
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut m = live(1, &RESET).unwrap();
    let saved = [
        (0x200, 0xc000_0000),
        (0x201, 0x0f_c000_0800),
        (0x250, 0x0606_0606_0606_0606),
        (0x2ff, 0xc06),
    ]
    .map(|(index, value)| MsrEntry { index, value });
    let indices = saved.map(|m| m.index);
    let cleared = indices.map(|index| MsrEntry { index, value: 0 });
    m.with_cpu(0, |cpu| cpu.set_msrs(&saved)).unwrap();
    let mut stream = std::io::Cursor::new(Vec::new());
    m.save(&mut stream).unwrap();
    m.with_cpu(0, |cpu| cpu.set_msrs(&cleared)).unwrap();
    assert_eq!(
        m.with_cpu(0, |cpu| cpu.get_msrs(&indices)).unwrap(),
        cleared
    );
    stream.set_position(0);
    m.restore(&mut stream).unwrap();
    assert_eq!(m.with_cpu(0, |cpu| cpu.get_msrs(&indices)).unwrap(), saved);
    m.close().unwrap()
}

#[test]
fn real_ovmf_q35_boot() {
    use std::{fs, path::PathBuf};
    use vmm_machine_x86::{Topology, X86GuestProfile};
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let ovmf_dir = std::env::var_os("FYRUN_OVMF_DIR").map(PathBuf::from);
    let mac_dir = std::env::var_os("FYRUN_MACOS_VM_DIR").map(PathBuf::from);
    let mut pairs = Vec::new();
    if let Some(dir) = &ovmf_dir {
        pairs.push((dir.join("OVMF_CODE_4M.fd"), dir.join("OVMF_VARS_4M.fd")));
    }
    if let Some(dir) = &mac_dir {
        pairs.push((dir.join("OVMF_CODE.fd"), dir.join("OVMF_VARS.fd")));
    }
    if pairs.is_empty() {
        eprintln!(
            "SKIP real_ovmf_q35_boot: set FYRUN_OVMF_DIR (OVMF_CODE_4M.fd/OVMF_VARS_4M.fd) or FYRUN_MACOS_VM_DIR (OVMF_CODE.fd/OVMF_VARS.fd)"
        );
        return;
    }
    let Some((code_path, vars_path)) = pairs
        .into_iter()
        .find(|(c, v)| c.try_exists().unwrap() && v.try_exists().unwrap())
    else {
        assert!(
            std::env::var_os("FYRUN_ALLOW_MISSING_OVMF").as_deref()
                == Some(std::ffi::OsStr::new("1"))
                || std::env::var_os("REIMS_ALLOW_MISSING_OVMF").as_deref()
                    == Some(std::ffi::OsStr::new("1")),
            "missing OVMF CODE/VARS pair in FYRUN_OVMF_DIR ({ovmf_dir:?}) and FYRUN_MACOS_VM_DIR ({mac_dir:?})"
        );
        eprintln!("SKIP real_ovmf_q35_boot: no local firmware pair");
        return;
    };
    struct Copy(PathBuf);
    impl Drop for Copy {
        fn drop(&mut self) {
            if let Err(e) = fs::remove_file(&self.0) {
                eprintln!("VARS cleanup: {e}");
            }
        }
    }
    let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.debug/tmp");
    fs::create_dir_all(&tmp).unwrap();
    let path = tmp.join(format!("ovmf-vars-{}.fd", std::process::id()));
    let mut dst = fs::File::create_new(&path).unwrap();
    let copy = Copy(path);
    std::io::copy(&mut fs::File::open(vars_path).unwrap(), &mut dst).unwrap();
    drop(dst);
    let code = fs::read(&code_path).unwrap();
    let vars = fs::read(&copy.0).unwrap();
    let topology = Topology::new(
        X86GuestProfile::LinuxGpu.blueprint(1).unwrap(),
        256 << 20,
        None,
    )
    .unwrap();
    let cfg = VmConfig {
        arch: GuestArch::X86_64,
        vcpu_count: 1,
        enable_x2apic: false,
        intercept_msr_gp: true,
        cpuid_policy: vec![],
    };
    let mut m = Machine::whp(
        topology,
        cfg,
        Boot::Ovmf {
            code: &code,
            vars: &vars,
        },
    )
    .unwrap();
    let trace = fw_trace::install(&m);
    let debug = m.take_debugcon().unwrap();
    let com = m.take_com1().unwrap();
    let mut log = Vec::new();
    let mut serial = Vec::new();
    let start = Instant::now();
    m.resume().unwrap();
    let mut reached = false;
    while start.elapsed() < Duration::from_secs(12) {
        std::thread::sleep(Duration::from_millis(20));
        log.extend(debug.try_iter());
        serial.extend(com.try_iter());
        reached = [&log, &serial].iter().any(|s| {
            let s = String::from_utf8_lossy(s);
            s.contains("UEFI Interactive Shell")
        });
        if reached
            || serial.len() > 1100 && String::from_utf8_lossy(&serial).contains("Exception Type")
            || m.is_stopped()
        {
            break;
        }
    }
    let stop = m.pause();
    eprintln!(
        "OVMF {code_path:?} {:?} {stop:?} debugcon={} COM1={}",
        start.elapsed(),
        log.len(),
        serial.len()
    );
    for s in [&log, &serial] {
        eprintln!(
            "{}",
            String::from_utf8_lossy(&s[s.len().saturating_sub(1800)..])
        );
    }
    if !reached {
        eprintln!("regs {:?}", m.with_cpu(0, |c| c.get_x86_regs()));
        eprintln!("sregs {:?}", m.with_cpu(0, |c| c.get_x86_sregs()));
    }
    m.close().unwrap();
    let t = trace.lock().unwrap();
    eprintln!("fw_cfg read selectors: {:x?}", t.reads);
    assert_eq!(stop.unwrap(), VcpuRunControl::Stop);
    assert!(reached, "no UEFI shell output");
    // Sorted catalog without a shared pool: ACPI RSDP/tables, E820,
    // SMBIOS anchor/tables, table-loader.
    for selector in 0x20..=0x25 {
        assert!(
            t.reads.contains(&selector),
            "firmware skipped {selector:#x}"
        );
    }
}
