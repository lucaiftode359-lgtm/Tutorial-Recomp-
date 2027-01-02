//! Execution engine for lifted x86-64 code.
#![forbid(unsafe_code)]

#[cfg(feature = "lifted")]
pub mod generated;
#[cfg(not(feature = "lifted"))]
#[path = "stub.rs"]
pub mod generated;
pub mod ops;
pub mod simd;

use anyhow::{bail, Context, Result};
use tutorial_core::shims::ShimRegistry;
use tutorial_core::{CpuContext, Perms, VirtualMemory};

pub const HOST_TRAP_BASE: u64 = 0x0000_7FFF_F000_0000;
pub const HOST_TRAP_STRIDE: u64 = 16;
pub use tutorial_core::shims::{HALT_ADDR, IMPORT_NID_BASE, SYSCALL_NID};
pub const BLOCK_BUDGET: u32 = 200_000;
pub const TLS_MAP_BASE: u64 = 0x0000_7FFF_E000_0000;
const TLS_CANARY: u64 = 0x5AFE_C0DE_0BAD_F000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    Continue,
    /// The guest called `tutorial_present`; the host should show the frame before resuming.
    Presented,
    Halted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Next,
    Halt,
    Syscall,
}

#[derive(Debug, Clone, Copy)]
pub struct Import {
    pub slot: u64,
    pub name: &'static str,
    pub is_object: bool,
}

pub fn import_name(nid: u32) -> Option<&'static str> {
    let index = usize::try_from(nid.checked_sub(IMPORT_NID_BASE)?).ok()?;
    generated::IMPORTS.get(index).map(|import| import.name)
}

pub fn link_image(cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<()> {
    let bias = generated::LOAD_BIAS;
    for &(offset, addend) in generated::RELATIVE_RELOCS {
        let value = bias.wrapping_add(addend);
        mem.poke(bias.wrapping_add(offset), &value.to_le_bytes())
            .context("applying a relative relocation")?;
    }
    for (index, import) in generated::IMPORTS.iter().enumerate() {
        if import.is_object {
            continue;
        }
        let stride_offset = (index as u64)
            .checked_mul(HOST_TRAP_STRIDE)
            .context("import trap offset overflow")?;
        let trap = HOST_TRAP_BASE
            .checked_add(stride_offset)
            .context("import trap address overflow")?;
        mem.poke(bias.wrapping_add(import.slot), &trap.to_le_bytes())
            .with_context(|| format!("binding import '{}'", import.name))?;
    }
    if cpu.fs_base == 0 {
        setup_tls(cpu, mem)?;
    }
    Ok(())
}

fn setup_tls(cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<()> {
    let align = generated::TLS_ALIGN.max(16);
    let block = generated::TLS_MEM_SIZE
        .max(generated::TLS_IMAGE.len() as u64)
        .next_multiple_of(align);
    let below = block.next_multiple_of(0x1000);
    let size = below + 0x1000;
    if !mem.regions().iter().any(|r| r.base == TLS_MAP_BASE) {
        mem.map("tls", TLS_MAP_BASE, usize::try_from(size)?, Perms::RW)?;
    }
    let thread_pointer = TLS_MAP_BASE + below;
    let tls_start = thread_pointer
        .checked_sub(block)
        .context("TLS block underflow")?;
    if !generated::TLS_IMAGE.is_empty() {
        mem.write(tls_start, generated::TLS_IMAGE)?;
    }
    mem.write_u64(thread_pointer, thread_pointer)?;
    mem.write_u64(thread_pointer + 0x28, TLS_CANARY)?;
    cpu.fs_base = thread_pointer;
    Ok(())
}

fn import_index(rip: u64) -> Option<usize> {
    let offset = rip.checked_sub(HOST_TRAP_BASE)?;
    let index = usize::try_from(offset / HOST_TRAP_STRIDE).ok()?;
    (offset % HOST_TRAP_STRIDE == 0 && index < generated::IMPORTS.len()).then_some(index)
}

pub fn step(
    cpu: &mut CpuContext,
    mem: &mut VirtualMemory,
    shims: &mut ShimRegistry,
) -> Result<StepOutcome> {
    if !generated::LIFTED {
        return Ok(StepOutcome::Continue);
    }
    let bias = generated::LOAD_BIAS;
    if cpu.fs_base == 0 && cpu.rip == bias.wrapping_add(generated::ENTRY) {
        link_image(cpu, mem)?;
        ops::push(cpu, mem, HALT_ADDR)?;
    }

    for _ in 0..BLOCK_BUDGET {
        let rip = cpu.rip;
        if rip == HALT_ADDR {
            return Ok(StepOutcome::Halted);
        }
        if let Some(index) = import_index(rip) {
            let nid = IMPORT_NID_BASE + index as u32;
            shims.dispatch(nid, cpu, mem)?;
            if cpu.rip == rip {
                cpu.rip = ops::pop(cpu, mem)?;
            }
            if import_name(nid) == Some("tutorial_present") {
                return Ok(StepOutcome::Presented);
            }
            continue;
        }
        let exit = match rip.checked_sub(bias) {
            Some(vaddr) => generated::dispatch(vaddr, cpu, mem)
                .with_context(|| format!("guest fault in block 0x{rip:016X}"))?,
            None => None,
        };
        match exit {
            Some(Exit::Next) => {}
            Some(Exit::Halt) => {
                cpu.rip = HALT_ADDR;
                return Ok(StepOutcome::Halted);
            }
            Some(Exit::Syscall) => shims.dispatch(SYSCALL_NID, cpu, mem)?,
            None => bail!(
                "no lifted block at 0x{rip:016X} (load bias 0x{bias:X}); \
                 re-lift with --every-instruction if this is an indirect branch target"
            ),
        }
    }
    Ok(StepOutcome::Continue)
}