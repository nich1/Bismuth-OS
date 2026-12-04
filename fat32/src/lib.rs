//! Allocation-free FAT32 reader for generated, immutable volumes.
//! Only the first FAT is consulted. A second mirrored copy is neither
//! compared nor used for recovery. This is not a whole-volume checker.
#![no_std]
#![forbid(unsafe_code)]

pub mod directory;

#[cfg(test)]
mod tests;

/// Stable, volume-relative sectors. A successful read fills the whole buffer.
/// Implementations can return Cancelled at each sector request.
pub trait Blocks {
    /// Number of available sectors, including the boot sector.
    fn sectors(&self) -> u64;
    /// Read one sector without changing the volume.
    fn read(&mut self, sector: u32, out: &mut [u8; 512]) -> Result<(), Error>;
}

/// A failed operation. No error implies that a partial result is usable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Invalid or unsupported boot parameters.
    Geometry,
    /// An invalid cluster number, cycle or length mismatch.
    Chain,
    /// Sector transfer failed.
    Io,
    /// The source or visitor cancelled the request.
    Cancelled,
    /// A resource bound was exceeded.
    Limit,
    /// A malformed directory entry.
    Directory,
    /// An invalid name.
    Name,
    /// Invalid path syntax.
    Path,
    /// No matching entry.
    NotFound,
    /// Expected a directory.
    NotDirectory,
    /// Expected a regular file.
    IsDirectory,
    /// Multiple matching entries.
    Ambiguous,
    /// Unsupported directory encoding or feature.
    Unsupported,
}

/// Metadata from a directory on this volume. This is not an access token.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct File {
    /// First cluster, zero only for an empty file.
    pub first: u32,
    /// Logical size in bytes.
    pub size: u32,
}

/// A volume and its exclusively owned block source.
pub struct Volume<B> {
    blocks: B,
    fat: u32,
    data: u32,
    clusters: u32,
    stride: u32,
    root: u32,
}

const MAX_CHAIN: u32 = 524288;

impl<B: Blocks> Volume<B> {
    /// Check the BPB and the complete data and FAT extents before following links.
    pub fn mount(mut blocks: B) -> Result<Self, Error> {
        // Microsoft FAT specification, sections 3.1–3.5 (BPB and type determination).
        if blocks.sectors() == 0 {
            return Err(Error::Geometry);
        }
        let mut b = [0; 512];
        blocks.read(0, &mut b)?;
        let word = |i: usize| u32::from(u16::from_le_bytes([b[i], b[i + 1]]));
        let long = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let stride = u32::from(b[13]);
        let fat = word(14);
        let copies = u32::from(b[16]);
        let total = long(32);
        let length = long(36);
        if word(510) != 0xaa55
            || word(11) != 512
            || !stride.is_power_of_two()
            || stride > 64
            || fat == 0
            || !(1..=2).contains(&copies)
            || word(17) != 0
            || word(19) != 0
            || word(22) != 0
            || word(40) != 0
            || word(42) != 0
            || u64::from(total) > blocks.sectors()
        {
            return Err(Error::Geometry);
        }
        let data = length
            .checked_mul(copies)
            .and_then(|n| n.checked_add(fat))
            .ok_or(Error::Geometry)?;
        let clusters = total.saturating_sub(data) / stride;
        if !(65525..=0x0fffffee).contains(&clusters) || length < (clusters + 2).div_ceil(128) {
            return Err(Error::Geometry);
        }
        let volume = Self {
            blocks,
            fat,
            data,
            clusters,
            stride,
            root: long(44),
        };
        if !volume.valid_cluster(volume.root) {
            return Err(Error::Geometry);
        }
        Ok(volume)
    }

    /// First cluster of the root directory.
    pub fn root(&self) -> u32 {
        self.root
    }

    /// Whether this number addresses a complete data cluster.
    pub fn valid_cluster(&self, cluster: u32) -> bool {
        (2..self.clusters + 2).contains(&cluster)
    }

    // Microsoft FAT specification section 4, FAT32 entries use their low 28 bits.
    fn next(&mut self, cluster: u32) -> Result<Option<u32>, Error> {
        let mut b = [0; 512];
        self.blocks.read(self.fat + cluster / 128, &mut b)?;
        let i = (cluster % 128) as usize * 4;
        let n = u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) & 0x0fffffff;
        match n {
            0x0ffffff8.. => Ok(None),
            _ if self.valid_cluster(n) => Ok(Some(n)),
            _ => Err(Error::Chain),
        }
    }

    fn validate(&mut self, first: u32, expected: Option<u32>) -> Result<u32, Error> {
        if !self.valid_cluster(first) {
            return Err(Error::Chain);
        }
        let mut cluster = first;
        let mut checkpoint = first;
        for count in 1..=MAX_CHAIN {
            let Some(next) = self.next(cluster)? else {
                if expected.is_some_and(|n| n != count) {
                    return Err(Error::Chain);
                }
                return Ok(count);
            };
            // Brent's cycle detection, with checkpoints before runs of 1, 2, 4, ... links.
            if next == checkpoint || expected == Some(count) {
                return Err(Error::Chain);
            }
            if (count + 1).is_power_of_two() {
                checkpoint = next
            }
            cluster = next;
        }
        Err(Error::Limit)
    }

    fn sector(&self, cluster: u32) -> u32 {
        self.data + (cluster - 2) * self.stride
    }

    /// Validate a directory chain, then visit its sectors until false or an error.
    pub fn visit_chain(
        &mut self,
        first: u32,
        mut visit: impl FnMut(&[u8; 512]) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let count = self.validate(first, None)?;
        let mut cluster = first;
        let mut b = [0; 512];
        for index in 0..count {
            if index != 0 {
                cluster = self.next(cluster)?.ok_or(Error::Chain)?
            }
            for s in 0..self.stride {
                self.blocks.read(self.sector(cluster) + s, &mut b)?;
                if !visit(&b)? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Validate the exact allocation once. At most 524288 clusters per chain.
    pub fn reader(&mut self, file: File) -> Result<Reader<'_, B>, Error> {
        if file.size == 0 {
            if file.first != 0 {
                return Err(Error::Chain);
            }
        } else {
            let count = file.size.div_ceil(self.stride * 512);
            if count > MAX_CHAIN {
                return Err(Error::Limit);
            }
            self.validate(file.first, Some(count))?;
        }
        Ok(Reader {
            volume: self,
            file,
            index: 0,
            cluster: file.first,
        })
    }
}

/// Borrows the volume until dropped. Forward reads reuse the last cluster.
pub struct Reader<'a, B> {
    volume: &'a mut Volume<B>,
    file: File,
    index: u32,
    cluster: u32,
}

impl<B: Blocks> Reader<'_, B> {
    /// Return bytes copied, stopping at EOF (zero at or beyond it).
    /// On error a prefix may have been overwritten. Discard the result buffer.
    pub fn read_at(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        if offset >= u64::from(self.file.size) {
            return Ok(0);
        }
        let mut pos = offset as u32;
        let len = out.len().min((self.file.size - pos) as usize);
        let mut done = 0;
        let mut b = [0; 512];
        while done < len {
            let sector = pos / 512;
            let target = sector / self.volume.stride;
            if target < self.index {
                self.index = 0;
                self.cluster = self.file.first
            }
            while self.index < target {
                self.cluster = self.volume.next(self.cluster)?.ok_or(Error::Chain)?;
                self.index += 1;
            }
            let lba = self.volume.sector(self.cluster) + sector % self.volume.stride;
            self.volume.blocks.read(lba, &mut b)?;
            let start = (pos % 512) as usize;
            let n = (512 - start).min(len - done);
            out[done..done + n].copy_from_slice(&b[start..start + n]);
            done += n;
            pos += n as u32;
        }
        Ok(done)
    }
}
