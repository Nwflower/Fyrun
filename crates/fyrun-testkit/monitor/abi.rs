//! Little-endian u64 words at a fixed GPA. No host pointers or native struct layout.
//! v1 uses one vCPU, a 39-bit TTBR0 and one aligned EL0 data window.
//! The host sets up long mode, TSS, IDT, supervisor mappings and a ring-0 stack.
//! Entry preserves X0..X5 in R11/RDI/RSI/R12/R13/R14. Completion uses OUT 0xe9.
pub const ENTRY: usize = 24;
pub const IMAGE: usize = 0x30000;
pub const LIMIT: usize = 0x4000;
pub const BOOT: usize = 0x90000;
pub const USER: usize = 0xf000;
pub const RESULT: usize = 0xa000;
pub const WINDOW: usize = 0x1000000;
pub const ROOT: usize = 0x20000;
pub const SHADOW: usize = 0x10000;
pub const RAM: usize = 4 << 20;
pub const VERSION: u64 = 1;
pub const MAGIC: u64 = u64::from_le_bytes(*b"FYRUNMMU");
pub const READY: u64 = 1;
pub const COMPLETE: u64 = 2;
pub const FAILED: u64 = 3;
pub const STATUS: usize = RESULT + 48;
pub const WORDS: usize = 14;

// magic, version, RAM bytes, image bytes, user code bytes, granule,
// frame A, frame B, read-only B, remap return RIP, store RIP, ARM PC,
// guest base VA, initial X2. All addresses except the last three are GPAs
// or identity-mapped guest RIPs. Fixed pages below 1 MiB are monitor-owned.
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
        store,
        pc,
        va,
        _,
    ] = *b;
    magic == MAGIC
        && version == VERSION
        && ram == RAM as u64
        && (0xc0 + ENTRY as u64..=LIMIT as u64).contains(&image)
        && (1..=4096).contains(&code)
        && matches!(size, 4096 | 16384)
        && [a, b]
            .into_iter()
            .all(|p| p >= 0x100000 && p <= ram - size && p % size == 0)
        && a != b
        && ro <= 1
        && resume > USER as u64 + 2
        && store > resume
        && store < USER as u64 + code
        && pc & 3 == 0
        && pc <= (1 << 39) - 24
        && va == WINDOW as u64 + size - 4096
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
            0xf014,
            0x8000,
            WINDOW as u64 + 12288,
            0,
        ];
        assert!(valid(&good));
        for (i, bad) in [
            (0, 0),
            (1, VERSION + 1),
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
            (10, 0xf040),
            (11, u64::MAX),
            (12, 0),
        ] {
            let mut changed = good;
            changed[i] = bad;
            assert!(!valid(&changed), "accepted word {i} = {bad:#x}");
        }
    }
}
