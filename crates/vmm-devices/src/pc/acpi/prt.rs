use super::aml::*;
use crate::pc::routing::gsi;
use vmm_contracts::VmmError;

fn link(i: u8) -> [u8; 4] {
    [b'L', b'N', b'K', b'A' + i]
}

pub(super) fn tables() -> Result<Vec<u8>, VmmError> {
    let mut out = Vec::new();
    for i in 0..8 {
        out.extend(link_device(i));
    }
    for pic in [true, false] {
        let mut entries = vec![128];
        for slot in 0..32 {
            for pin in 0..4 {
                let irq = gsi(slot, pin)?;
                let mut entry = vec![4];
                entry.extend(integer((u32::from(slot) << 16) | 0xffff));
                entry.extend(integer(u32::from(pin)));
                if pic {
                    entry.extend(link(irq as u8 - 16));
                    entry.push(0);
                } else {
                    entry.push(0);
                    entry.extend(integer(irq));
                }
                entries.extend(block(&[0x12], entry));
            }
        }
        out.extend(name(
            if pic { b"PRTP" } else { b"PRTA" },
            block(&[0x12], entries),
        ));
    }
    let mut body = block(&[0xa0], b"PICF\xa4PRTA".to_vec());
    body.extend(b"\xa4PRTP");
    out.extend(method(b"_PRT", 0, body));
    Ok(out)
}

/// PCI_Config fields on the ICH9 LPC function, PIRQ A-D at 60h and E-H at 68h.
pub(super) fn fields() -> Vec<u8> {
    let mut out = Vec::new();
    for (group, offset) in [(b'A', 0x60), (b'E', 0x68)] {
        let region = [b'P', b'R', b'G', group];
        out.extend([0x5b, 0x80]);
        out.extend(region);
        out.extend([2, 10, offset, 10, 4]);
        let mut fields = region.to_vec();
        fields.push(1);
        for i in 0..4 {
            fields.extend([b'P', b'R', b'Q', group + i, 8]);
        }
        out.extend(block(&[0x5b, 0x81], fields));
    }
    out
}

fn link_device(i: u8) -> Vec<u8> {
    // Absolute MultiNamePath avoids dependence on method or device scope.
    let mut reg = b"\\/\x04_SB_PCI0LPCBPRQ".to_vec();
    reg.push(b'A' + i);
    let mut body = name(b"_HID", integer(0x0f0c_d041));
    body.extend(name(b"_UID", integer(i.into())));
    body.extend(name(b"_PRS", resource(vec![0x23, 0x20, 0x0c, 0x18])));
    body.extend(name(b"RBUF", resource(vec![0x23, 0, 0, 0x18])));
    body.extend(b"\x8bRBUF\x01MASK"); // CreateWordField at IRQ bitmap
    let mut disable = vec![0x70, 10, 0x80];
    disable.extend(&reg);
    body.extend(method(b"_DIS", 0, disable));
    let mut disabled = vec![0x7b];
    disabled.extend(&reg);
    disabled.extend([10, 0x80, 0]);
    let mut status = disabled.clone();
    status.extend([0xa4, 10, 9]);
    let mut sta = block(&[0xa0], status);
    sta.extend([0xa4, 10, 11]);
    body.extend(method(b"_STA", 0, sta));
    // Return an empty mask when disabled, otherwise 1 << (PIRQ & 15).
    let mut current = vec![0x70, 0];
    current.extend(b"MASK");
    current.extend([0xa4]);
    current.extend(b"RBUF");
    disabled.extend(current);
    let mut crs = block(&[0xa0], disabled);
    crs.extend([0x79, 1, 0x7b]);
    crs.extend(&reg);
    crs.extend([10, 15, 0]);
    crs.extend(b"MASK\xa4RBUF");
    body.extend(method(b"_CRS", 8, crs));
    // FindSetRightBit returns a one-based bit number.
    let mut set = b"\x8b\x68\x01BITS\x74\x82BITS\x00\x01".to_vec();
    set.extend(reg);
    body.extend(method(b"_SRS", 9, set));
    device(&link(i), body)
}
