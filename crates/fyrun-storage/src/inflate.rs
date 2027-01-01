//! Bounded RFC 1951 decoder. The caller supplies exactly one cluster/grain.
use crate::VmmError;

fn bad() -> VmmError {
    VmmError::Storage("invalid or truncated DEFLATE stream".into())
}

struct Bits<'a> {
    bytes: &'a [u8],
    bit: usize,
}

impl Bits<'_> {
    fn take(&mut self, n: usize) -> Result<usize, VmmError> {
        let mut value = 0;
        for i in 0..n {
            let byte = self.bytes.get(self.bit / 8).ok_or_else(bad)?;
            value |= usize::from((byte >> (self.bit % 8)) & 1) << i;
            self.bit += 1;
        }
        Ok(value)
    }
}

// Canonical codes are consecutive within each length, ordered by symbol.
struct Tree {
    count: [usize; 16],
    symbols: Vec<usize>,
}

impl Tree {
    fn new(lengths: &[usize], codes: bool) -> Result<Self, VmmError> {
        let mut count = [0; 16];
        for &n in lengths {
            count[n] += 1;
        }
        let mut left = 1usize;
        let mut symbols = Vec::with_capacity(lengths.len());
        for (n, &used) in count.iter().enumerate().skip(1) {
            left = (left * 2).checked_sub(used).ok_or_else(bad)?;
            symbols.extend((0..lengths.len()).filter(|&i| lengths[i] == n));
        }
        if left != 0 && (codes || count[0] + count[1] != lengths.len()) {
            return Err(bad());
        }
        Ok(Self { count, symbols })
    }

    fn decode(&self, input: &mut Bits<'_>) -> Result<usize, VmmError> {
        let (mut index, mut code) = (0, 0);
        for &n in &self.count[1..] {
            code = (code << 1) | input.take(1)?;
            if code < n {
                return Ok(self.symbols[index + code]);
            }
            index += n;
            code -= n;
        }
        Err(bad())
    }
}

fn trees(input: &mut Bits<'_>, fixed: bool) -> Result<(Tree, Tree), VmmError> {
    if fixed {
        let mut lengths = [8; 288];
        lengths[144..256].fill(9);
        lengths[256..280].fill(7);
        return Ok((Tree::new(&lengths, false)?, Tree::new(&[5; 32], false)?));
    }
    let literals = input.take(5)? + 257;
    let distances = input.take(5)? + 1;
    if literals > 286 || distances > 30 {
        return Err(bad());
    }
    let order = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut lens = [0; 19];
    for &i in &order[..input.take(4)? + 4] {
        lens[i] = input.take(3)?;
    }
    let alphabet = Tree::new(&lens, true)?;
    let total = literals + distances;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let (value, repeat) = match alphabet.decode(input)? {
            16 => (*lengths.last().ok_or_else(bad)?, 3 + input.take(2)?),
            17 => (0, 3 + input.take(3)?),
            18 => (0, 11 + input.take(7)?),
            n => (n, 1),
        };
        if repeat + lengths.len() > total {
            return Err(bad());
        }
        lengths.resize(lengths.len() + repeat, value);
    }
    if lengths[256] == 0 {
        return Err(bad());
    }
    Ok((
        Tree::new(&lengths[..literals], false)?,
        Tree::new(&lengths[literals..], false)?,
    ))
}

fn decode(src: &[u8], out: &mut [u8]) -> Result<usize, VmmError> {
    const LENGTH: [usize; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    let mut input = Bits { bytes: src, bit: 0 };
    let mut pos = 0;
    loop {
        let last = input.take(1)?;
        let kind = input.take(2)?;
        if kind == 0 {
            input.bit = input.bit.next_multiple_of(8);
            let len = input.take(16)?;
            if len ^ input.take(16)? != 65535 {
                return Err(bad());
            }
            let at = input.bit / 8;
            out.get_mut(pos..pos + len)
                .ok_or_else(bad)?
                .copy_from_slice(src.get(at..at + len).ok_or_else(bad)?);
            input.bit += len * 8;
            pos += len;
        } else if kind == 3 {
            return Err(bad());
        } else {
            let (lit, dist) = trees(&mut input, kind == 1)?;
            loop {
                match lit.decode(&mut input)? {
                    byte @ 0..=255 => {
                        *out.get_mut(pos).ok_or_else(bad)? = byte as u8;
                        pos += 1;
                    }
                    256 => break,
                    symbol @ 257..=285 => {
                        let i = symbol - 257;
                        let extra = if i == 28 {
                            0
                        } else {
                            (i / 4).saturating_sub(1)
                        };
                        let len = LENGTH[i] + input.take(extra)?;
                        let d = dist.decode(&mut input)?;
                        if d >= 30 {
                            return Err(bad());
                        }
                        let shift = (d / 2).saturating_sub(1);
                        let back = if d < 4 {
                            d + 1
                        } else {
                            1 + ((2 + d % 2) << shift) + input.take(shift)?
                        };
                        if back > pos || pos + len > out.len() {
                            return Err(bad());
                        }
                        for _ in 0..len {
                            out[pos] = out[pos - back];
                            pos += 1;
                        }
                    }
                    _ => return Err(bad()),
                }
            }
        }
        if last != 0 {
            return (pos == out.len())
                .then_some(input.bit.div_ceil(8))
                .ok_or_else(bad);
        }
    }
}

pub fn zlib(src: &[u8], out: &mut [u8]) -> Result<(), VmmError> {
    if src.len() < 6
        || src[0] & 15 != 8
        || src[0] > 0x78
        || src[1] & 32 != 0
        || !u16::from_be_bytes([src[0], src[1]]).is_multiple_of(31)
    {
        return Err(bad());
    }
    let end = 2 + decode(&src[2..], out)?;
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in out.iter() {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    if src.get(end..end + 4) != Some(&(b << 16 | a).to_be_bytes()[..]) {
        return Err(bad());
    }
    Ok(())
}

pub fn cluster(src: &[u8], out: &mut [u8]) -> Result<(), VmmError> {
    // QCOW2 uses raw DEFLATE with possible sector padding.
    decode(src, out).map(|_| ()).or_else(|_| zlib(src, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_blocks_require_lengths_exact_output_and_complete_input() {
        let blocks = [0, 2, 0, 253, 255, b'a', b'b', 1, 1, 0, 254, 255, b'c'];
        let mut out = [0; 3];
        cluster(&blocks, &mut out).unwrap();
        assert_eq!(&out, b"abc");
        for n in 0..blocks.len() {
            assert!(cluster(&blocks[..n], &mut out).is_err());
        }
        assert!(cluster(&blocks, &mut [0; 2]).is_err());
        assert!(cluster(&blocks, &mut [0; 4]).is_err());
        let mut corrupt = blocks;
        corrupt[3] ^= 1;
        assert!(cluster(&corrupt, &mut out).is_err());
    }
}
