#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gpr {
    Rax,
    Rcx,
    Rdx,
    Rbx,
    Rsp,
    Rbp,
    Rsi,
    Rdi,
    R8,
    R9,
    R10,
    R11,
    R12,
    R13,
    R14,
    R15,
}

pub const FLAG_CF: u64 = 1 << 0;
pub const FLAG_PF: u64 = 1 << 2;
pub const FLAG_ZF: u64 = 1 << 6;
pub const FLAG_SF: u64 = 1 << 7;
pub const FLAG_DF: u64 = 1 << 10;
pub const FLAG_OF: u64 = 1 << 11;

/// System V AMD64 integer argument registers, in call order.
const ARG_REGS: [Gpr; 6] = [Gpr::Rdi, Gpr::Rsi, Gpr::Rdx, Gpr::Rcx, Gpr::R8, Gpr::R9];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuContext {
    pub gpr: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
    pub xmm: [u128; 16],
    pub fs_base: u64,
    pub gs_base: u64,
}

impl CpuContext {
    pub fn new(entry: u64, stack_top: u64) -> Self {
        let mut ctx = Self::default();
        ctx.rip = entry;
        ctx.set_reg(Gpr::Rsp, stack_top);
        ctx.rflags = 0x202;
        ctx
    }

    pub fn reg(&self, reg: Gpr) -> u64 {
        self.gpr[reg as usize]
    }

    pub fn set_reg(&mut self, reg: Gpr, value: u64) {
        self.gpr[reg as usize] = value;
    }

    /// 32-bit writes zero-extend into the full 64-bit register, as on x86-64.
    pub fn set_reg32(&mut self, reg: Gpr, value: u32) {
        self.set_reg(reg, value as u64);
    }

    pub fn arg(&self, index: usize) -> u64 {
        ARG_REGS.get(index).map_or(0, |reg| self.reg(*reg))
    }

    pub fn set_return(&mut self, value: u64) {
        self.set_reg(Gpr::Rax, value);
    }

    pub fn flag(&self, flag: u64) -> bool {
        (self.rflags & flag) != 0
    }

    pub fn set_flag(&mut self, flag: u64, on: bool) {
        if on {
            self.rflags |= flag;
        } else {
            self.rflags &= !flag;
        }
    }

    /// Updates ZF, SF and PF from a result of the given operand width.
    pub fn update_zero_sign_parity(&mut self, result: u64, width_bits: u32) {
        let width = width_bits.clamp(1, 64);
        let mask = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
        let value = result & mask;
        self.set_flag(FLAG_ZF, value == 0);
        self.set_flag(FLAG_SF, (value >> (width - 1)) & 1 == 1);
        self.set_flag(FLAG_PF, (value as u8).count_ones() % 2 == 0);
    }
}
