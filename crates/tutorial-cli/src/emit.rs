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

        // `xmm[dst] = simd::name(xmm[dst], src)`.
        const BINARY: &[&str] = &[
            "addss", "addsd", "addps", "addpd", "subss", "subsd", "subps", "subpd", "mulss",
            "mulsd", "mulps", "mulpd", "divss", "divsd", "divps", "divpd", "minss", "minsd",
            "minps", "minpd", "maxss", "maxsd", "maxps", "maxpd", "sqrtss", "sqrtsd", "sqrtps",
            "sqrtpd", "pxor", "pand", "por", "pandn", "paddb", "paddw", "paddd", "paddq",
            "psubb", "psubw", "psubd", "psubq", "pmullw", "pmuludq", "pcmpeqb", "pcmpeqw",
            "pcmpeqd", "pcmpgtb", "pcmpgtw", "pcmpgtd", "pminub", "pmaxub", "psllw", "pslld",
            "psllq", "psrlw", "psrld", "psrlq", "psraw", "psrad", "pslldq", "psrldq",
            "punpcklbw", "punpcklwd", "punpckldq", "punpcklqdq", "punpckhbw", "punpckhwd",
            "punpckhdq", "punpckhqdq", "unpcklps", "unpckhps", "unpcklpd", "unpckhpd",
            "movlhps", "movhlps", "cvtss2sd", "cvtsd2ss", "cvtdq2ps", "cvtdq2pd", "cvttps2dq",
            "cvtps2dq", "cvtps2pd", "cvtpd2ps",
        ];
        const ALIASES: &[(&str, &str)] = &[
            ("xorps", "pxor"), ("xorpd", "pxor"), ("andps", "pand"), ("andpd", "pand"),
            ("orps", "por"), ("orpd", "por"), ("andnps", "pandn"), ("andnpd", "pandn"),
        ];
        let name = ALIASES.iter().find(|(a, _)| *a == m).map_or(m, |(_, b)| *b);
        if BINARY.contains(&name) {
            let d = xmm(dst)?;
            return Some(format!(
                "let b = {};\ncpu.xmm[{d}] = simd::{name}(cpu.xmm[{d}], b);",
                self.read128(src?)?
            ));
        }

        Some(match m {
            "pshufd" | "pshuflw" | "pshufhw" | "shufps" | "shufpd" | "cmpss" | "cmpsd"
            | "cmpps" | "cmppd" => {
                let d = xmm(dst)?;
                format!(
                    "let b = {};\ncpu.xmm[{d}] = simd::{m}(cpu.xmm[{d}], b, {});",
                    self.read128(src?)?,
                    third?
                )
            }
            "movaps" | "movups" | "movapd" | "movupd" | "movdqa" | "movdqu" | "lddqu"
            | "movntps" | "movntdq" => match (dst, src?) {
                (Operand::Mem(mem), s) => format!(
                    "let v = {};\nops::store128(mem, {}, v, 16)?;",
                    self.read128(s)?,
                    self.address(mem)
                ),
                (d, s) => format!("let v = {};\ncpu.xmm[{}] = v;", self.read128(s)?, xmm(d)?),
            },
            "movd" | "movq" => {
                let width: u8 = if m == "movd" { 4 } else { 8 };
                if let Some(d) = xmm(dst) {
                    let value = match src? {
                        s if xmm(s).is_some() => format!("cpu.xmm[{}] as u64", xmm(s)?),
                        s => self.read(s, width)?,
                    };
                    format!("let v = {value};\ncpu.xmm[{d}] = v as u128;")
                } else {
                    let s = xmm(src?)?;
                    format!(
                        "let v = cpu.xmm[{s}] as u64 & 0x{:X};\n{}",
                        mask(width),
                        self.write(dst, "v")?
                    )
                }
            }
            "movss" | "movsd" => {
                let width: u8 = if m == "movss" { 4 } else { 8 };
                let low = mask(width);
                match (dst, src?) {
                    (Operand::Mem(mem), s) => format!(
                        "let v = cpu.xmm[{}];\nops::store128(mem, {}, v, {width})?;",
                        xmm(s)?,
                        self.address(mem)
                    ),
                    (d, Operand::Mem(mem)) => format!(
                        "let v = ops::load128(mem, {}, {width})?;\ncpu.xmm[{}] = v;",
                        self.address(mem),
                        xmm(d)?
                    ),
                    (d, s) => {
                        let (d, s) = (xmm(d)?, xmm(s)?);
                        format!(
                            "let v = cpu.xmm[{s}] & 0x{low:X}u128;\n\
                             cpu.xmm[{d}] = (cpu.xmm[{d}] & !0x{low:X}u128) | v;"
                        )
                    }
                }
            }
            "movlps" | "movlpd" | "movhps" | "movhpd" => {
                let shift = if m.starts_with("movh") { 64 } else { 0 };
                match (dst, src?) {
                    (Operand::Mem(mem), s) => format!(
                        "let v = cpu.xmm[{}] >> {shift};\nops::store128(mem, {}, v, 8)?;",
                        xmm(s)?,
                        self.address(mem)
                    ),
                    (d, Operand::Mem(mem)) => {
                        let d = xmm(d)?;
                        format!(
                            "let v = ops::load128(mem, {}, 8)?;\n\
                             cpu.xmm[{d}] = (cpu.xmm[{d}] & !(u128::from(u64::MAX) << {shift})) | (v << {shift});",
                            self.address(mem)
                        )
                    }
                    _ => return None,
                }
            }
            "ucomiss" | "comiss" | "ucomisd" | "comisd" => {
                let a = xmm(dst)?;
                let b = self.read128(src?)?;
                if m.ends_with("ss") {
                    format!(
                        "let b = f32::from_bits({b} as u32);\n\
                         let a = f32::from_bits(cpu.xmm[{a}] as u32);\n\
                         simd::compare(cpu, a as f64, b as f64);"
                    )
                } else {
                    format!(
                        "let b = f64::from_bits({b} as u64);\n\
                         let a = f64::from_bits(cpu.xmm[{a}] as u64);\n\
                         simd::compare(cpu, a, b);"
                    )
                }
            }
            "cvtsi2ss" | "cvtsi2sd" => {
                let d = xmm(dst)?;
                let width = size_of(src?)?;
                format!(
                    "let v = {};\ncpu.xmm[{d}] = simd::{m}(cpu.xmm[{d}], v, {width});",
                    self.read(src?, width)?
                )
            }
            "cvttss2si" | "cvtss2si" | "cvttsd2si" | "cvtsd2si" => {
                let width = size_of(dst)?;
                let b = self.read128(src?)?;
                let value = if m.contains("ss2") {
                    format!("f32::from_bits({b} as u32) as f64")
                } else {
                    format!("f64::from_bits({b} as u64)")
                };
                format!(
                    "let x = {value};\nlet v = simd::to_int(x, {width}, {});\n{}",
                    m.starts_with("cvtt"),
                    self.write(dst, "v")?
                )
            }
            "pmovmskb" | "movmskps" | "movmskpd" => {
                let lane = match m {
                    "pmovmskb" => 8,
                    "movmskps" => 32,
                    _ => 64,
                };
                format!(
                    "let v = simd::movemask(cpu.xmm[{}], {lane});\n{}",
                    xmm(src?)?,
                    self.write(dst, "v")?
                )
            }
            "stmxcsr" => self.write(dst, "0x1F80")?,
            _ => return None,
        })
    }

    fn lift(&self, i: &Insn) -> Code {
        self.control(i)
            .or_else(|| self.string_op(i))
            .or_else(|| self.integer(i))
            .unwrap_or_else(|| self.sse(i))
    }
}

fn block_name(addr: u64) -> String {
    format!("block_{addr:016x}")
}

fn emit_block(ctx: &Ctx, block: &[&Insn], stats: &mut Stats) -> String {
    let start = block[0].ip;
    let mut out = format!(
        "pub fn {}(cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<Exit> {{\n",
        block_name(start)
    );
    let mut ended = false;
    for insn in block {
        stats.instructions += 1;
        let _ = writeln!(out, "    // {:x}: {}", insn.ip, insn.mnemonic);
        match ctx.lift(insn) {
            Some(code) if code.is_empty() => {}
            Some(code) => {
                out.push_str("    {\n");
                for line in code.lines() {
                    let _ = writeln!(out, "        {line}");
                }
                out.push_str("    }\n");
                ended = insn.ends_block();
            }
            None => {
                *stats.unsupported.entry(insn.mnemonic.clone()).or_default() += 1;
                let _ = writeln!(
                    out,
                    "    Err(ops::unsupported(0x{:x}, \"{}\"))\n}}\n",
                    insn.ip, insn.mnemonic
                );
                return out;
            }
        }
    }
    if !ended {
        let next = block[block.len() - 1].next_ip();
        let _ = writeln!(out, "    cpu.rip = {};\n    Ok(Exit::Next)", ctx.abs(next));
    }
    out.push_str("}\n\n");
    out
}

const PRELUDE: &str = "// @generated by tutorial-cli. Do not edit.\n\
#![allow(unused, unreachable_code, clippy::all)]\n\n\
use anyhow::Result;\n\
use tutorial_core::{CpuContext, VirtualMemory};\n\n\
use crate::{ops, simd, Exit};\n\n";

fn emit_module(meta: &ImageMeta, chunks: &[Vec<u64>]) -> String {
    let mut out = String::from(
        "// @generated by tutorial-cli. Do not edit.\n\
         #![allow(unused, clippy::all)]\n\n\
         use anyhow::Result;\n\
         use tutorial_core::{CpuContext, VirtualMemory};\n\n\
         use crate::{Exit, Import};\n\n",
    );
    for i in 0..chunks.len() {
        let _ = writeln!(out, "mod blocks_{i:03};");
    }
    let _ = writeln!(out, "\npub const LIFTED: bool = true;");
    let _ = writeln!(out, "pub const LOAD_BIAS: u64 = 0x{:X};", meta.load_bias);
    let _ = writeln!(out, "pub const ENTRY: u64 = 0x{:X};", meta.entry);
    let _ = writeln!(out, "pub const TLS_MEM_SIZE: u64 = 0x{:X};", meta.tls_mem_size);
    let _ = writeln!(out, "pub const TLS_ALIGN: u64 = 0x{:X};", meta.tls_align.max(1));
    let _ = writeln!(out, "pub static TLS_IMAGE: &[u8] = &{:?};", meta.tls_image);
    out.push_str("pub static IMPORTS: &[Import] = &[\n");
    for (slot, name, is_object) in &meta.imports {
        let _ = writeln!(
            out,
            "    Import {{ slot: 0x{slot:X}, name: {name:?}, is_object: {is_object} }},"
        );
    }
    out.push_str("];\npub static RELATIVE_RELOCS: &[(u64, u64)] = &[\n");
    for (offset, addend) in &meta.relative_relocs {
        let _ = writeln!(out, "    (0x{offset:X}, 0x{addend:X}),");
    }
    out.push_str("];\n\n");

    // Two-level dispatch keeps each match small for large binaries.
    out.push_str(
        "pub fn dispatch(\n    vaddr: u64,\n    cpu: &mut CpuContext,\n    \
         mem: &mut VirtualMemory,\n) -> Result<Option<Exit>> {\n",
    );
    for (i, chunk) in chunks.iter().enumerate() {
        if let Some(last) = chunk.last() {
            let _ = writeln!(
                out,
                "    if vaddr <= 0x{last:X} {{\n        return blocks_{i:03}::dispatch(vaddr, cpu, mem);\n    }}"
            );
        }
    }
    out.push_str("    Ok(None)\n}\n");
    out
}

pub fn generate(program: &Program, meta: &ImageMeta) -> Output {
    let ctx = Ctx { bias: meta.load_bias };
    let blocks = program.blocks();
    let mut stats = Stats { blocks: blocks.len(), ..Stats::default() };
    let mut files = Vec::new();
    let mut chunks = Vec::new();

    for (n, chunk) in blocks.chunks(BLOCKS_PER_FILE).enumerate() {
        let mut body = String::from(PRELUDE);
        let starts: Vec<u64> = chunk.iter().map(|b| b[0].ip).collect();
        body.push_str(
            "pub fn dispatch(\n    vaddr: u64,\n    cpu: &mut CpuContext,\n    \
             mem: &mut VirtualMemory,\n) -> Result<Option<Exit>> {\n    match vaddr {\n",
        );
        for &start in &starts {
            let _ = writeln!(
                body,
                "        0x{start:X} => {}(cpu, mem).map(Some),",
                block_name(start)
            );
        }
        body.push_str("        _ => Ok(None),\n    }\n}\n\n");
        for block in chunk {
            body.push_str(&emit_block(&ctx, block, &mut stats));
        }
        files.push((format!("blocks_{n:03}.rs"), body));
        chunks.push(starts);
    }
    files.push(("mod.rs".to_string(), emit_module(meta, &chunks)));
    Output { files, stats }
}
