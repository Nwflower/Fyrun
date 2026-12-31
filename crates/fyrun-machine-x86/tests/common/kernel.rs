pub fn image(program: &[u8]) -> Vec<u8> {
    let mut b = vec![0; 3072 + program.len()];
    b[0x1fe..0x200].copy_from_slice(&[0x55, 0xaa]);
    b[0x201] = 0x66;
    b[0x202..0x206].copy_from_slice(b"HdrS");
    b[0x206..0x208].copy_from_slice(&0x20cu16.to_le_bytes());
    b[0x211] = 1;
    b[0x234] = 1;
    b[0x236] = 1;
    for (i, v) in [
        (0x22c, 0x37ffffffu32),
        (0x230, 0x200000),
        (0x238, 2048),
        (0x260, 0x100000),
    ] {
        b[i..i + 4].copy_from_slice(&v.to_le_bytes())
    }
    b[3072..].copy_from_slice(program);
    b
}
