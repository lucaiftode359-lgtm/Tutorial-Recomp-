//! Integer instruction semantics. Operand sizes are in bytes (1, 2, 4 or 8).

use anyhow::{anyhow, Result};
use tutorial_core::cpu::{FLAG_CF, FLAG_DF, FLAG_OF, FLAG_ZF};
use tutorial_core::{CpuContext, VirtualMemory};

const RAX: usize = 0;
const RBX: usize = 3;
const RCX: usize = 1;
const RDX: usize = 2;
const RSP: usize = 4;
const RSI: usize = 6;
const RDI: usize = 7;

pub fn unsupported(address: u64, text: &str) -> anyhow::Error {
    anyhow!("unsupported instruction at 0x{address:X}: {text}")
}

pub fn mask(size: u32) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (size * 8)) - 1
    }
}

fn msb(value: u64, size: u32) -> bool {
    (value >> (size * 8 - 1)) & 1 != 0
}

pub fn sext(value: u64, size: u32) -> u64 {
    let shift = 64 - size.min(8) * 8;
    (((value << shift) as i64) >> shift) as u64
}

pub fn rd(cpu: &CpuContext, reg: usize, size: u32) -> u64 {
    cpu.gpr[reg] & mask(size)
}

/// AH, CH, DH and BH.
pub fn rd_hi(cpu: &CpuContext, reg: usize) -> u64 {
    (cpu.gpr[reg] >> 8) & 0xFF
}

/// 32-bit writes zero-extend; 8 and 16-bit writes preserve the upper bits.
pub fn wr(cpu: &mut CpuContext, reg: usize, size: u32, value: u64) {
    let m = mask(size);
    cpu.gpr[reg] = match size {
        4 | 8 => value & m,
        _ => (cpu.gpr[reg] & !m) | (value & m),
    };
}

pub fn wr_hi(cpu: &mut CpuContext, reg: usize, value: u64) {
    cpu.gpr[reg] = (cpu.gpr[reg] & !0xFF00) | ((value & 0xFF) << 8);
}

pub fn load(mem: &VirtualMemory, addr: u64, size: u32) -> Result<u64> {
    let mut buf = [0u8; 8];
    let n = size as usize;
    buf[..n].copy_from_slice(mem.read(addr, n)?);
    Ok(u64::from_le_bytes(buf))
}

pub fn store(mem: &mut VirtualMemory, addr: u64, value: u64, size: u32) -> Result<()> {
    mem.write(addr, &value.to_le_bytes()[..size as usize])
}

pub fn load128(mem: &VirtualMemory, addr: u64, size: u32) -> Result<u128> {
    let mut buf = [0u8; 16];
    let n = size as usize;
    buf[..n].copy_from_slice(mem.read(addr, n)?);
    Ok(u128::from_le_bytes(buf))
}

pub fn store128(mem: &mut VirtualMemory, addr: u64, value: u128, size: u32) -> Result<()> {
    mem.write(addr, &value.to_le_bytes()[..size as usize])
}

pub fn push(cpu: &mut CpuContext, mem: &mut VirtualMemory, value: u64) -> Result<()> {
    let sp = cpu.gpr[RSP].wrapping_sub(8);
    mem.write_u64(sp, value)?;
    cpu.gpr[RSP] = sp;
    Ok(())
}

pub fn pop(cpu: &mut CpuContext, mem: &VirtualMemory) -> Result<u64> {
    let value = mem.read_u64(cpu.gpr[RSP])?;
    cpu.gpr[RSP] = cpu.gpr[RSP].wrapping_add(8);
    Ok(value)
}

fn result_flags(cpu: &mut CpuContext, result: u64, size: u32) {
    cpu.update_zero_sign_parity(result, size * 8);
}

pub fn add(cpu: &mut CpuContext, a: u64, b: u64, carry: bool, size: u32) -> u64 {
    let (a, b) = (a & mask(size), b & mask(size));
    let wide = a as u128 + b as u128 + carry as u128;
    let r = wide as u64 & mask(size);
    cpu.set_flag(FLAG_CF, wide > mask(size) as u128);
    cpu.set_flag(FLAG_OF, msb((a ^ r) & (b ^ r), size));
    result_flags(cpu, r, size);
    r
}

pub fn sub(cpu: &mut CpuContext, a: u64, b: u64, borrow: bool, size: u32) -> u64 {
    let (a, b) = (a & mask(size), b & mask(size));
    let r = a.wrapping_sub(b).wrapping_sub(borrow as u64) & mask(size);
    cpu.set_flag(FLAG_CF, (a as u128) < b as u128 + borrow as u128);
    cpu.set_flag(FLAG_OF, msb((a ^ b) & (a ^ r), size));
    result_flags(cpu, r, size);
    r
}

/// Flags for AND, OR, XOR and TEST.
pub fn logic(cpu: &mut CpuContext, value: u64, size: u32) -> u64 {
    let r = value & mask(size);
    cpu.set_flag(FLAG_CF, false);
    cpu.set_flag(FLAG_OF, false);
    result_flags(cpu, r, size);
    r
}

/// INC and DEC leave CF untouched.
pub fn inc(cpu: &mut CpuContext, a: u64, size: u32) -> u64 {
    let carry = cpu.flag(FLAG_CF);
    let r = add(cpu, a, 1, false, size);
    cpu.set_flag(FLAG_CF, carry);
    r
}

pub fn dec(cpu: &mut CpuContext, a: u64, size: u32) -> u64 {
    let carry = cpu.flag(FLAG_CF);
    let r = sub(cpu, a, 1, false, size);
    cpu.set_flag(FLAG_CF, carry);
    r
}

fn shift_count(count: u64, size: u32) -> u32 {
    (count as u32) & if size == 8 { 63 } else { 31 }
}

pub fn shl(cpu: &mut CpuContext, a: u64, count: u64, size: u32) -> u64 {
    let n = shift_count(count, size);
    let a = a & mask(size);
    if n == 0 {
        return a;
    }
    let bits = size * 8;
    let r = if n < bits { (a << n) & mask(size) } else { 0 };
    let carry = n <= bits && (a >> (bits - n)) & 1 != 0;
    cpu.set_flag(FLAG_CF, carry);
    cpu.set_flag(FLAG_OF, msb(r, size) != carry);
    result_flags(cpu, r, size);
    r
}

pub fn shr(cpu: &mut CpuContext, a: u64, count: u64, size: u32) -> u64 {
    let n = shift_count(count, size);
    let a = a & mask(size);
    if n == 0 {
        return a;
    }
    let r = a >> n;
    cpu.set_flag(FLAG_CF, (a >> (n - 1)) & 1 != 0);
    cpu.set_flag(FLAG_OF, msb(a, size));
    result_flags(cpu, r, size);
    r
}

pub fn sar(cpu: &mut CpuContext, a: u64, count: u64, size: u32) -> u64 {
    let n = shift_count(count, size);
    if n == 0 {
        return a & mask(size);
    }
    let signed = sext(a, size) as i64;
    let r = (signed >> n) as u64 & mask(size);
    cpu.set_flag(FLAG_CF, (signed >> (n - 1)) & 1 != 0);
    cpu.set_flag(FLAG_OF, false);
    result_flags(cpu, r, size);
    r
}

pub fn rol(cpu: &mut CpuContext, a: u64, count: u64, size: u32) -> u64 {
    let n = shift_count(count, size);
    let a = a & mask(size);
    if n == 0 {
        return a;
    }
    let bits = size * 8;
    let k = n % bits;
    let r = if k == 0 { a } else { ((a << k) | (a >> (bits - k))) & mask(size) };
    let carry = r & 1 != 0;
    cpu.set_flag(FLAG_CF, carry);
    cpu.set_flag(FLAG_OF, msb(r, size) != carry);
    r
}

pub fn ror(cpu: &mut CpuContext, a: u64, count: u64, size: u32) -> u64 {
    let n = shift_count(count, size);
    let a = a & mask(size);
    if n == 0 {
        return a;
    }
    let bits = size * 8;
    let k = n % bits;
    let r = if k == 0 { a } else { ((a >> k) | (a << (bits - k))) & mask(size) };
    cpu.set_flag(FLAG_CF, msb(r, size));
    cpu.set_flag(FLAG_OF, msb(r, size) != ((r >> (bits - 2)) & 1 != 0));
    r
}

/// SHLD (`left`) and SHRD. Counts beyond the operand width are architecturally undefined.
pub fn double_shift(
    cpu: &mut CpuContext,
    dst: u64,
    src: u64,
    count: u64,
    size: u32,
    left: bool,
) -> u64 {
    let n = shift_count(count, size);
    let bits = size * 8;
    let dst = dst & mask(size);
    let src = src & mask(size);
    if n == 0 || n > bits {
        return dst;
    }
    let (r, carry) = if left {
        let wide = ((dst as u128) << bits) | src as u128;
        (((wide << n) >> bits) as u64 & mask(size), (dst >> (bits - n)) & 1 != 0)
    } else {
        let wide = ((src as u128) << bits) | dst as u128;
        ((wide >> n) as u64 & mask(size), (dst >> (n - 1)) & 1 != 0)
    };
    cpu.set_flag(FLAG_CF, carry);
    cpu.set_flag(FLAG_OF, msb(r, size) != msb(dst, size));
    result_flags(cpu, r, size);
    r
}

/// Two and three operand IMUL: truncated result, CF=OF=1 when significant bits were lost.
pub fn imul_trunc(cpu: &mut CpuContext, a: u64, b: u64, size: u32) -> u64 {
    let full = (sext(a, size) as i64 as i128) * (sext(b, size) as i64 as i128);
    let r = full as u64 & mask(size);
    let lost = full != sext(r, size) as i64 as i128;
    cpu.set_flag(FLAG_CF, lost);
    cpu.set_flag(FLAG_OF, lost);
    result_flags(cpu, r, size);
    r
}

fn write_double(cpu: &mut CpuContext, low: u64, high: u64, size: u32) {
    if size == 1 {
        wr(cpu, RAX, 2, (low & 0xFF) | ((high & 0xFF) << 8));
    } else {
        wr(cpu, RAX, size, low);
        wr(cpu, RDX, size, high);
    }
}

/// One operand MUL / IMUL into rDX:rAX (AX for byte operands).
pub fn mul_wide(cpu: &mut CpuContext, src: u64, size: u32, signed: bool) {
    let a = rd(cpu, RAX, size);
    let b = src & mask(size);
    let bits = size * 8;
    let full = if signed {
        ((sext(a, size) as i64 as i128) * (sext(b, size) as i64 as i128)) as u128
    } else {
        a as u128 * b as u128
    };
    let low = full as u64 & mask(size);
    let high = (full >> bits) as u64 & mask(size);
    let overflow = if signed {
        full as i128 != sext(low, size) as i64 as i128
    } else {
        high != 0
    };
    write_double(cpu, low, high, size);
    cpu.set_flag(FLAG_CF, overflow);
    cpu.set_flag(FLAG_OF, overflow);
}

/// DIV / IDIV. A zero divisor or oversized quotient is a guest fault (x86 #DE).
pub fn divide(cpu: &mut CpuContext, src: u64, size: u32, signed: bool) -> Result<()> {
    let bits = size * 8;
    let dividend = if size == 1 {
        rd(cpu, RAX, 2) as u128
    } else {
        ((rd(cpu, RDX, size) as u128) << bits) | rd(cpu, RAX, size) as u128
    };
    let fault = || anyhow!("guest divide error");
    let (quotient, remainder) = if signed {
        let shift = 128 - bits * 2;
        let n = ((dividend << shift) as i128) >> shift;
        let d = sext(src, size) as i64 as i128;
        let q = n.checked_div(d).ok_or_else(fault)?;
        let r = n.checked_rem(d).ok_or_else(fault)?;
        let limit = 1i128 << (bits - 1);
        if q < -limit || q >= limit {
            return Err(fault());
        }
        (q as u64, r as u64)
    } else {
        let d = (src & mask(size)) as u128;
        let q = dividend.checked_div(d).ok_or_else(fault)?;
        if q > mask(size) as u128 {
            return Err(fault());
        }
        (q as u64, (dividend % d) as u64)
    };
    write_double(cpu, quotient, remainder, size);
    Ok(())
}

/// CBW, CWDE, CDQE: sign-extend the low half of rAX in place.
pub fn extend_acc(cpu: &mut CpuContext, size: u32) {
    let value = sext(rd(cpu, RAX, size / 2), size / 2);
    wr(cpu, RAX, size, value);
}

/// CWD, CDQ, CQO: replicate the sign of rAX into rDX.
pub fn extend_dx(cpu: &mut CpuContext, size: u32) {
    let fill = if msb(rd(cpu, RAX, size), size) { u64::MAX } else { 0 };
    wr(cpu, RDX, size, fill);
}

/// Condition codes in x86 encoding order (0 = O ... 15 = G).
pub fn cc(cpu: &CpuContext, code: u8) -> bool {
    let cf = cpu.flag(FLAG_CF);
    let zf = cpu.flag(FLAG_ZF);
    let sf = cpu.flag(tutorial_core::cpu::FLAG_SF);
    let of = cpu.flag(FLAG_OF);
    let pf = cpu.flag(tutorial_core::cpu::FLAG_PF);
    let base = match code >> 1 {
        0 => of,
        1 => cf,
        2 => zf,
        3 => cf || zf,
        4 => sf,
        5 => pf,
        6 => sf != of,
        _ => zf || sf != of,
    };
    base != (code & 1 != 0)
}

/// BT family on a value already reduced to one operand. `kind`: 0 BT, 1 BTS, 2 BTR, 3 BTC.
pub fn bit_test(cpu: &mut CpuContext, value: u64, index: u64, size: u32, kind: u8) -> u64 {
    let bit = 1u64 << (index % (size as u64 * 8));
    cpu.set_flag(FLAG_CF, value & bit != 0);
    match kind {
        1 => value | bit,
        2 => value & !bit,
        3 => value ^ bit,
        _ => value,
    }
}

/// With a memory operand and register index, the bit string extends beyond the operand.
pub fn bit_address(base: u64, index: u64, size: u32) -> u64 {
    let element = (sext(index, size) as i64).div_euclid(size as i64 * 8);
    base.wrapping_add((element * size as i64) as u64)
}

/// BSF / BSR leave the destination unchanged (returns `None`) when the source is zero.
pub fn bit_scan(cpu: &mut CpuContext, src: u64, size: u32, reverse: bool) -> Option<u64> {
    let v = src & mask(size);
    cpu.set_flag(FLAG_ZF, v == 0);
    (v != 0).then(|| {
        if reverse {
            63 - v.leading_zeros() as u64
        } else {
            v.trailing_zeros() as u64
        }
    })
}

/// TZCNT (`trailing`) and LZCNT.
pub fn count_zeros(cpu: &mut CpuContext, src: u64, size: u32, trailing: bool) -> u64 {
    let v = src & mask(size);
    let bits = size * 8;
    let r = if trailing {
        v.trailing_zeros().min(bits)
    } else {
        v.leading_zeros() - (64 - bits)
    } as u64;
    cpu.set_flag(FLAG_CF, v == 0);
    cpu.set_flag(FLAG_ZF, r == 0);
    r
}

pub fn popcnt(cpu: &mut CpuContext, src: u64, size: u32) -> u64 {
    let v = src & mask(size);
    logic(cpu, 1, 1);
    cpu.set_flag(FLAG_ZF, v == 0);
    cpu.set_flag(tutorial_core::cpu::FLAG_PF, false);
    v.count_ones() as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringOp {
    Movs,
    Stos,
    Lods,
    Scas,
    Cmps,
}

/// String instructions, optionally under REP / REPE (`repeat`) or REPNE (`until_equal`).
pub fn string(
    cpu: &mut CpuContext,
    mem: &mut VirtualMemory,
    op: StringOp,
    size: u32,
    repeat: bool,
    until_equal: bool,
) -> Result<()> {
    let step = if cpu.flag(FLAG_DF) {
        (size as u64).wrapping_neg()
    } else {
        size as u64
    };
    let repeated = repeat || until_equal;
    loop {
        if repeated && cpu.gpr[RCX] == 0 {
            return Ok(());
        }
        let (si, di) = (cpu.gpr[RSI], cpu.gpr[RDI]);
        match op {
            StringOp::Movs => {
                let v = load(mem, si, size)?;
                store(mem, di, v, size)?;
            }
            StringOp::Stos => store(mem, di, rd(cpu, RAX, size), size)?,
            StringOp::Lods => {
                let v = load(mem, si, size)?;
                wr(cpu, RAX, size, v);
            }
            StringOp::Scas => {
                let v = load(mem, di, size)?;
                let a = rd(cpu, RAX, size);
                sub(cpu, a, v, false, size);
            }
            StringOp::Cmps => {
                let a = load(mem, si, size)?;
                let b = load(mem, di, size)?;
                sub(cpu, a, b, false, size);
            }
        }
        if matches!(op, StringOp::Movs | StringOp::Lods | StringOp::Cmps) {
            cpu.gpr[RSI] = si.wrapping_add(step);
        }
        if op != StringOp::Lods {
            cpu.gpr[RDI] = di.wrapping_add(step);
        }
        if !repeated {
            return Ok(());
        }
        cpu.gpr[RCX] -= 1;
        if matches!(op, StringOp::Scas | StringOp::Cmps) && cpu.flag(FLAG_ZF) == until_equal {
            return Ok(());
        }
    }
}

/// CPUID reporting a baseline x86-64 processor (no AVX), so guests take SSE2 code paths.
pub fn cpuid(cpu: &mut CpuContext) {
    let (a, b, c, d) = match cpu.gpr[RAX] as u32 {
        0 => (1, 0x6F74_7554, 0x2020_6C61, 0x6972_6972),
        1 => (0x0000_0600, 0, 0, 0x0780_8111),
        0x8000_0000 => (0x8000_0001, 0, 0, 0),
        0x8000_0001 => (0, 0, 0, 0x2000_0800),
        _ => (0, 0, 0, 0),
    };
    cpu.gpr[RAX] = a;
    cpu.gpr[RBX] = b;
    cpu.gpr[RCX] = c;
    cpu.gpr[RDX] = d;
}
