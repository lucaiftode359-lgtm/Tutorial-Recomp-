//! Deterministic Rust source generation from basic blocks.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::analyze::Program;
use crate::ir::{Insn, Mem, Operand, Segment};

const BLOCKS_PER_FILE: usize = 256;
const RSP: u8 = 4;
const RBP: u8 = 5;

pub struct ImageMeta {
    pub load_bias: u64,
    pub entry: u64,
    /// (slot address, symbol name, is data object)
    pub imports: Vec<(u64, String, bool)>,
    /// (slot address, link-time value to add to the load bias)
    pub relative_relocs: Vec<(u64, u64)>,
    pub tls_image: Vec<u8>,
    pub tls_mem_size: u64,
    pub tls_align: u64,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub blocks: usize,
    pub instructions: usize,
    /// Mnemonic to number of unsupported sites.
    pub unsupported: BTreeMap<String, usize>,
}

pub struct Output {
    /// (file name, contents)
    pub files: Vec<(String, String)>,
    pub stats: Stats,
}

/// `None` means the instruction form is not supported.
type Code = Option<String>;

struct Ctx {
    bias: u64,
}

fn size_of(op: &Operand) -> Option<u8> {
    match op {
        Operand::Reg(r) => Some(r.size),
        Operand::Mem(m) => Some(m.size),
        _ => None,
    }
}

fn mask(size: u8) -> u64 {
    if size >= 8 { u64::MAX } else { (1u64 << (size * 8)) - 1 }
}

fn xmm(op: &Operand) -> Option<u8> {
    match op {
        Operand::Reg(r) if r.is_xmm() => Some(r.index),
        _ => None,
    }
}

fn imm(op: &Operand) -> Option<u64> {
    match op {
        Operand::Imm(v) => Some(*v),
        _ => None,
    }
}

impl Ctx {
    fn abs(&self, addr: u64) -> String {
        format!("0x{:X}u64", self.bias.wrapping_add(addr))
    }

    /// Offset part of an effective address (no segment base). This is what LEA produces.
    fn offset(&self, m: &Mem) -> String {
        if m.rip_relative {
            return self.abs(m.disp);
        }
        let mut terms = Vec::new();
        if let Some(base) = m.base {
            terms.push(format!("cpu.gpr[{base}]"));
        }
        if let Some((index, scale)) = m.index {
            terms.push(format!("cpu.gpr[{index}].wrapping_mul({scale})"));
        }
        if m.disp != 0 || terms.is_empty() {
            terms.push(format!("0x{:X}u64", m.disp));
        }
        let mut expr = terms.remove(0);
        for term in terms {
            let _ = write!(expr, ".wrapping_add({term})");
        }
        if m.addr32 {
            expr = format!("({expr}) & 0xFFFF_FFFF");
        }
        expr
    }

    fn address(&self, m: &Mem) -> String {
        match m.segment {
            Segment::Flat => self.offset(m),
            Segment::Fs => format!("cpu.fs_base.wrapping_add({})", self.offset(m)),
            Segment::Gs => format!("cpu.gs_base.wrapping_add({})", self.offset(m)),
        }
    }

    /// Expression reading an integer operand, truncated to `size` bytes.
    fn read(&self, op: &Operand, size: u8) -> Code {
        Some(match op {
            Operand::Reg(r) if r.is_xmm() => return None,
            Operand::Reg(r) if r.high8 => format!("ops::rd_hi(cpu, {})", r.index),
            Operand::Reg(r) => format!("ops::rd(cpu, {}, {size})", r.index),
            Operand::Mem(m) if size <= 8 => {
                format!("ops::load(mem, {}, {size})?", self.address(m))
            }
            Operand::Imm(v) => format!("0x{:X}u64", v & mask(size)),
            _ => return None,
        })
    }

    /// Statement writing `value` to an integer operand. `value` must not borrow `cpu`.
    fn write(&self, op: &Operand, value: &str) -> Code {
        Some(match op {
            Operand::Reg(r) if r.is_xmm() => return None,
            Operand::Reg(r) if r.high8 => format!("ops::wr_hi(cpu, {}, {value});", r.index),
            Operand::Reg(r) => format!("ops::wr(cpu, {}, {}, {value});", r.index, r.size),
            Operand::Mem(m) if m.size <= 8 => format!(
                "ops::store(mem, {}, {value}, {})?;",
                self.address(m),
                m.size
            ),
            _ => return None,
        })
    }

    /// Source operand of an SSE instruction as a `u128` (memory zero-extended).
    fn read128(&self, op: &Operand) -> Code {
        Some(match op {
            Operand::Reg(r) if r.is_xmm() => format!("cpu.xmm[{}]", r.index),
            Operand::Mem(m) => format!("ops::load128(mem, {}, {})?", self.address(m), m.size),
            Operand::Imm(v) => format!("{v}u128"),
            _ => return None,
        })
    }

    fn goto(&self, addr_expr: &str) -> String {
        format!("cpu.rip = {addr_expr};\nreturn Ok(Exit::Next);")
    }

    /// Destination expression of JMP or CALL.
    fn branch_value(&self, op: &Operand) -> Code {
        match op {
            Operand::Target(t) => Some(self.abs(*t)),
            other => self.read(other, 8),
        }
    }

    fn control(&self, i: &Insn) -> Option<Code> {
        let next = self.abs(i.next_ip());
        let first = i.ops.first();
        let conditional = |cond: String, target: u64| {
            format!(
                "cpu.rip = if {cond} {{ {} }} else {{ {next} }};\nreturn Ok(Exit::Next);",
                self.abs(target)
            )
        };
        if let Some(code) = i.condition("j") {
            return Some(i.direct_target().map(|t| conditional(format!("ops::cc(cpu, {code})"), t)));
        }
        Some(match i.mnemonic.as_str() {
            "jmp" => first
                .and_then(|op| self.branch_value(op))
                .map(|v| format!("let target = {v};\n{}", self.goto("target"))),
            "call" => first.and_then(|op| self.branch_value(op)).map(|v| {
                format!(
                    "let target = {v};\nops::push(cpu, mem, {next})?;\n{}",
                    self.goto("target")
                )
            }),
            "ret" => {
                let extra = first.and_then(imm).unwrap_or(0);
                let mut code = String::from("let target = ops::pop(cpu, mem)?;\n");
                if extra != 0 {
                    let _ = writeln!(code, "cpu.gpr[4] = cpu.gpr[4].wrapping_add({extra});");
                }
                Some(code + &self.goto("target"))
            }
            "jrcxz" => i.direct_target().map(|t| conditional("cpu.gpr[1] == 0".into(), t)),
            "jecxz" => i
                .direct_target()
                .map(|t| conditional("cpu.gpr[1] as u32 == 0".into(), t)),
            "loop" | "loope" | "loopne" => i.direct_target().map(|t| {
                let extra = match i.mnemonic.as_str() {
                    "loope" => " && ops::cc(cpu, 4)",
                    "loopne" => " && ops::cc(cpu, 5)",
                    _ => "",
                };
                format!(
                    "cpu.gpr[1] = cpu.gpr[1].wrapping_sub(1);\n{}",
                    conditional(format!("cpu.gpr[1] != 0{extra}"), t)
                )
            }),
            "hlt" => Some(format!("cpu.rip = {next};\nreturn Ok(Exit::Halt);")),
            "syscall" => Some(format!(
                "cpu.gpr[1] = {next};\ncpu.gpr[11] = cpu.rflags;\ncpu.rip = {next};\n\
                 return Ok(Exit::Syscall);"
            )),
            "ud2" | "int3" | "int" | "retf" => None,
            _ => return None,
        })
    }

    fn string_op(&self, i: &Insn) -> Option<Code> {
        let stem = i.mnemonic.get(..4)?;
        let op = match stem {
            "movs" => "Movs",
            "stos" => "Stos",
            "lods" => "Lods",
            "scas" => "Scas",
            "cmps" => "Cmps",
            _ => return None,
        };
        let size = match i.mnemonic.get(4..)? {
            "b" => 1,
            "w" => 2,
            "d" => 4,
            "q" => 8,
            _ => return None,
        };
        // MOVSD and CMPSD also name SSE instructions, which carry XMM or real memory operands.
        if i.ops.iter().any(|o| xmm(o).is_some() || matches!(o, Operand::Imm(_))) {
            return None;
        }
        Some(Some(format!(
            "ops::string(cpu, mem, ops::StringOp::{op}, {size}, {}, {})?;",
            i.rep, i.repne
        )))
    }

    fn integer(&self, i: &Insn) -> Option<Code> {
        let m = i.mnemonic.as_str();
        let o = &i.ops;
        let size = o.first().and_then(size_of).unwrap_or(8);
        let dst = o.first();
        let src = o.get(1);

        if let Some(code) = i.condition("set") {
            return Some((|| {
                Some(format!(
                    "let v = ops::cc(cpu, {code}) as u64;\n{}",
                    self.write(dst?, "v")?
                ))
            })());
        }
        if let Some(code) = i.condition("cmov") {
            return Some((|| {
                Some(format!(
                    "let s = {};\nlet d = {};\nlet v = if ops::cc(cpu, {code}) {{ s }} else {{ d }};\n{}",
                    self.read(src?, size)?,
                    self.read(dst?, size)?,
                    self.write(dst?, "v")?
                ))
            })());
        }

        // Read-modify-write forms: `body` computes `r` from `a` (and `b`).
        let binary = |body: String, store: bool| -> Code {
            let mut code = format!(
                "let a = {};\nlet b = {};\n",
                self.read(dst?, size)?,
                self.read(src?, size)?
            );
            if store {
                let _ = write!(code, "let r = {body};\n{}", self.write(dst?, "r")?);
            } else {
                let _ = write!(code, "{body};");
            }
            Some(code)
        };
        let unary = |body: String| -> Code {
            Some(format!(
                "let a = {};\nlet r = {body};\n{}",
                self.read(dst?, size)?,
                self.write(dst?, "r")?
            ))
        };

        Some(match m {
            "nop" | "endbr64" | "endbr32" | "pause" | "mfence" | "lfence" | "sfence"
            | "prefetcht0" | "prefetcht1" | "prefetcht2" | "prefetchnta" | "prefetchw"
            | "emms" => Some(String::new()),
            "mov" => (|| {
                Some(format!(
                    "let v = {};\n{}",
                    self.read(src?, size)?,
                    self.write(dst?, "v")?
                ))
            })(),
            "movnti" => (|| {
                let v = self.read(src?, size)?;
                Some(format!("let v = {v};\n{}", self.write(dst?, "v")?))
            })(),
            "movzx" => (|| {
                let v = self.read(src?, size_of(src?)?)?;
                Some(format!("let v = {v};\n{}", self.write(dst?, "v")?))
            })(),
            "movsx" | "movsxd" => (|| {
                let from = size_of(src?)?;
                Some(format!(
                    "let v = ops::sext({}, {from});\n{}",
                    self.read(src?, from)?,
                    self.write(dst?, "v")?
                ))
            })(),
            "lea" => match (dst, src) {
                (Some(d), Some(Operand::Mem(mem))) => self
                    .write(d, "v")
                    .map(|w| format!("let v = {};\n{w}", self.offset(mem))),
                _ => None,
            },
            "add" => binary(format!("ops::add(cpu, a, b, false, {size})"), true),
            "adc" | "sbb" => (|| {
                let op = if m == "adc" { "add" } else { "sub" };
                Some(format!(
                    "let a = {};\nlet b = {};\nlet c = cpu.flag(tutorial_core::cpu::FLAG_CF);\n\
                     let r = ops::{op}(cpu, a, b, c, {size});\n{}",
                    self.read(dst?, size)?,
                    self.read(src?, size)?,
                    self.write(dst?, "r")?
                ))
            })(),
            "sub" => binary(format!("ops::sub(cpu, a, b, false, {size})"), true),
            "cmp" => binary(format!("ops::sub(cpu, a, b, false, {size})"), false),
            "test" => binary(format!("ops::logic(cpu, a & b, {size})"), false),
            "and" => binary(format!("ops::logic(cpu, a & b, {size})"), true),
            "or" => binary(format!("ops::logic(cpu, a | b, {size})"), true),
            "xor" => binary(format!("ops::logic(cpu, a ^ b, {size})"), true),
            "shl" | "sal" | "shr" | "sar" | "rol" | "ror" => (|| {
                let name = if m == "sal" { "shl" } else { m };
                let count = match src {
                    Some(s) => self.read(s, 1)?,
                    None => "1u64".to_string(),
                };
                Some(format!(
                    "let a = {};\nlet n = {count};\nlet r = ops::{name}(cpu, a, n, {size});\n{}",
                    self.read(dst?, size)?,
                    self.write(dst?, "r")?
                ))
            })(),
            "shld" | "shrd" => (|| {
                Some(format!(
                    "let a = {};\nlet b = {};\nlet n = {};\n\
                     let r = ops::double_shift(cpu, a, b, n, {size}, {});\n{}",
                    self.read(dst?, size)?,
                    self.read(src?, size)?,
                    self.read(o.get(2)?, 1)?,
                    m == "shld",
                    self.write(dst?, "r")?
                ))
            })(),
            "inc" => unary(format!("ops::inc(cpu, a, {size})")),
            "dec" => unary(format!("ops::dec(cpu, a, {size})")),
            "neg" => unary(format!("ops::sub(cpu, 0, a, false, {size})")),
            "not" => unary("!a".to_string()),
            "bswap" => unary(if size == 8 {
                "a.swap_bytes()".to_string()
            } else {
                "(a as u32).swap_bytes() as u64".to_string()
            }),
            "imul" if o.len() >= 2 => (|| {
                let (x, y) = if o.len() == 3 { (o.get(1)?, o.get(2)?) } else { (dst?, src?) };
                Some(format!(
                    "let a = {};\nlet b = {};\nlet r = ops::imul_trunc(cpu, a, b, {size});\n{}",
                    self.read(x, size)?,
                    self.read(y, size)?,
                    self.write(dst?, "r")?
                ))
            })(),
            "mul" | "imul" => (|| {
                Some(format!(
                    "let s = {};\nops::mul_wide(cpu, s, {size}, {});",
                    self.read(dst?, size)?,
                    m == "imul"
                ))
            })(),
            "div" | "idiv" => (|| {
                Some(format!(
                    "let s = {};\nops::divide(cpu, s, {size}, {})?;",
                    self.read(dst?, size)?,
                    m == "idiv"
                ))
            })(),
            "cbw" => Some("ops::extend_acc(cpu, 2);".into()),
            "cwde" => Some("ops::extend_acc(cpu, 4);".into()),
            "cdqe" => Some("ops::extend_acc(cpu, 8);".into()),
            "cwd" => Some("ops::extend_dx(cpu, 2);".into()),
            "cdq" => Some("ops::extend_dx(cpu, 4);".into()),
            "cqo" => Some("ops::extend_dx(cpu, 8);".into()),
            "push" => (|| {
                let v = match dst? {
                    Operand::Imm(v) => format!("0x{v:X}u64"),
                    other => self.read(other, 8)?,
                };
                (size_of(dst?) != Some(2)).then(|| format!("let v = {v};\nops::push(cpu, mem, v)?;"))
            })(),
            "pop" => (|| {
                (size == 8).then_some(())?;
                Some(format!("let v = ops::pop(cpu, mem)?;\n{}", self.write(dst?, "v")?))
            })(),
            "leave" => Some(format!(
                "cpu.gpr[{RSP}] = cpu.gpr[{RBP}];\nlet v = ops::pop(cpu, mem)?;\ncpu.gpr[{RBP}] = v;"
            )),
            "pushfq" => Some("let v = cpu.rflags;\nops::push(cpu, mem, v)?;".into()),
            "popfq" => Some("cpu.rflags = (ops::pop(cpu, mem)? & 0xCD5) | 0x202;".into()),
            "clc" => Some("cpu.set_flag(tutorial_core::cpu::FLAG_CF, false);".into()),
            "stc" => Some("cpu.set_flag(tutorial_core::cpu::FLAG_CF, true);".into()),
            "cmc" => Some(
                "let c = cpu.flag(tutorial_core::cpu::FLAG_CF);\ncpu.set_flag(tutorial_core::cpu::FLAG_CF, !c);"
                    .into(),
            ),
            "cld" => Some("cpu.set_flag(tutorial_core::cpu::FLAG_DF, false);".into()),
            "std" => Some("cpu.set_flag(tutorial_core::cpu::FLAG_DF, true);".into()),
            "cpuid" => Some("ops::cpuid(cpu);".into()),
            "xchg" => (|| {
                Some(format!(
                    "let a = {};\nlet b = {};\n{}\n{}",
                    self.read(dst?, size)?,
                    self.read(src?, size)?,
                    self.write(dst?, "b")?,
                    self.write(src?, "a")?
                ))
            })(),
            "xadd" => (|| {
                Some(format!(
                    "let a = {};\nlet b = {};\nlet r = ops::add(cpu, a, b, false, {size});\n{}\n{}",
                    self.read(dst?, size)?,
                    self.read(src?, size)?,
                    self.write(src?, "a")?,
                    self.write(dst?, "r")?
                ))
            })(),
            "cmpxchg" => (|| {
                Some(format!(
                    "let d = {};\nlet s = {};\nlet acc = ops::rd(cpu, 0, {size});\n\
                     ops::sub(cpu, acc, d, false, {size});\n\
                     if acc == d {{\n{}\n}} else {{\nops::wr(cpu, 0, {size}, d);\n}}",
                    self.read(dst?, size)?,
                    self.read(src?, size)?,
                    self.write(dst?, "s")?
                ))
            })(),
            "bt" | "bts" | "btr" | "btc" => (|| {
                let kind = ["bt", "bts", "btr", "btc"].iter().position(|n| *n == m)?;
                let index_size = size_of(src?).unwrap_or(size);
                let mut code = format!("let n = {};\n", self.read(src?, index_size)?);
                match (dst?, src?) {
                    (Operand::Mem(mem), Operand::Reg(_)) => {
                        let _ = writeln!(
                            code,
                            "let ea = ops::bit_address({}, n, {size});\nlet a = ops::load(mem, ea, {size})?;",
                            self.address(mem)
                        );
                        let _ = write!(code, "let r = ops::bit_test(cpu, a, n, {size}, {kind});");
                        if kind != 0 {
                            let _ = write!(code, "\nops::store(mem, ea, r, {size})?;");
                        }
                    }
                    _ => {
                        let _ = write!(
                            code,
                            "let a = {};\nlet r = ops::bit_test(cpu, a, n, {size}, {kind});",
                            self.read(dst?, size)?
                        );
                        if kind != 0 {
                            let _ = write!(code, "\n{}", self.write(dst?, "r")?);
                        }
                    }
                }
                Some(code)
            })(),
            "bsf" | "bsr" => (|| {
                Some(format!(
                    "let s = {};\nif let Some(v) = ops::bit_scan(cpu, s, {size}, {}) {{\n{}\n}}",
                    self.read(src?, size)?,
                    m == "bsr",
                    self.write(dst?, "v")?
                ))
            })(),
            "tzcnt" | "lzcnt" | "popcnt" => (|| {
                let call = match m {
                    "popcnt" => format!("ops::popcnt(cpu, s, {size})"),
                    _ => format!("ops::count_zeros(cpu, s, {size}, {})", m == "tzcnt"),
                };
                Some(format!(
                    "let s = {};\nlet v = {call};\n{}",
                    self.read(src?, size)?,
                    self.write(dst?, "v")?
                ))
            })(),
            _ => return None,
        })
    }

    fn sse(&self, i: &Insn) -> Code {
        let m = i.mnemonic.as_str();
        let dst = i.ops.first()?;
        let src = i.ops.get(1);
        let third = i.ops.get(2).and_then(imm);

        // Two-operand forms whose helper in `simd` has the same name as the instruction.
        const BINARY: &[&str] = &[
            "addss", "addsd", "addps", "addpd", "subss", "subsd", "subps", "subpd", "mulss",
            "mulsd", "mulps", "mulpd", "divss", "divsd", "divps", "divpd", "minss", "minsd",
            "minps", "minpd", "maxss", "maxsd", "maxps", "maxpd", "sqrtss", "sqrtsd", "sqrtps",
            "sqrtpd", "punpcklbw", "punpcklwd", "punpckldq", "punpcklqdq", "punpckhbw",
            "punpckhwd", "punpckhdq", "punpckhqdq", "unpcklps", "unpckhps", "unpcklpd",
            "unpckhpd", "movlhps", "movhlps", "paddb", "paddw", "paddd", "paddq", "psubb",
            "psubw", "psubd", "psubq", "pmullw", "pmuludq", "pminub", "pmaxub", "pand", "pandn",
            "por", "pxor", "pcmpeqb", "pcmpeqw", "pcmpeqd", "pcmpgtb", "pcmpgtw", "pcmpgtd",
            "cvtss2sd", "cvtsd2ss", "cvtdq2ps", "cvtdq2pd", "cvttps2dq", "cvtps2dq",
            "cvtps2pd", "cvtpd2ps",
        ];

        let helper = match m {
            "andps" | "andpd" => "pand",
            "andnps" | "andnpd" => "pandn",
            "orps" | "orpd" => "por",
            "xorps" | "xorpd" => "pxor",
            other => other,
        };
        if BINARY.contains(&helper) {
            let d = xmm(dst)?;
            let s = self.read128(src?)?;
            return Some(format!("cpu.xmm[{d}] = simd::{helper}(cpu.xmm[{d}], {s});"));
        }

        let store = |value_reg: u8| -> Code {
            let Operand::Mem(mem) = dst else { return None };
            Some(format!(
                "ops::store128(mem, {}, cpu.xmm[{value_reg}], {})?;",
                self.address(mem),
                mem.size
            ))
        };
        let float = |name: &str, var: &str| {
            if name.contains("ss") {
                format!("f32::from_bits({var} as u32) as f64")
            } else {
                format!("f64::from_bits({var} as u64)")
            }
        };

        match m {
            "movaps" | "movapd" | "movups" | "movupd" | "movdqa" | "movdqu" => match xmm(dst) {
                Some(d) => Some(format!("cpu.xmm[{d}] = {};", self.read128(src?)?)),
                None => store(xmm(src?)?),
            },
            "movss" | "movsd" => {
                let low: &str = if m == "movss" {
                    "0xFFFF_FFFFu128"
                } else {
                    "0xFFFF_FFFF_FFFF_FFFFu128"
                };
                match (xmm(dst), src?) {
                    (Some(d), Operand::Reg(r)) if r.is_xmm() => Some(format!(
                        "cpu.xmm[{d}] = (cpu.xmm[{d}] & !{low}) | (cpu.xmm[{}] & {low});",
                        r.index
                    )),
                    (Some(d), s) => Some(format!("cpu.xmm[{d}] = {} & {low};", self.read128(s)?)),
                    (None, s) => store(xmm(s)?),
                }
            }
            "movq" => match xmm(dst) {
                Some(d) => {
                    let s = src?;
                    let v = match xmm(s) {
                        Some(_) => self.read128(s)?,
                        None => format!("({} as u128)", self.read(s, 8)?),
                    };
                    Some(format!("cpu.xmm[{d}] = {v} & 0xFFFF_FFFF_FFFF_FFFFu128;"))
                }
                None => {
                    let si = xmm(src?)?;
                    Some(format!(
                        "let v = cpu.xmm[{si}] as u64;\n{}",
                        self.write(dst, "v")?
                    ))
                }
            },
            "movd" => match xmm(dst) {
                Some(d) => Some(format!(
                    "cpu.xmm[{d}] = ({} as u32) as u128;",
                    self.read(src?, 4)?
                )),
                None => {
                    let si = xmm(src?)?;
                    Some(format!(
                        "let v = cpu.xmm[{si}] as u32 as u64;\n{}",
                        self.write(dst, "v")?
                    ))
                }
            },
            "pshufd" | "pshuflw" | "pshufhw" | "shufps" | "shufpd" => {
                let d = xmm(dst)?;
                let s = self.read128(src?)?;
                Some(format!(
                    "cpu.xmm[{d}] = simd::{m}(cpu.xmm[{d}], {s}, {} as u8);",
                    third?
                ))
            }
            "psllw" | "pslld" | "psllq" | "psrlw" | "psrld" | "psrlq" | "psraw" | "psrad"
            | "pslldq" | "psrldq" => {
                let d = xmm(dst)?;
                let count = self.read128(src?)?;
                Some(format!("cpu.xmm[{d}] = simd::{m}(cpu.xmm[{d}], {count});"))
            }
            "comiss" | "comisd" | "ucomiss" | "ucomisd" => {
                let d = xmm(dst)?;
                let s = self.read128(src?)?;
                Some(format!(
                    "let x = cpu.xmm[{d}];\nlet y = {s};\nlet a = {};\nlet b = {};\n\
                     simd::compare(cpu, a, b);",
                    float(m, "x"),
                    float(m, "y")
                ))
            }
            "cvttss2si" | "cvttsd2si" | "cvtss2si" | "cvtsd2si" => {
                let size = size_of(dst).unwrap_or(8);
                let s = self.read128(src?)?;
                Some(format!(
                    "let x = {s};\nlet v = simd::to_int({}, {size}, {});\n{}",
                    float(m, "x"),
                    m.starts_with("cvtt"),
                    self.write(dst, "v")?
                ))
            }
            "cvtsi2ss" | "cvtsi2sd" => {
                let d = xmm(dst)?;
                let size = size_of(src?).unwrap_or(8);
                let s = self.read(src?, size)?;
                Some(format!(
                    "let s = {s};\ncpu.xmm[{d}] = simd::{m}(cpu.xmm[{d}], s, {size});"
                ))
            }
            _ => None,
        }
    }

    fn emit_insn(&self, i: &Insn, unsupported: &mut BTreeMap<String, usize>) -> String {
        let code = self
            .control(i)
            .flatten()
            .or_else(|| self.string_op(i).flatten())
            .or_else(|| self.integer(i).flatten())
            .or_else(|| self.sse(i));
        match code {
            Some(c) => c,
            None => {
                *unsupported.entry(i.mnemonic.clone()).or_default() += 1;
                format!(
                    "anyhow::bail!(\"unsupported instruction {} at 0x{:X}\");",
                    i.mnemonic, i.ip
                )
            }
        }
    }
}

pub fn generate(program: &Program, meta: &ImageMeta) -> Output {
    let ctx = Ctx { bias: meta.load_bias };
    let mut stats = Stats::default();
    let mut files = Vec::new();

    // (start, end, body), in address order.
    let mut blocks: Vec<(u64, u64, String)> = Vec::new();
    for insns in program.blocks() {
        let (Some(first), Some(last)) = (insns.first(), insns.last()) else {
            continue;
        };
        let (start, end) = (first.ip, last.next_ip());
        let mut body = String::new();
        for insn in &insns {
            stats.instructions += 1;
            let line = ctx.emit_insn(insn, &mut stats.unsupported);
            let _ = writeln!(body, "{line}");
        }
        // Reached only when the last instruction did not transfer control itself.
        let _ = writeln!(body, "cpu.rip = {};\nOk(Some(Exit::Next))", ctx.abs(end));
        // Control transfers are written as `return Ok(Exit::..)`; block functions return an Option.
        for exit in ["Next", "Halt", "Syscall"] {
            body = body.replace(
                &format!("return Ok(Exit::{exit});"),
                &format!("return Ok(Some(Exit::{exit}));"),
            );
        }
        blocks.push((start, end, body));
        stats.blocks += 1;
    }

    for (chunk_idx, chunk) in blocks.chunks(BLOCKS_PER_FILE).enumerate() {
        let mut src = String::from(
            "#![allow(unused, unreachable_code, clippy::all)]\n\
             use anyhow::Result;\n\
             use tutorial_core::{CpuContext, VirtualMemory};\n\
             use crate::{ops, simd, Exit};\n\n",
        );
        for (i, (start, end, body)) in chunk.iter().enumerate() {
            let idx = chunk_idx * BLOCKS_PER_FILE + i;
            let _ = writeln!(
                src,
                "/// 0x{start:X}..0x{end:X}\n\
                 pub fn block_{idx}(_vaddr: u64, cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<Option<Exit>> {{\n\
                 {body}}}\n"
            );
        }
        files.push((format!("blocks_{chunk_idx:03}.rs"), src));
    }

    let mut mod_rs = String::from(
        "use anyhow::Result;\n\
         use tutorial_core::{CpuContext, VirtualMemory};\n\
         use crate::{Exit, Import};\n\n\
         pub type BlockFn = fn(u64, &mut CpuContext, &mut VirtualMemory) -> Result<Option<Exit>>;\n\n\
         pub struct BlockRange {\n\
             pub start: u64,\n\
             pub end: u64,\n\
             pub func: BlockFn,\n\
         }\n\n",
    );
    for chunk_idx in 0..files.len() {
        let _ = writeln!(mod_rs, "pub mod blocks_{chunk_idx:03};");
    }
    let _ = writeln!(mod_rs, "\npub const LIFTED: bool = true;");
    let _ = writeln!(mod_rs, "pub const LOAD_BIAS: u64 = 0x{:X};", meta.load_bias);
    let _ = writeln!(mod_rs, "pub const ENTRY: u64 = 0x{:X};", meta.entry);
    let _ = writeln!(mod_rs, "pub const TLS_ALIGN: u64 = {};", meta.tls_align);
    let _ = writeln!(mod_rs, "pub const TLS_MEM_SIZE: u64 = {};", meta.tls_mem_size);

    let _ = writeln!(mod_rs, "\npub static IMPORTS: &[Import] = &[");
    for (slot, name, is_object) in &meta.imports {
        let _ = writeln!(
            mod_rs,
            "    Import {{ slot: 0x{slot:X}, name: {name:?}, is_object: {is_object} }},"
        );
    }
    let _ = writeln!(mod_rs, "];");

    let _ = writeln!(mod_rs, "\npub static RELATIVE_RELOCS: &[(u64, u64)] = &[");
    for (offset, addend) in &meta.relative_relocs {
        let _ = writeln!(mod_rs, "    (0x{offset:X}, 0x{addend:X}),");
    }
    let _ = writeln!(mod_rs, "];");

    let _ = writeln!(mod_rs, "\npub static TLS_IMAGE: &[u8] = &{:?};", meta.tls_image);

    let _ = writeln!(mod_rs, "\npub static BLOCKS: &[BlockRange] = &[");
    for (idx, (start, end, _)) in blocks.iter().enumerate() {
        let chunk_idx = idx / BLOCKS_PER_FILE;
        let _ = writeln!(
            mod_rs,
            "    BlockRange {{ start: 0x{start:X}, end: 0x{end:X}, func: blocks_{chunk_idx:03}::block_{idx} }},"
        );
    }
    let _ = writeln!(mod_rs, "];");

    let _ = writeln!(
        mod_rs,
        "\npub fn dispatch(vaddr: u64, cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<Option<Exit>> {{\n\
             match BLOCKS.binary_search_by_key(&vaddr, |r| r.start) {{\n\
                 Ok(i) => (BLOCKS[i].func)(vaddr, cpu, mem),\n\
                 Err(_) => Ok(None),\n\
             }}\n\
         }}"
    );

    files.push(("mod.rs".to_string(), mod_rs));

    Output { files, stats }
}
       