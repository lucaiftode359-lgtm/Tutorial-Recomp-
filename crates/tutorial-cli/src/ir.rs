//! Decoder-independent instruction form consumed by the analyser and emitter.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reg {
    /// x86 encoding number: 0 = rax ... 15 = r15, or the XMM index.
    pub index: u8,
    /// Bytes: 1, 2, 4, 8, or 16 for XMM.
    pub size: u8,
    pub high8: bool,
}

impl Reg {
    /// Parses names such as `al`, `ah`, `r8d`, `r9l`, `rsp` or `xmm12`.
    pub fn parse(name: &str) -> Option<Reg> {
        const NAMES: [[&str; 8]; 4] = [
            ["al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil"],
            ["ax", "cx", "dx", "bx", "sp", "bp", "si", "di"],
            ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"],
            ["rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi"],
        ];
        let name = name.to_ascii_lowercase();
        let reg = |index: u8, size: u8| Some(Reg { index, size, high8: false });
        for (row, size) in NAMES.iter().zip([1u8, 2, 4, 8]) {
            if let Some(i) = row.iter().position(|n| *n == name) {
                return reg(i as u8, size);
            }
        }
        if let Some(i) = ["ah", "ch", "dh", "bh"].iter().position(|n| *n == name) {
            return Some(Reg { index: i as u8, size: 1, high8: true });
        }
        if let Some(number) = name.strip_prefix("xmm") {
            return reg(number.parse().ok().filter(|n| *n < 16)?, 16);
        }
        let rest = name.strip_prefix('r')?;
        let (digits, size) = match rest.as_bytes().last()? {
            b'b' | b'l' => (&rest[..rest.len() - 1], 1),
            b'w' => (&rest[..rest.len() - 1], 2),
            b'd' => (&rest[..rest.len() - 1], 4),
            _ => (rest, 8),
        };
        reg(digits.parse().ok().filter(|n| (8u8..16).contains(n))?, size)
    }

    pub fn is_xmm(&self) -> bool {
        self.size == 16
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    Flat,
    Fs,
    Gs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mem {
    pub segment: Segment,
    pub base: Option<u8>,
    /// Index register and scale.
    pub index: Option<(u8, u8)>,
    /// Displacement. For RIP-relative operands, the absolute link-time target address.
    pub disp: u64,
    pub rip_relative: bool,
    /// 32-bit address size (effective address truncated to 32 bits).
    pub addr32: bool,
    /// Access width in bytes.
    pub size: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    Reg(Reg),
    Mem(Mem),
    Imm(u64),
    /// Direct branch destination (link-time address).
    Target(u64),
    /// Implicit string-instruction memory operand.
    Implicit,
    /// Segment, control, x87 or other register the lifter does not model.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insn {
    pub ip: u64,
    pub len: u8,
    /// Lower-case canonical mnemonic (`mov`, `jae`, `cmovne`, ...).
    pub mnemonic: String,
    pub ops: Vec<Operand>,
    pub rep: bool,
    pub repne: bool,
}

/// Condition suffixes in x86 encoding order.
const CONDITIONS: [&str; 16] = [
    "o", "no", "b", "ae", "e", "ne", "be", "a", "s", "ns", "p", "np", "l", "ge", "le", "g",
];

impl Insn {
    pub fn next_ip(&self) -> u64 {
        self.ip.wrapping_add(self.len as u64)
    }

    /// Condition code of `<prefix><cc>`, e.g. `condition("cmov")` on `cmovne` gives 5.
    pub fn condition(&self, prefix: &str) -> Option<u8> {
        let suffix = self.mnemonic.strip_prefix(prefix)?;
        CONDITIONS.iter().position(|c| *c == suffix).map(|i| i as u8)
    }

    pub fn direct_target(&self) -> Option<u64> {
        self.ops.iter().find_map(|op| match op {
            Operand::Target(t) => Some(*t),
            _ => None,
        })
    }

    pub fn ends_block(&self) -> bool {
        matches!(
            self.mnemonic.as_str(),
            "jmp" | "call" | "ret" | "retf" | "hlt" | "ud2" | "int3" | "int" | "syscall"
                | "jrcxz" | "jecxz" | "loop" | "loope" | "loopne"
        ) || self.condition("j").is_some()
    }

    /// Whether execution can continue at the following address (directly or after a return).
    pub fn falls_through(&self) -> bool {
        !matches!(self.mnemonic.as_str(), "jmp" | "ret" | "retf" | "ud2" | "hlt")
    }
}
