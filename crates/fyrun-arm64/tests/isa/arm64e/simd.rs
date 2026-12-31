use super::*;

#[test]
fn conditional_compare_short_circuits_signaling_nan() {
    let mut s = cpu();
    s.v[1] = u128::from(f32::NAN.to_bits());
    let r = run(&[0x1e220433], s.clone(), NullCompat);
    assert_eq!((r.pstate.nzcv, r.fpsr), (3, 0));
    s.pstate.nzcv = 4;
    let r = run(&[0x1e220433], s.clone(), NullCompat);
    assert_eq!((r.pstate.nzcv, r.fpsr), (3, 1));
    let r = run(&[0x1e220423], s.clone(), NullCompat);
    assert_eq!((r.pstate.nzcv, r.fpsr), (3, 0));
    s.v[1] = u128::from(1.0f64.to_bits());
    s.v[2] = u128::from(2.0f64.to_bits());
    assert_eq!(run(&[0x1e620423], s, NullCompat).pstate.nzcv, 8);
}

#[test]
fn logical_permute_count_reverse() {
    let mut s = cpu();
    let a = u128::from_le_bytes(std::array::from_fn(|i| i as u8));
    let b = u128::from_le_bytes(std::array::from_fn(|i| i as u8 + 16));
    let d = u128::from_le_bytes([0x55; 16]);
    s.v[..3].copy_from_slice(&[d, a, b]);
    let bytes = |f: fn(usize) -> u8| u128::from_le_bytes(std::array::from_fn(f));
    for (op, expected) in [
        (0x4ee21c20, a | !b),
        (0x6e621c20, (a & d) | (b & !d)),
        (0x6ea21c20, (a & b) | (d & !b)),
        (0x6ee21c20, (a & !b) | (d & b)),
        (0x6e205820, !a),
        (0x4e021820, bytes(|i| (i * 2) as u8)),
        (0x4e025820, bytes(|i| (i * 2 + 1) as u8)),
        (0x4e022820, bytes(|i| ((i & !1) + (i % 2) * 16) as u8)),
        (0x4e026820, bytes(|i| ((i & !1) + 1 + (i % 2) * 16) as u8)),
        (0x4e023820, bytes(|i| (i / 2 + (i % 2) * 16) as u8)),
        (0x4e027820, bytes(|i| (i / 2 + 8 + (i % 2) * 16) as u8)),
        (0x4e201820, bytes(|i| (i ^ 1) as u8)),
        (0x6e200820, bytes(|i| (i ^ 3) as u8)),
        (0x4e200820, bytes(|i| (i ^ 7) as u8)),
        (0x4e205820, bytes(|i| i.count_ones() as u8)),
        (0x4e22bc20, bytes(|i| (i * 4 + 1) as u8)),
    ] {
        assert_eq!(run(&[op], s.clone(), NullCompat).v[0], expected, "{op:x}");
    }
    assert_eq!(
        run(&[0x2e205820], s, NullCompat).v[0],
        !a & u128::from(u64::MAX)
    );
}

#[test]
fn reductions_accumulate_widen_and_narrow() {
    let mut s = cpu();
    s.v[0] = u128::from_le_bytes([5; 16]);
    s.v[1] = u128::from_le_bytes([0xfe, 1, 2, 3, 4, 5, 6, 7, 0xff, 1, 2, 3, 4, 5, 6, 7]);
    s.v[2] = u128::from_le_bytes([2; 16]);
    for (op, expected) in [
        (0x4e30a820, 7),
        (0x6e30a820, 255),
        (0x4e31a820, 254),
        (0x6e31a820, 1),
        (0x4e31b820, 53),
        (
            0x5ef1b820,
            u128::from((s.v[1] as u64).wrapping_add((s.v[1] >> 64) as u64)),
        ),
    ] {
        assert_eq!(run(&[op], s.clone(), NullCompat).v[0], expected, "{op:x}");
    }
    for (op, factor) in [(0x4e229420, 2u8), (0x6e229420, 254)] {
        let expected = s.v[1]
            .to_le_bytes()
            .map(|x| x.wrapping_mul(factor).wrapping_add(5));
        assert_eq!(
            run(&[op], s.clone(), NullCompat).v[0].to_le_bytes(),
            expected
        );
    }
    for (op, low) in [
        (0x0e22c020, 0xfffc),
        (0x4e22c020, 0xfffe),
        (0x2e22c020, 508),
        (0x6e22c020, 510),
    ] {
        let r = run(&[op], s.clone(), NullCompat);
        assert_eq!(r.v[0], 0x000e000c000a00080006000400020000 | low);
    }
    let lo = 0x060402ff060402fe;
    assert_eq!(run(&[0x0e212820], s.clone(), NullCompat).v[0], lo);
    assert_eq!(
        run(&[0x4e212820], s, NullCompat).v[0],
        (lo << 64) | 0x0505050505050505
    );
    for w in [0x0ec23820, 0x4ee00820, 0x0ee2bc20, 0x4ee2c020] {
        assert_eq!(decode(w), Err(DecodeFault::Undefined));
    }
}

#[test]
fn structures_interleave_and_replicate_with_wraparound() {
    for (n, op) in [(2, 0x8000), (3, 0x4000), (4, 0)] {
        let mut bus = Bus::new(8192);
        let mut s = cpu();
        s.x[1] = 4096;
        s.x[2] = 4352;
        for (i, x) in bus.ram[4096..4160].iter_mut().enumerate() {
            *x = i as u8;
        }
        code(&mut bus, 0, &[0x4cdf003f | op, 0x4c9f005f | op]);
        let (r, mem, _) = compare(bus, s, NullCompat, 2);
        assert_eq!(r.x[1], 4096 + 16 * n);
        assert_eq!(r.x[2], 4352 + 16 * n);
        let n = n as usize;
        assert_eq!(&mem.ram[4352..4352 + n * 16], &mem.ram[4096..4096 + n * 16]);
        for i in 0..n {
            assert_eq!(
                r.v[(31 + i) % 32].to_le_bytes(),
                std::array::from_fn(|j| (j * n + i) as u8)
            );
        }
    }
    for (op, n) in [
        (0x4ddfc020, 1),
        (0x4dffc020, 2),
        (0x4ddfe020, 3),
        (0x4dffe020, 4),
    ] {
        let mut bus = Bus::new(8192);
        let mut s = cpu();
        s.x[1] = 4096;
        bus.ram[4096..4100].copy_from_slice(&[10, 11, 12, 13]);
        code(&mut bus, 0, &[op]);
        let r = compare(bus, s, NullCompat, 1).0;
        assert_eq!(r.x[1], 4096 + n);
        for (i, reg) in r.v.iter().take(n as usize).enumerate() {
            assert_eq!(reg.to_le_bytes(), [10 + i as u8; 16]);
        }
    }
}

fn pack(words: [u32; 4]) -> u128 {
    words
        .into_iter()
        .rev()
        .fold(0, |v, x| (v << 32) | u128::from(x))
}

fn unpack(v: u128) -> [u32; 4] {
    std::array::from_fn(|i| (v >> (32 * i)) as u32)
}

// The complete padded "abc" block exercises both schedule instructions, including
// their dependencies on lanes computed earlier in the same instruction.
fn schedule(sha1: bool) -> Vec<[u32; 4]> {
    let mut groups = vec![[0x61626380, 0, 0, 0], [0; 4], [0; 4], [0, 0, 0, 24]];
    for i in 4..if sha1 { 20 } else { 16 } {
        let mut s = cpu();
        for j in 0..4 {
            s.v[j] = pack(groups[i + j - 4]);
        }
        let ops = if sha1 {
            [0x5e023020, 0x5e281860]
        } else {
            [0x5e282820, 0x5e036040]
        };
        groups.push(unpack(run(&ops, s, NullCompat).v[0]));
    }
    groups
}

#[test]
fn sha1_abc_fips180_4() {
    let iv = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let mut s = cpu();
    s.v[0] = pack([iv[0], iv[1], iv[2], iv[3]]);
    s.v[1] = u128::from(iv[4]);
    for (i, words) in schedule(true).into_iter().enumerate() {
        let k = [0x5a827999, 0x6ed9eba1, 0x8f1bbcdc, 0xca62c1d6][i / 5];
        s.v[2] = pack(words.map(|w| w.wrapping_add(k)));
        let op = [0x5e020020, 0x5e021020, 0x5e022020, 0x5e021020][i / 5];
        s.pc = 0;
        s = run(&[0x5e280803, op], s, NullCompat);
        s.v[1] = s.v[3];
    }
    let mut digest = unpack(s.v[0]).to_vec();
    digest.push(s.v[1] as u32);
    for (x, init) in digest.iter_mut().zip(iv) {
        *x = x.wrapping_add(init);
    }
    assert_eq!(
        digest,
        [0xa9993e36, 0x4706816a, 0xba3e2571, 0x7850c26c, 0x9cd0d89d]
    );
}

#[test]
fn sha256_abc_fips180_4() {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let iv = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut s = cpu();
    s.v[0] = pack(iv[..4].try_into().unwrap());
    s.v[1] = pack(iv[4..].try_into().unwrap());
    for (i, words) in schedule(false).into_iter().enumerate() {
        s.v[2] = pack(std::array::from_fn(|j| words[j].wrapping_add(K[i * 4 + j])));
        s.v[3] = s.v[0];
        s.pc = 0;
        s = run(&[0x5e024020, 0x5e025061], s, NullCompat);
    }
    let digest: Vec<_> = unpack(s.v[0])
        .into_iter()
        .chain(unpack(s.v[1]))
        .zip(iv)
        .map(|(x, y)| x.wrapping_add(y))
        .collect();
    assert_eq!(
        digest,
        [
            0xba7816bf, 0x8f01cfea, 0x414140de, 0x5dae2223, 0xb00361a3, 0x96177a9c, 0xb410ff61,
            0xf20015ad
        ]
    );
}

#[test]
fn structure_load_fault_keeps_all_destinations_and_base() {
    for op in [0x4cc24820, 0x4de2ec20] {
        let mut s = cpu();
        s.x[1] = 8176;
        s.x[2] = 64;
        s.v[..4].fill(u128::MAX);
        let r = run(&[op], s.clone(), NullCompat);
        assert_eq!(r.sys.esr_el1 >> 26, 0x25);
        assert_eq!(r.sys.far_el1, 8192);
        assert_eq!(r.x[1], 8176);
        assert_eq!(r.v, s.v);
    }
}
