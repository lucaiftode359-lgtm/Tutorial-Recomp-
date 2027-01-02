use anyhow::{bail, Result};

use crate::cpu::CpuContext;
use crate::memory::VirtualMemory;

/// Educational NID values used by the sample shim.
pub const NID_LOG_WRITE: u32 = 0x0001;
/// Imports are dispatched as `IMPORT_NID_BASE + index` into the table given to `bind_imports`.
pub const IMPORT_NID_BASE: u32 = 0x8000_0000;
/// The `syscall` instruction is dispatched with this NID; the number is in `rax`.
pub const SYSCALL_NID: u32 = 0x7FFF_FFFF;
/// A `rip` equal to this value means the guest has finished.
pub const HALT_ADDR: u64 = 0;

/// A group of host-implemented functions that stand in for guest system library calls.
pub trait HleModule {
    fn module_name(&self) -> &'static str;

    /// Handles a raw NID (syscalls and the sample log shim). Returns `Ok(true)` when handled.
    fn call(&mut self, nid: u32, cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<bool> {
        let _ = (nid, cpu, mem);
        Ok(false)
    }

    /// Handles an imported symbol by name. Returns `Ok(true)` when this module provides it.
    fn call_import(
        &mut self,
        name: &str,
        cpu: &mut CpuContext,
        mem: &mut VirtualMemory,
    ) -> Result<bool> {
        let _ = (name, cpu, mem);
        Ok(false)
    }
}

/// Backend-agnostic file access that the runtime implements per platform.
pub trait FileSystemShim {
    fn open(&mut self, path: &str) -> Result<i32>;
    fn read(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize>;
    fn close(&mut self, fd: i32) -> Result<()>;
}

/// Backend-agnostic presentation hook implemented by the runtime's renderer.
pub trait GraphicsShim {
    fn set_resolution(&mut self, width: u32, height: u32) -> Result<()>;
    fn present(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<()>;
}

#[derive(Default)]
pub struct ShimRegistry {
    modules: Vec<Box<dyn HleModule>>,
    import_names: Vec<&'static str>,
}

impl ShimRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, module: Box<dyn HleModule>) {
        self.modules.push(module);
    }

    /// Sets the names behind `IMPORT_NID_BASE + index`, in the lifter's import order.
    pub fn bind_imports(&mut self, names: Vec<&'static str>) {
        self.import_names = names;
    }

    /// Runs the first module that handles the call. An unprovided symbol is an error, not a
    /// silent zero return, so missing functionality is visible.
    pub fn dispatch(&mut self, nid: u32, cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<()> {
        let import = nid
            .checked_sub(IMPORT_NID_BASE)
            .and_then(|i| self.import_names.get(i as usize).copied());
        for module in self.modules.iter_mut() {
            let handled = match import {
                Some(name) => module.call_import(name, cpu, mem)?,
                None => module.call(nid, cpu, mem)?,
            };
            if handled {
                return Ok(());
            }
        }
        match import {
            Some(name) => bail!("unresolved import '{name}' called at rip 0x{:016X}", cpu.rip),
            None => bail!("unhandled system call 0x{nid:08X} at rip 0x{:016X}", cpu.rip),
        }
    }
}

/// Sample module: forwards a guest string to the host log.
pub struct LogShim;

impl HleModule for LogShim {
    fn module_name(&self) -> &'static str {
        "tutorial_log"
    }

    fn call(&mut self, nid: u32, cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<bool> {
        match nid {
            NID_LOG_WRITE => {
                let ptr = cpu.arg(0);
                let len = (cpu.arg(1) as usize).min(4096);
                let bytes = mem.read(ptr, len)?;
                let text = String::from_utf8_lossy(bytes);
                eprintln!("[guest] {text}");
                cpu.set_return(len as u64);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// Last-resort module: logs each unimplemented import once, then fails the call explicitly.
/// Register it after every real module, so it only sees symbols that nobody provides.
#[derive(Default)]
pub struct UnimplementedLog {
    reported: std::collections::HashSet<String>,
}

impl HleModule for UnimplementedLog {
    fn module_name(&self) -> &'static str {
        "unimplemented"
    }

    fn call_import(
        &mut self,
        name: &str,
        cpu: &mut CpuContext,
        _mem: &mut VirtualMemory,
    ) -> Result<bool> {
        if self.reported.insert(name.to_owned()) {
            eprintln!(
                "[shim] unimplemented import '{name}' called at rip 0x{:016X}",
                cpu.rip
            );
        }
        bail!("import '{name}' is not implemented yet")
    }
}