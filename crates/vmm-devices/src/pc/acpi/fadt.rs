use super::encode::{gas, put32, put64, table};
use crate::pc::PmConfig;

pub(super) fn build(pm: PmConfig, dsdt: u32) -> Vec<u8> {
    let mut t = table(b"FACP", 5, 268);
    // The FACS relative address is zero. Both pointer widths are relocated.
    put32(&mut t, 40, dsdt);
    put64(&mut t, 140, u64::from(dsdt));
    t[46] = 9;
    t[108] = 0x32;
    for (legacy, extended, delta, bits, access) in [
        (56, 148, 0, 32, 2),
        (64, 172, 4, 16, 2),
        (76, 208, 8, 32, 3),
    ] {
        put32(&mut t, legacy, u32::from(pm.base + delta));
        gas(&mut t, extended, pm.base + delta, bits, access);
    }
    t[88..92].copy_from_slice(&[4, 2, 0, 4]);
    t[96..100].fill(0xff);
    // WBINVD, SLP_BUTTON (no fixed sleep button), RESET_REG_SUP, optional TMR_VAL_EXT.
    put32(
        &mut t,
        112,
        1 | (1 << 5) | (1 << 10) | (u32::from(pm.timer_32bit) << 8),
    );
    gas(&mut t, 116, 0xcf9, 8, 1);
    t[128] = 0x0f;
    t
}
