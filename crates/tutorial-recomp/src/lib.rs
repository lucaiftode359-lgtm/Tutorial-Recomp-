//! Execution engine for lifted x86-64 code.
//!
//! `tutorial-cli` writes one Rust function per basic block into `src/generated/`. This crate
//! provides the instruction semantics those functions call and the dispatch loop around them.
#![forbid(unsafe_code)]

pub mod generated;
pub mod ops;
pub mod simd;

use anyhow::{bail, Context, Result};
use tutorial_core::shims::ShimRegistry;
use tutorial_core::{CpuContext, Perms, VirtualMemory};

/// GOT slots of imported functions receive `HOST_TRAP_BASE + index * HOST_TRAP_STRIDE`.
pub const HOST_TRAP_BASE: u64 = 0x0000_7FFF_F000_0000;
pub const HOST_TRAP_STRIDE: u64 = 16;
pub use tutorial_core::shims::{HALT_ADDR, IMPORT_NID_BASE, SYSCALL_NID};
/// Upper bound on basic blocks per `step`, so the host frame loop stays responsive.
pub const BLOCK_BUDGET: u32 = 200_000;
/// Base of the initial thread's TLS mapping, created when `fs_base` is still zero.
pub const TLS_MAP_BASE: u64 = 0x0000_7FFF_E000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    Continue,
    Halted,
}

/// How a lifted block handed control back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Next,
    Halt,
    Syscall,
}

/// An undefined dynamic symbol and the guest slot (virtual address) that refers to it.
#[derive(Debug, Clone, Copy)]
pub struct Import {
    pub slot: u64,
    pub name: &'static str,
    /// Data imports (`stdout`, `environ`, ...) need host-provided storage, not a trap address.
    pub is_object: bool,
}

/// Name of the import behind a shim NID, for use by name-based resolvers.
pub fn import_name(nid: u32) -> Option<&'static str> {
    let index = nid.checked_sub(IMPORT_NID_BASE)? as usize;
    generated::IMPORTS.get(index).map(|import| import.name)
}

/// Applies relative relocations, binds function imports and sets up the initial thread's TLS
/// (which also sets `fs_base`). Call once, before the first instruction runs.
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
        let trap = HOST_TRAP_BASE + index as u64 * HOST_TRAP_STRIDE;
        mem.poke(bias.wrapping_add(import.slot), &trap.to_le_bytes())
            .with_context(|| format!("binding import '{}'", import.name))?;
    }
    if cpu.fs_base == 0 {
        setup_tls(cpu, mem)?;
    }
    Ok(())
}

/// x86-64 TLS (variant II): the static block sits directly below the thread pointer.
fn setup_tls(cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<()> {
    let align = generated::TLS_ALIGN.max(16);
    let block = generated::TLS_MEM_SIZE.next_multiple_of(align);
    let below = block.next_multiple_of(0x1000);
    let size = below + 0x1000;
    if !mem.regions().iter().any(|r| r.base == TLS_MAP_BASE) {
        mem.map("tls", TLS_MAP_BASE, size as usize, Perms::RW)?;
    }
    let thread_pointer = TLS_MAP_BASE + below;
    mem.write(thread_pointer - block, generated::TLS_IMAGE)?;
    mem.write_u64(thread_pointer, thread_pointer)?;
    mem.write_u64(thread_pointer + 0x28, 0x5AFE_C0DE_0BAD_F000)?;
    cpu.fs_base = thread_pointer;
    Ok(())
}

fn import_index(rip: u64) -> Option<usize> {
    let offset = rip.checked_sub(HOST_TRAP_BASE)?;
    let index = usize::try_from(offset / HOST_TRAP_STRIDE).ok()?;
    (offset % HOST_TRAP_STRIDE == 0 && index < generated::IMPORTS.len()).then_some(index)
}

/// Runs lifted guest code until it halts or `BLOCK_BUDGET` blocks have executed.
///
/// Before the lifter has run this does nothing and returns `Continue`.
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
        // Returning from the entry function reaches HALT_ADDR and ends the guest.
        ops::push(cpu, mem, HALT_ADDR)?;
    }

    for _ in 0..BLOCK_BUDGET {
        let rip = cpu.rip;
        if rip == HALT_ADDR {
            return Ok(StepOutcome::Halted);
        }
        if let Some(index) = import_index(rip) {
            shims.dispatch(IMPORT_NID_BASE + index as u32, cpu, mem)?;
            // A shim that leaves `rip` alone returns to its caller. One that changes it has
            // transferred control itself (guest callback, thread start, exit).
            if cpu.rip == rip {
                cpu.rip = ops::pop(cpu, mem)?;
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
