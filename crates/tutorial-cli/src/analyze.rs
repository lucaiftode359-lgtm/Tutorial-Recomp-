//! Control-flow discovery and basic-block construction.

use std::collections::{BTreeMap, BTreeSet};

use crate::ir::{Insn, Operand};

const MAX_TABLE_ENTRIES: usize = 4096;

pub struct Input<'a> {
    /// Half-open executable address ranges.
    pub code: &'a [(u64, u64)],
    /// Initialised non-executable data: (address, bytes).
    pub data: &'a [(u64, Vec<u8>)],
    /// Entry point, function symbols, relocation targets.
    pub seeds: &'a [u64],
}

#[derive(Debug, Default)]
pub struct Program {
    pub insns: BTreeMap<u64, Insn>,
    pub leaders: BTreeSet<u64>,
}

impl Program {
    /// Each block runs from a leader up to a control transfer or the next leader.
    pub fn blocks(&self) -> Vec<Vec<&Insn>> {
        let mut blocks = Vec::new();
        for &leader in &self.leaders {
            let mut block = Vec::new();
            let mut ip = leader;
            while let Some(insn) = self.insns.get(&ip) {
                block.push(insn);
                ip = insn.next_ip();
                if insn.ends_block() || self.leaders.contains(&ip) {
                    break;
                }
            }
            if !block.is_empty() {
                blocks.push(block);
            }
        }
        blocks
    }
}

struct Walker<'a, D: FnMut(u64) -> Option<Insn>> {
    code: &'a [(u64, u64)],
    decode: D,
    program: Program,
    work: Vec<u64>,
}

impl<D: FnMut(u64) -> Option<Insn>> Walker<'_, D> {
    fn is_code(&self, addr: u64) -> bool {
        self.code.iter().any(|&(start, end)| addr >= start && addr < end)
    }

    fn reference(&mut self, addr: u64) {
        if self.is_code(addr) {
            self.program.leaders.insert(addr);
            self.work.push(addr);
        }
    }

    fn record(&mut self, insn: Insn) {
        for op in insn.ops.clone() {
            match op {
                Operand::Target(t) => self.reference(t),
                Operand::Mem(m) if m.rip_relative && insn.mnemonic == "lea" => {
                    self.reference(m.disp)
                }
                // Absolute code pointers in position-dependent executables.
                Operand::Imm(v) if v >= 0x1000 => self.reference(v),
                _ => {}
            }
        }
        if insn.ends_block() {
            // Return sites and fall-through paths are block boundaries; the fall-through
            // address is also queued so recursive descent decodes it.
            let next = insn.next_ip();
            self.program.leaders.insert(next);
            if insn.falls_through() {
                self.reference(next);
            }
        }
        self.program.insns.insert(insn.ip, insn);
    }

    fn drain(&mut self) {
        while let Some(mut ip) = self.work.pop() {
            while self.is_code(ip) && !self.program.insns.contains_key(&ip) {
                let Some(insn) = (self.decode)(ip) else { break };
                let (next, falls) = (insn.next_ip(), insn.falls_through());
                self.record(insn);
                if !falls {
                    break;
                }
                ip = next;
            }
        }
    }

    /// Decodes bytes recursive descent did not reach (jump-table cases, unreferenced code).
    /// A candidate instruction is accepted only if it does not run into a known instruction.
    fn sweep(&mut self) {
        for &(start, end) in self.code {
            let mut ip = start;
            let mut in_gap = true;
            while ip < end {
                if let Some(insn) = self.program.insns.get(&ip) {
                    ip = insn.next_ip();
                    in_gap = false;
                    continue;
                }
                let limit = self
                    .program
                    .insns
                    .range(ip + 1..)
                    .next()
                    .map_or(end, |(known, _)| (*known).min(end));
                match (self.decode)(ip) {
                    Some(insn) if insn.next_ip() <= limit => {
                        if in_gap {
                            self.program.leaders.insert(ip);
                        }
                        in_gap = insn.ends_block();
                        ip = insn.next_ip();
                        self.record(insn);
                    }
                    _ => {
                        in_gap = true;
                        ip += 1;
                    }
                }
            }
        }
        self.drain();
    }
}

/// Marks targets reached only through tables: 32-bit table-relative offsets addressed by a
/// RIP-relative `lea`, and aligned 64-bit code pointers. Extra leaders only split blocks.
fn table_targets(program: &Program, data: &[(u64, Vec<u8>)]) -> Vec<u64> {
    let mut found = Vec::new();
    let tables: BTreeSet<u64> = program
        .insns
        .values()
        .filter(|i| i.mnemonic == "lea")
        .flat_map(|i| &i.ops)
        .filter_map(|op| match op {
            Operand::Mem(m) if m.rip_relative => Some(m.disp),
            _ => None,
        })
        .collect();

    for &table in &tables {
        let Some((base, bytes)) = data
            .iter()
            .find(|(base, bytes)| table >= *base && table < *base + bytes.len() as u64)
        else {
            continue;
        };
        let start = (table - base) as usize;
        for chunk in bytes[start..].chunks_exact(4).take(MAX_TABLE_ENTRIES) {
            let offset = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let target = table.wrapping_add(offset as i64 as u64);
            if !program.insns.contains_key(&target) {
                break;
            }
            found.push(target);
        }
    }

    for (base, bytes) in data {
        let skip = (base.wrapping_neg() % 8) as usize;
        for chunk in bytes.get(skip..).unwrap_or(&[]).chunks_exact(8) {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(chunk);
            let target = u64::from_le_bytes(raw);
            if program.insns.contains_key(&target) {
                found.push(target);
            }
        }
    }
    found
}

pub fn discover(input: &Input<'_>, decode: impl FnMut(u64) -> Option<Insn>) -> Program {
    let mut walker = Walker {
        code: input.code,
        decode,
        program: Program::default(),
        work: Vec::new(),
    };
    for &seed in input.seeds {
        walker.reference(seed);
    }
    walker.drain();
    walker.sweep();

    let mut program = walker.program;
    let extra = table_targets(&program, input.data);
    program.leaders.extend(extra);
    let insns = &program.insns;
    program.leaders.retain(|addr| insns.contains_key(addr));
    program
}
