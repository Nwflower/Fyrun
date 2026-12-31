//! A64 AES, SHA-1/SHA-256/SHA-512 and carryless widening multiply.
use crate::{CpuState, CryptoOp, ShaOp};
use ShaOp::*;

fn mul(mut x: u8, mut y: u8) -> u8 {
    let mut r = 0;
    for _ in 0..8 {
        r ^= x & 0u8.wrapping_sub(y & 1);
        x = (x << 1) ^ (0x1b & 0u8.wrapping_sub(x >> 7));
        y >>= 1;
    }
    r
}

fn substitute(x: u8, inverse: bool) -> u8 {
    let mut a = if inverse {
        x.rotate_left(1) ^ x.rotate_left(3) ^ x.rotate_left(6) ^ 5
    } else {
        x
    };
    // Multiplicative inverse in GF(2^8), with zero mapped to zero.
    let mut inv = 1;
    for _ in 0..7 {
        a = mul(a, a);
        inv = mul(inv, a);
    }
    if inverse {
        inv
    } else {
        inv ^ inv.rotate_left(1)
            ^ inv.rotate_left(2)
            ^ inv.rotate_left(3)
            ^ inv.rotate_left(4)
            ^ 0x63
    }
}

fn aes(d: u128, n: u128, inverse: bool, mix: bool) -> u128 {
    let mut out = [0; 16];
    if mix {
        let bytes = n.to_le_bytes();
        let factors = if inverse {
            [14, 11, 13, 9]
        } else {
            [2, 3, 1, 1]
        };
        for (i, byte) in out.iter_mut().enumerate() {
            for (j, factor) in factors.iter().enumerate() {
                *byte ^= mul(bytes[(i & 12) | ((i + j) & 3)], *factor);
            }
        }
    } else {
        let bytes = (d ^ n).to_le_bytes();
        for (i, byte) in out.iter_mut().enumerate() {
            let offset = if inverse { 12 } else { 4 };
            *byte = substitute(bytes[(i + offset * (i & 3)) & 15], inverse);
        }
    }
    u128::from_le_bytes(out)
}

fn pmull(a: u128, b: u128, upper: bool, wide: bool) -> u128 {
    let bits = if wide { 64 } else { 8 };
    let base = if upper { 64 } else { 0 };
    let mask = (1u128 << bits) - 1;
    let mut out = 0;
    for offset in (0..64).step_by(bits) {
        let x = (a >> (base + offset)) & mask;
        let y = b >> (base + offset);
        for i in 0..bits {
            out ^= ((x << i) & 0u128.wrapping_sub((y >> i) & 1)) << (2 * offset);
        }
    }
    out
}

impl CpuState {
    pub(crate) fn crypto(&mut self, op: CryptoOp, rd: u8, rn: u8, rm: u8) {
        let n = self.v[rn as usize];
        self.v[rd as usize] = match op {
            CryptoOp::Sha(op) => sha(op, self.v[rd as usize], n, self.v[rm as usize]),
            CryptoOp::Aes { inverse, mix } => aes(self.v[rd as usize], n, inverse, mix),
            CryptoOp::Pmull { upper, wide } => pmull(n, self.v[rm as usize], upper, wide),
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sha512Op {
    H,
    H2,
    Su0,
    Su1,
}

pub(super) fn sha512(op: Sha512Op, d: u128, n: u128, m: u128) -> u128 {
    let [[dl, dh], [nl, nh], [ml, mh]] = [d, n, m].map(|v| [v as u64, (v >> 64) as u64]);
    // H and H2 consume the high lane first. Round two depends on round one.
    let [lo, hi] = match op {
        Sha512Op::H => {
            let t1 = |e: u64, f, g, wk: u64| {
                let sigma = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
                wk.wrapping_add(sigma).wrapping_add((e & f) ^ (!e & g))
            };
            let hi = t1(mh, nl, nh, dh);
            [t1(ml.wrapping_add(hi), mh, nl, dl), hi]
        }
        Sha512Op::H2 => {
            let next_a = |a: u64, b, c, t1: u64| {
                let sigma = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                t1.wrapping_add(sigma).wrapping_add(maj)
            };
            let hi = next_a(ml, mh, nl, dh);
            [next_a(hi, ml, mh, dl), hi]
        }
        Sha512Op::Su0 => {
            let s0 = |x: u64| x.rotate_right(1) ^ x.rotate_right(8) ^ (x >> 7);
            [dl.wrapping_add(s0(dh)), dh.wrapping_add(s0(nl))]
        }
        Sha512Op::Su1 => {
            let s1 = |x: u64| x.rotate_right(19) ^ x.rotate_right(61) ^ (x >> 6);
            [
                dl.wrapping_add(s1(nl)).wrapping_add(ml),
                dh.wrapping_add(s1(nh)).wrapping_add(mh),
            ]
        }
    };
    (u128::from(hi) << 64) | u128::from(lo)
}

type Words = [u32; 4];

fn words(v: u128) -> Words {
    std::array::from_fn(|i| (v >> (32 * i)) as u32)
}

fn choose(x: u32, y: u32, z: u32) -> u32 {
    (x & y) ^ (!x & z)
}
fn majority(x: u32, y: u32, z: u32) -> u32 {
    (x & y) ^ (x & z) ^ (y & z)
}

fn sha1_rounds(op: ShaOp, [mut a, mut b, mut c, mut d]: Words, mut e: u32, wk: Words) -> Words {
    for word in wk {
        let f = match op {
            Sha1C => choose(b, c, d),
            Sha1M => majority(b, c, d),
            _ => b ^ c ^ d,
        };
        let t = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(word);
        (a, b, c, d, e) = (t, a, b.rotate_right(2), c, d);
    }
    [a, b, c, d]
}

fn sha256_rounds(mut lo: Words, mut hi: Words, wk: Words, second: bool) -> Words {
    for word in wk {
        let [a, b, c, d] = lo;
        let [e, f, g, h] = hi;
        let big0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let big1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let t1 = h
            .wrapping_add(big1)
            .wrapping_add(choose(e, f, g))
            .wrapping_add(word);
        let t2 = big0.wrapping_add(majority(a, b, c));
        lo = [t1.wrapping_add(t2), a, b, c];
        hi = [d.wrapping_add(t1), e, f, g];
    }
    if second { hi } else { lo }
}

fn sha(op: ShaOp, d: u128, n: u128, m: u128) -> u128 {
    let [d, n, m] = [d, n, m].map(words);
    let result: Words = match op {
        Sha1C | Sha1P | Sha1M => sha1_rounds(op, d, n[0], m),
        Sha1H => [n[0].rotate_right(2), 0, 0, 0],
        Sha1Su0 => std::array::from_fn(|i| d[i] ^ m[i] ^ [d[2], d[3], n[0], n[1]][i]),
        Sha1Su1 => {
            let mut out = [0u32; 4];
            for i in 0..4 {
                let prev = if i == 3 { out[0] } else { n[i + 1] };
                out[i] = (d[i] ^ prev).rotate_left(1);
            }
            out
        }
        Sha256H => sha256_rounds(d, n, m, false),
        Sha256H2 => sha256_rounds(n, d, m, true),
        Sha256Su0 => std::array::from_fn(|i| {
            let x = [d[1], d[2], d[3], n[0]][i];
            d[i].wrapping_add(x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3))
        }),
        Sha256Su1 => {
            let mut out = [0u32; 4];
            for i in 0..4 {
                // The last two lanes depend on the first two newly expanded words.
                let x = if i < 2 { m[i + 2] } else { out[i - 2] };
                let small1 = x.rotate_right(17) ^ x.rotate_right(19) ^ (x >> 10);
                out[i] = d[i]
                    .wrapping_add([n[1], n[2], n[3], m[0]][i])
                    .wrapping_add(small1);
            }
            out
        }
    };
    result
        .into_iter()
        .rev()
        .fold(0, |v, x| (v << 32) | u128::from(x))
}
