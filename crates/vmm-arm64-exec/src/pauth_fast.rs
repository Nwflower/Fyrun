//! Raw QARMA5 only. No pointer layout, authorization result or guest state here.
use crate::pauth;
use vmm_contracts::HostSimdCap;

#[derive(Clone, Copy, Default)]
struct Slot {
    original: u64,
    modifier: u64,
    key: [u64; 2],
    output: u64,
}
const _: () = assert!(size_of::<Slot>() == 40);

/// One private table per engine. N=0 exposes the uncached primitive to differential tests.
pub struct Qarma5Cache<const N: usize = 128> {
    slots: Box<[Slot; N]>,
    ssse3: bool,
}

impl<const N: usize> Qarma5Cache<N> {
    pub fn new(cap: HostSimdCap) -> Self {
        Self::with_ssse3(cap != HostSimdCap::Sse2)
    }

    pub(crate) fn with_ssse3(allow: bool) -> Self {
        const { assert!(N == 0 || (N >= 2 && N.is_power_of_two())) };
        let mut slots = Box::new([Slot::default(); N]);
        if N != 0 {
            // A zero tag maps only to slot 0. Seed that slot with a tag whose
            // hash has its low bit set, so it cannot match there.
            slots[0].original = 1;
        }
        Self {
            slots,
            ssse3: allow && has_ssse3(),
        }
    }

    #[allow(unsafe_code)]
    fn raw(&self, data: u64, modifier: u64, key: u128) -> u64 {
        #[cfg(target_arch = "x86_64")]
        if self.ssse3 {
            // SAFETY: construction checks runtime SSSE3 support even if the caller allows it.
            return unsafe { vector::qarma5(data, modifier, key) };
        }
        pauth::qarma5(data, modifier, key)
    }

    #[inline]
    pub fn compute(&mut self, original: u64, modifier: u64, key: u128) -> u64 {
        if N == 0 {
            return self.raw(original, modifier, key);
        }
        // Fold the page number into aligned PC/SP bits before masking.
        let x = original ^ modifier.rotate_left(17);
        let hash = x ^ (x >> 2) ^ (x >> 14) ^ (x >> 21) ^ (x >> 31);
        let i = hash as usize & (N - 1);
        let slot = &self.slots[i];
        let halves = [key as u64, (key >> 64) as u64];
        if slot.original == original && slot.modifier == modifier && slot.key == halves {
            return slot.output;
        }
        let output = self.raw(original, modifier, key);
        self.slots[i] = Slot {
            original,
            modifier,
            key: halves,
            output,
        };
        output
    }
}

#[cfg(target_arch = "x86_64")]
fn has_ssse3() -> bool {
    is_x86_feature_detected!("ssse3")
}

#[cfg(not(target_arch = "x86_64"))]
fn has_ssse3() -> bool {
    false
}

/// Differential probe for the linear layer, including nibble packing.
#[allow(unsafe_code)]
pub fn mix(cap: HostSimdCap, data: u64) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if cap != HostSimdCap::Sse2 && has_ssse3() {
        // SAFETY: has_ssse3() checked SSSE3 on this host.
        return unsafe { vector::mix_word(data) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = cap;
    pauth::mix(data)
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
mod vector {
    use crate::pauth::{ALPHA, INV_SHUFFLE, RC, SBOX, SHUFFLE, TWEAK, TWEAK_LFSR_MASK, inverse};
    use core::arch::x86_64::*;

    const fn cells(x: u64) -> [u8; 16] {
        let mut out = [0; 16];
        let mut i = 0;
        while i < 16 {
            out[i] = ((x >> (4 * i)) & 15) as u8;
            i += 1;
        }
        out
    }

    #[inline]
    fn table(bytes: [u8; 16]) -> __m128i {
        // SAFETY: both types are 16 bytes, all bit patterns valid, x86 is little endian.
        unsafe { core::mem::transmute(bytes) }
    }

    #[inline]
    #[target_feature(enable = "ssse3")]
    fn unpack(x: u64) -> __m128i {
        let bytes = _mm_cvtsi64_si128(x as i64);
        _mm_and_si128(
            _mm_unpacklo_epi8(bytes, _mm_srli_epi16::<4>(bytes)),
            _mm_set1_epi8(15),
        )
    }

    #[inline]
    #[target_feature(enable = "ssse3")]
    fn pack(x: __m128i) -> u64 {
        // Adjacent nibbles have weights 1 and 16. The largest pair sum is 255.
        let pairs = _mm_maddubs_epi16(x, _mm_set1_epi16(0x1001));
        _mm_cvtsi128_si64(_mm_packus_epi16(pairs, pairs)) as u64
    }

    const fn map(shift: u8) -> [u8; 16] {
        let mut out = [0; 16];
        let mut i = 0;
        while i < 16 {
            let x = i as u8;
            out[i] = if shift == 0 {
                (x >> 1) | (((x ^ (x >> 1)) & 1) << 3)
            } else {
                ((x << shift) & 15) | (x >> (4 - shift))
            };
            i += 1;
        }
        out
    }

    #[inline]
    #[target_feature(enable = "ssse3")]
    fn mix(x: __m128i) -> __m128i {
        // Each dword is one row. Adjacent rows contribute ROL4(1), opposite ROL4(2).
        let a = _mm_shuffle_epi8(table(map(1)), x);
        let b = _mm_shuffle_epi8(table(map(2)), x);
        let adj = _mm_xor_si128(_mm_shuffle_epi32::<0x39>(a), _mm_shuffle_epi32::<0x93>(a));
        _mm_xor_si128(adj, _mm_shuffle_epi32::<0x4e>(b))
    }

    #[target_feature(enable = "ssse3")]
    pub(super) fn mix_word(x: u64) -> u64 {
        pack(mix(unpack(x)))
    }

    #[inline]
    #[target_feature(enable = "ssse3")]
    fn tweak<const REVERSE: bool>(mut x: __m128i) -> __m128i {
        if !REVERSE {
            x = _mm_shuffle_epi8(x, table(TWEAK));
        }
        let lut = if REVERSE {
            const { inverse(map(0)) }
        } else {
            map(0)
        };
        let mask = table(cells(TWEAK_LFSR_MASK));
        let rotated = _mm_shuffle_epi8(table(lut), x);
        x = _mm_or_si128(_mm_and_si128(mask, rotated), _mm_andnot_si128(mask, x));
        if REVERSE {
            _mm_shuffle_epi8(x, table(const { inverse(TWEAK) }))
        } else {
            x
        }
    }

    #[target_feature(enable = "ssse3")]
    pub(super) fn qarma5(data: u64, modifier: u64, key: u128) -> u64 {
        let w = (key >> 64) as u64;
        let k = unpack(key as u64);
        let tail = unpack(w.rotate_right(1) ^ (w >> 63));
        let mut t = unpack(modifier);
        let mut x = unpack(data ^ w);
        let s = table(SBOX);
        let inv = table(const { inverse(SBOX) });
        let perm = table(SHUFFLE);
        let rev = table(INV_SHUFFLE);
        for (i, rc) in RC.into_iter().enumerate() {
            x = _mm_xor_si128(x, _mm_xor_si128(k, _mm_xor_si128(t, unpack(rc))));
            if i != 0 {
                x = mix(_mm_shuffle_epi8(x, perm));
            }
            x = _mm_shuffle_epi8(s, x);
            t = tweak::<false>(t);
        }
        x = _mm_xor_si128(x, _mm_xor_si128(tail, t));
        x = _mm_shuffle_epi8(s, mix(_mm_shuffle_epi8(x, perm)));
        x = _mm_shuffle_epi8(_mm_xor_si128(mix(_mm_shuffle_epi8(x, perm)), k), rev);
        x = _mm_shuffle_epi8(mix(_mm_shuffle_epi8(inv, x)), rev);
        x = _mm_xor_si128(x, _mm_xor_si128(unpack(w), t));
        for (i, rc) in RC.into_iter().enumerate().rev() {
            t = tweak::<true>(t);
            x = _mm_shuffle_epi8(inv, x);
            if i != 0 {
                x = _mm_shuffle_epi8(mix(x), rev);
            }
            x = _mm_xor_si128(x, _mm_xor_si128(k, _mm_xor_si128(t, unpack(rc ^ ALPHA))));
        }
        pack(_mm_xor_si128(x, tail))
    }
}

#[test]
fn dispatch_and_private_slot_reuse() {
    let mut a = Qarma5Cache::<64>::new(HostSimdCap::Auto);
    let mut b = Qarma5Cache::<64>::new(HostSimdCap::Sse2);
    assert!(!b.ssse3);
    #[cfg(target_arch = "x86_64")]
    assert_eq!(a.ssse3, is_x86_feature_detected!("ssse3"));
    let value = pauth::qarma5(0, 0, 0);
    assert_eq!(a.compute(0, 0, 0), value);
    // A test-only marker distinguishes a cache hit from recomputation.
    a.slots[0].output = !value;
    assert_eq!(a.compute(0, 0, 0), !value);
    assert_eq!(b.compute(0, 0, 0), value);
    assert_eq!(a.compute(0, 0, 1), pauth::qarma5(0, 0, 1));
    assert_eq!(a.compute(0, 0, 0), value);
}
