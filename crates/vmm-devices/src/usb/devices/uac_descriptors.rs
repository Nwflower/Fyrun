//! Full-speed, synchronous stereo PCM. Both signal paths share SOF.
use super::uac::AudioClass;

pub(super) fn device(class: AudioClass) -> [u8; 18] {
    let mut d = [
        18, 1, 0, 2, 0, 0, 0, 64, 0x36, 0x1b, 0x40, 0, 0, 1, 0, 0, 0, 1,
    ];
    if class == AudioClass::Uac2 {
        d[4..7].copy_from_slice(&[0xef, 2, 1]);
        d[10] = 0x41;
    }
    d
}

pub(super) fn config(class: AudioClass) -> Vec<u8> {
    let v2 = class == AudioClass::Uac2;
    let protocol = if v2 { 0x20 } else { 0 };
    let mut d = vec![9, 2, 0, 0, 3, 1, 0, 0x80, 50];
    if v2 {
        d.extend([8, 11, 0, 3, 1, 0, protocol, 0]);
    }
    d.extend([9, 4, 0, 0, 0, 1, 1, protocol, 0]);
    let start = d.len();
    if v2 {
        d.extend([9, 0x24, 1, 0, 2, 4, 0, 0, 0]);
        // Clock source 7: fixed, SOF synchronized, frequency readable.
        d.extend([8, 0x24, 10, 7, 5, 1, 0, 0]);
    } else {
        d.extend([10, 0x24, 1, 0, 1, 0, 0, 2, 1, 2]);
    }
    // USB -> FU 2 -> speaker, microphone -> FU 5 -> USB.
    for (id, source, sink) in [(1, [1, 1], [1, 3]), (4, [1, 2], [1, 1])] {
        let [a, b] = source;
        let [x, y] = sink;
        if v2 {
            d.extend([17, 0x24, 2, id, a, b, 0, 7, 2, 3, 0, 0, 0, 0, 0, 0, 0]);
            d.extend([
                18,
                0x24,
                6,
                id + 1,
                id,
                15,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ]);
            d.extend([12, 0x24, 3, id + 2, x, y, 0, id + 1, 7, 0, 0, 0]);
        } else {
            d.extend([12, 0x24, 2, id, a, b, 0, 2, 3, 0, 0, 0]);
            d.extend([10, 0x24, 6, id + 1, id, 1, 3, 0, 0, 0]);
            d.extend([9, 0x24, 3, id + 2, x, y, 0, id + 1, 0]);
        }
    }
    let total = (d.len() - start) as u16;
    let offset = start + if v2 { 6 } else { 5 };
    d[offset..offset + 2].copy_from_slice(&total.to_le_bytes());
    for (iface, terminal, ep) in [(1, 1, 1), (2, 6, 0x82)] {
        for alt in [0, 1] {
            d.extend([9, 4, iface, alt, alt, 1, 2, protocol, 0]);
        }
        if v2 {
            d.extend([16, 0x24, 1, terminal, 0, 1, 1, 0, 0, 0, 2, 3, 0, 0, 0, 0]);
            d.extend([6, 0x24, 2, 1, 2, 16]);
            d.extend([7, 5, ep, 13, 192, 0, 1]);
            d.extend([8, 0x25, 1, 0, 0, 0, 0, 0]);
        } else {
            d.extend([7, 0x24, 1, terminal, 1, 1, 0]);
            d.extend([11, 0x24, 2, 1, 2, 2, 16, 1, 0x80, 0xbb, 0]);
            d.extend([9, 5, ep, 13, 192, 0, 1, 0, 0]);
            d.extend([7, 0x25, 1, 0, 0, 0, 0]);
        }
    }
    let len = d.len() as u16;
    d[2..4].copy_from_slice(&len.to_le_bytes());
    d
}
