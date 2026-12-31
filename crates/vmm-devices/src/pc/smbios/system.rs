use super::{
    AppleProfile,
    encode::{Tables, word},
};
use crate::pc::PlatformConfig;
use vmm_contracts::VmmError;

pub(super) fn build(
    c: &PlatformConfig,
    t: &mut Tables,
    apple: Option<&AppleProfile>,
) -> Result<(), VmmError> {
    let (product, board_id, chassis_type) =
        apple.map_or((c.product.as_str(), "Q35", 3), |p| p.model.descriptors());
    let vendor = if apple.is_some() {
        "Apple Inc."
    } else {
        "Reims"
    };
    let mut bios = vec![0; 24];
    bios[4] = 1;
    bios[5] = 2;
    bios[8] = 3;
    bios[9] = ((c.code_len / 65536).saturating_sub(1)).min(255) as u8;
    bios[10] = 8;
    bios[19] = 8; // UEFI
    bios[20..24].fill(0xff);
    t.add(0, 0, bios, &[vendor, "Q35", "01/01/2024"])?;
    let mut system = vec![0; 27];
    system[4..6].copy_from_slice(&[1, 2]);
    system[24] = 6;
    let mut board = vec![0; 15];
    board[4..6].copy_from_slice(&[1, 2]);
    board[9] = 1;
    word(&mut board, 11, 0x300);
    board[13] = 10;
    if let Some(p) = apple {
        system[7] = 3;
        system[8..24].copy_from_slice(&p.uuid);
        board[7] = 3;
        t.add(1, 0x100, system, &[vendor, product, &p.serial])?;
        t.add(2, 0x200, board, &[vendor, board_id, &p.mlb])?;
    } else {
        system[8..24].copy_from_slice(&c.uuid);
        t.add(1, 0x100, system, &[vendor, product])?;
        t.add(2, 0x200, board, &[vendor, board_id])?;
    }
    let mut chassis = vec![0; 22];
    chassis[4] = 1;
    chassis[5] = chassis_type;
    chassis[9..13].fill(2);
    t.add(3, 0x300, chassis, &[vendor])
}
