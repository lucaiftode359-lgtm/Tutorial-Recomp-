use anyhow::{bail, Context, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Perms {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
}

impl Perms {
    pub const R: Self = Self { read: true, write: false, exec: false };
    pub const RW: Self = Self { read: true, write: true, exec: false };
    pub const RX: Self = Self { read: true, write: false, exec: true };
}

#[derive(Debug)]
pub struct Region {
    pub name: String,
    pub base: u64,
    pub perms: Perms,
    data: Vec<u8>,
}

impl Region {
    pub fn size(&self) -> usize {
        self.data.len()
    }

    pub fn end(&self) -> u64 {
        self.base + self.data.len() as u64
    }
}

#[derive(Debug, Default)]
pub struct VirtualMemory {
    regions: Vec<Region>,
}

impl VirtualMemory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    pub fn map(&mut self, name: impl Into<String>, base: u64, size: usize, perms: Perms) -> Result<()> {
        let end = base
            .checked_add(size as u64)
            .context("mapping wraps the address space")?;
        if self.regions.iter().any(|r| base < r.end() && r.base < end) {
            bail!("mapping 0x{base:016X}..0x{end:016X} overlaps an existing region");
        }
        self.regions.push(Region {
            name: name.into(),
            base,
            perms,
            data: vec![0; size],
        });
        self.regions.sort_by_key(|r| r.base);
        Ok(())
    }

    pub fn unmap(&mut self, base: u64) -> bool {
        let before = self.regions.len();
        self.regions.retain(|r| r.base != base);
        self.regions.len() != before
    }

    fn locate(&self, addr: u64, len: usize) -> Result<(usize, usize)> {
        let end = addr
            .checked_add(len as u64)
            .context("address range wraps the address space")?;
        self.regions
            .iter()
            .enumerate()
            .find(|(_, r)| addr >= r.base && end <= r.end())
            .map(|(i, r)| (i, (addr - r.base) as usize))
            .with_context(|| format!("unmapped access at 0x{addr:016X} (+{len})"))
    }

    pub fn read(&self, addr: u64, len: usize) -> Result<&[u8]> {
        let (i, off) = self.locate(addr, len)?;
        let r = &self.regions[i];
        if !r.perms.read {
            bail!("read from non-readable region '{}'", r.name);
        }
        Ok(&r.data[off..off + len])
    }

    pub fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        let (i, off) = self.locate(addr, bytes.len())?;
        let r = &mut self.regions[i];
        if !r.perms.write {
            bail!("write to non-writable region '{}'", r.name);
        }
        r.data[off..off + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    /// Loader path: writes ignore region permissions (used to place segments and patch code).
    pub fn poke(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        let (i, off) = self.locate(addr, bytes.len())?;
        self.regions[i].data[off..off + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    pub fn read_u32(&self, addr: u64) -> Result<u32> {
        let bytes = self.read(addr, 4)?;
        let arr: [u8; 4] = bytes.try_into()?;
        Ok(u32::from_le_bytes(arr))
    }

    pub fn read_u64(&self, addr: u64) -> Result<u64> {
        let bytes = self.read(addr, 8)?;
        let arr: [u8; 8] = bytes.try_into()?;
        Ok(u64::from_le_bytes(arr))
    }

    pub fn write_u32(&mut self, addr: u64, value: u32) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }

    pub fn write_u64(&mut self, addr: u64, value: u64) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }

    pub fn aob_scan(&self, pattern: &AobPattern) -> Vec<u64> {
        let mut hits = Vec::new();
        for r in &self.regions {
            if !r.perms.read || r.data.len() < pattern.len() {
                continue;
            }
            for off in 0..=(r.data.len() - pattern.len()) {
                if pattern.matches(&r.data[off..]) {
                    hits.push(r.base + off as u64);
                }
            }
        }
        hits
    }

    /// Replaces a uniquely matched pattern. Replacement must be the same length as the pattern.
    pub fn aob_patch(&mut self, pattern: &AobPattern, replacement: &[u8]) -> Result<u64> {
        if replacement.len() != pattern.len() {
            bail!("replacement must be exactly {} bytes", pattern.len());
        }
        let hits = self.aob_scan(pattern);
        match hits.as_slice() {
            [] => bail!("AOB pattern not found"),
            [addr] => {
                self.poke(*addr, replacement)?;
                Ok(*addr)
            }
            many => bail!("AOB pattern matched {} times; refusing ambiguous patch", many.len()),
        }
    }
}

/// Array-of-bytes signature. `??` or `?` is a wildcard byte.
#[derive(Debug, Clone)]
pub struct AobPattern {
    bytes: Vec<Option<u8>>,
}

impl AobPattern {
    pub fn parse(text: &str) -> Result<Self> {
        let mut bytes = Vec::new();
        for token in text.split_whitespace() {
            if token == "?" || token == "??" {
                bytes.push(None);
            } else {
                let value = u8::from_str_radix(token, 16)
                    .with_context(|| format!("invalid AOB byte '{token}'"))?;
                bytes.push(Some(value));
            }
        }
        if bytes.is_empty() {
            bail!("empty AOB pattern");
        }
        Ok(Self { bytes })
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn matches(&self, haystack: &[u8]) -> bool {
        self.bytes
            .iter()
            .zip(haystack)
            .all(|(pattern, byte)| pattern.map_or(true, |b| b == *byte))
    }
}
