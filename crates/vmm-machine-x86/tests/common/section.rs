use vmm_contracts::VmStateSection;

/// Offset of the version field and payload in a freshly saved VMState stream.
pub fn q35(data: &[u8], sections: &[VmStateSection]) -> (usize, usize) {
    let header = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    let mut pos = 16 + header;
    for s in sections {
        pos += 8 + s.device_kind.len() + s.instance_id.len();
        if s.device_kind == "q35" {
            assert_eq!(s.state_version, 2);
            return (pos, pos + 12);
        }
        pos += 12 + s.payload_len as usize;
    }
    panic!("missing q35 section")
}
