use anyhow::{bail, Context, Result};
use goblin::elf::header::{EM_X86_64, ET_DYN, ET_EXEC};
use goblin::elf::program_header::{PF_W, PF_X, PT_LOAD};
use goblin::elf::Elf;

use crate::memory::{Perms, VirtualMemory};

pub const PKG_MAGIC: [u8; 4] = [0x7F, b'C', b'N', b'T'];
pub const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
pub const EBOOT_ENTRY_ID: u32 = 0x1000;
const PKG_ENTRY_SIZE: usize = 0x20;
const PAGE_SIZE: usize = 0x1000;
// PS4 executable types, accepted by the lifter as well.
const ET_SCE_EXEC: u16 = 0xFE00;
const ET_SCE_RELEXEC: u16 = 0xFE08;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PkgEntry {
    pub id: u32,
    pub offset: usize,
    pub size: usize,
}

pub struct PkgArchive<'a> {
    data: &'a [u8],
    entries: Vec<PkgEntry>,
}

impl<'a> PkgArchive<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        if data.get(0..4) != Some(&PKG_MAGIC[..]) {
            bail!("not a PKG archive (missing magic)");
        }

        let be32 = |off: usize| -> Result<u32> {
            let bytes = data.get(off..off + 4).context("PKG header or table truncated")?;
            let arr: [u8; 4] = bytes.try_into()?;
            Ok(u32::from_be_bytes(arr))
        };

        let entry_count = be32(0x10)? as usize;
        let table_offset = be32(0x18)? as usize;

        let mut entries = Vec::with_capacity(entry_count);
        for i in 0..entry_count {
            let base = table_offset + i * PKG_ENTRY_SIZE;
            entries.push(PkgEntry {
                id: be32(base)?,
                offset: be32(base + 0x10)? as usize,
                size: be32(base + 0x14)? as usize,
            });
        }

        Ok(Self { data, entries })
    }

    pub fn entries(&self) -> &[PkgEntry] {
        &self.entries
    }

    pub fn find(&self, id: u32) -> Option<PkgEntry> {
        self.entries.iter().copied().find(|e| e.id == id)
    }

    pub fn entry_data(&self, entry: PkgEntry) -> Result<&'a [u8]> {
        let data: &'a [u8] = self.data;
        data.get(entry.offset..entry.offset + entry.size)
            .context("PKG entry points outside the file")
    }

    pub fn eboot(&self) -> Result<&'a [u8]> {
        let entry = self
            .find(EBOOT_ENTRY_ID)
            .with_context(|| format!("no eboot entry (id 0x{EBOOT_ENTRY_ID:04X}) in PKG"))?;
        self.entry_data(entry)
    }
}

#[derive(Debug, Clone)]
pub struct LoadedImage {
    pub entry: u64,
    pub segments: Vec<(u64, usize)>,
}

/// Maps the PT_LOAD segments of an x86-64 ELF into guest memory at `base`.
pub fn load_elf(elf_bytes: &[u8], mem: &mut VirtualMemory, base: u64) -> Result<LoadedImage> {
    let elf = Elf::parse(elf_bytes).context("goblin failed to parse ELF")?;
    if !elf.is_64 {
        bail!("only 64-bit ELF images are supported");
    }
    if elf.header.e_machine != EM_X86_64 {
        bail!("ELF machine type is not x86-64");
    }

    // Position-independent images are placed at `base`; non-PIE images keep their link addresses.
    let bias = match elf.header.e_type {
        ET_DYN | ET_SCE_RELEXEC => base,
        ET_EXEC | ET_SCE_EXEC => 0,
        other => bail!("ELF type {other} is not an executable or shared object"),
    };

    let mut segments = Vec::new();
    for ph in elf.program_headers.iter().filter(|ph| ph.p_type == PT_LOAD) {
        if ph.p_memsz == 0 {
            continue;
        }
        let vaddr = bias
            .checked_add(ph.p_vaddr)
            .context("segment address overflows")?;
        let memsz = ph.p_memsz as usize;
        let filesz = ph.p_filesz as usize;
        let start = ph.p_offset as usize;
        let file_bytes = elf_bytes
            .get(start..start + filesz)
            .context("segment data lies outside the ELF file")?;

        let mapped = memsz.next_multiple_of(PAGE_SIZE);
        let perms = Perms {
            read: true,
            write: ph.p_flags & PF_W != 0,
            exec: ph.p_flags & PF_X != 0,
        };
        mem.map(format!("elf:{vaddr:#x}"), vaddr, mapped, perms)?;
        mem.poke(vaddr, file_bytes)?;
        segments.push((vaddr, mapped));
    }

    Ok(LoadedImage {
        entry: bias + elf.entry,
        segments,
    })
}