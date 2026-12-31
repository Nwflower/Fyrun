use super::DISK_SIZE;

pub(super) fn pattern() -> Vec<u8> {
    (0..DISK_SIZE).map(|i| (i % 251) as u8).collect()
}

pub(super) fn qcow() -> Vec<u8> {
    // 4 KiB clusters: header, L1, L2, refcount table, refcount block, data.
    const C: usize = 4096;
    let mut b = vec![0; 5 * C + DISK_SIZE];
    for (offset, word) in [
        (0, 0x514649fbu32),
        (4, 3),
        (20, 12),
        (28, DISK_SIZE as u32),
        (36, 1),
        (44, C as u32),
        (52, 3 * C as u32),
        (56, 1),
        (96, 4),
        (100, 104),
    ] {
        b[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
    }
    let copied = 1u64 << 63;
    b[C..C + 8].copy_from_slice(&(copied | 8192).to_be_bytes());
    b[3 * C..3 * C + 8].copy_from_slice(&16384u64.to_be_bytes());
    for i in 0..5 + DISK_SIZE / C {
        b[4 * C + i * 2 + 1] = 1;
        if i >= 5 {
            let start = 2 * C + (i - 5) * 8;
            b[start..start + 8].copy_from_slice(&(copied | (i * C) as u64).to_be_bytes());
        }
    }
    b[5 * C..].copy_from_slice(&pattern());
    b
}
