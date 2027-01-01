//! SSE / SSE2 semantics. Function names match the instruction mnemonics; `a` is the
//! destination operand and `b` the source.

use tutorial_core::cpu::{FLAG_CF, FLAG_OF, FLAG_PF, FLAG_SF, FLAG_ZF};
use tutorial_core::CpuContext;

fn lane(v: u128, width: u32, i: u32) -> u64 {
    (v >> (i * width)) as u64 & (u64::MAX >> (64 - width))
}

fn build(width: u32, mut f: impl FnMut(u32) -> u64) -> u128 {
    (0..128 / width).fold(0, |acc, i| {
        acc | (((f(i) & (u64::MAX >> (64 - width))) as u128) << (i * width))
    })
}

fn zip(a: u128, b: u128, width: u32, f: impl Fn(u64, u64) -> u64) -> u128 {
    build(width, |i| f(lane(a, width, i), lane(b, width, i)))
}

fn f32_of(bits: u64) -> f32 {
    f32::from_bits(bits as u32)
}

fn f64_of(bits: u64) -> f64 {
    f64::from_bits(bits)
}

fn low32(a: u128, v: u64) -> u128 {
    (a & !0xFFFF_FFFF) | (v & 0xFFFF_FFFF) as u128
}

fn low64(a: u128, v: u64) -> u128 {
    (a & !(u64::MAX as u128)) | v as u128
}

macro_rules! float_ops {
    ($($ss:ident $sd:ident $ps:ident $pd:ident => |$x:ident, $y:ident| $e:expr;)*) => {$(
        pub fn $ss(a: u128, b: u128) -> u128 {
            let ($x, $y) = (f32_of(a as u64), f32_of(b as u64));
            low32(a, ($e).to_bits() as u64)
        }
        pub fn $sd(a: u128, b: u128) -> u128 {
            let ($x, $y) = (f64_of(a as u64), f64_of(b as u64));
            low64(a, ($e).to_bits())
        }
        pub fn $ps(a: u128, b: u128) -> u128 {
            zip(a, b, 32, |p, q| {
                let ($x, $y) = (f32_of(p), f32_of(q));
                ($e).to_bits() as u64
            })
        }
        pub fn $pd(a: u128, b: u128) -> u128 {
            zip(a, b, 64, |p, q| {
                let ($x, $y) = (f64_of(p), f64_of(q));
                ($e).to_bits()
            })
        }
    )*};
}

float_ops! {
    addss addsd addps addpd => |x, y| x + y;
    subss subsd subps subpd => |x, y| x - y;
    mulss mulsd mulps mulpd => |x, y| x * y;
    divss divsd divps divpd => |x, y| x / y;
    minss minsd minps minpd => |x, y| if x < y { x } else { y };
    maxss maxsd maxps maxpd => |x, y| if x > y { x } else { y };
}

pub fn sqrtss(a: u128, b: u128) -> u128 {
    low32(a, f32_of(b as u64).sqrt().to_bits() as u64)
}
pub fn sqrtsd(a: u128, b: u128) -> u128 {
    low64(a, f64_of(b as u64).sqrt().to_bits())
}
pub fn sqrtps(_a: u128, b: u128) -> u128 {
    build(32, |i| f32_of(lane(b, 32, i)).sqrt().to_bits() as u64)
}
pub fn sqrtpd(_a: u128, b: u128) -> u128 {
    build(64, |i| f64_of(lane(b, 64, i)).sqrt().to_bits())
}

pub fn pxor(a: u128, b: u128) -> u128 {
    a ^ b
}
pub fn pand(a: u128, b: u128) -> u128 {
    a & b
}
pub fn por(a: u128, b: u128) -> u128 {
    a | b
}
pub fn pandn(a: u128, b: u128) -> u128 {
    !a & b
}

macro_rules! lane_ops {
    ($($name:ident $width:literal => |$x:ident, $y:ident| $e:expr;)*) => {$(
        pub fn $name(a: u128, b: u128) -> u128 {
            zip(a, b, $width, |$x, $y| $e)
        }
    )*};
}

fn signed(v: u64, width: u32) -> i64 {
    ((v << (64 - width)) as i64) >> (64 - width)
}

lane_ops! {
    paddb 8 => |x, y| x.wrapping_add(y);
    paddw 16 => |x, y| x.wrapping_add(y);
    paddd 32 => |x, y| x.wrapping_add(y);
    paddq 64 => |x, y| x.wrapping_add(y);
    psubb 8 => |x, y| x.wrapping_sub(y);
    psubw 16 => |x, y| x.wrapping_sub(y);
    psubd 32 => |x, y| x.wrapping_sub(y);
    psubq 64 => |x, y| x.wrapping_sub(y);
    pmullw 16 => |x, y| x.wrapping_mul(y);
    pcmpeqb 8 => |x, y| if x == y { u64::MAX } else { 0 };
    pcmpeqw 16 => |x, y| if x == y { u64::MAX } else { 0 };
    pcmpeqd 32 => |x, y| if x == y { u64::MAX } else { 0 };
    pcmpgtb 8 => |x, y| if signed(x, 8) > signed(y, 8) { u64::MAX } else { 0 };
    pcmpgtw 16 => |x, y| if signed(x, 16) > signed(y, 16) { u64::MAX } else { 0 };
    pcmpgtd 32 => |x, y| if signed(x, 32) > signed(y, 32) { u64::MAX } else { 0 };
    pminub 8 => |x, y| x.min(y);
    pmaxub 8 => |x, y| x.max(y);
}

pub fn pmuludq(a: u128, b: u128) -> u128 {
    build(64, |i| (lane(a, 64, i) & 0xFFFF_FFFF) * (lane(b, 64, i) & 0xFFFF_FFFF))
}

macro_rules! shift_ops {
    ($($name:ident $width:literal $kind:literal;)*) => {$(
        pub fn $name(a: u128, count: u128) -> u128 {
            let n = count as u64;
            build($width, |i| {
                let v = lane(a, $width, i);
                match $kind {
                    0 => if n < $width { v << n } else { 0 },
                    1 => if n < $width { v >> n } else { 0 },
                    _ => (signed(v, $width) >> n.min($width - 1)) as u64,
                }
            })
        }
    )*};
}

shift_ops! {
    psllw 16 0; pslld 32 0; psllq 64 0;
    psrlw 16 1; psrld 32 1; psrlq 64 1;
    psraw 16 2; psrad 32 2;
}

pub fn pslldq(a: u128, bytes: u128) -> u128 {
    if bytes < 16 { a << (bytes as u32 * 8) } else { 0 }
}
pub fn psrldq(a: u128, bytes: u128) -> u128 {
    if bytes < 16 { a >> (bytes as u32 * 8) } else { 0 }
}

fn interleave(a: u128, b: u128, width: u32, high: bool) -> u128 {
    let offset = if high { 64 / width } else { 0 };
    build(width, |i| {
        let source = if i % 2 == 0 { a } else { b };
        lane(source, width, offset + i / 2)
    })
}

macro_rules! unpack_ops {
    ($($name:ident $width:literal $high:literal;)*) => {$(
        pub fn $name(a: u128, b: u128) -> u128 {
            interleave(a, b, $width, $high)
        }
    )*};
}

unpack_ops! {
    punpcklbw 8 false; punpcklwd 16 false; punpckldq 32 false; punpcklqdq 64 false;
    punpckhbw 8 true; punpckhwd 16 true; punpckhdq 32 true; punpckhqdq 64 true;
    unpcklps 32 false; unpckhps 32 true; unpcklpd 64 false; unpckhpd 64 true;
}

pub fn movlhps(a: u128, b: u128) -> u128 {
    interleave(a, b, 64, false)
}
pub fn movhlps(a: u128, b: u128) -> u128 {
    low64(a, (b >> 64) as u64)
}

pub fn pshufd(_a: u128, b: u128, imm: u8) -> u128 {
    build(32, |i| lane(b, 32, ((imm >> (i * 2)) & 3) as u32))
}
pub fn pshuflw(_a: u128, b: u128, imm: u8) -> u128 {
    build(16, |i| {
        if i < 4 { lane(b, 16, ((imm >> (i * 2)) & 3) as u32) } else { lane(b, 16, i) }
    })
}
pub fn pshufhw(_a: u128, b: u128, imm: u8) -> u128 {
    build(16, |i| {
        if i < 4 { lane(b, 16, i) } else { lane(b, 16, 4 + ((imm >> ((i - 4) * 2)) & 3) as u32) }
    })
}
pub fn shufps(a: u128, b: u128, imm: u8) -> u128 {
    build(32, |i| {
        let source = if i < 2 { a } else { b };
        lane(source, 32, ((imm >> (i * 2)) & 3) as u32)
    })
}
pub fn shufpd(a: u128, b: u128, imm: u8) -> u128 {
    build(64, |i| {
        let source = if i == 0 { a } else { b };
        lane(source, 64, ((imm >> i) & 1) as u32)
    })
}

/// Sign-bit mask of each lane, for PMOVMSKB (8), MOVMSKPS (32) and MOVMSKPD (64).
pub fn movemask(v: u128, width: u32) -> u64 {
    (0..128 / width).fold(0, |acc, i| acc | ((lane(v, width, i) >> (width - 1)) << i))
}

fn predicate(x: f64, y: f64, imm: u8) -> bool {
    match imm & 7 {
        0 => x == y,
        1 => x < y,
        2 => x <= y,
        3 => x.is_nan() || y.is_nan(),
        4 => x != y,
        5 => !(x < y),
        6 => !(x <= y),
        _ => !(x.is_nan() || y.is_nan()),
    }
}

pub fn cmpss(a: u128, b: u128, imm: u8) -> u128 {
    let hit = predicate(f32_of(a as u64) as f64, f32_of(b as u64) as f64, imm);
    low32(a, if hit { u64::MAX } else { 0 })
}
pub fn cmpsd(a: u128, b: u128, imm: u8) -> u128 {
    low64(a, if predicate(f64_of(a as u64), f64_of(b as u64), imm) { u64::MAX } else { 0 })
}
pub fn cmpps(a: u128, b: u128, imm: u8) -> u128 {
    zip(a, b, 32, |p, q| {
        if predicate(f32_of(p) as f64, f32_of(q) as f64, imm) { u64::MAX } else { 0 }
    })
}
pub fn cmppd(a: u128, b: u128, imm: u8) -> u128 {
    zip(a, b, 64, |p, q| if predicate(f64_of(p), f64_of(q), imm) { u64::MAX } else { 0 })
}

/// EFLAGS for (U)COMISS / (U)COMISD.
pub fn compare(cpu: &mut CpuContext, a: f64, b: f64) {
    let unordered = a.is_nan() || b.is_nan();
    cpu.set_flag(FLAG_ZF, unordered || a == b);
    cpu.set_flag(FLAG_PF, unordered);
    cpu.set_flag(FLAG_CF, unordered || a < b);
    cpu.set_flag(FLAG_OF, false);
    cpu.set_flag(FLAG_SF, false);
}

/// Float to signed integer. NaN and out-of-range give the x86 "integer indefinite" value.
/// `truncate` selects CVTT*; otherwise the default round-to-nearest-even mode applies.
pub fn to_int(value: f64, size: u32, truncate: bool) -> u64 {
    let v = if truncate { value.trunc() } else { value.round_ties_even() };
    let limit = if size == 8 { 9_223_372_036_854_775_808.0 } else { 2_147_483_648.0 };
    if v >= -limit && v < limit {
        v as i64 as u64 & crate::ops::mask(size)
    } else {
        1u64 << (size * 8 - 1)
    }
}

pub fn cvtsi2ss(a: u128, value: u64, size: u32) -> u128 {
    low32(a, (crate::ops::sext(value, size) as i64 as f32).to_bits() as u64)
}
pub fn cvtsi2sd(a: u128, value: u64, size: u32) -> u128 {
    low64(a, (crate::ops::sext(value, size) as i64 as f64).to_bits())
}
pub fn cvtss2sd(a: u128, b: u128) -> u128 {
    low64(a, (f32_of(b as u64) as f64).to_bits())
}
pub fn cvtsd2ss(a: u128, b: u128) -> u128 {
    low32(a, (f64_of(b as u64) as f32).to_bits() as u64)
}
pub fn cvtdq2ps(_a: u128, b: u128) -> u128 {
    build(32, |i| (lane(b, 32, i) as u32 as i32 as f32).to_bits() as u64)
}
pub fn cvtdq2pd(_a: u128, b: u128) -> u128 {
    build(64, |i| (lane(b, 32, i) as u32 as i32 as f64).to_bits())
}
pub fn cvttps2dq(_a: u128, b: u128) -> u128 {
    build(32, |i| to_int(f32_of(lane(b, 32, i)) as f64, 4, true))
}
pub fn cvtps2dq(_a: u128, b: u128) -> u128 {
    build(32, |i| to_int(f32_of(lane(b, 32, i)) as f64, 4, false))
}
pub fn cvtps2pd(_a: u128, b: u128) -> u128 {
    build(64, |i| (f32_of(lane(b, 32, i)) as f64).to_bits())
}
pub fn cvtpd2ps(_a: u128, b: u128) -> u128 {
    build(32, |i| if i < 2 { (f64_of(lane(b, 64, i)) as f32).to_bits() as u64 } else { 0 })
}
