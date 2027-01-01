use super::{DecodeFault, IcKind, Instruction, Invalidate};

fn hint(imm: u8) -> Instruction {
    use Instruction::*;
    // PACIA, PACIB, AUTIA, AUTIB in increasing encoding order.
    let op = [0, 1, 4, 5][usize::from((imm >> 1) & 3)];
    match imm {
        3 => Wfi,
        7 => Pauth {
            op: 16,
            rd: 30,
            rn: 31,
        }, // XPACLRI
        8 | 10 | 12 | 14 => Pauth { op, rd: 17, rn: 16 },
        24..=31 => Pauth {
            // Even encodings select the zero modifier, odd ones SP.
            op: if imm & 1 == 0 { op + 8 } else { op },
            rd: 30,
            rn: 31,
        },
        // No event wait or speculation model. PFR1.BT is zero.
        _ => Nop,
    }
}

pub(super) fn decode(w: u32) -> Result<Instruction, DecodeFault> {
    use Instruction::*;
    let rt = w as u8 & 31;
    let imm = (w >> 5) as u16;
    Ok(match w {
        _ if w & 0xffff_f01f == 0xd503_201f => hint(imm as u8 & 127),
        0xd503_30ff => Nop, // SB is in the separate barrier space.
        0xd69f_03e0 => Eret,
        0xd69f_0bff | 0xd69f_0fff => crate::IsaExt::EretAuth {
            key_b: w & 0x400 != 0,
        }
        .into(),
        _ if w & 0xffff_f0ff == 0xd500_409f => crate::IsaExt::SetPan(w & 0x100 != 0).into(),
        _ if w & 0xffff_f0ff == 0xd500_407f => crate::IsaExt::SetUao(w & 0x100 != 0).into(),
        _ if w & 0xffff_f0ff == 0xd503_405f => crate::IsaExt::SetDit(w & 0x100 != 0).into(),
        _ if w & 0xffff_f0ff == 0xd503_403f => crate::IsaExt::SetSsbs(w & 0x100 != 0).into(),
        _ if matches!(w & 0xffff_ffe0, 0xd508_7640 | 0xd508_7a40 | 0xd508_7e40) => {
            crate::IsaExt::DcSetWay.into()
        }
        0xd500_40bf | 0xd500_41bf => SelectSp(w & 0x100 != 0),
        _ if w & 0xffff_f0df == 0xd503_40df => Daif {
            set: w & 0x20 == 0,
            mask: (w >> 8) as u8 & 15,
        },
        _ if w >> 16 == 0xdac1 => {
            let op = (w >> 10) as u8 & 63;
            let rn = imm as u8 & 31;
            if op > 17 || (op >= 8 && rn != 31) {
                return Err(DecodeFault::Undefined);
            }
            Pauth { op, rd: rt, rn }
        }
        _ if w & 0xffff_f0ff == 0xd503_305f => Clrex,
        _ if matches!(w & 0xffff_f0ff, 0xd503_309f | 0xd503_30bf | 0xd503_30df) => Barrier,
        // IC IALLUIS (0xd508_711f), IC IALLU (0xd508_751f), IC IVAU (0xd50b_7520 | rt)
        0xd508_711f => Ic {
            kind: IcKind::All,
            rt: 31,
            shareable: true,
        },
        0xd508_751f => Ic {
            kind: IcKind::All,
            rt: 31,
            shareable: false,
        },
        _ if w & 0xffff_ffe0 == 0xd50b_7520 => Ic {
            kind: IcKind::Va,
            rt,
            shareable: true,
        },
        // DC IVAC requires EL1 and write permission, unlike the clean operations.
        _ if w & 0xffff_ffe0 == 0xd508_7620 => Dc {
            rt,
            invalidate_only: true,
        },
        _ if matches!(
            w & 0xffff_ffe0,
            0xd50b_7c20 | 0xd50b_7b20 | 0xd50b_7a20 | 0xd50b_7e20
        ) =>
        {
            Dc {
                rt,
                invalidate_only: false,
            }
        }
        _ if w & 0xffff_ffe0 == 0xd50b_7420 => CacheZero { rt },
        _ if w & 0xffff_ff80 == 0xd508_7800 => AtTranslate {
            op: imm as u8 & 3,
            rt,
        },
        // PAN-aware AT uses CRm=9. Also accept the M1 op=4/5 encoding.
        _ if matches!(w & 0xffff_ffc0, 0xd508_7900 | 0xd508_7880) => AtTranslate {
            op: 4 | (imm as u8 & 1),
            rt,
        },
        // MRS/MSR (op0=2/3). Resolve privilege and unknown IDs at execution.
        _ if w & 0xffd0_0000 == 0xd510_0000 => System {
            read: w & (1 << 21) != 0,
            register: imm,
            rt,
        },
        _ if w & 0xffff_f000 == 0xd508_8000 => {
            let crm = (w >> 8) & 15;
            let kind = match (crm, (w >> 5) & 7) {
                // Range operands encode scale and count, not a single VA.
                (2 | 5 | 6, 1 | 5) => Invalidate::VaRange,
                (2 | 5 | 6, 3 | 7) => Invalidate::AllAsidsVaRange,
                (1 | 3 | 7, 0) if rt == 31 => Invalidate::All,
                (1 | 3 | 7, 1 | 5) => Invalidate::Va,
                (1 | 3 | 7, 2) => Invalidate::Asid,
                (1 | 3 | 7, 3 | 7) => Invalidate::AllAsidsVa,
                _ => return Err(DecodeFault::Unimplemented),
            };
            Tlbi {
                kind,
                rt,
                shareable: !matches!(crm, 6 | 7),
            }
        }
        _ if w & 0xffe0_001f == 0xd400_0001 => Svc(imm),
        _ if w & 0xffe0_001f == 0xd400_0002 => Hvc(imm),
        _ if w & 0xffe0_001f == 0xd400_0003 => Smc(imm),
        _ => return Err(DecodeFault::Unimplemented),
    })
}
