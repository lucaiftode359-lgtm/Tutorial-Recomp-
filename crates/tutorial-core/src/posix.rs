//! POSIX/BSD-style libc shims: heap, memory and string primitives, file descriptors over the
//! resource VFS, clocks, process exit, and a single-threaded pthread model.
//!
//! Model limits: one guest thread (`pthread_create` fails with `EAGAIN`); `atexit` handlers
//! and `.init_array`/`.fini_array` functions are not run; `nanosleep` is capped at one second.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};

use crate::cpu::{CpuContext, Gpr};
use crate::memory::VirtualMemory;
use crate::mods::ResourceVfs;
use crate::shims::{HleModule, HALT_ADDR, SYSCALL_NID};

/// Guest heap region; the runtime maps `HEAP_SIZE` bytes here before running code.
pub const HEAP_BASE: u64 = 0x0000_0000_6000_0000;
pub const HEAP_SIZE: usize = 16 << 20;

const FIRST_FD: u64 = 3;
const ERR: u64 = u64::MAX;
const EIO: u64 = 5;
const EBADF: u64 = 9;
const EAGAIN: u64 = 11;
const ENOMEM: u64 = 12;
const EACCES: u64 = 13;
const EINVAL: u64 = 22;
const ENOENT: u64 = 2;
const EDEADLK: u64 = 35;
const MAX_PATH: usize = 4096;
const MAX_IO: usize = 16 << 20;

/// First-fit allocator over the heap region, with block reuse through a free list.
struct Heap {
    next: u64,
    end: u64,
    live: HashMap<u64, usize>,
    free: Vec<(u64, usize)>,
}

impl Heap {
    fn new(base: u64, size: usize) -> Self {
        Self {
            next: base,
            end: base + size as u64,
            live: HashMap::new(),
            free: Vec::new(),
        }
    }

    fn alloc(&mut self, requested: usize) -> Option<u64> {
        let size = requested.max(16).checked_next_multiple_of(16)?;
        if let Some(i) = self.free.iter().position(|&(_, s)| s >= size) {
            let (addr, block) = self.free.swap_remove(i);
            self.live.insert(addr, block);
            return Some(addr);
        }
        let addr = self.next;
        let end = addr.checked_add(size as u64)?;
        if end > self.end {
            return None;
        }
        self.next = end;
        self.live.insert(addr, size);
        Some(addr)
    }

    /// Returns false for pointers this heap did not hand out (ignored by `free`).
    fn release(&mut self, addr: u64) -> bool {
        match self.live.remove(&addr) {
            Some(size) => {
                self.free.push((addr, size));
                true
            }
            None => false,
        }
    }

    fn size_of(&self, addr: u64) -> Option<usize> {
        self.live.get(&addr).copied()
    }
}

struct OpenFile {
    data: Vec<u8>,
    pos: usize,
}

pub struct PosixModule {
    vfs: Arc<ResourceVfs>,
    heap: Heap,
    files: Vec<Option<OpenFile>>,
    start: Instant,
    errno: u64,
    /// Set by `exit`, `_exit` and `abort`.
    pub exit_code: Option<i32>,
}

impl PosixModule {
    pub fn new(vfs: Arc<ResourceVfs>) -> Self {
        Self {
            vfs,
            heap: Heap::new(HEAP_BASE, HEAP_SIZE),
            files: Vec::new(),
            start: Instant::now(),
            errno: 0,
            exit_code: None,
        }
    }

    pub fn errno(&self) -> u64 {
        self.errno
    }

    fn fail(&mut self, errno: u64) -> u64 {
        self.errno = errno;
        ERR
    }

    fn allocate(&mut self, size: usize) -> u64 {
        match self.heap.alloc(size) {
            Some(p) => p,
            None => {
                self.errno = ENOMEM;
                0
            }
        }
    }

    fn reallocate(&mut self, ptr: u64, size: usize, mem: &mut VirtualMemory) -> Result<u64> {
        if ptr == 0 {
            return Ok(self.allocate(size));
        }
        let Some(old) = self.heap.size_of(ptr) else {
            self.errno = EINVAL;
            return Ok(0);
        };
        if size == 0 {
            self.heap.release(ptr);
            return Ok(0);
        }
        let fresh = self.allocate(size);
        if fresh == 0 {
            return Ok(0);
        }
        let data = mem.read(ptr, old.min(size))?.to_vec();
        mem.write(fresh, &data)?;
        self.heap.release(ptr);
        Ok(fresh)
    }

    fn index(&self, fd: u64) -> Option<usize> {
        let i = usize::try_from(fd.checked_sub(FIRST_FD)?).ok()?;
        matches!(self.files.get(i), Some(Some(_))).then_some(i)
    }

    fn file_mut(&mut self, fd: u64) -> Option<&mut OpenFile> {
        let i = self.index(fd)?;
        self.files[i].as_mut()
    }

    fn open(&mut self, path_ptr: u64, flags: u64, mem: &VirtualMemory) -> Result<u64> {
        let raw = read_cstr(mem, path_ptr)?;
        // Read-only: any access mode other than O_RDONLY, or O_CREAT/O_TRUNC, is refused.
        if flags & 3 != 0 || flags & 0o1100 != 0 {
            return Ok(self.fail(EACCES));
        }
        let path = raw.trim_start_matches("./").trim_start_matches('/');
        let Some(data) = self.vfs.get(path).map(<[u8]>::to_vec) else {
            return Ok(self.fail(ENOENT));
        };
        let file = Some(OpenFile { data, pos: 0 });
        let slot = match self.files.iter().position(Option::is_none) {
            Some(i) => {
                self.files[i] = file;
                i
            }
            None => {
                self.files.push(file);
                self.files.len() - 1
            }
        };
        Ok(FIRST_FD + slot as u64)
    }

    fn read_fd(&mut self, fd: u64, ptr: u64, len: usize, mem: &mut VirtualMemory) -> Result<u64> {
        if fd == 0 {
            return Ok(0);
        }
        let (start, count) = match self.file_mut(fd) {
            Some(file) => {
                let start = file.pos.min(file.data.len());
                let count = len.min(MAX_IO).min(file.data.len() - start);
                file.pos = start + count;
                (start, count)
            }
            None => return Ok(self.fail(EBADF)),
        };
        let data = self.files[self.index(fd).unwrap_or(0)]
            .as_ref()
            .map(|f| f.data[start..start + count].to_vec())
            .unwrap_or_default();
        mem.write(ptr, &data)?;
        Ok(count as u64)
    }

    fn write_fd(&mut self, fd: u64, ptr: u64, len: usize, mem: &VirtualMemory) -> Result<u64> {
        if fd != 1 && fd != 2 {
            return Ok(self.fail(EBADF));
        }
        let bytes = mem.read(ptr, len.min(MAX_IO))?;
        Ok(if self.emit(fd, bytes) {
            bytes.len() as u64
        } else {
            self.fail(EIO)
        })
    }

    fn emit(&self, fd: u64, bytes: &[u8]) -> bool {
        if fd == 2 {
            std::io::stderr().write_all(bytes).is_ok()
        } else {
            let mut out = std::io::stdout();
            out.write_all(bytes).and_then(|()| out.flush()).is_ok()
        }
    }

    fn close_fd(&mut self, fd: u64) -> u64 {
        match self.index(fd) {
            Some(i) => {
                self.files[i] = None;
                0
            }
            None => self.fail(EBADF),
        }
    }

    fn seek(&mut self, fd: u64, offset: i64, whence: u64) -> u64 {
        let (pos, len) = match self.file_mut(fd) {
            Some(f) => (f.pos as i64, f.data.len() as i64),
            None => return self.fail(EBADF),
        };
        let base = match whence {
            0 => 0,
            1 => pos,
            2 => len,
            _ => return self.fail(EINVAL),
        };
        match base.checked_add(offset) {
            Some(p) if p >= 0 => {
                if let Some(f) = self.file_mut(fd) {
                    f.pos = p as usize;
                }
                p as u64
            }
            _ => self.fail(EINVAL),
        }
    }

    fn exit(&mut self, code: i32, cpu: &mut CpuContext) {
        self.exit_code = Some(code);
        cpu.rip = HALT_ADDR;
    }
}

fn read_cstr(mem: &VirtualMemory, ptr: u64) -> Result<String> {
    let mut bytes = Vec::new();
    for i in 0..MAX_PATH as u64 {
        let byte = mem.read(ptr.wrapping_add(i), 1)?[0];
        if byte == 0 {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        bytes.push(byte);
    }
    bail!("unterminated string at 0x{ptr:016X}")
}

fn cstr_len(mem: &VirtualMemory, ptr: u64) -> Result<u64> {
    let mut len = 0u64;
    while mem.read(ptr.wrapping_add(len), 1)?[0] != 0 {
        len += 1;
        if len as usize > MAX_IO {
            bail!("unterminated string at 0x{ptr:016X}");
        }
    }
    Ok(len)
}

fn checked_len(len: u64) -> Result<usize> {
    match usize::try_from(len) {
        Ok(n) if n <= MAX_IO => Ok(n),
        _ => bail!("length {len} is too large"),
    }
}

fn compare(mem: &VirtualMemory, a: u64, b: u64, limit: u64, stop_at_nul: bool) -> Result<u64> {
    for i in 0..limit {
        let x = mem.read(a.wrapping_add(i), 1)?[0];
        let y = mem.read(b.wrapping_add(i), 1)?[0];
        if x != y {
            return Ok((i32::from(x) - i32::from(y)) as i64 as u64);
        }
        if stop_at_nul && x == 0 {
            break;
        }
    }
    Ok(0)
}

impl HleModule for PosixModule {
    fn module_name(&self) -> &'static str {
        "tutorial_posix"
    }

    /// Linux syscall numbers for the few calls handled here.
    fn call(&mut self, nid: u32, cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<bool> {
        if nid != SYSCALL_NID {
            return Ok(false);
        }
        let number = cpu.reg(Gpr::Rax);
        let (a, b, c) = (cpu.reg(Gpr::Rdi), cpu.reg(Gpr::Rsi), cpu.reg(Gpr::Rdx));
        let result = match number {
            0 => self.read_fd(a, b, checked_len(c)?, mem)?,
            1 => self.write_fd(a, b, checked_len(c)?, mem)?,
            3 => self.close_fd(a),
            8 => self.seek(a, b as i64, c),
            60 | 231 => {
                self.exit(a as i32, cpu);
                0
            }
            _ => return Ok(false),
        };
        cpu.set_return(result);
        Ok(true)
    }

    fn call_import(
        &mut self,
        name: &str,
        cpu: &mut CpuContext,
        mem: &mut VirtualMemory,
    ) -> Result<bool> {
        let (a, b, c) = (cpu.arg(0), cpu.arg(1), cpu.arg(2));
        let result = match name {
            "malloc" => self.allocate(checked_len(a)?),
            "calloc" => {
                let size = checked_len(a.saturating_mul(b))?;
                let ptr = self.allocate(size);
                if ptr != 0 {
                    mem.write(ptr, &vec![0; size])?;
                }
                ptr
            }
            "realloc" => self.reallocate(a, checked_len(b)?, mem)?,
            "free" => {
                self.heap.release(a);
                0
            }
            "memcpy" | "memmove" => {
                let data = mem.read(b, checked_len(c)?)?.to_vec();
                mem.write(a, &data)?;
                a
            }
            "memset" => {
                mem.write(a, &vec![b as u8; checked_len(c)?])?;
                a
            }
            "memcmp" => compare(mem, a, b, c, false)?,
            "strlen" => cstr_len(mem, a)?,
            "strcmp" => compare(mem, a, b, u64::MAX, true)?,
            "strncmp" => compare(mem, a, b, c, true)?,
            "strcpy" => {
                let len = checked_len(cstr_len(mem, b)? + 1)?;
                let data = mem.read(b, len)?.to_vec();
                mem.write(a, &data)?;
                a
            }
            "open" => self.open(a, b, mem)?,
            "read" => self.read_fd(a, b, checked_len(c)?, mem)?,
            "write" => self.write_fd(a, b, checked_len(c)?, mem)?,
            "close" => self.close_fd(a),
            "lseek" => self.seek(a, b as i64, c),
            "puts" => {
                let mut line = mem.read(a, checked_len(cstr_len(mem, a)?)?)?.to_vec();
                line.push(b'\n');
                self.emit(1, &line);
                0
            }
            "putchar" => {
                self.emit(1, &[a as u8]);
                u64::from(a as u8)
            }
            "exit" | "_exit" => {
                self.exit(a as i32, cpu);
                0
            }
            "abort" => {
                self.exit(134, cpu);
                0
            }
            "__stack_chk_fail" => bail!("guest stack check failed"),
            "__cxa_atexit" | "atexit" | "__cxa_finalize" => 0,
            "time" => {
                let secs = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
                if a != 0 {
                    mem.write_u64(a, secs)?;
                }
                secs
            }
            "clock_gettime" => {
                let now = if a == 0 {
                    SystemTime::now().duration_since(UNIX_EPOCH)?
                } else {
                    self.start.elapsed()
                };
                mem.write_u64(b, now.as_secs())?;
                mem.write_u64(b.wrapping_add(8), u64::from(now.subsec_nanos()))?;
                0
            }
            "usleep" => {
                std::thread::sleep(Duration::from_micros(a.min(1_000_000)));
                0
            }
            "nanosleep" => {
                let secs = mem.read_u64(a)?.min(1);
                let nanos = mem.read_u64(a.wrapping_add(8))?.min(999_999_999);
                let wait = Duration::new(secs, nanos as u32).min(Duration::from_secs(1));
                std::thread::sleep(wait);
                0
            }
            "pthread_self" => 1,
            "pthread_create" => EAGAIN,
            "pthread_join" => EDEADLK,
            "pthread_mutex_init" | "pthread_mutex_destroy" | "pthread_mutex_lock"
            | "pthread_mutex_unlock" => 0,
            _ => return Ok(false),
        };
        cpu.set_return(result);
        Ok(true)
    }
}