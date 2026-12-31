use super::aml::{block, device, integer, method, name, string};

// ToUUID("a0b5b7c6-1318-441c-b0c9-fe695eaf949b")
const PLUGIN_UUID: [u8; 16] = [
    0xc6, 0xb7, 0xb5, 0xa0, 0x18, 0x13, 0x1c, 0x44, 0xb0, 0xc9, 0xfe, 0x69, 0x5e, 0xaf, 0x94, 0x9b,
];

fn if_darwin(body: Vec<u8>) -> Vec<u8> {
    let mut condition = b"_OSI".to_vec();
    condition.extend(string("Darwin"));
    condition.extend(body);
    block(&[0xa0], condition)
}

fn status() -> Vec<u8> {
    let mut body = if_darwin(vec![0xa4, 0x0a, 0x0f]); // Return (0x0F)
    body.extend([0xa4, 0]); // Return (Zero)
    method(b"_STA", 0, body)
}

pub(super) fn ec() -> Vec<u8> {
    let mut body = name(b"_HID", string("PNP0C09"));
    body.extend(status());
    device(b"EC__", body)
}

fn buffer(bytes: &[u8]) -> Vec<u8> {
    let mut body = integer(bytes.len() as u32);
    body.extend(bytes);
    block(&[0x11], body)
}

fn if_function(index: u8, result: Vec<u8>) -> Vec<u8> {
    // If (LEqual (Arg2, Zero/One)) { Return (result) }
    let mut body = vec![0x93, 0x6a, index, 0xa4];
    body.extend(result);
    block(&[0xa0], body)
}

pub(super) fn cpu(id: u8) -> Vec<u8> {
    let mut cpu = name(b"_HID", string("ACPI0007"));
    cpu.extend(name(b"_UID", integer(id.into())));
    cpu.extend(status());
    if id != 0 {
        // AML NameSeg is four bytes. Use CPxx after the decimal CPU0..CPU9.
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let name = if id < 10 {
            [b'C', b'P', b'U', b'0' + id]
        } else {
            [b'C', b'P', HEX[(id >> 4) as usize], HEX[(id & 15) as usize]]
        };
        return device(&name, cpu);
    }

    let mut properties = vec![2];
    properties.extend(string("plugin-type"));
    properties.extend(integer(1));

    let mut plugin = vec![0x93, 0x68]; // LEqual (Arg0, ToUUID (...))
    plugin.extend(buffer(&PLUGIN_UUID));
    plugin.extend(if_function(0, buffer(&[3])));
    plugin.extend(if_function(1, block(&[0x12], properties)));
    let mut dsm = if_darwin(block(&[0xa0], plugin));
    dsm.push(0xa4);
    dsm.extend(buffer(&[0]));
    cpu.extend(method(b"_DSM", 4, dsm));
    device(b"CPU0", cpu)
}
