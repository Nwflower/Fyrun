use super::encode::{Tables, dword, qword, word};
use crate::pc::{Dimm, PlatformConfig, invalid, layout::Layout};
use vmm_contracts::{AddressRangeKind, MemoryLayout, VmmError};

const ARRAY: u16 = 0x1000;
pub(super) fn build(
    c: &PlatformConfig,
    layout: &Layout,
    t: &mut Tables,
    apple: bool,
) -> Result<(), VmmError> {
    let mib = c.ram_bytes / MemoryLayout::MIB;
    let auto;
    let dimms = if c.dimms.is_empty() {
        auto = [Dimm {
            mib: u32::try_from(mib).map_err(|_| invalid("DIMM too large"))?,
            speed_mt_s: if apple { 2666 } else { 0 },
            memory_type: if apple { 26 } else { 2 },
            form_factor: 9,
        }];
        &auto[..]
    } else {
        &c.dimms
    };
    if dimms.len() > 4096
        || dimms.iter().any(|d| d.mib > 0x7fff_ffff)
        || dimms.iter().map(|d| u64::from(d.mib)).sum::<u64>() != mib
    {
        return Err(invalid("invalid DIMM count, capacity or RAM total"));
    }
    let mut array = vec![0; 23];
    array[4..7].copy_from_slice(&[3, 3, 3]);
    if mib >= 1 << 21 {
        dword(&mut array, 7, 0x8000_0000);
        qword(&mut array, 15, c.ram_bytes);
    } else {
        dword(&mut array, 7, (mib * 1024) as u32);
    }
    word(&mut array, 11, 0xfffe);
    word(&mut array, 13, dimms.len() as u16);
    t.add(16, ARRAY, array, &[])?;
    for (i, d) in dimms.iter().enumerate() {
        let mut r = vec![0; 40];
        word(&mut r, 4, ARRAY);
        word(&mut r, 6, 0xfffe);
        word(&mut r, 8, 0xffff);
        word(&mut r, 10, 0xffff);
        word(&mut r, 12, d.mib.min(0x7fff) as u16);
        if d.mib >= 0x7fff {
            dword(&mut r, 28, d.mib);
        }
        r[14] = d.form_factor;
        r[16] = 1;
        r[18] = d.memory_type;
        word(&mut r, 19, 4);
        if d.mib != 0 {
            word(&mut r, 21, d.speed_mt_s);
            word(&mut r, 32, d.speed_mt_s);
        }
        t.add(17, 0x4000 + i as u16, r, &[&format!("DIMM{i}")])?;
    }
    for (i, span) in layout
        .e820
        .iter()
        .filter(|s| s.kind == AddressRangeKind::Ram)
        .enumerate()
    {
        let mut r = vec![0; 31];
        let last = span.end()? - 1;
        if last / 1024 >= u64::from(u32::MAX) {
            r[4..12].fill(0xff);
            qword(&mut r, 15, span.start);
            qword(&mut r, 23, last);
        } else {
            dword(&mut r, 4, (span.start / 1024) as u32);
            dword(&mut r, 8, (last / 1024) as u32);
        }
        word(&mut r, 12, ARRAY);
        r[14] = 1;
        t.add(19, 0x1300 + i as u16, r, &[])?;
    }
    Ok(())
}
