//! Compiled when the `lifted` feature is off. Must mirror the items `tutorial-cli` emits.
use crate::{Exit, Import};
use anyhow::Result;
use tutorial_core::{CpuContext, VirtualMemory};

pub type BlockFn = fn(u64, &mut CpuContext, &mut VirtualMemory) -> Result<Option<Exit>>;

pub struct BlockRange {
    pub start: u64,
    pub end: u64,
    pub func: BlockFn,
}

pub static BLOCKS: &[BlockRange] = &[];
pub static IMPORTS: &[Import] = &[];
pub static RELATIVE_RELOCS: &[(u64, u64)] = &[];
pub static TLS_IMAGE: &[u8] = &[];

pub const LIFTED: bool = false;
pub const LOAD_BIAS: u64 = 0;
pub const ENTRY: u64 = 0;
pub const TLS_ALIGN: u64 = 16;
pub const TLS_MEM_SIZE: u64 = 0;

pub fn dispatch(
    vaddr: u64,
    cpu: &mut CpuContext,
    mem: &mut VirtualMemory,
) -> Result<Option<Exit>> {
    let idx = BLOCKS.binary_search_by(|r| {
        if vaddr < r.start {
            std::cmp::Ordering::Greater
        } else if vaddr >= r.end {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    });
    match idx {
        Ok(i) => (BLOCKS[i].func)(vaddr, cpu, mem),
        Err(_) => Ok(None),
    }
}