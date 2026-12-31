//! Finite binary arithmetic. A value is (-1)^neg * mag * 2^exp.
//! Products need at most 106 bits. Alignment leaves headroom for carry
//! and folds discarded bits into bit zero, well below either rounding point.
#[derive(Clone, Copy)]
pub(crate) struct Finite {
    pub neg: bool,
    pub mag: u128,
    pub exp: i32,
}

pub(crate) const IOC: u32 = 1;
pub(crate) const DZC: u32 = 2;
pub(crate) const OFC: u32 = 4;
pub(crate) const UFC: u32 = 8;
pub(crate) const IXC: u32 = 16;
pub(crate) const IDC: u32 = 128;

impl Finite {
    fn top(self) -> i32 {
        127 - self.mag.leading_zeros() as i32 + self.exp
    }

    fn aligned(self, exp: i32) -> u128 {
        let shift = exp - self.exp;
        if shift <= 0 {
            return self.mag << (-shift);
        }
        if shift >= 128 {
            return u128::from(self.mag != 0);
        }
        let high = self.mag >> shift;
        high | u128::from(high << shift != self.mag)
    }

    pub fn add(self, rhs: Self, mode: u8) -> Self {
        if self.mag == 0 && rhs.mag != 0 {
            return rhs;
        }
        if rhs.mag == 0 && self.mag != 0 {
            return self;
        }
        let exp = self.top().max(rhs.top()) - 125;
        let x = self.aligned(exp);
        let y = rhs.aligned(exp);
        if self.neg == rhs.neg {
            return Self {
                neg: self.neg,
                mag: x + y,
                exp,
            };
        }
        let neg = if x == y {
            mode == 2
        } else if x > y {
            self.neg
        } else {
            rhs.neg
        };
        Self {
            neg,
            mag: x.abs_diff(y),
            exp,
        }
    }

    pub fn mul(self, rhs: Self) -> Self {
        Self {
            neg: self.neg ^ rhs.neg,
            mag: self.mag * rhs.mag,
            exp: self.exp + rhs.exp,
        }
    }

    pub fn div(self, rhs: Self) -> Self {
        // Normalize before division, capping shift to available headroom so u128 never overflows.
        let want = 69 + self.mag.leading_zeros() as i32 - rhs.mag.leading_zeros() as i32;
        let max_left = self.mag.leading_zeros() as i32;
        let (dividend, shift) = if want > max_left {
            (self.mag << max_left, max_left)
        } else if want < 0 {
            let right = (-want).min(127) as u32;
            let hi = self.mag >> right;
            (
                hi | u128::from((hi << right) != self.mag),
                -i32::from(right as u8),
            )
        } else {
            (self.mag << want, want)
        };
        let q = dividend / rhs.mag;
        Self {
            neg: self.neg ^ rhs.neg,
            mag: q | u128::from(!dividend.is_multiple_of(rhs.mag)),
            exp: self.exp - rhs.exp - shift,
        }
    }

    pub fn sqrt(self) -> Self {
        let shift = ((self.mag.leading_zeros() as i32 - 1) & !1) + (self.exp & 1);
        let n = self.mag << shift;
        let root = n.isqrt();
        Self {
            neg: false,
            mag: root | u128::from(root * root != n),
            exp: (self.exp - shift) / 2,
        }
    }

    // Round to a multiple of 2^exp. The caller bounds the retained width.
    fn rounded(self, exp: i32, mode: u8) -> (u128, bool) {
        let shift = exp - self.exp;
        if shift <= 0 {
            return (self.mag << (-shift), false);
        }
        let (whole, half, tail) = if shift > 128 {
            (0, false, self.mag != 0)
        } else {
            let bit = 1u128 << (shift - 1);
            (
                self.mag.checked_shr(shift as u32).unwrap_or(0),
                self.mag & bit != 0,
                self.mag & (bit - 1) != 0,
            )
        };
        let lost = half || tail;
        let up = match mode {
            0 => half && (tail || whole & 1 != 0),
            1 => !self.neg && lost,
            2 => self.neg && lost,
            4 => half,
            _ => false,
        };
        (whole + u128::from(up), lost)
    }

    pub fn integral(self, mode: u8, exact: bool, flags: &mut u32) -> Self {
        if self.exp >= 0 {
            return self;
        }
        let (mag, lost) = self.rounded(0, mode);
        if lost && exact {
            *flags |= IXC;
        }
        Self {
            mag,
            exp: 0,
            ..self
        }
    }

    pub fn integer(self, width: u8, unsigned: bool, mode: u8, flags: &mut u32) -> u64 {
        let limit = if unsigned {
            if self.neg { 0 } else { (1u128 << width) - 1 }
        } else {
            (1u128 << (width - 1)) - u128::from(!self.neg)
        };
        let (mut mag, lost) = if self.top() > 63 {
            (limit + 1, false)
        } else {
            self.rounded(0, mode)
        };
        if mag > limit {
            *flags |= IOC;
            mag = limit;
        } else if lost {
            *flags |= IXC;
        }
        let n = mag as u64;
        if self.neg { n.wrapping_neg() } else { n }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Format {
    pub sign: u64,
    pub inf: u64,
    pub quiet: u64,
    pub frac: u8,
    pub mode: u8,
    pub bias: i32,
    pub fz: bool,
    pub dn: bool,
    pub ahp: bool,
}

impl Format {
    pub fn new(bits: u8, fpcr: u32) -> Self {
        let sign = 1u64 << (bits - 1);
        let frac = match bits {
            64 => 52,
            32 => 23,
            _ => 10,
        };
        let inf = sign - (1 << frac);
        // ARMv8.2-A: FPCR.FZ (bit 24) applies to F32/F64; FPCR.FZ16 (bit 19) applies to F16.
        let fz = if bits == 16 {
            fpcr & (1 << 19) != 0
        } else {
            fpcr & (1 << 24) != 0
        };
        Self {
            sign,
            inf,
            quiet: 1 << (frac - 1),
            frac,
            mode: (fpcr >> 22) as u8 & 3,
            bias: (inf >> (frac + 1)) as i32,
            fz,
            dn: fpcr & (1 << 25) != 0,
            ahp: false,
        }
    }

    /// Half-precision conversion format (ARM `FPUnpackCV`/`FPRoundCV`): never flushes to zero,
    /// and honors `FPCR.AHP` (bit 26).
    pub fn half_cv(fpcr: u32) -> Self {
        let mut f = Self::new(16, fpcr);
        f.fz = false;
        f.ahp = fpcr & (1 << 26) != 0;
        f
    }

    pub fn flush(self, x: u64, flags: &mut u32) -> u64 {
        if self.fz && x & self.inf == 0 && x & (self.sign - 1) != 0 {
            // ARM FPUnpackBase: FPCR.FZ16 flushes F16 denormals without raising FPSR.IDC.
            if self.frac != 10 {
                *flags |= IDC;
            }
            x & self.sign
        } else {
            x
        }
    }
    pub fn nan(self, x: u64) -> bool {
        x & (self.sign - 1) > self.inf
    }
    pub fn signaling(self, x: u64) -> bool {
        self.nan(x) && x & self.quiet == 0
    }
    pub fn invalid(self, flags: &mut u32) -> u64 {
        *flags |= IOC;
        self.inf | self.quiet
    }
    pub fn propagate(self, values: &[u64], flags: &mut u32) -> Option<u64> {
        let snan = values.iter().copied().find(|&v| self.signaling(v));
        if snan.is_some() {
            *flags |= IOC;
        }
        let n = snan.or_else(|| values.iter().copied().find(|&v| self.nan(v)))?;
        Some(if self.dn {
            self.inf | self.quiet
        } else {
            n | self.quiet
        })
    }
    pub fn unpack(self, x: u64) -> Finite {
        let e = ((x & self.inf) >> self.frac) as i32;
        let unit = 1 << self.frac;
        let sig = (x & (unit - 1)) | if e == 0 { 0 } else { unit };
        Finite {
            neg: x & self.sign != 0,
            mag: sig.into(),
            exp: e.max(1) - self.bias - i32::from(self.frac),
        }
    }
    pub fn pack(self, x: Finite, flags: &mut u32) -> u64 {
        let sign = if x.neg { self.sign } else { 0 };
        if x.mag == 0 {
            return sign;
        }
        let min = 1 - self.bias;
        let tiny = x.top() < min;
        if tiny && self.fz {
            *flags |= UFC;
            return sign;
        }
        let mut exponent = x.top().max(min);
        let (mut mag, lost) = x.rounded(exponent - i32::from(self.frac), self.mode);
        if mag >= 2 << self.frac {
            mag >>= 1;
            exponent += 1;
        }
        if exponent > self.bias {
            *flags |= OFC | IXC;
            let infinity = self.mode == 0 || self.mode == if x.neg { 2 } else { 1 };
            return sign | (self.inf - u64::from(!infinity));
        }
        if lost {
            *flags |= IXC;
            if tiny {
                *flags |= UFC;
            }
        }
        // Include the implicit leading bit in the sum. For subnormals it is zero.
        sign | ((((exponent - min) as u64) << self.frac) + mag as u64)
    }

    pub fn convert(self, target: Self, x: u64, flags: &mut u32) -> u64 {
        if self.ahp {
            // Alternative Half-Precision source has no NaN or Infinity; exp=31 is normal finite.
            return target.pack(self.unpack(x), flags);
        }
        if let Some(n) = self.propagate(&[x], flags) {
            if target.ahp {
                *flags |= IOC;
                return if x & self.sign != 0 { target.sign } else { 0 };
            }
            let payload = (u128::from(n & (self.sign - 1)) << target.frac) >> self.frac;
            return (if n & self.sign != 0 { target.sign } else { 0 })
                | target.inf
                | (payload as u64 & ((1 << target.frac) - 1));
        }
        if x & (self.sign - 1) == self.inf {
            let s = if x & self.sign != 0 { target.sign } else { 0 };
            if target.ahp {
                *flags |= IOC;
                return s | (target.sign - 1);
            }
            return target.inf | s;
        }
        if target.ahp {
            return target.pack_ahp(self.unpack(x), flags);
        }
        target.pack(self.unpack(x), flags)
    }

    fn pack_ahp(self, x: Finite, flags: &mut u32) -> u64 {
        let sign = if x.neg { self.sign } else { 0 };
        if x.mag == 0 {
            return sign;
        }
        let min = 1 - self.bias;
        let max_exp = self.bias + 1; // Exponent 31 (unbiased +16) is finite in AHP.
        let tiny = x.top() < min;
        let mut exponent = x.top().max(min);
        let (mut mag, lost) = x.rounded(exponent - i32::from(self.frac), self.mode);
        if mag >= 2 << self.frac {
            mag >>= 1;
            exponent += 1;
        }
        if exponent > max_exp {
            *flags |= IOC;
            return sign | (self.sign - 1);
        }
        if lost {
            *flags |= IXC;
            if tiny {
                *flags |= UFC;
            }
        }
        sign | ((((exponent - min) as u64) << self.frac) + mag as u64)
    }
}
