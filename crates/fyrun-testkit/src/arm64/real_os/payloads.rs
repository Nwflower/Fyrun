//! The Linux Image header places code 16 MiB into RAM. The control image keeps
//! the same size and load cost, branching directly to the common UART epilogue.
use super::{Case, Engine, Result, Variant, Workload, baremetal, require};
use crate::arm64::{VIRT_RAM_BASE, mmu_payloads::emit_hex_sum, payloads::A64Asm};
use fyrun_machine_arm64::platform::RAM_BASE;

const OFFSET: u64 = 16 << 20;
const PAGE: usize = 16 << 10;
const BUFFER: usize = 64 * PAGE;
const NOP: u32 = 0xd503_201f;

pub fn checksum(case: Case, n: u64) -> u64 {
    match case.workload {
        Workload::ZeroPage => 0,
        Workload::CrossPageCall | Workload::SamePageCall => 256 * n,
        Workload::MmuContextSwitch if case.variant == Variant::Asid16 => {
            (16 * (11 + 7) + 12 * 120) * n
        }
        Workload::MmuContextSwitch => (11 + 23 + 2 * 7) * n,
        Workload::SyscallReturn => n * (n + 1) / 2,
        Workload::SmpStoreTax => {
            n * if case.variant == Variant::IndependentWrites {
                2
            } else {
                1
            }
        }
    }
}

pub(super) fn pad(a: &mut A64Asm, offset: usize) -> Result<()> {
    require(64 + 4 * a.pc() <= offset, "payload regions overlap")?;
    while 64 + 4 * a.pc() < offset {
        a.emit(0);
    }
    Ok(())
}

pub(super) fn repeat(a: &mut A64Asm, counter: u32, start: usize) {
    a.subs_imm_x(counter, counter, 1);
    a.b_cond(1, start as i32 - a.pc() as i32);
}

/// Failed checks shut down without a valid result. Branch over all four
/// instructions of emit_psci_system_off only on the requested condition.
pub(super) fn guard(a: &mut A64Asm, cond: u32) {
    a.b_cond(cond, 5);
    a.emit_psci_system_off();
}

pub(super) fn finish(a: &mut A64Asm) {
    a.emit_uart_init();
    a.emit_uart_str("SUM=");
    emit_hex_sum(a);
    a.emit_uart_str("\nDONE\n");
    a.emit_psci_system_off();
}

pub fn verify(uart: &[u8], expected: &str) -> Result<String> {
    require(
        uart == format!("SUM={expected}\nDONE\n").as_bytes(),
        &format!("invalid PL011 result {uart:?}, expected {expected}"),
    )?;
    Ok(expected.to_owned())
}

pub fn image(case: Case, engine: Engine, n: u64, empty: bool) -> Result<Vec<u8>> {
    let base = OFFSET
        + match engine {
            Engine::Reims => RAM_BASE,
            Engine::Qemu => VIRT_RAM_BASE,
        };
    let mut a = A64Asm::new();
    a.movz_x(8, 0, 0);
    a.load_u64(9, n);
    let entry = 64 + a.pc() * 4;
    a.emit(NOP);
    let mut bytes = match case.workload {
        Workload::ZeroPage => zero(a, base, case.variant),
        Workload::CrossPageCall | Workload::SamePageCall => {
            chain(a, base, case.workload == Workload::CrossPageCall)?
        }
        Workload::MmuContextSwitch => baremetal::context(a, base, case.variant)?,
        Workload::SyscallReturn => baremetal::syscall(a, base, case.variant)?,
        Workload::SmpStoreTax => stores(a, base, case.variant)?,
    };
    if empty {
        // Replace only the entry path. No loop, AP startup, or MMU setup.
        let mut stub = A64Asm::new();
        finish(&mut stub);
        let code = stub.into_linux_image();
        bytes[entry..entry + code.len() - 64].copy_from_slice(&code[64..]);
    }
    bytes[8..16].copy_from_slice(&OFFSET.to_le_bytes());
    let size = (bytes.len() as u64).next_multiple_of(4096);
    bytes[16..24].copy_from_slice(&size.to_le_bytes());
    Ok(bytes)
}

fn zero(mut a: A64Asm, base: u64, variant: Variant) -> Vec<u8> {
    a.load_u64(10, base + PAGE as u64);
    if variant == Variant::DcZva {
        a.emit(0xd53b_00e0); // DCZID_EL0.BS must be 4 (64 bytes).
        a.emit(0x9240_0c00); // and x0,x0,#15
        a.subs_imm_x(31, 0, 4);
        guard(&mut a, 0);
    }
    let sweep = a.pc();
    a.orr_x(11, 31, 10);
    a.load_u64(12, (BUFFER / 64) as u64);
    let line = a.pc();
    if variant == Variant::DcZva {
        a.emit(0xd50b_742b); // dc zva, x11
    } else {
        for pair in 0..4 {
            a.emit(0xa900_7d7f | (pair << 16)); // stp xzr,xzr,[x11,#16*pair]
        }
    }
    a.add_imm_x(11, 11, 64);
    repeat(&mut a, 12, line);
    repeat(&mut a, 9, sweep);
    // Bitwise OR cannot cancel nonzero bytes. Poison all 1 MiB in the image.
    a.load_u64(12, (BUFFER / 8) as u64);
    let scan = a.pc();
    a.ldr_x(13, 10);
    a.orr_x(8, 8, 13);
    a.add_imm_x(10, 10, 8);
    repeat(&mut a, 12, scan);
    finish(&mut a);
    let mut bytes = a.into_linux_image();
    bytes.resize(PAGE, 0);
    bytes.resize(PAGE + BUFFER, 0xa5);
    bytes
}

fn chain(mut a: A64Asm, base: u64, cross: bool) -> Result<Vec<u8>> {
    a.load_u64(10, base + (8 << 20));
    a.add_imm_x(31, 10, 0);
    let call = a.pc();
    let first = PAGE / 4 - 16;
    a.emit(0x9400_0000 | (first - call) as u32);
    repeat(&mut a, 9, call);
    finish(&mut a);
    // 256 identical five-instruction frames, only the spacing changes.
    let stride = if cross { PAGE } else { 32 };
    for i in 0..256 {
        pad(&mut a, PAGE + i * stride)?;
        a.emit(0xa9bf_7bfd); // stp x29,x30,[sp,#-16]!
        a.add_imm_x(8, 8, 1);
        a.emit(if i == 255 {
            NOP
        } else {
            0x9400_0000 | (stride as u32 / 4 - 2)
        });
        a.emit(0xa8c1_7bfd); // ldp x29,x30,[sp],#16
        a.emit(0xd65f_03c0);
    }
    let mut bytes = a.into_linux_image();
    bytes.resize(PAGE * 257, 0);
    Ok(bytes)
}

fn store_loop(a: &mut A64Asm, address: u64) {
    a.load_u64(10, address);
    a.movz_x(8, 0, 0);
    let start = a.pc();
    a.add_imm_x(8, 8, 1);
    a.str_x(8, 10);
    repeat(a, 9, start);
    a.ldr_x(8, 10);
}

fn stores(mut a: A64Asm, base: u64, variant: Variant) -> Result<Vec<u8>> {
    let shared = base + 0x1_0000;
    let dual = variant == Variant::IndependentWrites;
    let smp = variant != Variant::Single;
    if smp {
        a.load_u64(0, 0xc400_0003); // PSCI CPU_ON64
        a.load_u64(1, 1);
        a.load_u64(2, base + 4096);
        a.orr_x(3, 31, 9); // AP context = iterations
        a.emit(0xd400_0002);
        a.subs_imm_x(31, 0, 0);
        guard(&mut a, 0);
        wait_flag(&mut a, shared);
        signal(&mut a, shared + 64);
    }
    store_loop(&mut a, shared + 4096);
    if dual {
        wait_flag(&mut a, shared + 128);
        a.load_u64(10, shared + 8192);
        a.ldr_x(11, 10);
        a.add_x(8, 8, 11);
    }
    finish(&mut a);
    if smp {
        pad(&mut a, 4096)?;
        a.orr_x(9, 31, 0);
        signal(&mut a, shared);
        if dual {
            wait_flag(&mut a, shared + 64);
            store_loop(&mut a, shared + 8192);
            signal(&mut a, shared + 128);
        }
        a.emit(0xd503_207f); // wfi until SYSTEM_OFF
        a.b_rel(-1);
    }
    Ok(a.into_linux_image())
}

fn signal(a: &mut A64Asm, addr: u64) {
    a.load_u64(10, addr);
    a.movz_x(11, 1, 0);
    a.emit(0xc89f_fd4b); // stlr x11,[x10]
}

fn wait_flag(a: &mut A64Asm, addr: u64) {
    a.load_u64(10, addr);
    a.emit(0xc8df_fd4b); // ldar x11,[x10]
    a.subs_imm_x(31, 11, 1);
    a.b_cond(1, -2);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64::real_os::TIER_A_CASES;
    use fyrun_arm64::ExitReason;
    use fyrun_machine_arm64::{
        Arm64Machine, Arm64MachineConfig, Arm64SmpRunner, SmpEngineKind,
        platform::linux_image::LinuxImage,
    };
    use fyrun_types::{Gpa, GuestMemory, VmmError};

    fn io(e: std::io::Error) -> VmmError {
        VmmError::Storage(e.to_string())
    }

    fn baremetal_cases() -> impl Iterator<Item = Case> {
        TIER_A_CASES.into_iter()
    }

    #[test]
    #[ignore = "export Tier A kernels for arm64_attribution.py --suite tier-a"]
    fn export_tier_a_images() -> Result<()> {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.debug/oracle/tier-a");
        std::fs::create_dir_all(&dir).map_err(io)?;
        for case in baremetal_cases() {
            let id = serde_json::to_value(case)
                .map_err(|e| fyrun_types::VmmError::Device(e.to_string()))?;
            let field = |name: &str| {
                id[name]
                    .as_str()
                    .ok_or_else(|| fyrun_types::VmmError::Device(format!("missing case {name}")))
            };
            let stem = format!("{}_{}", field("workload")?, field("variant")?);
            for engine in [Engine::Reims, Engine::Qemu] {
                let bytes = image(case, engine, case.iterations(), false)?;
                std::fs::write(dir.join(format!("{stem}-{engine:?}.img")), bytes).map_err(io)?;
            }
        }
        Ok(())
    }

    #[test]
    fn image_placement_and_empty_control() -> Result<()> {
        for case in baremetal_cases() {
            for (engine, ram) in [(Engine::Qemu, VIRT_RAM_BASE), (Engine::Reims, RAM_BASE)] {
                let hot = image(case, engine, 8, false)?;
                let cold = image(case, engine, 8, true)?;
                assert_eq!(hot.len(), cold.len());
                assert_ne!(hot, cold);
                assert_eq!(
                    LinuxImage::detect(&hot, ram, None)?.map(|h| h.load),
                    Some(ram + OFFSET)
                );
                assert!(hot.windows(4).any(|w| w == 0xd400_0002u32.to_le_bytes()));
            }
        }
        assert!(verify(b"DONE\n", "0000000000000000").is_err());
        assert!(verify(b"SUM=0000000000000001\nDONE\n", "0000000000000000").is_err());
        Ok(())
    }

    #[test]
    fn short_images_reach_psci_with_exact_uart() -> Result<()> {
        for case in baremetal_cases() {
            let mut cfg = Arm64MachineConfig::new(RAM_BASE, 32 << 20).with_vcpus(case.cores);
            cfg.entry_pc = RAM_BASE + OFFSET;
            cfg.exec_config.pauth_policy = fyrun_types::PauthPolicy::FullQarma5;
            cfg.exec_config.jit_code_cache_mib = 16;
            let m = Arm64Machine::new(cfg)?;
            let bytes = image(case, Engine::Reims, 8, false)?;
            m.memory().write_gpa(Gpa(RAM_BASE + OFFSET), &bytes)?;
            let out = Arm64SmpRunner::new(&m, SmpEngineKind::Jit)
                .run(m.initial_cpu_state(), 5_000_000)?;
            let cpu = &out.vcpus[0];
            assert_eq!(
                cpu.reason,
                ExitReason::SystemOff,
                "{case:?} {:?}",
                cpu.state
            );
            let uart = m.uart().tx_bytes()?;
            match case.variant {
                Variant::PacMmuOn => assert_eq!(uart, b"SUM=0000000000000024\nDONE\n"),
                Variant::Asid16 => assert_eq!(uart, b"SUM=0000000000003600\nDONE\n"),
                _ => {}
            }
            assert_eq!(
                uart,
                format!("SUM={:016x}\nDONE\n", checksum(case, 8)).as_bytes(),
                "{case:?} {:?}",
                cpu.state
            );
        }
        Ok(())
    }
}
