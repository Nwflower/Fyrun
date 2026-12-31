//! ABI v2. Little-endian u64s, never host pointers or native structs.
pub const ENTRY: usize = 24;
pub const IMAGE: usize = 0x30000;
pub const LIMIT: usize = 0x4000;
pub const BOOT: usize = 0x90000;
pub const USER: usize = 0xf000;
pub const RESULT: usize = 0xa000;
pub const WINDOW: usize = 0x1000000;
pub const SHADOW: usize = 0x10000;
pub const RAM: usize = 4 << 20;
pub const VERSION: u64 = 2;
pub const MAGIC: u64 = u64::from_le_bytes(*b"FYRUNMMU");
pub const READY: u64 = 1;
pub const COMPLETE: u64 = 2;
pub const FAILED: u64 = 3;
pub const STATUS: usize = RESULT + 48;
pub const WORDS: usize = 14;
pub const SITE: usize = 4;
pub const SLOW: usize = RESULT + 56;

// magic, version, RAM bytes, image bytes, user code bytes, granule,
// two backing frames, read-only B, remap return RIP, TTBR0, VA bits,
// one address in the remapped granule, number of fault sites.
pub fn valid(b: &[u64; WORDS]) -> bool {
    let [
        magic,
        version,
        ram,
        image,
        code,
        size,
        a,
        b,
        ro,
        resume,
        root,
        bits,
        va,
        count,
    ] = *b;
    magic == MAGIC
        && version == VERSION
        && ram == RAM as u64
        && (0x108..=LIMIT as u64).contains(&image)
        && (1..=4096).contains(&code)
        && matches!(size, 4096 | 16384)
        && [a, b]
            .into_iter()
            .all(|p| p >= 0x100000 && p <= ram - size && p % size == 0)
        && a != b
        && ro <= 1
        && resume > USER as u64 + 2
        && resume < USER as u64 + code
        && table_word((root & 0xffff_ffff_ffff) as usize)
        && root % size == 0
        && (25..=48).contains(&bits)
        && (WINDOW as u64..2 * WINDOW as u64).contains(&va)
        && (1..=64).contains(&count)
}

// Tables cannot intersect the monitor, boot records, x86 tables or data.
pub fn table_word(addr: usize) -> bool {
    (0x20000..IMAGE).contains(&addr) || (0x40000..BOOT).contains(&addr)
}

pub fn valid_sites(b: &[u64; WORDS], sites: &[[u64; SITE]]) -> bool {
    valid(b)
        && sites.len() as u64 == b[13]
        && sites.windows(2).all(|s| s[0][0] < s[1][0])
        && sites.iter().all(|&[offset, pc, write, abort]| {
            offset < b[4]
                && pc & 3 == 0
                && pc < 1 << b[11]
                && write <= 1
                && abort > offset
                && abort <= b[4].saturating_sub(4)
        })
}

#[cfg(any(test, target_os = "none"))]
pub fn lookup(sites: &[[u64; SITE]], rip: u64) -> Option<[u64; SITE]> {
    let offset = rip.checked_sub(USER as u64)?;
    sites.iter().find(|s| s[0] == offset).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_incompatible_or_overlapping_regions() {
        let good = [
            MAGIC,
            VERSION,
            RAM as u64,
            2048,
            64,
            16384,
            0x200000,
            0x204000,
            0,
            0xf010,
            0x20000,
            39,
            WINDOW as u64 + 12288,
            2,
        ];
        let sites = [[0, 0x8000, 0, 32], [14, 0x8004, 1, 48]];
        assert!(valid_sites(&good, &sites));
        for (i, bad) in [
            (0, 0),
            (1, VERSION - 1),
            (2, 0),
            (3, 16),
            (3, LIMIT as u64 + 1),
            (4, 4097),
            (5, 8192),
            (6, IMAGE as u64),
            (6, 0x201000),
            (7, good[6]),
            (7, RAM as u64),
            (7, u64::MAX),
            (8, 2),
            (9, 0),
            (10, IMAGE as u64),
            (10, BOOT as u64),
            (11, 49),
            (12, 0),
            (13, 65),
        ] {
            let mut changed = good;
            changed[i] = bad;
            assert!(!valid(&changed), "accepted word {i} = {bad:#x}");
        }
        assert_eq!(lookup(&sites, USER as u64 + 14), Some(sites[1]));
        assert_eq!(lookup(&sites, USER as u64 + 1), None);
        assert_eq!(lookup(&sites, 0), None);
        for bad in [
            [0, 0, 0, 0],
            [64, 0, 0, 0],
            [14, 1, 0, 0],
            [14, 0, 2, 0],
            [14, 0, 0, 64],
            [14, 0, 0, 61],
        ] {
            assert!(!valid_sites(&good, &[sites[0], bad]));
        }
    }
}
