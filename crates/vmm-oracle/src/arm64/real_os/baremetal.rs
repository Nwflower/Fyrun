//! EL1 stage-1 switching and the lower-EL AArch64 synchronous vector.
use super::{
    Result, Variant,
    payloads::{finish, guard, pad, repeat},
};
use crate::arm64::payloads::A64Asm;

const ISB: u32 = 0xd503_3fdf;
const ERET: u32 = 0xd69f_03e0;
// 39-bit VA, 40-bit PA, AS=1 (16-bit ASIDs), EPD1, WBWA inner-shareable.
const TCR: u64 = 0x12_8099_3519;

const NORMAL: u64 = 0x703; // AF, inner shareable, L3 page
const USER: u64 = NORMAL | 0x840; // nG, AP[1]

fn enable_mmu(a: &mut A64Asm, tcr: u64, extra: u64) {
    a.load_u64(0, 0xff);
    a.emit(0xd518_a200); // mair_el1
    a.load_u64(0, tcr);
    a.emit(0xd518_2040);
    a.emit(0xd518_200c); // ttbr0_el1,x12
    a.emit(0xd503_3f9f);
    a.emit(ISB);
    a.emit(0xd508_871f); // tlbi vmalle1
    a.emit(0xd503_3f9f);
    a.emit(ISB);
    a.emit(0xd538_1011); // preserve original SCTLR_EL1 in x17
    a.load_u64(1, 0x1005 | extra);
    a.orr_x(0, 17, 1);
    a.emit(0xd518_1000);
    a.emit(ISB);
}

fn disable_mmu(a: &mut A64Asm) {
    a.emit(0xd503_3f9f);
    a.emit(0xd518_1011);
    a.emit(ISB);
}

fn put(bytes: &mut [u8], offset: u64, value: u64) {
    let start = offset as usize;
    bytes[start..start + 8].copy_from_slice(&value.to_le_bytes());
}

// All mapped VAs stay in the same L2 span at either granule.
fn map_pages(bytes: &mut [u8], base: u64, table: u64, page: u64, pages: &[(u64, u64)]) {
    let shift = page.trailing_zeros();
    let stride = shift - 3;
    let slot = |va, level| ((va >> (shift + stride * (3u32 - level))) & (page / 8 - 1)) * 8;
    let leaf = table + 2 * page;
    put(bytes, table - base + slot(base, 1), (table + page) | 3);
    put(bytes, table - base + page + slot(base, 2), leaf | 3);
    for &(va, descriptor) in pages {
        put(bytes, leaf - base + slot(va, 3), descriptor);
    }
}

pub(super) fn context(mut a: A64Asm, base: u64, variant: Variant) -> Result<Vec<u8>> {
    let large = variant == Variant::Granule16k;
    let page = if large { 16384 } else { 4096 };
    let root = base + page;
    // x14/x15 are load destinations, x17 holds the original SCTLR.
    let regs = [
        12, 13, 16, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30,
    ];
    let regs = if variant == Variant::Asid16 {
        &regs[..]
    } else {
        &regs[..2]
    };
    let kernel = root + regs.len() as u64 * 3 * page;
    let user = kernel + page;
    a.load_u64(10, kernel);
    a.load_u64(11, user);
    for (i, &reg) in regs.iter().enumerate() {
        let i = i as u64;
        a.load_u64(reg, (root + i * 3 * page) | ((i + 1) << 48));
    }
    enable_mmu(&mut a, TCR | if large { 2 << 14 } else { 0 }, 0);
    let start = a.pc();
    for &reg in regs.iter().rev() {
        a.emit(0xd518_2000 | reg);
        a.emit(ISB);
        a.emit(0xd500_409f); // msr pan,#0
        a.ldr_x(14, 11);
        a.emit(0xd500_419f); // msr pan,#1
        a.ldr_x(15, 10);
        a.add_x(8, 8, 14);
        a.add_x(8, 8, 15);
    }
    repeat(&mut a, 9, start);
    disable_mmu(&mut a);
    finish(&mut a);
    pad(&mut a, page as usize)?;
    let mut bytes = a.into_linux_image();
    bytes.resize((user - base) as usize + regs.len() * page as usize, 0);
    put(&mut bytes, kernel - base, 7);
    for i in 0..regs.len() as u64 {
        let physical = user + i * page;
        map_pages(
            &mut bytes,
            base,
            root + i * 3 * page,
            page,
            &[
                (base, base | NORMAL),
                (kernel, kernel | NORMAL),
                (user, physical | USER),
            ],
        );
        put(&mut bytes, physical - base, 11 + 12 * i);
    }
    Ok(bytes)
}

pub(super) fn syscall(mut a: A64Asm, base: u64, variant: Variant) -> Result<Vec<u8>> {
    a.load_u64(0, base + 0x8000);
    a.emit(0xd518_c000); // VBAR_EL1
    let mmu = variant == Variant::PacMmuOn;
    let table = base + 0x3000;
    if mmu {
        a.load_u64(10, base + 0x2000);
        a.load_u64(11, base + 0x9000);
        a.load_u64(12, table);
        enable_mmu(&mut a, TCR, 1 << 31);
    } else {
        a.load_u64(0, TCR);
        a.emit(0xd518_2040);
        a.emit(0xd538_1000);
        a.load_u64(1, 1 << 31);
        a.orr_x(0, 0, 1);
        a.emit(0xd518_1000); // SCTLR_EL1.EnIA
    }
    a.load_u64(0, base + 0x1_0000);
    a.add_imm_x(31, 0, 0);
    a.load_u64(0, base + 0x1000);
    a.emit(0xd518_4020); // ELR_EL1
    a.load_u64(0, 0x3c0); // EL0t, DAIF masked
    a.emit(0xd518_4000);
    a.movz_x(14, 0, 0); // aggregate PAC changes
    a.movz_x(15, 0, 0); // completed ERETs
    a.orr_x(16, 31, 9);
    a.emit(ISB);
    a.emit(ERET);

    pad(&mut a, 0x1000)?;
    let user = a.pc();
    if mmu {
        a.ldr_x(12, 10); // Exercise the EL0 data TLB on every return.
    }
    a.emit(0xd400_0001); // svc #0
    if mmu {
        a.add_x(15, 15, 12);
    } else {
        a.add_imm_x(15, 15, 1);
    }
    repeat(&mut a, 9, user);
    a.emit(0xd400_0001); // final SVC returns control to EL1 for shutdown
    a.b_rel(0);

    pad(&mut a, 0x8400)?;
    a.emit(0xd538_5200); // ESR_EL1
    if mmu {
        a.ldr_x(1, 11); // Privileged EL1 data, checked against ESR on each entry.
    } else {
        a.load_u64(1, 0x5600_0000); // EC=SVC64, IL=1, imm=0
    }
    a.subs_x(31, 0, 1);
    guard(&mut a, 0);
    a.subs_imm_x(31, 9, 0);
    a.b_cond(0, 14);
    a.orr_x(30, 31, 9);
    a.emit(0xdac1_03fe); // pacia x30,sp
    a.eor_x(0, 30, 9);
    a.orr_x(14, 14, 0);
    a.emit(0xdac1_13fe); // autia x30,sp
    a.subs_x(31, 30, 9);
    guard(&mut a, 0); // authentication failure cannot reach DONE
    a.add_x(8, 8, 30);
    a.emit(ERET);
    a.subs_x(31, 15, 16);
    guard(&mut a, 0);
    a.subs_imm_x(31, 14, 0);
    guard(&mut a, 1);
    if mmu {
        disable_mmu(&mut a); // PL011 is outside the identity map.
    }
    finish(&mut a);
    let mut bytes = a.into_linux_image();
    if mmu {
        bytes.resize(0xa000, 0);
        // Keep code identity-mapped, but put both data sentinels at different
        // physical addresses. An MMU-off execution cannot pass the guards.
        put(&mut bytes, 0x6000, 1);
        put(&mut bytes, 0x7000, 0x5600_0000);
        let pages = [
            (base, base | NORMAL),
            (base + 0x1000, (base + 0x1000) | USER),
            (base + 0x2000, (base + 0x6000) | USER),
            (base + 0x8000, (base + 0x8000) | NORMAL),
            (base + 0x9000, (base + 0x7000) | NORMAL),
        ];
        map_pages(&mut bytes, base, table, 4096, &pages);
    }
    Ok(bytes)
}
