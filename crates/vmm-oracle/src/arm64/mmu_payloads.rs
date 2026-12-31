//! E003 EL1 Images for QEMU virt. All addresses use the E002 128 MiB RAM layout.

use vmm_contracts::{PauthPolicy, TcrGranule, VmmError};

use super::payloads::{
    A64Asm, VIRT_PL011_UART_BASE, VIRT_RAM_BASE, VIRT_STACK_BASE, VIRT_WALK_BUFFER_BASE,
};

pub const IMAGE_PA: u64 = VIRT_RAM_BASE + 0x80000;
pub const WINDOW_VA: u64 = 1 << 36;
pub const PAGES: u64 = 256;
pub const MAIR_EL1: u64 = 0xff00; // Attr0 Device-nGnRnE, Attr1 Normal WB RA WA.

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MmuWorkload {
    MmuTlbWalk4K,
    MmuTlbWalk16K,
    XnuMixedTrace,
}

impl MmuWorkload {
    pub const ALL: [Self; 3] = [Self::MmuTlbWalk4K, Self::MmuTlbWalk16K, Self::XnuMixedTrace];

    pub const fn granule(self) -> TcrGranule {
        match self {
            Self::MmuTlbWalk4K => TcrGranule::Granule4K,
            Self::MmuTlbWalk16K | Self::XnuMixedTrace => TcrGranule::Granule16K,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct MmuPayload {
    pub bytes: Vec<u8>,
    pub code_end: usize,
    pub ttbr0_el1: u64,
    pub tcr_el1: u64,
    pub expected_uart: String,
    /// Dynamic instructions in the nested loop only, excluding setup and verification.
    pub guest_insns: u64,
}

struct Tables {
    root: u64,
    entries: usize,
    shifts: [u32; 3],
    words: Vec<u64>,
}

impl Tables {
    fn new(page: u64) -> Self {
        let offset = page.trailing_zeros();
        let stride = offset - 3;
        let entries = 1usize << stride;
        Self {
            root: IMAGE_PA + page,
            entries,
            shifts: [offset + 2 * stride, offset + stride, offset],
            words: vec![0; entries],
        }
    }

    fn map(&mut self, va: u64, pa: u64, attrs: u64) -> Result<(), VmmError> {
        let mut base = 0;
        for shift in self.shifts {
            let slot = base + ((va >> shift) as usize & (self.entries - 1));
            if shift == self.shifts[2] {
                if self.words[slot] != 0 {
                    return Err(VmmError::MemoryMap(format!("duplicate E003 VA {va:#x}")));
                }
                self.words[slot] = pa | attrs | 3; // L3 page
                break;
            }
            if self.words[slot] == 0 {
                let next = self.words.len();
                self.words.resize(next + self.entries, 0);
                self.words[slot] = (self.root + next as u64 * 8) | 3; // table
            }
            base = (((self.words[slot] & !3) - self.root) / 8) as usize;
        }
        Ok(())
    }

    fn populate(&mut self, page: u64) -> Result<(), VmmError> {
        const AF: u64 = 1 << 10;
        const UXN: u64 = 1 << 54;
        const PXN: u64 = 1 << 53;
        const NORMAL: u64 = AF | (3 << 8) | (1 << 2); // Inner shareable, Attr1
        const DATA: u64 = NORMAL | UXN | PXN;
        self.map(IMAGE_PA, IMAGE_PA, NORMAL | UXN | (2 << 6))?; // EL1 RO, executable
        self.map(
            VIRT_PL011_UART_BASE,
            VIRT_PL011_UART_BASE,
            AF | (2 << 8) | UXN | PXN,
        )?;
        self.map(VIRT_STACK_BASE - page, VIRT_STACK_BASE - page, DATA)?;
        for i in 0..PAGES {
            let pa = VIRT_WALK_BUFFER_BASE + i * page;
            self.map(pa, pa, DATA)?;
            self.map(WINDOW_VA + i * page, pa, DATA)?;
        }
        Ok(())
    }
}

/// One sweep updates every page. The 32-bit NEON lane must never overflow.
pub fn build_mmu_payload(
    kind: MmuWorkload,
    policy: PauthPolicy,
    sweeps: u32,
) -> Result<MmuPayload, VmmError> {
    if policy == PauthPolicy::ImpdefFast {
        return Err(VmmError::Unsupported("E003 needs FullQarma5 or NullCompat"));
    }
    build_tier2_mmu_payload(kind, policy, sweeps)
}

pub(super) fn build_tier2_mmu_payload(
    kind: MmuWorkload,
    policy: PauthPolicy,
    sweeps: u32,
) -> Result<MmuPayload, VmmError> {
    if sweeps == 0 || sweeps > (u32::MAX - PAGES as u32) / 3 {
        return Err(VmmError::InvalidConfig("invalid E003 sweep count".into()));
    }
    let full = match policy {
        PauthPolicy::FullQarma5 | PauthPolicy::ImpdefFast => true,
        PauthPolicy::NullCompat => false,
        _ => return Err(VmmError::Unsupported("E003 needs FullQarma5 or NullCompat")),
    };
    let page = u64::from(kind.granule().bytes());
    let mut tables = Tables::new(page);
    tables.populate(page)?;

    // 39-bit TTBR0 VA (start at L1), 40-bit PA, WB RA WA, Inner Shareable.
    // Disable TTBR1 walks, with valid T1SZ and TG1 (4K) even when unused.
    let tg0 = if kind.granule() == TcrGranule::Granule4K {
        0
    } else {
        2
    };
    let tcr = (2u64 << 32)
        | (2 << 30)
        | (1 << 23)
        | (25 << 16)
        | (tg0 << 14)
        | (3 << 12)
        | (1 << 10)
        | (1 << 8)
        | 25;
    let mixed = kind == MmuWorkload::XnuMixedTrace;
    let mut a = A64Asm::new();
    enable_mmu(&mut a, tables.root, tcr);
    a.load_u64(15, page);
    // Initialize through the identity mapping with distinct descending seeds.
    a.load_u64(10, VIRT_WALK_BUFFER_BASE);
    a.orr_x(12, 31, 10);
    a.movz_x(13, PAGES as u16, 0);
    let seed = a.pc();
    a.str_x(13, 12);
    next_page(&mut a, seed);
    a.emit(0xd503_3f9f); // dsb sy

    if mixed {
        init_mixed(&mut a);
    }
    a.load_u64(9, WINDOW_VA);
    a.load_u64(11, sweeps.into());
    let outer = a.pc();
    a.orr_x(12, 31, 9);
    a.movz_x(13, PAGES as u16, 0);
    let inner = a.pc();
    a.ldr_x(14, 12);
    if mixed {
        mixed_update(&mut a, full);
    } else {
        a.add_imm_x(14, 14, 1);
    }
    a.str_x(14, 12);
    next_page(&mut a, inner);
    // Skip the four literal words, untaken arm and failure-only PSCI stub.
    let per_page = a.pc() - inner - if mixed { 4 + 2 + 4 } else { 0 };
    a.subs_imm_x(11, 11, 1);
    a.b_cond(1, outer as i32 - a.pc() as i32);
    a.emit(0xd503_3f9f); // dsb sy
    if mixed {
        a.subs_x(31, 24, 31); // Did any signature change the pointer?
        require(&mut a, if full { 1 } else { 0 });
    }

    // Read back through the original PA aliases. Emit the actual sum, never a baked answer.
    a.movz_x(8, 0, 0);
    a.orr_x(12, 31, 10);
    a.movz_x(13, PAGES as u16, 0);
    let sum = a.pc();
    a.ldr_x(14, 12);
    a.add_x(8, 8, 14);
    next_page(&mut a, sum);
    let prefix = format!("E003:MMU=ON:TG={}K:{kind:?}:{policy:?}:SUM=", page / 1024);
    a.emit_uart_init();
    a.emit_uart_str(&prefix);
    emit_hex_sum(&mut a);
    a.emit_uart_str("\n");
    a.emit_psci_system_off();
    let mut bytes = a.into_linux_image();
    let code_end = bytes.len();
    if code_end > page as usize {
        return Err(VmmError::MemoryMap("E003 code overlaps L1".into()));
    }
    bytes.resize(page as usize, 0);
    bytes.extend(tables.words.into_iter().flat_map(u64::to_le_bytes));
    let size = bytes.len() as u64;
    bytes[16..24].copy_from_slice(&size.to_le_bytes());
    let flags = if page == 4096 { 2u64 } else { 4 };
    bytes[24..32].copy_from_slice(&flags.to_le_bytes());
    let checksum = PAGES * (PAGES + 1) / 2 + PAGES * u64::from(sweeps) * if mixed { 2 } else { 1 };
    Ok(MmuPayload {
        bytes,
        code_end,
        ttbr0_el1: tables.root,
        tcr_el1: tcr,
        expected_uart: format!("{prefix}{checksum:016x}\n"),
        guest_insns: (per_page as u64 * PAGES + 4) * u64::from(sweeps),
    })
}

// A failed invariant shuts down without printing a success line.
fn require(a: &mut A64Asm, condition: u32) {
    a.b_cond(condition, 5);
    a.emit_psci_system_off();
}

fn enable_mmu(a: &mut A64Asm, root: u64, tcr: u64) {
    a.load_u64(0, MAIR_EL1);
    a.emit(0xd518_a200); // msr mair_el1, x0
    a.load_u64(2, tcr);
    a.emit(0xd518_2042); // msr tcr_el1, x2
    a.load_u64(0, root);
    a.emit(0xd518_2000); // msr ttbr0_el1, x0
    a.emit(0xd503_3f9f); // dsb sy
    a.emit(0xd503_3fdf); // isb
    a.emit(0xd508_871f); // tlbi vmalle1
    a.emit(0xd503_3f9f); // dsb sy
    a.emit(0xd503_3fdf); // isb
    a.emit(0xd538_1000); // mrs x0, sctlr_el1
    a.load_u64(1, 0x8000_1005); // EnIA, I, C, M
    a.orr_x(0, 0, 1);
    a.emit(0xd518_1000); // msr sctlr_el1, x0
    a.emit(0xd503_3fdf); // isb
    a.emit(0xd538_1000); // mrs x0, sctlr_el1
    a.load_u64(1, 0x1005);
    a.emit(0x8a01_0000); // and x0, x0, x1
    a.subs_x(31, 0, 1);
    require(a, 0);
    a.emit(0xd538_2040); // mrs x0, tcr_el1
    a.subs_x(31, 0, 2);
    require(a, 0);
}

fn next_page(a: &mut A64Asm, start: usize) {
    a.add_x(12, 12, 15);
    a.subs_imm_x(13, 13, 1);
    a.b_cond(1, start as i32 - a.pc() as i32);
}

fn init_mixed(a: &mut A64Asm) {
    a.load_u64(0, 3 << 20);
    a.emit(0xd518_1040); // msr cpacr_el1, x0
    a.emit(0xd503_3fdf); // isb
    a.load_u64(1, VIRT_STACK_BASE - 16);
    a.add_imm_x(31, 1, 0); // mov sp, x1
    a.movz_x(24, 0, 0);
}

fn mixed_update(a: &mut A64Asm, full: bool) {
    a.emit(0xf900_03ee); // str x14, [sp]
    a.emit(0x9240_01a0); // and x0, x13, #1
    if a.pc().is_multiple_of(2) {
        a.emit(0xd503_201f); // nop for 8-byte table alignment
    }
    a.emit(0x1000_0070); // adr x16, .+12
    a.emit(0xf860_7a11); // ldr x17, [x16, x0, lsl #3]
    a.emit(0xd61f_0220); // br x17
    let first = IMAGE_PA + 64 + (a.pc() as u64 + 4) * 4;
    for target in [first, first + 8] {
        a.emit(target as u32);
        a.emit((target >> 32) as u32);
    }
    a.movz_x(3, 1, 0);
    a.b_rel(3);
    a.movz_x(3, 3, 0);
    a.b_rel(1);
    a.emit(0xf940_03ee); // ldr x14, [sp]
    a.dup_4s(0, 14);
    a.dup_4s(1, 3);
    a.add_4s(0, 0, 1);
    a.umov_w_s0(14, 0);
    a.orr_x(30, 31, 12);
    // The E002 runtime supports pauth=off via HINTs only. Both pairs use X30 and SP.
    a.emit(if full { 0xdac1_03fe } else { 0xd503_233f }); // pacia x30, sp / paciasp
    a.eor_x(0, 30, 12);
    a.orr_x(24, 24, 0);
    a.emit(if full { 0xdac1_13fe } else { 0xd503_23bf }); // autia x30, sp / autiasp
    a.subs_x(31, 30, 12);
    require(a, 0); // authenticated pointer must round-trip
    a.emit(0xd53b_e041); // mrs x1, cntvct_el0 (excluded from checksum)
}

pub(super) fn emit_hex_sum(a: &mut A64Asm) {
    for shift in (0..64).step_by(4).rev() {
        // ubfx x20, x8, #shift, #4
        a.emit(0xd340_0114 | (shift << 16) | ((shift + 3) << 10));
        a.subs_imm_x(31, 20, 10);
        a.b_cond(3, 2); // b.lo decimal
        a.add_imm_x(20, 20, 39);
        a.add_imm_x(20, 20, 48);
        a.str_w(20, 19);
    }
}
