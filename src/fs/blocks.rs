//! Sparse file contents. The tree validates offsets and charges logical size
//! against the volume quota before it changes any blocks.
use super::{Result, Seek};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

pub const BLOCK_SIZE: u64 = 4096;
type Block = [u8; BLOCK_SIZE as usize];

// Shared with tree snapshots and copied only when a block changes.
#[derive(Clone, Default)]
pub(super) struct Blocks(BTreeMap<u64, Arc<Block>>);

// Encode each allocated block as one byte string, including written zeros.
// Holes have no map entry. Reject other block sizes before copying the data.
struct Bytes<'a>(&'a Block);

impl Serialize for Bytes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0)
    }
}

impl Serialize for Blocks {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(index, block)| (index, Bytes(block))))
    }
}

impl<'de> Deserialize<'de> for Blocks {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let blocks = BTreeMap::<u64, &[u8]>::deserialize(deserializer)?;
        let mut data = BTreeMap::new();
        for (index, bytes) in blocks {
            let block: &Block = bytes
                .try_into()
                .map_err(|_| de::Error::custom("invalid block size"))?;
            data.insert(index, Arc::new(*block));
        }
        Ok(Self(data))
    }
}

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
    pub fn valid(&self, size: u64) -> bool {
        // Extending a file must never reveal stale bytes past EOF.
        let Some((&index, block)) = self.0.last_key_value() else {
            return true;
        };
        let tail = (size % BLOCK_SIZE) as usize;
        index < size / BLOCK_SIZE
            || (index == size / BLOCK_SIZE && tail != 0 && block[tail..].iter().all(|&b| b == 0))
    }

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
                .or_insert_with(|| Arc::new([0; BLOCK_SIZE as usize]));
            Arc::make_mut(block)[range].copy_from_slice(part);
            data = rest;
        }
    }

    pub fn truncate(&mut self, size: u64) {
        self.0.split_off(&size.div_ceil(BLOCK_SIZE));
        // A later extension must never expose bytes beyond the new EOF.
        if let Some(block) = self.0.get_mut(&(size / BLOCK_SIZE)) {
            Arc::make_mut(block)[(size % BLOCK_SIZE) as usize..].fill(0);
        }
    }

    pub fn punch(&mut self, start: u64, end: u64) {
        for (index, range) in spans(start, end) {
            if range.len() == BLOCK_SIZE as usize {
                self.0.remove(&index);
            } else if let Some(block) = self.0.get_mut(&index) {
                Arc::make_mut(block)[range].fill(0);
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
