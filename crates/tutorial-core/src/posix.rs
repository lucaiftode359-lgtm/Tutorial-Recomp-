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
use crate::shims::{HleModule, HALT_ADDR};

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
        let key = normalize(&String::from_utf8_lossy(&raw));
        let data = match self.vfs.get(&key) {
            Some(bytes) => bytes.to_vec(),
            None => return Ok(self.fail(ENOENT)),
        };
        let slot = Some(OpenFile { data, pos: 0 });
        let index = match self.files.iter().position(Option::is_none) {
            Some(i) => {
                self.files[i] = slot;
                i
            }
            None => {
                self.files.push(slot);
                self.files.len() - 1
            }
        };
        Ok(index as u64 + FIRST_FD)
    }

    fn write_fd(&mut self, fd: u64, buf: u64, count: usize, mem: &VirtualMemory) -> Result<u64> {
        let len = count.min(MAX_IO);
        let data = mem.read(buf, len)?;
        let result = match fd {
            1 => std::io::stdout().write_all(data),
            2 => std::io::stderr().write_all(data),
            _ => return Ok(self.fail(EBADF)),
        };
        Ok(match result {
            Ok(()) => len as u64,
            Err(_) => self.fail(EIO),
        })
    }

    fn read_fd(&mut self, fd: u64, buf: u64, count: usize, mem: &mut VirtualMemory) -> Result<u64> {
        if fd == 0 {
            return Ok(0); // stdin is empty in this runtime
        }
        let len = count.min(MAX_IO);
        let chunk = match self.file_mut(fd) {
            Some(file) => {
                let start = file.pos.min(file.data.len());
                let end = (start + len).min(file.data.len());
                file.pos = end;
                file.data[start..end].to_vec()
            }
            None => return Ok(self.fail(EBADF)),
        };
        mem.write(buf, &chunk)?;
        Ok(chunk.len() as u64)
    }

    fn close(&mut self, fd: u64) -> u64 {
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
            Some(file) => (file.pos as i64, file.data.len() as i64),
            None => return self.fail(EBADF),
        };
        let base = match whence {
            0 => 0,
            1 => pos,
            2 => len,
            _ => return self.fail(EINVAL),
        };
        let target = match base.checked_add(offset) {
            Some(t) if t >= 0 => t,
            _ => return self.fail(EINVAL),
        };
        if let Some(file) = self.file_mut(fd) {
            file.pos = target as usize;
        }
        target as u64
    }

    fn clock(&self, clock_id: u64) -> Duration {
        if clock_id == 0 {
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
        } else {
            self.start.elapsed()
        }
    }

    /// `__libc_start_main(main, argc, argv, ...)`: tail-calls `main` so its `ret` reaches the
    /// halt sentinel. Init and fini arrays are not run.
    fn start_main(&mut self, args: [u64; 6], cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<u64> {
        let (main, argc, argv) = (args[0], args[1], args[2]);
        let envp = argv.wrapping_add(argc.wrapping_add(1).wrapping_mul(8));
        // Replace the return address into `_start` with the halt sentinel, keeping the stack
        // alignment `main` expects at entry.
        mem.write_u64(cpu.reg(Gpr::Rsp), HALT_ADDR)?;
        cpu.set_reg(Gpr::Rdi, argc);
        cpu.set_reg(Gpr::Rsi, argv);
        cpu.set_reg(Gpr::Rdx, envp);
        cpu.rip = main;
        Ok(0)
    }
}

impl HleModule for PosixModule {
    fn module_name(&self) -> &'static str {
        "posix"
    }

    fn call_import(&mut self, name: &str, cpu: &mut CpuContext, mem: &mut VirtualMemory) -> Result<bool> {
        let args: [u64; 6] = std::array::from_fn(|i| cpu.arg(i));
        let value = match name {
            "malloc" => self.allocate(args[0] as usize),
            "calloc" => match (args[0] as usize).checked_mul(args[1] as usize) {
                Some(n) => {
                    let p = self.allocate(n);
                    if p != 0 {
                        // Reused blocks are not zero, so clear explicitly.
                        mem.write(p, &vec![0; n])?;
                    }
                    p
                }
                None => {
                    self.errno = ENOMEM;
                    0
                }
            },
            "free" => {
                self.heap.release(args[0]);
                0
            }
            "realloc" => self.reallocate(args[0], args[1] as usize, mem)?,
            "memcpy" | "memmove" => {
                let data = mem.read(args[1], args[2] as usize)?.to_vec();
                mem.write(args[0], &data)?;
                args[0]
            }
            "memset" => {
                let fill = vec![args[1] as u8; args[2] as usize];
                mem.write(args[0], &fill)?;
                args[0]
            }
            "memcmp" => {
                let n = args[2] as usize;
                let a = mem.read(args[0], n)?.to_vec();
                let b = mem.read(args[1], n)?;
                let diff = a
                    .iter()
                    .zip(b)
                    .find(|(x, y)| x != y)
                    .map_or(0, |(x, y)| *x as i32 - *y as i32);
                diff as i64 as u64
            }
            "strlen" => read_cstr(mem, args[0])?.len() as u64,
            "puts" => {
                let mut line = read_cstr(mem, args[0])?;
                line.push(b'\n');
                match std::io::stdout().write_all(&line) {
                    Ok(()) => 1,
                    Err(_) => self.fail(EIO),
                }
            }
            "write" => self.write_fd(args[0], args[1], args[2] as usize, mem)?,
            "read" => self.read_fd(args[0], args[1], args[2] as usize, mem)?,
            "open" | "open64" => self.open(args[0], args[1], mem)?,
            "close" => self.close(args[0]),
            "lseek" | "lseek64" => self.seek(args[0], args[1] as i64, args[2]),
            "clock_gettime" => {
                let d = self.clock(args[0]);
                write_pair(mem, args[1], d.as_secs(), d.subsec_nanos() as u64)?;
                0
            }
            "gettimeofday" => {
                let d = self.clock(0);
                if args[0] != 0 {
                    write_pair(mem, args[0], d.as_secs(), d.subsec_micros() as u64)?;
                }
                0
            }
            "nanosleep" => {
                let secs = mem.read_u64(args[0])?;
                let nanos = mem.read_u64(args[0].wrapping_add(8))?;
                let capped = Duration::new(secs.min(1), (nanos % 1_000_000_000) as u32);
                std::thread::sleep(capped);
                0
            }
            "exit" | "_exit" => {
                self.exit_code = Some(args[0] as i32);
                cpu.rip = HALT_ADDR;
                0
            }
            "abort" | "__stack_chk_fail" => {
                self.exit_code = Some(134);
                cpu.rip = HALT_ADDR;
                0
            }
            "__libc_start_main" => self.start_main(args, cpu, mem)?,
            "atexit" | "__cxa_finalize" => 0,
            // One guest thread: locks are never contended, and waiting on a condition
            // variable could never be satisfied, so it reports a deadlock.
            "pthread_mutex_init" | "pthread_mutex_destroy" | "pthread_mutex_lock"
            | "pthread_mutex_unlock" | "pthread_cond_init" | "pthread_cond_destroy"
            | "pthread_cond_signal" | "pthread_cond_broadcast" => 0,
            "pthread_cond_wait" | "pthread_cond_timedwait" => EDEADLK,
            "pthread_create" => EAGAIN,
            "pthread_self" => 1,
            _ => return Ok(false),
        };
        cpu.set_return(value);
        Ok(true)
    }
}

/// Reads a NUL-terminated guest string, bounded by `MAX_PATH`.
pub fn read_cstr(mem: &VirtualMemory, addr: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for i in 0..MAX_PATH as u64 {
        let byte = mem.read(addr.wrapping_add(i), 1)?[0];
        if byte == 0 {
            return Ok(out);
        }
        out.push(byte);
    }
    bail!("guest string at 0x{addr:016X} exceeds {MAX_PATH} bytes")
}

fn write_pair(mem: &mut VirtualMemory, addr: u64, first: u64, second: u64) -> Result<()> {
    mem.write_u64(addr, first)?;
    mem.write_u64(addr.wrapping_add(8), second)
}

/// Maps guest paths such as `./assets/x` or `/assets/x` to VFS keys such as `assets/x`.
fn normalize(path: &str) -> String {
    let mut p = path;
    loop {
        if let Some(rest) = p.strip_prefix("./") {
            p = rest;
        } else if let Some(rest) = p.strip_prefix('/') {
            p = rest;
        } else {
            break;
        }
    }
    p.to_string()
}
