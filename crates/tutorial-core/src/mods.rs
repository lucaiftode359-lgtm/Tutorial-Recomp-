use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use wasmi::{Caller, Engine, Extern, Instance, Linker, Module, Store};

use crate::memory::VirtualMemory;

#[derive(Default)]
struct HostState {
    mem: VirtualMemory,
    log: Vec<String>,
}

/// A WASM gameplay mod. Exports `on_init` and/or `on_tick` (no parameters, no results).
/// Imports from module `env`: `mem_read_u32(u64) -> u32`, `mem_write_u32(u64, u32)`,
/// `log(ptr: u32, len: u32)` reading UTF-8 from the mod's exported `memory`.
pub struct WasmMod {
    pub name: String,
    store: Store<HostState>,
    instance: Instance,
}

impl WasmMod {
    pub fn load(engine: &Engine, name: impl Into<String>, wasm: &[u8]) -> Result<Self> {
        let module = Module::new(engine, wasm).context("invalid WASM module")?;
        let mut store = Store::new(engine, HostState::default());
        let mut linker = Linker::<HostState>::new(engine);
        link_host(&mut linker)?;
        let instance = linker
            .instantiate(&mut store, &module)?
            .start(&mut store)?;
        Ok(Self {
            name: name.into(),
            store,
            instance,
        })
    }

    pub fn init(&mut self, mem: &mut VirtualMemory) -> Result<()> {
        self.invoke(mem, "on_init")
    }

    pub fn tick(&mut self, mem: &mut VirtualMemory) -> Result<()> {
        self.invoke(mem, "on_tick")
    }

    fn invoke(&mut self, mem: &mut VirtualMemory, export: &str) -> Result<()> {
        std::mem::swap(&mut self.store.data_mut().mem, mem);
        let result = self.call_export(export);
        std::mem::swap(&mut self.store.data_mut().mem, mem);
        for line in self.store.data_mut().log.drain(..) {
            eprintln!("[mod {}] {line}", self.name);
        }
        result
    }

    fn call_export(&mut self, export: &str) -> Result<()> {
        if let Ok(func) = self.instance.get_typed_func::<(), ()>(&self.store, export) {
            func.call(&mut self.store, ())?;
        }
        Ok(())
    }
}

fn link_host(linker: &mut Linker<HostState>) -> Result<()> {
    linker.func_wrap(
        "env",
        "mem_read_u32",
        |caller: Caller<'_, HostState>, addr: u64| -> u32 {
            caller.data().mem.read_u32(addr).unwrap_or(0)
        },
    )?;

    linker.func_wrap(
        "env",
        "mem_write_u32",
        |mut caller: Caller<'_, HostState>, addr: u64, value: u32| {
            let _ = caller.data_mut().mem.write_u32(addr, value);
        },
    )?;

    linker.func_wrap(
        "env",
        "log",
        |mut caller: Caller<'_, HostState>, ptr: u32, len: u32| {
            let Some(memory) = caller.get_export("memory").and_then(Extern::into_memory) else {
                return;
            };
            let mut buf = vec![0u8; len as usize];
            if memory.read(&caller, ptr as usize, &mut buf).is_ok() {
                let text = String::from_utf8_lossy(&buf).into_owned();
                caller.data_mut().log.push(text);
            }
        },
    )?;

    Ok(())
}

/// Loads and ticks the mods the user has enabled in the in-game mod list.
pub struct ModManager {
    engine: Engine,
    mods: Vec<WasmMod>,
}

impl Default for ModManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ModManager {
    pub fn new() -> Self {
        Self {
            engine: Engine::default(),
            mods: Vec::new(),
        }
    }

    /// Lists every `.wasm` mod available in `dir`, for display in the mod list.
    pub fn available(dir: &Path) -> Result<Vec<String>> {
        let mut names = Vec::new();
        if !dir.exists() {
            return Ok(names);
        }
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("wasm") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn load_enabled(&mut self, dir: &Path, enabled: &[String], mem: &mut VirtualMemory) -> Result<()> {
        for name in enabled {
            let path = dir.join(format!("{name}.wasm"));
            let bytes = fs::read(&path)
                .with_context(|| format!("cannot read mod {}", path.display()))?;
            let mut module = WasmMod::load(&self.engine, name.clone(), &bytes)?;
            module.init(mem)?;
            self.mods.push(module);
        }
        Ok(())
    }

    pub fn tick_all(&mut self, mem: &mut VirtualMemory) -> Result<()> {
        for module in &mut self.mods {
            module.tick(mem)?;
        }
        Ok(())
    }

    pub fn loaded_names(&self) -> Vec<&str> {
        self.mods.iter().map(|m| m.name.as_str()).collect()
    }
}

/// Layered asset override filesystem for Java-format resource packs.
/// Later mounts override earlier ones. Only paths under `assets/` are kept.
#[derive(Default)]
pub struct ResourceVfs {
    files: HashMap<String, Vec<u8>>,
}

impl ResourceVfs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mount_folder(&mut self, root: &Path) -> Result<()> {
        let mut paths = Vec::new();
        collect_files(root, &mut paths)?;
        for path in paths {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            let Some(key) = normalize_asset_key(&rel) else {
                continue;
            };
            let bytes = fs::read(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            self.files.insert(key, bytes);
        }
        Ok(())
    }

    pub fn mount_zip(&mut self, zip_bytes: &[u8]) -> Result<()> {
        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))
            .context("resource pack is not a valid zip archive")?;
        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            if file.is_dir() {
                continue;
            }
            let name = file.name().replace('\\', "/");
            let Some(key) = normalize_asset_key(&name) else {
                continue;
            };
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)?;
            self.files.insert(key, buf);
        }
        Ok(())
    }

    pub fn get(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(Vec::as_slice)
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

fn normalize_asset_key(path: &str) -> Option<String> {
    if path.starts_with("assets/") {
        Some(path.to_string())
    } else {
        path.find("/assets/").map(|pos| path[pos + 1..].to_string())
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}
