//! A two-grain image, one populated grain followed by a hole.
pub fn sparse(stream: bool) -> Vec<u8> {
    let mut bytes = vec![0; 4 * 512];
    bytes[..4].copy_from_slice(b"KDMV");
    for (at, value) in [
        (4, 1),
        (12, 2),
        (20, 1),
        (44, 128),
        (56, 1),
        (64, 3),
        (512, 2),
        (1024, 3),
    ] {
        bytes[at] = value;
    }
    if stream {
        bytes[4] = 3;
        bytes[10] = 3;
        bytes[77] = 1;
        // zlib.compress(b"Z" * 512), using fixed Huffman codes.
        let z = [120, 156, 139, 138, 26, 5, 35, 25, 0, 0, 102, 140, 180, 1];
        bytes[1536 + 8] = z.len() as u8;
        bytes[1548..1548 + z.len()].copy_from_slice(&z);
    } else {
        bytes[1536..].fill(b'Z');
    }
    bytes
}
