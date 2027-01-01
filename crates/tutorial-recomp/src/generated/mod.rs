//! Placeholder. `tutorial-cli` overwrites this file and adds `blocks_NNN.rs` next to it.
use anyhow::Result;
use tutorial_core::{CpuContext, VirtualMemory};

use crate::{Exit, Import};

pub const LIFTED: bool = false;
pub const LOAD_BIAS: u64 = 0;
pub const ENTRY: u64 = 0;
pub const TLS_MEM_SIZE: u64 = 0;
pub const TLS_ALIGN: u64 = 1;
pub static TLS_IMAGE: &[u8] = &[];
pub static IMPORTS: &[Import] = &[];
pub static RELATIVE_RELOCS: &[(u64, u64)] = &[];

pub fn dispatch(
    _vaddr: u64,
    _cpu: &mut CpuContext,
    _mem: &mut VirtualMemory,
) -> Result<Option<Exit>> {
    Ok(None)
}
