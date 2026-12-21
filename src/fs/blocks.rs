//! Sparse file contents. The tree validates offsets and charges logical size
//! against the volume quota before it changes any blocks.
use super::{Result, Seek};
use std::collections::BTreeMap;
use std::ops::Range;

pub const BLOCK_SIZE: u64 = 4096;
type Block = [u8; BLOCK_SIZE as usize];

#[derive(Default)]
pub(super) struct Blocks(BTreeMap<u64, Box<Block>>);

/// Split a nonempty file range into slices relative to each block.
fn spans(start: u64, end: u64) -> impl Iterator<Item = (u64, Range<usize>)> {
    (start / BLOCK_SIZE..end.div_ceil(BLOCK_SIZE)).map(move |index| {
        let base = index * BLOCK_SIZE;
        let from = start.saturating_sub(base) as usize;
        let to = (end - base).min(BLOCK_SIZE) as usize;
        (index, from..to)
    })
}

impl Blocks {
    /// Linux st_blocks counts 512-byte units, including the last partial block.
    pub fn sectors(&self) -> u64 {
        self.0.len() as u64 * (BLOCK_SIZE / 512)
    }

    pub fn read(&self, start: u64, end: u64) -> Vec<u8> {
        let mut data = Vec::with_capacity((end - start) as usize);
        for (index, range) in spans(start, end) {
            if let Some(block) = self.0.get(&index) {
                data.extend_from_slice(&block[range]);
            } else {
                data.resize(data.len() + range.len(), 0);
            }
        }
        data
    }

    pub fn write(&mut self, start: u64, mut data: &[u8]) {
        for (index, range) in spans(start, start + data.len() as u64) {
            let (part, rest) = data.split_at(range.len());
            let block = self
                .0
                .entry(index)
                .or_insert_with(|| Box::new([0; BLOCK_SIZE as usize]));
            block[range].copy_from_slice(part);
            data = rest;
        }
    }

    pub fn truncate(&mut self, size: u64) {
        self.0.split_off(&size.div_ceil(BLOCK_SIZE));
        // A later extension must never expose bytes beyond the new EOF.
        if let Some(block) = self.0.get_mut(&(size / BLOCK_SIZE)) {
            block[(size % BLOCK_SIZE) as usize..].fill(0);
        }
    }

    pub fn punch(&mut self, start: u64, end: u64) {
        for (index, range) in spans(start, end) {
            if range.len() == BLOCK_SIZE as usize {
                self.0.remove(&index);
            } else if let Some(block) = self.0.get_mut(&index) {
                block[range].fill(0);
            }
        }
    }

    pub fn seek(&self, offset: u64, size: u64, whence: Seek) -> Result<u64> {
        if offset >= size {
            return Err(libc::ENXIO);
        }
        let mut index = offset / BLOCK_SIZE;
        let mut allocated = self.0.range(index..);
        match whence {
            Seek::Data => {
                let (&next, _) = allocated.next().ok_or(libc::ENXIO)?;
                Ok(offset.max(next * BLOCK_SIZE))
            }
            Seek::Hole => {
                for (&next, _) in allocated {
                    if next != index {
                        break;
                    }
                    index += 1;
                }
                Ok(offset.max(index * BLOCK_SIZE).min(size))
            }
        }
    }
}
