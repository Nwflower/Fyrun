//! Accelerated table-based implementation of DDI 0487 ComputePACQARMA and baseline FEAT_PAuth.
//! Cell zero is the least significant nibble. Keys are held as Hi:Lo.
use crate::decode::ones;
use crate::{CpuState, PauthPolicy};

pub(crate) const SHUFFLE: [u8; 16] = [13, 6, 11, 0, 7, 12, 1, 10, 8, 3, 14, 5, 2, 9, 4, 15];
pub(crate) const SBOX: [u8; 16] = [11, 6, 8, 15, 12, 0, 9, 14, 3, 7, 4, 5, 13, 2, 1, 10];
pub(crate) const TWEAK: [u8; 16] = [4, 5, 6, 7, 11, 2, 3, 8, 12, 13, 14, 15, 0, 1, 10, 9];
pub(crate) const RC: [u64; 5] = [
    0,
    0x13198a2e03707344,
    0xa4093822299f31d0,
    0x082efa98ec4e6c89,
    0x452821e638d01377,
];
pub(crate) const ALPHA: u64 = 0xc0ac29b7c97c50dd;
pub(crate) const TWEAK_LFSR_MASK: u64 = 0xff0f_f000_f00f_0f00;

pub(crate) const fn inverse(table: [u8; 16]) -> [u8; 16] {
    let mut inv = [0; 16];
    let mut i = 0;
    while i < 16 {
        inv[table[i] as usize] = i as u8;
        i += 1;
    }
    inv
}

pub(crate) const INV_SHUFFLE: [u8; 16] = inverse(SHUFFLE);

const fn byte_sbox(sbox: [u8; 16]) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let lo = sbox[i & 15];
        let hi = sbox[i >> 4];
        lut[i] = lo | (hi << 4);
        i += 1;
    }
    lut
}

const SBOX_BYTE: [u8; 256] = byte_sbox(SBOX);
const INV_SBOX_BYTE: [u8; 256] = byte_sbox(inverse(SBOX));

#[inline(always)]
fn shuffle_cells(x: u64, order: &[u8; 16]) -> u64 {
    ((x >> (order[0] * 4)) & 15)
        | (((x >> (order[1] * 4)) & 15) << 4)
        | (((x >> (order[2] * 4)) & 15) << 8)
        | (((x >> (order[3] * 4)) & 15) << 12)
        | (((x >> (order[4] * 4)) & 15) << 16)
        | (((x >> (order[5] * 4)) & 15) << 20)
        | (((x >> (order[6] * 4)) & 15) << 24)
        | (((x >> (order[7] * 4)) & 15) << 28)
        | (((x >> (order[8] * 4)) & 15) << 32)
        | (((x >> (order[9] * 4)) & 15) << 36)
        | (((x >> (order[10] * 4)) & 15) << 40)
        | (((x >> (order[11] * 4)) & 15) << 44)
        | (((x >> (order[12] * 4)) & 15) << 48)
        | (((x >> (order[13] * 4)) & 15) << 52)
        | (((x >> (order[14] * 4)) & 15) << 56)
        | (((x >> (order[15] * 4)) & 15) << 60)
}

#[inline(always)]
fn tweak(x: u64) -> u64 {
    let p = shuffle_cells(x, &TWEAK);
    let m = p & TWEAK_LFSR_MASK;
    let rotated =
        ((m >> 1) & 0x7777_7777_7777_7777) | (((m ^ (m >> 1)) & 0x1111_1111_1111_1111) << 3);
    (p & !TWEAK_LFSR_MASK) | rotated
}

// Rotate every nibble once in parallel. Each output row combines the adjacent
// rows rotated once and the opposite row rotated twice.
#[inline(always)]
pub(crate) fn mix(x: u64) -> u64 {
    let once = |v: u64| ((v & 0x7777_7777_7777_7777) << 1) | ((v >> 3) & 0x1111_1111_1111_1111);
    let y = once(x);
    y.rotate_left(16) ^ y.rotate_right(16) ^ once(y).rotate_left(32)
}

#[inline(always)]
fn permute(x: u64) -> u64 {
    shuffle_cells(x, &SHUFFLE)
}

#[inline(always)]
fn unpermute(x: u64) -> u64 {
    shuffle_cells(x, &INV_SHUFFLE)
}

#[inline(always)]
fn sub_lut(x: u64, lut: &[u8; 256]) -> u64 {
    let b = x.to_le_bytes();
    u64::from_le_bytes([
        lut[b[0] as usize],
        lut[b[1] as usize],
        lut[b[2] as usize],
        lut[b[3] as usize],
        lut[b[4] as usize],
        lut[b[5] as usize],
        lut[b[6] as usize],
        lut[b[7] as usize],
    ])
}

#[inline]
pub(crate) fn qarma5(data: u64, modifier: u64, key: u128) -> u64 {
    let w = (key >> 64) as u64;
    let k = key as u64;
    let tail = w.rotate_right(1) ^ (w >> 63);
    let mut tweaks = [modifier; 6];
    let mut x = data ^ w;
    for (i, constant) in RC.iter().enumerate() {
        x ^= k ^ tweaks[i] ^ constant;
        if i != 0 {
            x = mix(permute(x));
        }
        x = sub_lut(x, &SBOX_BYTE);
        tweaks[i + 1] = tweak(tweaks[i]);
    }
    let middle = tweaks[5];
    x = sub_lut(mix(permute(x ^ tail ^ middle)), &SBOX_BYTE);
    x = unpermute(mix(permute(x)) ^ k);
    x = unpermute(mix(sub_lut(x, &INV_SBOX_BYTE))) ^ w ^ middle;
    for i in (0..5).rev() {
        x = sub_lut(x, &INV_SBOX_BYTE);
        if i != 0 {
            x = unpermute(mix(x));
        }
        x ^= RC[i] ^ tweaks[i] ^ k ^ ALPHA;
    }
    x ^ tail
}

impl<P: crate::Platform> crate::Interpreter<P> {
    /// Explicit opt-in for the implementation-defined simulation policy.
    /// Construct the same reference core used by the JIT's slow path.
    pub fn new_with_pauth(
        config: crate::Arm64ExecConfig,
        mode: crate::TranslationMode,
        platform: P,
        vcpu: u16,
    ) -> Result<Self, vmm_contracts::VmmError> {
        if config.pauth_policy != PauthPolicy::ImpdefFast {
            return Self::new(config, mode, platform, vcpu);
        }
        let mut vm = Self::new(
            crate::Arm64ExecConfig {
                pauth_policy: PauthPolicy::FullQarma5,
                ..config
            },
            mode,
            platform,
            vcpu,
        )?;
        vm.policy = config.pauth_policy;
        Ok(vm)
    }
}

/// Deterministic simulation hash. No cryptographic guarantees or
/// signature compatibility with other implementation-defined policies.
#[inline]
fn impdef(data: u64, modifier: u64, key: u128) -> u64 {
    let a = (data ^ key as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let b = modifier.wrapping_add((key >> 64) as u64).rotate_left(23);
    let x = a.wrapping_add(b) ^ 0xd1b5_4a32_d192_ed03;
    let y = (x ^ (x >> 29)).wrapping_mul(0x94d0_49bb_1331_11eb);
    y ^ y.rotate_left(31)
}

/// The address format depends only on TCR, code/data and the address
/// half. A native dispatch can precompute all four before entering RX.
#[derive(Clone, Copy)]
pub(crate) struct PauthLayout {
    extension: u64,
    top: u8,
}

impl PauthLayout {
    pub(crate) fn new(tcr_el1: u64, upper: bool, code: bool) -> Self {
        let tcr = tcr_el1 >> u32::from(upper);
        let tagged = tcr & (1 << 37) != 0 && (!code || tcr & (1 << 51) == 0);
        let top = if tagged { 55 } else { 63 };
        let sz = (tcr_el1 >> if upper { 16 } else { 0 }) as u8 & 63;
        let bottom = 64 - sz.clamp(16, 39);
        Self {
            extension: ones(top + 1) & !ones(bottom),
            top,
        }
    }
}

#[inline]
pub(crate) fn compute_pauth(
    policy: PauthPolicy,
    sctlr_el1: u64,
    layout: PauthLayout,
    key: u128,
    op: u8,
    (ptr, modifier): (u64, u64),
    full: impl FnOnce(u64, u64, u128) -> u64,
) -> u64 {
    let strip = op >= 16;
    let auth = op & 4 != 0;
    let b = op & 1 != 0;
    let enable = [31, 30, 27, 13][usize::from(op & 3)];
    if !strip && (policy == PauthPolicy::NullCompat || sctlr_el1 & (1 << enable) == 0) {
        return ptr;
    }
    let upper = ptr & (1 << 55) != 0;
    let PauthLayout { top, extension } = layout;
    let tagged = top == 55;
    let extend_ones = if auth || strip || tagged {
        upper
    } else {
        ptr >> 63 != 0
    };
    let original = (ptr & !extension) | if extend_ones { extension } else { 0 };
    if strip {
        return original;
    }
    let mut pac = if policy == PauthPolicy::ImpdefFast {
        impdef(original, modifier, key)
    } else {
        full(original, modifier, key)
    };
    let mask = extension & !(1 << 55);
    if auth {
        if (ptr ^ pac) & mask == 0 {
            original
        } else {
            let error = if b { 2 } else { 1 };
            (original & !(3 << (top - 2))) | (error << (top - 2))
        }
    } else {
        if ptr & extension != 0 && ptr & extension != extension {
            pac ^= 1 << (top - 1);
        }
        (original & !mask) | (pac & mask)
    }
}

pub(crate) fn compute_pacga(
    policy: PauthPolicy,
    key: u128,
    data: u64,
    modifier: u64,
    full: impl FnOnce(u64, u64, u128) -> u64,
) -> u64 {
    let value = match policy {
        PauthPolicy::FullQarma5 => full(data, modifier, key),
        PauthPolicy::ImpdefFast => impdef(data, modifier, key),
        _ => 0,
    };
    value & 0xffff_ffff_0000_0000
}

impl CpuState {
    pub(crate) fn pauth(&mut self, policy: PauthPolicy, op: u8, rd: u8, rn: u8) {
        let ptr = self.reg(rd, false);
        let modifier = if op >= 8 { 0 } else { self.reg(rn, true) };
        let result = self.pauth_value(policy, op, ptr, modifier);
        self.put(rd, false, result);
    }

    pub(crate) fn pacga(&self, policy: PauthPolicy, rn: u8, rm: u8) -> u64 {
        let data = self.reg(rn, false);
        let modifier = self.reg(rm, true);
        compute_pacga(policy, self.keys.ga, data, modifier, qarma5)
    }

    pub(crate) fn pauth_value(&self, policy: PauthPolicy, op: u8, ptr: u64, modifier: u64) -> u64 {
        let code = if op >= 16 { op == 16 } else { op & 2 == 0 };
        let b = op & 1 != 0;
        let key = match (code, b) {
            (true, false) => self.keys.ia,
            (true, true) => self.keys.ib,
            (false, false) => self.keys.da,
            (false, true) => self.keys.db,
        };
        compute_pauth(
            policy,
            self.sys.sctlr_el1,
            PauthLayout::new(self.sys.tcr_el1, ptr & (1 << 55) != 0, code),
            key,
            op,
            (ptr, modifier),
            qarma5,
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn simulation_hash_timing() {
        use std::hint::black_box;
        use std::time::Instant;
        let n = if cfg!(debug_assertions) { 256 } else { 200_000 };
        let timed = |f: fn(u64, u64, u128) -> u64| {
            let start = Instant::now();
            let mut sum = 0;
            for i in 0..n {
                sum ^= f(
                    black_box(i),
                    black_box(i + 1),
                    black_box(0x1234_5678_90ab_cdef),
                );
            }
            black_box(sum);
            start.elapsed()
        };
        let full = timed(super::qarma5);
        let fast = timed(super::impdef);
        println!(
            "Hash calls={n} qarma5={full:?} impdef={fast:?} speedup={:.2}x",
            full.as_secs_f64() / fast.as_secs_f64()
        );
    }

    #[test]
    fn avanzi_qarma64_five_round_vector() {
        assert_eq!(
            super::qarma5(
                0xfb623599da6e8127,
                0x477d469dec0b8762,
                0x84be85ce9804e94b_ec2802d4e0a488e9
            ),
            0xc003b93999b33765
        );
    }
}
