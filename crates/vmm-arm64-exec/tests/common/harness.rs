#![allow(dead_code)]
//! Shared AArch64 mini-assembler and machine helpers for `arm64_platform_*` tests.
use std::collections::BTreeMap;
pub use vmm_arm64_exec::platform::{
    AUX_BASE, Arm64MachineConfig, ECAM_BASE, GICD_BASE, GICR_BASE, ITS_BASE, PCI_MMIO_BASE,
    PL011_BASE, RAM_BASE, RTC_BASE,
};
use vmm_arm64_exec::{Arm64Machine, CpuState, Interpreter, RunOutcome, TranslationMode};
use vmm_contracts::{Gpa, GuestMemory};

pub const ENTRY_PA: u64 = RAM_BASE + 0x1000;
pub const VECTOR_PA: u64 = RAM_BASE + 0x2000;
pub const RESULT_PA: u64 = RAM_BASE + 0x8000;
pub const SCRATCH_PA: u64 = RAM_BASE + 0x9000;
pub const FDT_PA: u64 = RAM_BASE + 0x10_0000;
pub const DATA_PA: u64 = RAM_BASE + 0x20_0000;
pub const TEST_RAM_MIB: usize = 16;

pub const ICC_IAR1_EL1: u16 = 0xC660;
pub const ICC_EOIR1_EL1: u16 = 0xC661;
pub const ICC_SRE_EL1: u16 = 0xC665;
pub const ICC_PMR_EL1: u16 = 0xC230;
pub const ICC_IGRPEN1_EL1: u16 = 0xC667;
pub const ICC_SGI1R_EL1: u16 = 0xC65D;
pub const ICC_CTLR_EL1: u16 = 0xC664;
pub const ICC_BPR1_EL1: u16 = 0xC663;
pub const CNTFRQ_EL0: u16 = 0xDF00;
pub const CNTV_CTL_EL0: u16 = 0xDF19;
pub const CNTV_CVAL_EL0: u16 = 0xDF1A;
pub const CNTV_TVAL_EL0: u16 = 0xDF18;
pub const CNTP_CTL_EL0: u16 = 0xDF11;

pub const GICD_CTLR: u64 = GICD_BASE;
pub const GICD_ISENABLER1: u64 = GICD_BASE + 0x104;
pub const GICR0_CTLR: u64 = GICR_BASE;
pub const GICR0_WAKER: u64 = GICR_BASE + 0x14;
pub const GICR0_PROPBASER: u64 = GICR_BASE + 0x70;
pub const GICR0_IGROUPR0: u64 = GICR_BASE + 0x1_0080;
pub const GICR0_ISENABLER0: u64 = GICR_BASE + 0x1_0100;
pub const ITS_CTLR: u64 = ITS_BASE;
pub const ITS_CBASER: u64 = ITS_BASE + 0x80;
pub const ITS_CWRITER: u64 = ITS_BASE + 0x88;
pub const ITS_CREADR: u64 = ITS_BASE + 0x90;
pub const ITS_BASER0: u64 = ITS_BASE + 0x100;
pub const ITS_BASER1: u64 = ITS_BASE + 0x108;
pub const ITS_TRANSLATER: u64 = ITS_BASE + 0x1_0040;
pub const UART_BASE: u64 = PL011_BASE;
pub const UART_DR: u64 = PL011_BASE;
pub const UART_FR: u64 = PL011_BASE + 0x18;
pub const UART_IMSC: u64 = PL011_BASE + 0x38;
pub const UART_ICR: u64 = PL011_BASE + 0x44;
pub const RTC_DR: u64 = RTC_BASE;
pub const RTC_MR: u64 = RTC_BASE + 0x04;
pub const RTC_IMSC: u64 = RTC_BASE + 0x10;
pub const RTC_RIS: u64 = RTC_BASE + 0x14;
pub const RTC_ICR: u64 = RTC_BASE + 0x1C;
pub const AUX_BASE_PA: u64 = AUX_BASE;
pub const AUX_META_OFFSET: u64 = 0x2_0000;
pub const ECAM_PA: u64 = ECAM_BASE;
pub const PCI_MMIO_PA: u64 = PCI_MMIO_BASE;

pub fn ecam(slot: u8, function: u8, offset: u16) -> u64 {
    ECAM_PA | (u64::from(slot) << 15) | (u64::from(function) << 12) | u64::from(offset)
}

enum FixupKind {
    Branch,
    Link,
    Cond,
    Test,
}

struct Fixup {
    index: usize,
    label: String,
    kind: FixupKind,
}

pub struct Asm {
    words: Vec<u32>,
    labels: BTreeMap<String, usize>,
    fixups: Vec<Fixup>,
}

impl Asm {
    pub fn new() -> Self {
        Self {
            words: Vec::new(),
            labels: BTreeMap::new(),
            fixups: Vec::new(),
        }
    }

    pub fn emit(&mut self, word: u32) {
        self.words.push(word);
    }

    pub fn label(&mut self, name: &str) {
        self.labels.insert(name.to_owned(), self.words.len());
    }

    pub fn finish(mut self) -> Vec<u32> {
        for fixup in std::mem::take(&mut self.fixups) {
            let target = *self
                .labels
                .get(&fixup.label)
                .unwrap_or_else(|| panic!("undefined label {}", fixup.label))
                as i64;
            let pc = fixup.index as i64;
            let imm = target - pc;
            match fixup.kind {
                FixupKind::Branch => {
                    self.words[fixup.index] |= (imm as u32) & 0x03ff_ffff;
                }
                FixupKind::Link => {
                    self.words[fixup.index] |= (imm as u32) & 0x03ff_ffff;
                }
                FixupKind::Cond | FixupKind::Test => {
                    self.words[fixup.index] |= ((imm as u32) & 0x7ffff) << 5;
                }
            }
        }
        self.words
    }

    pub fn movz64(&mut self, rd: u8, imm16: u16, shift: u8) {
        let word =
            0xd280_0000 | (u32::from(shift / 16) << 21) | (u32::from(imm16) << 5) | u32::from(rd);
        self.emit(word);
    }

    pub fn movk64(&mut self, rd: u8, imm16: u16, shift: u8) {
        let word =
            0xf280_0000 | (u32::from(shift / 16) << 21) | (u32::from(imm16) << 5) | u32::from(rd);
        self.emit(word);
    }

    pub fn movz32(&mut self, rd: u8, imm16: u16, shift: u8) {
        let word =
            0x5280_0000 | (u32::from(shift / 16) << 21) | (u32::from(imm16) << 5) | u32::from(rd);
        self.emit(word);
    }

    pub fn movk32(&mut self, rd: u8, imm16: u16, shift: u8) {
        let word =
            0x7280_0000 | (u32::from(shift / 16) << 21) | (u32::from(imm16) << 5) | u32::from(rd);
        self.emit(word);
    }

    pub fn mov_imm(&mut self, rd: u8, value: u64) {
        for index in 0..4u8 {
            let chunk = ((value >> (16 * index)) & 0xffff) as u16;
            if index == 0 {
                self.movz64(rd, chunk, 0);
            } else if chunk != 0 {
                self.movk64(rd, chunk, 16 * index);
            }
        }
    }

    pub fn mov_imm32(&mut self, rd: u8, value: u32) {
        for index in 0..2u8 {
            let chunk = ((value >> (16 * index)) & 0xffff) as u16;
            if index == 0 {
                self.movz32(rd, chunk, 0);
            } else if chunk != 0 {
                self.movk32(rd, chunk, 16);
            }
        }
    }

    pub fn mov_reg(&mut self, rd: u8, rm: u8) {
        self.emit(0xaa00_03e0 | (u32::from(rm) << 16) | u32::from(rd));
    }

    pub fn add_imm(&mut self, rd: u8, rn: u8, imm: u32) {
        assert!(imm < 0x1000);
        self.emit(0x9100_0000 | (imm << 10) | (u32::from(rn) << 5) | u32::from(rd));
    }

    pub fn sub_imm(&mut self, rd: u8, rn: u8, imm: u32) {
        assert!(imm < 0x1000);
        self.emit(0xd100_0000 | (imm << 10) | (u32::from(rn) << 5) | u32::from(rd));
    }

    pub fn cmp_imm(&mut self, rn: u8, imm: u32) {
        assert!(imm < 0x1000);
        self.emit(0xf100_0000 | (imm << 10) | (u32::from(rn) << 5) | 31);
    }

    pub fn cmp_reg(&mut self, rn: u8, rm: u8) {
        self.emit(0xeb00_0000 | (u32::from(rm) << 16) | (u32::from(rn) << 5) | 31);
    }

    pub fn and_reg(&mut self, rd: u8, rn: u8, rm: u8) {
        self.emit(0x8a00_0000 | (u32::from(rm) << 16) | (u32::from(rn) << 5) | u32::from(rd));
    }

    pub fn orr_reg(&mut self, rd: u8, rn: u8, rm: u8) {
        self.emit(0xaa00_0000 | (u32::from(rm) << 16) | (u32::from(rn) << 5) | u32::from(rd));
    }

    pub fn eor_reg(&mut self, rd: u8, rn: u8, rm: u8) {
        self.emit(0xca00_0000 | (u32::from(rm) << 16) | (u32::from(rn) << 5) | u32::from(rd));
    }

    pub fn lsl_imm(&mut self, rd: u8, rn: u8, shift: u8) {
        assert!(shift < 64);
        let immr = (64 - u32::from(shift)) & 63;
        let imms = 63 - u32::from(shift);
        self.emit(0xd340_0000 | (immr << 16) | (imms << 10) | (u32::from(rn) << 5) | u32::from(rd));
    }

    pub fn lsr_imm(&mut self, rd: u8, rn: u8, shift: u8) {
        assert!(shift < 64);
        let immr = u32::from(shift);
        let imms = 63 - u32::from(shift);
        self.emit(0xd340_0000 | (immr << 16) | (imms << 10) | (u32::from(rn) << 5) | u32::from(rd));
    }

    pub fn ldr64(&mut self, rt: u8, rn: u8, offset: u32) {
        assert!(offset.is_multiple_of(8) && offset / 8 < 0x1000);
        self.emit(0xf940_0000 | ((offset / 8) << 10) | (u32::from(rn) << 5) | u32::from(rt));
    }

    pub fn str64(&mut self, rt: u8, rn: u8, offset: u32) {
        assert!(offset.is_multiple_of(8) && offset / 8 < 0x1000);
        self.emit(0xf900_0000 | ((offset / 8) << 10) | (u32::from(rn) << 5) | u32::from(rt));
    }

    pub fn ldr32(&mut self, rt: u8, rn: u8, offset: u32) {
        assert!(offset.is_multiple_of(4) && offset / 4 < 0x1000);
        self.emit(0xb940_0000 | ((offset / 4) << 10) | (u32::from(rn) << 5) | u32::from(rt));
    }

    pub fn str32(&mut self, rt: u8, rn: u8, offset: u32) {
        assert!(offset.is_multiple_of(4) && offset / 4 < 0x1000);
        self.emit(0xb900_0000 | ((offset / 4) << 10) | (u32::from(rn) << 5) | u32::from(rt));
    }

    pub fn ldrb(&mut self, rt: u8, rn: u8, offset: u32) {
        assert!(offset < 0x1000);
        self.emit(0x3940_0000 | (offset << 10) | (u32::from(rn) << 5) | u32::from(rt));
    }

    pub fn strb(&mut self, rt: u8, rn: u8, offset: u32) {
        assert!(offset < 0x1000);
        self.emit(0x3900_0000 | (offset << 10) | (u32::from(rn) << 5) | u32::from(rt));
    }

    pub fn mrs(&mut self, rt: u8, id: u16) {
        self.emit(0xd520_0000 | (u32::from(id) << 5) | u32::from(rt));
    }

    pub fn msr(&mut self, id: u16, rt: u8) {
        self.emit(0xd500_0000 | (u32::from(id) << 5) | u32::from(rt));
    }

    pub fn daif_clr(&mut self, mask: u8) {
        self.emit(0xd503_40ff | (u32::from(mask) << 8));
    }

    pub fn daif_set(&mut self, mask: u8) {
        self.emit(0xd503_40df | (u32::from(mask) << 8));
    }

    pub fn wfi(&mut self) {
        self.emit(0xd503_207f);
    }

    pub fn nop(&mut self) {
        self.emit(0xd503_201f);
    }

    pub fn eret(&mut self) {
        self.emit(0xd69f_03e0);
    }

    pub fn hvc(&mut self, imm: u16) {
        self.emit(0xd400_0002 | (u32::from(imm) << 5));
    }

    pub fn smc(&mut self, imm: u16) {
        self.emit(0xd400_0003 | (u32::from(imm) << 5));
    }

    pub fn b(&mut self, label: &str) {
        let index = self.words.len();
        self.emit(0x1400_0000);
        self.fixups.push(Fixup {
            index,
            label: label.to_owned(),
            kind: FixupKind::Branch,
        });
    }

    pub fn bl(&mut self, label: &str) {
        let index = self.words.len();
        self.emit(0x9400_0000);
        self.fixups.push(Fixup {
            index,
            label: label.to_owned(),
            kind: FixupKind::Link,
        });
    }

    pub fn bcond(&mut self, cond: u8, label: &str) {
        let index = self.words.len();
        self.emit(0x5400_0000 | u32::from(cond & 15));
        self.fixups.push(Fixup {
            index,
            label: label.to_owned(),
            kind: FixupKind::Cond,
        });
    }

    pub fn cbz(&mut self, rt: u8, label: &str, wide: bool) {
        let index = self.words.len();
        self.emit(0x3400_0000 | (u32::from(wide) << 31) | u32::from(rt));
        self.fixups.push(Fixup {
            index,
            label: label.to_owned(),
            kind: FixupKind::Test,
        });
    }

    pub fn cbnz(&mut self, rt: u8, label: &str, wide: bool) {
        let index = self.words.len();
        self.emit(0x3500_0000 | (u32::from(wide) << 31) | u32::from(rt));
        self.fixups.push(Fixup {
            index,
            label: label.to_owned(),
            kind: FixupKind::Test,
        });
    }

    pub fn br(&mut self, rn: u8) {
        self.emit(0xd61f_0000 | (u32::from(rn) << 5));
    }

    pub fn ret(&mut self) {
        self.emit(0xd65f_03c0);
    }
}

pub const COND_EQ: u8 = 0;
pub const COND_NE: u8 = 1;
pub const COND_GE: u8 = 10;

pub fn vector_table(handler: &[u32]) -> Vec<u32> {
    let mut words = vec![0x1400_0000u32; 0x800 / 4];
    let start = 0x280 / 4;
    assert!(start + handler.len() <= words.len());
    words[start..start + handler.len()].copy_from_slice(handler);
    words
}

pub fn write_words(memory: &vmm_core::memory::GuestMemoryManager, pa: u64, words: &[u32]) {
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    memory.write_gpa(Gpa(pa), &bytes).unwrap();
}

pub fn read_u64(memory: &vmm_core::memory::GuestMemoryManager, pa: u64) -> u64 {
    let mut buf = [0u8; 8];
    memory.read_gpa(Gpa(pa), &mut buf).unwrap();
    u64::from_le_bytes(buf)
}

pub fn read_u8(memory: &vmm_core::memory::GuestMemoryManager, pa: u64) -> u8 {
    let mut buf = [0u8; 1];
    memory.read_gpa(Gpa(pa), &mut buf).unwrap();
    buf[0]
}

pub fn read_u16(memory: &vmm_core::memory::GuestMemoryManager, pa: u64) -> u16 {
    let mut buf = [0u8; 2];
    memory.read_gpa(Gpa(pa), &mut buf).unwrap();
    u16::from_le_bytes(buf)
}

pub fn read_u32(memory: &vmm_core::memory::GuestMemoryManager, pa: u64) -> u32 {
    let mut buf = [0u8; 4];
    memory.read_gpa(Gpa(pa), &mut buf).unwrap();
    u32::from_le_bytes(buf)
}

pub fn read_bytes(memory: &vmm_core::memory::GuestMemoryManager, pa: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    memory.read_gpa(Gpa(pa), &mut buf).unwrap();
    buf
}

pub fn build_machine(ram_mib: usize, vcpus: u16) -> Arm64Machine {
    let config = Arm64MachineConfig::new(RAM_BASE, (ram_mib as u64) << 20).with_vcpus(vcpus);
    Arm64Machine::new(config).unwrap()
}

pub fn run_interpreter(
    machine: Arm64Machine,
    cpu: CpuState,
    budget: u64,
) -> (Interpreter<Arm64Machine>, RunOutcome) {
    let mut vm = Interpreter::new(
        vmm_arm64_exec::default_macos_config(),
        TranslationMode::SoftTlb,
        machine,
        0,
    )
    .unwrap();
    vm.replace_state(cpu).unwrap();
    let outcome = vm.run(budget).unwrap();
    (vm, outcome)
}

#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
pub fn run_jit(
    machine: Arm64Machine,
    cpu: CpuState,
    budget: u64,
) -> (
    vmm_arm64_exec::jit::Tier1JitEngine<Arm64Machine>,
    RunOutcome,
) {
    let mut engine = vmm_arm64_exec::jit::Tier1JitEngine::new(
        vmm_arm64_exec::default_macos_config(),
        machine,
        0,
    )
    .unwrap();
    engine.replace_state(cpu).unwrap();
    let outcome = engine.run(budget).unwrap();
    (engine, outcome)
}

pub fn store_result(asm: &mut Asm, reg: u8, index: u32) {
    asm.mov_imm(20, RESULT_PA + u64::from(index) * 8);
    asm.str64(reg, 20, 0);
}

pub fn hvc_system_off(asm: &mut Asm) {
    asm.mov_imm(0, 0x8400_0008);
    asm.hvc(0);
    asm.label("halt");
    asm.b("halt");
}
