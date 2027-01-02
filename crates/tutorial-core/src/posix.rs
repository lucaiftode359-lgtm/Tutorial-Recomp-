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