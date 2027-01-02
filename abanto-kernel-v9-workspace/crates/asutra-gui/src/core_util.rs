#![deny(unsafe_op_in_unsafe_fn)]

//! Pure `#![no_std]`, zero-heap utility primitives and `softfloat`-safe Q16.16 fixed-point
//! math for `asutra-gui.aui` (Independent Core 03).
//! Zero `std`, zero `alloc`, zero SIMD intrinsics, zero floating-point instructions.

/// Fixed-size stack string formatter (`[u8; 160]`, zero heap).
#[derive(Clone, Copy)]
pub struct LineFmt {
    buf: [u8; 160],
    len: usize,
}

impl LineFmt {
    pub const fn new() -> Self {
        Self { buf: [0u8; 160], len: 0 }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn push_byte(&mut self, b: u8) {
        if self.len < self.buf.len() {
            self.buf[self.len] = b;
            self.len += 1;
        }
    }

    #[inline]
    pub fn push_bytes(&mut self, src: &[u8]) {
        let avail = self.buf.len().saturating_sub(self.len);
        let n = src.len().min(avail);
        if n > 0 {
            self.buf[self.len..self.len + n].copy_from_slice(&src[..n]);
            self.len += n;
        }
    }

    #[inline]
    pub fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    pub fn push_u64(&mut self, mut val: u64) {
        if val == 0 {
            self.push_byte(b'0');
            return;
        }
        let mut tmp = [0u8; 20];
        let mut n = 0usize;
        while val > 0 && n < tmp.len() {
            tmp[n] = b'0' + (val % 10) as u8;
            val /= 10;
            n += 1;
        }
        while n > 0 {
            n -= 1;
            self.push_byte(tmp[n]);
        }
    }

    pub fn push_i32(&mut self, val: i32) {
        if val < 0 {
            self.push_byte(b'-');
            self.push_u64(val.unsigned_abs() as u64);
        } else {
            self.push_u64(val as u64);
        }
    }

    pub fn push_hex(&mut self, val: u64, digits: usize) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut shift = digits.saturating_mul(4);
        while shift > 0 {
            shift -= 4;
            let nib = ((val >> shift) & 0xF) as usize;
            self.push_byte(HEX[nib]);
        }
    }
}

#[inline]
pub fn to_lower_ascii(b: u8) -> u8 {
    if b.is_ascii_uppercase() { b + 32 } else { b }
}

#[inline]
pub fn ascii_eq_ignore_case(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0usize;
    while i < a.len() {
        if to_lower_ascii(a[i]) != to_lower_ascii(b[i]) {
            return false;
        }
        i += 1;
    }
    true
}

#[inline]
pub fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first == b' ' || first == b'\t' || first == b'\r' || first == b'\n' {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last == b' ' || last == b'\t' || last == b'\r' || last == b'\n' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

/// Case-insensitive ASCII substring search (zero heap).
pub fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    let limit = haystack.len() - needle.len();
    let mut i = 0usize;
    while i <= limit {
        let mut j = 0usize;
        while j < needle.len() && to_lower_ascii(haystack[i + j]) == to_lower_ascii(needle[j]) {
            j += 1;
        }
        if j == needle.len() {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn parse_u64_ascii(raw: &[u8]) -> Option<u64> {
    let s = trim_ascii(raw);
    if s.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    let mut i = 0usize;
    while i < s.len() {
        let b = s[i];
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u64)?;
        i += 1;
    }
    Some(acc)
}

pub fn parse_i32_ascii(raw: &[u8]) -> Option<i32> {
    let s = trim_ascii(raw);
    if s.is_empty() {
        return None;
    }
    let (neg, digits) = if s[0] == b'-' {
        (true, &s[1..])
    } else if s[0] == b'+' {
        (false, &s[1..])
    } else {
        (false, s)
    };
    let mag = parse_u64_ascii(digits)?;
    if neg {
        if mag > (i32::MAX as u64) + 1 {
            return None;
        }
        Some((mag as i64).wrapping_neg() as i32)
    } else {
        if mag > i32::MAX as u64 {
            return None;
        }
        Some(mag as i32)
    }
}

#[inline]
fn hex_nibble(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as u32),
        b'a'..=b'f' => Some((b - b'a' + 10) as u32),
        b'A'..=b'F' => Some((b - b'A' + 10) as u32),
        _ => None,
    }
}

/// Parses `#RRGGBB` or `#AARRGGBB` (or `0x...`) into packed ARGB8888 (`u32`).
pub fn parse_hex_color(raw: &[u8]) -> Option<u32> {
    let s = trim_ascii(raw);
    let hex = if s.first() == Some(&b'#') {
        &s[1..]
    } else if s.len() >= 2 && s[0] == b'0' && (s[1] == b'x' || s[1] == b'X') {
        &s[2..]
    } else {
        s
    };
    if hex.len() != 6 && hex.len() != 8 {
        return None;
    }
    let mut val: u32 = 0;
    let mut i = 0usize;
    while i < hex.len() {
        val = (val << 4) | hex_nibble(hex[i])?;
        i += 1;
    }
    if hex.len() == 6 {
        val |= 0xFF00_0000;
    }
    Some(val)
}

/// Parses CSS `#RRGGBB` or `#RRGGBBAA` into `(0xFFRRGGBB, alpha)`.
pub fn parse_rgba_hex(raw: &[u8]) -> Option<(u32, u8)> {
    let s = trim_ascii(raw);
    let hex = if s.first() == Some(&b'#') {
        &s[1..]
    } else if s.len() >= 2 && s[0] == b'0' && (s[1] == b'x' || s[1] == b'X') {
        &s[2..]
    } else {
        s
    };
    if hex.len() != 6 && hex.len() != 8 {
        return None;
    }
    let mut val: u32 = 0;
    let mut i = 0usize;
    while i < hex.len() {
        val = (val << 4) | hex_nibble(hex[i])?;
        i += 1;
    }
    if hex.len() == 6 {
        Some((0xFF00_0000 | val, 255))
    } else {
        let rgb = 0xFF00_0000 | (val >> 8);
        let a = (val & 0xFF) as u8;
        Some((rgb, a))
    }
}

// ---------------------------------------------------------------------------
// Softfloat-Safe Q16.16 Fixed-Point Math (x86_64 / AArch64 / RISC-V 64)
// ---------------------------------------------------------------------------

pub const Q16_SHIFT: u32 = 16;
pub const Q16_ONE: i32 = 1 << Q16_SHIFT;

#[inline]
pub const fn q16_from_int(v: i32) -> i32 {
    v.saturating_mul(Q16_ONE)
}

#[inline]
pub const fn q16_to_int(v: i32) -> i32 {
    v >> Q16_SHIFT
}

#[inline]
pub const fn q16_mul(a: i32, b: i32) -> i32 {
    (((a as i64) * (b as i64)) >> Q16_SHIFT) as i32
}

#[inline]
pub const fn q16_div(a: i32, b: i32) -> i32 {
    if b == 0 {
        return 0;
    }
    (((a as i64) << Q16_SHIFT) / (b as i64)) as i32
}

#[inline]
pub const fn q16_lerp(a: i32, b: i32, t_q16: i32) -> i32 {
    let clamped = if t_q16 < 0 {
        0
    } else if t_q16 > Q16_ONE {
        Q16_ONE
    } else {
        t_q16
    };
    a.saturating_add(q16_mul(b.saturating_sub(a), clamped))
}

/// Integer square root via Newton-Raphson (zero floating-point).
pub fn isqrt_u32(n: u32) -> u32 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = (x + 1) >> 1;
    while y < x {
        x = y;
        y = (x + n / x) >> 1;
    }
    x
}

/// Quarter-wave sine LUT in Q16.16 (0..=90 deg in 16 steps).
const SIN_Q16_LUT: [i32; 17] = [
    0, 6424, 12785, 19024, 25080, 30893, 36410, 41576, 46341, 50660, 54491, 57798, 60547, 62714,
    64277, 65220, 65536,
];

/// Fixed-point sine for angle in discrete degrees (`0..=359`), returning Q16.16 in `[-65536, 65536]`.
pub fn q16_sin_deg(deg: i32) -> i32 {
    let mut d = deg % 360;
    if d < 0 {
        d += 360;
    }
    let (quad, local) = (d / 90, d % 90);
    let idx = (local * 16) / 90;
    let frac = ((local * 16) % 90) * Q16_ONE / 90;
    let (a, b) = match quad {
        0 => (idx as usize, (idx + 1).min(16) as usize),
        1 => ((16 - idx) as usize, (15 - idx).max(0) as usize),
        2 => (idx as usize, (idx + 1).min(16) as usize),
        _ => ((16 - idx) as usize, (15 - idx).max(0) as usize),
    };
    let mag = q16_lerp(SIN_Q16_LUT[a], SIN_Q16_LUT[b], frac);
    if quad >= 2 { -mag } else { mag }
}

/// Fixed-point cosine for angle in discrete degrees.
#[inline]
pub fn q16_cos_deg(deg: i32) -> i32 {
    q16_sin_deg(deg + 90)
}

/// ARGB8888 linear interpolation (`num / den`), pure integer math.
#[inline]
pub fn lerp_argb(c0: u32, c1: u32, num: i32, den: i32) -> u32 {
    if den <= 0 || num <= 0 {
        return c0;
    }
    if num >= den {
        return c1;
    }
    let n = num as u32;
    let d = den as u32;
    let inv = d - n;
    let a = (((c0 >> 24) & 0xFF) * inv + ((c1 >> 24) & 0xFF) * n) / d;
    let r = (((c0 >> 16) & 0xFF) * inv + ((c1 >> 16) & 0xFF) * n) / d;
    let g = (((c0 >> 8) & 0xFF) * inv + ((c1 >> 8) & 0xFF) * n) / d;
    let b = ((c0 & 0xFF) * inv + (c1 & 0xFF) * n) / d;
    (a << 24) | (r << 16) | (g << 8) | b
}

/// Source-over ARGB8888 alpha blend (`alpha` in `0..=255`).
#[inline]
pub fn blend_argb(dst: u32, src: u32, alpha: u8) -> u32 {
    if alpha == 255 {
        return src | 0xFF00_0000;
    }
    if alpha == 0 {
        return dst;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    let r = (((src >> 16) & 0xFF) * a + ((dst >> 16) & 0xFF) * inv) / 255;
    let g = (((src >> 8) & 0xFF) * a + ((dst >> 8) & 0xFF) * inv) / 255;
    let b = ((src & 0xFF) * a + (dst & 0xFF) * inv) / 255;
    0xFF00_0000 | (r << 16) | (g << 8) | b
}
