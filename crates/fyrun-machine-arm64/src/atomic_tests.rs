use crate::platform::RAM_BASE;
use crate::{Arm64Machine, Arm64MachineConfig};
use fyrun_types::{Gpa, GuestMemory, VmmError};

fn write_words(m: &Arm64Machine, pa: u64, words: &[u32]) -> Result<(), VmmError> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.memory().write_gpa(Gpa(pa), &bytes)
}

/// R1-02: 128-bit `CASP` (`LOCK CMPXCHG16B`) is single-copy atomic against a concurrent
/// lock-free native JIT reader (`LDR X; DMB ISHLD; LDR X`) in both word orders.
#[test]
#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
fn casp_128bit_single_copy_atomic_vs_concurrent_native_jit_reader() -> Result<(), VmmError> {
    use crate::ExitReason;
    use fyrun_jit::Tier1JitEngine;
    if !std::arch::is_x86_feature_detected!("cmpxchg16b") {
        return Ok(());
    }
    const ITERS: u64 = 30_000;
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
    let (code0, code1) = (RAM_BASE + 0x1_0000, RAM_BASE + 0x2_0000);
    let (data_pa, done_pa, ready_pa) = (
        RAM_BASE + 0x8_0000,
        RAM_BASE + 0x8_0040,
        RAM_BASE + 0x8_0080,
    );
    // vCPU 0: spin on ready_pa, then ITERS x CASPAL X0,X1,X2,X3,[X10] advancing (v,v)->(v+1,v+1).
    write_words(
        &m,
        code0,
        &[
            0xf940_01a4, // LDR X4, [X13]
            0xb4ff_ffe4, // CBZ X4, -4
            0x4860_fd42, // CASPAL X0, X1, X2, X3, [X10]
            0x9100_0040, // ADD X0, X2, #0
            0x9100_0061, // ADD X1, X3, #0
            0x9100_0442, // ADD X2, X2, #1
            0x9100_0463, // ADD X3, X3, #1
            0xf100_056b, // SUBS X11, X11, #1
            0x54ff_ff41, // B.NE -24 (back to CASPAL)
            0xd280_0024, // MOV X4, #1
            0xd503_3bbf, // DMB ISH
            0xf900_0184, // STR X4, [X12]
            0xd503_207f, // WFI -> ExitReason::Wfi
        ],
    )?;
    // vCPU 1: set ready_pa=1, then lock-free native JIT reads lo->hi (assert lo<=hi) & hi->lo (assert hi<=lo).
    write_words(
        &m,
        code1,
        &[
            0xd280_0024, // MOV X4, #1
            0xf900_01a4, // STR X4, [X13]
            0xd503_3bbf, // DMB ISH
            0xf940_0140, // LDR X0, [X10]
            0xd503_39bf, // DMB ISHLD
            0xf940_0541, // LDR X1, [X10, #8]
            0xeb01_001f, // CMP X0, X1
            0x9a9f_97e5, // CSET X5, HI (torn if lo > hi)
            0x8b05_0294, // ADD X20, X20, X5
            0xf940_0541, // LDR X1, [X10, #8]
            0xd503_39bf, // DMB ISHLD
            0xf940_0140, // LDR X0, [X10]
            0xeb00_003f, // CMP X1, X0
            0x9a9f_97e5, // CSET X5, HI (torn if hi > lo)
            0x8b05_02b5, // ADD X21, X21, X5
            0x9100_06d6, // ADD X22, X22, #1
            0xf940_0184, // LDR X4, [X12]
            0xb4ff_fe44, // CBZ X4, -56 (back to LDR X0)
            0xd503_207f, // WFI -> ExitReason::Wfi
        ],
    )?;
    let cfg = m.config().exec_config;
    let mut s0 = m.initial_cpu_state();
    s0.pc = code0;
    (s0.x[0], s0.x[1], s0.x[2], s0.x[3]) = (0, 0, 1, 1);
    (s0.x[10], s0.x[11], s0.x[12], s0.x[13]) = (data_pa, ITERS, done_pa, ready_pa);
    let mut s1 = m.initial_cpu_state();
    s1.pc = code1;
    (s1.x[10], s1.x[12], s1.x[13]) = (data_pa, done_pa, ready_pa);
    (s1.x[20], s1.x[21], s1.x[22]) = (0, 0, 0);
    let mut j0 = Tier1JitEngine::new(cfg, m.vcpu_platform(0)?, 0)?;
    let mut j1 = Tier1JitEngine::new(cfg, m.vcpu_platform(1)?, 1)?;
    j0.replace_state(s0)?;
    j1.replace_state(s1)?;
    let join_err = |_| VmmError::InvalidConfig("vcpu thread panicked".into());
    let ((reason0, x0), (reason1, x1, stats1)) = std::thread::scope(|sc| -> Result<_, VmmError> {
        let t1 = sc.spawn(move || -> Result<_, VmmError> {
            loop {
                let out = j1.run(100_000)?;
                if out.reason != ExitReason::Budget {
                    return Ok((out.reason, j1.state().x, j1.stats()));
                }
            }
        });
        let t0 = sc.spawn(move || -> Result<_, VmmError> {
            loop {
                let out = j0.run(100_000)?;
                if out.reason != ExitReason::Budget {
                    return Ok((out.reason, j0.state().x));
                }
            }
        });
        Ok((t0.join().map_err(join_err)??, t1.join().map_err(join_err)??))
    })?;
    assert_eq!((reason0, reason1), (ExitReason::Wfi, ExitReason::Wfi));
    assert_eq!((x0[0], x0[1]), (ITERS, ITERS));
    let mut pair = [0u8; 16];
    m.memory().read_gpa(Gpa(data_pa), &mut pair)?;
    let word = u128::from_le_bytes(pair);
    assert_eq!((word as u64, (word >> 64) as u64), (ITERS, ITERS));
    assert_eq!((x1[20], x1[21]), (0, 0));
    assert!(x1[22] > 0 && stats1.fast_hits > 0 && stats1.native_retired > 0);
    Ok(())
}

/// R2-P1: SMP 128-bit `CASP`/`STXP` rejects cleanly when `cas_pair_ram` returns `Ok(None)`.
#[test]
fn smp_128bit_casp_and_stxp_reject_without_cx16_instead_of_tearing() -> Result<(), VmmError> {
    use crate::{Interpreter, Platform, TranslationMode};
    use fyrun_types::BusAccessResult;
    struct NoCx16Smp<P>(P);
    impl<P: Platform> Platform for NoCx16Smp<P> {
        fn read(&mut self, g: Gpa, b: &mut [u8]) -> Result<BusAccessResult, VmmError> {
            self.0.read(g, b)
        }
        fn write(&mut self, g: Gpa, b: &[u8]) -> Result<BusAccessResult, VmmError> {
            self.0.write(g, b)
        }
        fn is_smp(&self) -> bool {
            true
        }
        fn is_ram_pa(&self, p: Gpa, l: usize) -> bool {
            self.0.is_ram_pa(p, l)
        }
        fn exclusive_monitor(&self) -> Option<&std::sync::Arc<crate::atomic::ExclusiveMonitor>> {
            self.0.exclusive_monitor()
        }
    }
    let m = Arm64Machine::new(Arm64MachineConfig::new(RAM_BASE, 4 << 20).with_vcpus(2))?;
    let (pc, data_pa) = (m.initial_cpu_state().pc, RAM_BASE + 0x8_0000);
    // CASPAL X0,X1,X2,X3,[X10]; LDAXP X0,X1,[X10]; STLXP W4,X2,X3,[X10]
    write_words(&m, pc, &[0x4860_fd42, 0xc87f_8540, 0xc824_8d42])?;
    let mut s = m.initial_cpu_state();
    (s.x[0], s.x[1], s.x[2], s.x[3], s.x[10]) = (0, 0, 1, 1, data_pa);
    let mut vm = Interpreter::new(
        m.config().exec_config,
        TranslationMode::SoftTlb,
        NoCx16Smp(m.vcpu_platform(0)?),
        0,
    )?;
    vm.replace_state(s.clone())?;
    assert!(matches!(vm.run(1), Err(VmmError::Unsupported(_))));
    s.pc = pc + 4;
    vm.replace_state(s)?;
    assert_eq!(vm.run(1)?.retired, 1); // LDAXP succeeds
    assert!(matches!(vm.run(1), Err(VmmError::Unsupported(_)))); // STLXP rejects
    Ok(())
}
