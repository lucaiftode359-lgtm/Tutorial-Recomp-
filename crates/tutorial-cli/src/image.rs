//! ELF64 loading: segments, code/data ranges, symbols, dynamic relocations and TLS.

use std::collections::BTreeSet;

use anyhow::{bail, Context, Result};
use goblin::elf::header::{EM_X86_64, ET_DYN, ET_EXEC};
use goblin::elf::program_header::{PF_X, PT_LOAD, PT_TLS};
use goblin::elf::reloc::{
    R_X86_64_64, R_X86_64_COPY, R_X86_64_GLOB_DAT, R_X86_64_IRELATIVE, R_X86_64_JUMP_SLOT,
    R_X86_64_RELATIVE,
};
use goblin::elf::section_header::{SHF_ALLOC, SHF_EXECINSTR, SHT_NOBITS};
use goblin::elf::sym::STT_OBJECT;
use goblin::elf::Elf;

use crate::emit::ImageMeta;

/// Load address for position-independent images; matches the runtime's `GUEST_BASE`.
pub const PIE_LOAD_BIAS: u64 = 0x0040_0000;
const SHT_RELR: u32 = 19;
const ET_SCE_EXEC: u16 = 0xFE00;
const ET_SCE_RELEXEC: u16 = 0xFE08;

/// Weak toolchain hooks that must stay null so startup code skips them.
const NULL_WEAK: [&str; 3] = [
    "__gmon_start__",
    "_ITM_deregisterTMCloneTable",
    "_ITM_registerTMCloneTable",
];

pub struct Image {
    /// Executable PT_LOAD file contents: (link-time address, bytes).
    pub exec: Vec<(u64, Vec<u8>)>,
    pub code: Vec<(u64, u64)>,
    pub data: Vec<(u64, Vec<u8>)>,
    pub seeds: Vec<u64>,
    pub meta: ImageMeta,
    pub warnings: Vec<String>,
}

impl Image {
    /// Bytes from `addr` to the end of its executable segment.
    pub fn bytes_at(&self, addr: u64) -> Option<&[u8]> {
        self.exec.iter().find_map(|(base, bytes)| {
            let offset = usize::try_from(addr.checked_sub(*base)?).ok()?;
            bytes.get(offset..).filter(|b| !b.is_empty())
        })
    }
}

fn file_range(file: &[u8], offset: u64, size: u64) -> Result<&[u8]> {
    let start = usize::try_from(offset)?;
    let end = start
        .checked_add(usize::try_from(size)?)
        .context("file range overflows")?;
    file.get(start..end).context("ELF range lies outside the file")
}

/// Expands a compact DT_RELR table into the addresses it relocates.
fn relr_offsets(table: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut base = 0u64;
    for chunk in table.chunks_exact(8) {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(chunk);
        let entry = u64::from_le_bytes(raw);
        if entry & 1 == 0 {
            out.push(entry);
            base = entry.wrapping_add(8);
        } else {
            for bit in 1u64..64 {
                if entry >> bit & 1 != 0 {
                    out.push(base.wrapping_add((bit - 1) * 8));
                }
            }
            base = base.wrapping_add(63 * 8);
        }
    }
    out
}

pub fn load(file: &[u8]) -> Result<Image> {
    let elf = Elf::parse(file).context("not a parsable ELF file")?;
    if !elf.is_64 || !elf.little_endian || elf.header.e_machine != EM_X86_64 {
        bail!("only little-endian ELF64 x86-64 images are supported");
    }
    let load_bias = match elf.header.e_type {
        ET_DYN | ET_SCE_RELEXEC => PIE_LOAD_BIAS,
        ET_EXEC | ET_SCE_EXEC => 0,
        other => bail!("ELF type {other} is not an executable or shared object"),
    };

    let mut warnings = Vec::new();
    let mut exec = Vec::new();
    let mut loads = Vec::new();
    let mut tls_image = Vec::new();
    let (mut tls_mem_size, mut tls_align) = (0, 1);

    for ph in &elf.program_headers {
        match ph.p_type {
            PT_LOAD => {
                let bytes = file_range(file, ph.p_offset, ph.p_filesz)?.to_vec();
                if ph.p_flags & PF_X != 0 {
                    exec.push((ph.p_vaddr, bytes.clone()));
                }
                loads.push((ph.p_vaddr, ph.p_flags, bytes));
            }
            PT_TLS => {
                tls_image = file_range(file, ph.p_offset, ph.p_filesz)?.to_vec();
                tls_mem_size = ph.p_memsz;
                tls_align = ph.p_align;
            }
            _ => {}
        }
    }
    if exec.is_empty() {
        bail!("no executable PT_LOAD segment");
    }

    let in_exec = |addr: u64| {
        exec.iter()
            .any(|(base, bytes)| addr >= *base && addr - base < bytes.len() as u64)
    };

    // Prefer section headers to separate code from data; stripped images fall back to segments.
    let mut code = Vec::new();
    let mut data = Vec::new();
    let mut relative = Vec::new();
    for sh in &elf.section_headers {
        if sh.sh_type == SHT_RELR {
            for offset in relr_offsets(file_range(file, sh.sh_offset, sh.sh_size)?) {
                // RELR stores the addend in the relocated slot itself.
                let slot = loads.iter().find_map(|(base, _, bytes)| {
                    let at = usize::try_from(offset.checked_sub(*base)?).ok()?;
                    let raw = bytes.get(at..at.checked_add(8)?)?;
                    <[u8; 8]>::try_from(raw).ok()
                });
                match slot {
                    Some(raw) => relative.push((offset, u64::from_le_bytes(raw))),
                    None => warnings.push(format!("RELR slot 0x{offset:X} is not in the file")),
                }
            }
        }
        if sh.sh_flags & u64::from(SHF_ALLOC) == 0 || sh.sh_type == SHT_NOBITS || sh.sh_size == 0 {
            continue;
        }
        if sh.sh_flags & u64::from(SHF_EXECINSTR) != 0 {
            if in_exec(sh.sh_addr) {
                code.push((sh.sh_addr, sh.sh_addr.saturating_add(sh.sh_size)));
            }
        } else {
            let bytes = file_range(file, sh.sh_offset, sh.sh_size)?.to_vec();
            data.push((sh.sh_addr, bytes));
        }
    }
    if code.is_empty() {
        code = exec
            .iter()
            .map(|(base, bytes)| (*base, base + bytes.len() as u64))
            .collect();
        data = loads
            .iter()
            .filter(|(_, flags, _)| flags & PF_X == 0)
            .map(|(base, _, bytes)| (*base, bytes.clone()))
            .collect();
    }
    code.sort_unstable();

    let mut seeds = BTreeSet::from([elf.entry]);
    for sym in elf.syms.iter().chain(elf.dynsyms.iter()) {
        if sym.is_function() && sym.st_value != 0 {
            seeds.insert(sym.st_value);
        }
    }

    let mut imports = Vec::new();
    let relocs = elf
        .dynrelas
        .iter()
        .chain(elf.dynrels.iter())
        .chain(elf.pltrelocs.iter());
    for reloc in relocs {
        let addend = reloc.r_addend.unwrap_or(0) as u64;
        match reloc.r_type {
            R_X86_64_RELATIVE => relative.push((reloc.r_offset, addend)),
            R_X86_64_64 | R_X86_64_GLOB_DAT | R_X86_64_JUMP_SLOT | R_X86_64_COPY => {
                let sym = elf
                    .dynsyms
                    .get(reloc.r_sym)
                    .context("relocation refers to a missing dynamic symbol")?;
                let name = elf.dynstrtab.get_at(sym.st_name).unwrap_or("").to_string();
                let is_copy = reloc.r_type == R_X86_64_COPY;
                if sym.st_shndx != 0 && !is_copy {
                    relative.push((reloc.r_offset, sym.st_value.wrapping_add(addend)));
                } else if !NULL_WEAK.contains(&name.as_str()) {
                    let is_object = is_copy || sym.st_type() == STT_OBJECT;
                    imports.push((reloc.r_offset, name, is_object));
                }
            }
            R_X86_64_IRELATIVE => warnings.push(format!(
                "IRELATIVE (ifunc) relocation at 0x{:X} is not applied; link dynamically",
                reloc.r_offset
            )),
            other => warnings.push(format!(
                "relocation type {other} at 0x{:X} is not applied",
                reloc.r_offset
            )),
        }
    }
    imports.sort();
    imports.dedup();
    relative.sort_unstable();
    relative.dedup();
    seeds.extend(relative.iter().map(|&(_, addend)| addend));

    Ok(Image {
        code,
        data,
        seeds: seeds.into_iter().filter(|&a| in_exec(a)).collect(),
        meta: ImageMeta {
            load_bias,
            entry: elf.entry,
            imports,
            relative_relocs: relative,
            tls_image,
            tls_mem_size,
            tls_align,
        },
        exec,
        warnings,
    })
}
