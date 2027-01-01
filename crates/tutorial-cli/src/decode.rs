//! Adapter from `iced-x86` to the lifter's instruction form.

use iced_x86::{Decoder, DecoderOptions, Instruction, OpKind, Register};

use crate::ir::{Insn, Mem, Operand, Reg, Segment};

/// Decodes one instruction at `ip` from the bytes that start there.
pub fn decode(bytes: &[u8], ip: u64) -> Option<Insn> {
    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
    if !decoder.can_decode() {
        return None;
    }
    let mut raw = Instruction::default();
    decoder.decode_out(&mut raw);
    if raw.is_invalid() {
        return None;
    }

    let ops = (0..raw.op_count()).map(|i| operand(&raw, i)).collect();
    Some(Insn {
        ip,
        len: raw.len() as u8,
        mnemonic: format!("{:?}", raw.mnemonic()).to_ascii_lowercase(),
        ops,
        rep: raw.has_rep_prefix(),
        repne: raw.has_repne_prefix(),
    })
}

fn register(reg: Register) -> Option<Reg> {
    Reg::parse(&format!("{reg:?}"))
}

fn operand(raw: &Instruction, index: u32) -> Operand {
    match raw.op_kind(index) {
        OpKind::Register => register(raw.op_register(index)).map_or(Operand::Other, Operand::Reg),
        OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64 => {
            Operand::Target(raw.near_branch_target())
        }
        OpKind::Immediate8
        | OpKind::Immediate8_2nd
        | OpKind::Immediate16
        | OpKind::Immediate32
        | OpKind::Immediate64
        | OpKind::Immediate8to16
        | OpKind::Immediate8to32
        | OpKind::Immediate8to64
        | OpKind::Immediate32to64 => Operand::Imm(raw.immediate(index)),
        OpKind::Memory => memory(raw),
        OpKind::FarBranch16 | OpKind::FarBranch32 => Operand::Other,
        _ => Operand::Implicit,
    }
}

fn memory(raw: &Instruction) -> Operand {
    let base = raw.memory_base();
    let index = raw.memory_index();
    let rip_relative = matches!(base, Register::RIP | Register::EIP);
    let base_reg = register(base);
    let index_reg = register(index);
    // Vector-indexed addressing (gathers) is outside the supported instruction set.
    if index_reg.is_some_and(|r| r.is_xmm()) || (index != Register::None && index_reg.is_none()) {
        return Operand::Other;
    }
    let addr32 = base_reg.or(index_reg).is_some_and(|r| r.size == 4) || base == Register::EIP;
    Operand::Mem(Mem {
        segment: match raw.segment_prefix() {
            Register::FS => Segment::Fs,
            Register::GS => Segment::Gs,
            _ => Segment::Flat,
        },
        base: base_reg.map(|r| r.index),
        index: index_reg.map(|r| (r.index, raw.memory_index_scale() as u8)),
        disp: if rip_relative {
            raw.ip_rel_memory_address()
        } else {
            raw.memory_displacement64()
        },
        rip_relative,
        addr32,
        size: raw.memory_size().size().min(255) as u8,
    })
}
