//! Sparse file contents. The tree validates offsets and charges logical size
//! against the volume quota before it changes any blocks. Only the allocation
//! bitmap is needed here: one bit per 4 KiB up to the last allocated block.
//! The store tracks which allocated blocks still refer to the checkpoint.
use super::shared::{Builder, Positioned};
use super::store::{Operation, Store};
use super::{Result, Seek};
use crate::rpc::{encode, invalid, read_value};
use std::io::{self, Read, Write};

pub const BLOCK_SIZE: u64 = 4096;
const BLOCK: usize = BLOCK_SIZE as usize;
const WORD: u64 = u64::BITS as u64;

#[derive(Default)]
pub(super) struct Blocks {
    // Without trailing zero words.
    words: Vec<u64>,
    count: u64,
}

/// Part of a bitmap from before a change.
pub(super) struct Saved {
    first: usize,
    words: Vec<u64>,
    len: usize,
    count: u64,
}

impl Blocks {
    /// Save the words that a change to these blocks can modify.
    fn snapshot(&self, first: u64, end: u64) -> Saved {
        let len = self.words.len();
        let first = ((first / WORD) as usize).min(len);
        let end = (end.div_ceil(WORD) as usize).clamp(first, len);
        Saved {
            first,
            words: self.words[first..end].to_vec(),
            len,
            count: self.count,
        }
    }

    pub fn restore(&mut self, saved: Saved) {
        self.words.resize(saved.len, 0);
        self.words[saved.first..saved.first + saved.words.len()].copy_from_slice(&saved.words);
        self.count = saved.count;
    }

    fn has(&self, index: u64) -> bool {
        self.words
            .get((index / WORD) as usize)
            .is_some_and(|word| word >> (index % WORD) & 1 != 0)
    }

    pub(super) fn insert(&mut self, index: u64) {
        let word = (index / WORD) as usize;
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        let bit = 1 << (index % WORD);
        self.count += u64::from(self.words[word] & bit == 0);
        self.words[word] |= bit;
    }

    fn trim(&mut self) {
        while self.words.last() == Some(&0) {
            self.words.pop();
        }
        // Avoid reallocating on each small truncate or append.
        if self.words.capacity() > 2 * self.words.len() + 64 {
            self.words.shrink_to_fit();
        }
    }

    fn clear(&mut self, index: u64) {
        if self.has(index) {
            self.words[(index / WORD) as usize] &= !(1 << (index % WORD));
            self.count -= 1;
        }
    }

    /// First block at or after `index` that is allocated, or is a hole.
    fn next(&self, index: u64, allocated: bool) -> Option<u64> {
        let first = (index / WORD) as usize;
        for (i, &word) in self.words.iter().enumerate().skip(first) {
            let mut bits = if allocated { word } else { !word };
            if i == first {
                bits &= u64::MAX << (index % WORD);
            }
            if bits != 0 {
                return Some(i as u64 * WORD + u64::from(bits.trailing_zeros()));
            }
        }
        // Everything after the bitmap is a hole.
        (!allocated).then_some(index.max(self.words.len() as u64 * WORD))
    }

    pub fn valid(&self, size: u64) -> bool {
        self.next(size.div_ceil(BLOCK_SIZE), true).is_none()
    }

    /// Linux st_blocks counts 512-byte units, including the last partial block.
    pub fn sectors(&self) -> u64 {
        self.count * (BLOCK_SIZE / 512)
    }

    pub fn read(&self, store: &Store, ino: u64, start: u64, end: u64) -> io::Result<Vec<u8>> {
        let mut data = vec![0; (end - start) as usize];
        let mut file = store.reader(ino);
        let mut position = start;
        while let Some(index) = self.next(position / BLOCK_SIZE, true) {
            let from = position.max(index * BLOCK_SIZE);
            if from >= end {
                break;
            }
            let hole = self.next(index, false).unwrap_or(u64::MAX / BLOCK_SIZE);
            position = end.min(hole * BLOCK_SIZE);
            let range = (from - start) as usize..(position - start) as usize;
            // Allocated blocks are always complete in the store, so a short
            // read is an error and can never be mistaken for a hole.
            file.read_exact_at(&mut data[range], from)?;
            if position == end {
                break;
            }
        }
        Ok(data)
    }

    /// Allocate the blocks of a write, and return the previous bitmap and the
    /// operation that stores the data.
    pub fn write(&mut self, start: u64, data: Vec<u8>) -> (Saved, Operation) {
        let end = start + data.len() as u64;
        let saved = self.snapshot(start / BLOCK_SIZE, end.div_ceil(BLOCK_SIZE));
        // Pad newly allocated edge blocks: the store may contain stale bytes.
        let head = match start % BLOCK_SIZE {
            n if !self.has(start / BLOCK_SIZE) => n as usize,
            _ => 0,
        };
        let tail = match end % BLOCK_SIZE {
            n if n != 0 && !self.has(end / BLOCK_SIZE) => (BLOCK_SIZE - n) as usize,
            _ => 0,
        };
        let data = if head == 0 && tail == 0 {
            data
        } else {
            let mut padded = vec![0; head + data.len() + tail];
            padded[head..head + data.len()].copy_from_slice(&data);
            padded
        };
        for index in start / BLOCK_SIZE..end.div_ceil(BLOCK_SIZE) {
            self.insert(index);
        }
        let offset = start - head as u64;
        (saved, Operation::Write { offset, data })
    }

    pub fn truncate(&mut self, size: u64) -> (Saved, Vec<Operation>) {
        let keep = size.div_ceil(BLOCK_SIZE);
        let saved = self.snapshot(keep, u64::MAX);
        if self.count == 0 {
            return (saved, Vec::new());
        }
        let mut operations = vec![Operation::Truncate {
            len: keep * BLOCK_SIZE,
        }];
        self.words.truncate(keep.div_ceil(WORD) as usize);
        if !keep.is_multiple_of(WORD)
            && let Some(word) = self.words.get_mut((keep / WORD) as usize)
        {
            *word &= (1 << (keep % WORD)) - 1;
        }
        self.trim();
        self.count -= saved
            .words
            .iter()
            .map(|w| u64::from(w.count_ones()))
            .sum::<u64>();
        self.count += self
            .words
            .iter()
            .skip(saved.first)
            .map(|w| u64::from(w.count_ones()))
            .sum::<u64>();
        // A later extension must never expose bytes beyond the new EOF.
        if size < keep * BLOCK_SIZE && self.has(size / BLOCK_SIZE) {
            operations.push(Operation::Write {
                offset: size,
                data: vec![0; (keep * BLOCK_SIZE - size) as usize],
            });
        }
        (saved, operations)
    }

    pub fn punch(&mut self, start: u64, end: u64) -> (Saved, Vec<Operation>) {
        let saved = self.snapshot(start / BLOCK_SIZE, end.div_ceil(BLOCK_SIZE));
        let mut operations = Vec::new();
        if self.count == 0 {
            return (saved, operations);
        }
        let edges = [start / BLOCK_SIZE, (end - 1) / BLOCK_SIZE];
        for (i, &index) in edges.iter().enumerate() {
            let base = index * BLOCK_SIZE;
            let (from, to) = (start.max(base), end.min(base + BLOCK_SIZE));
            let partial = to - from < BLOCK_SIZE;
            if partial && self.has(index) && (i == 0 || edges[0] != index) {
                operations.push(Operation::Write {
                    offset: from,
                    data: vec![0; (to - from) as usize],
                });
            }
        }
        let full = start.div_ceil(BLOCK_SIZE)..end / BLOCK_SIZE;
        if full.start < full.end {
            operations.push(Operation::Punch {
                offset: full.start * BLOCK_SIZE,
                len: (full.end - full.start) * BLOCK_SIZE,
            });
            let limit = full.end.min(self.words.len() as u64 * WORD);
            for index in full.start..limit {
                self.clear(index);
            }
            self.trim();
        }
        (saved, operations)
    }

    pub fn seek(&self, offset: u64, size: u64, whence: Seek) -> Result<u64> {
        if offset >= size {
            return Err(libc::ENXIO);
        }
        let allocated = matches!(whence, Seek::Data);
        let next = self
            .next(offset / BLOCK_SIZE, allocated)
            .ok_or(libc::ENXIO)?;
        Ok(offset.max(next * BLOCK_SIZE).min(size))
    }

    /// Write a postcard map from block index to a 4 KiB byte string.
    pub fn save(
        &self,
        store: &Store,
        ino: u64,
        out: &mut Positioned<impl Write>,
        target: &mut Store,
    ) -> io::Result<()> {
        out.write_all(&encode(&self.count)?)?;
        if self.count == 0 {
            return Ok(());
        }
        let mut file = store.reader(ino);
        let mut builder = Builder::default();
        let mut block = [0; BLOCK];
        let mut next = 0;
        while let Some(index) = self.next(next, true) {
            file.read_exact_at(&mut block, index * BLOCK_SIZE)?;
            let start = out.position;
            out.write_all(&encode(&(index, BLOCK_SIZE))?)?;
            out.write_all(&block)?;
            builder.record(index, start, out.position, &block);
            next = index + 1;
        }
        if let Some(groups) = builder.finish() {
            target.index.insert(ino, groups);
        }
        Ok(())
    }

    pub fn load(
        store: &mut Store,
        ino: u64,
        size: u64,
        input: &mut Positioned<impl Read>,
    ) -> io::Result<Self> {
        let mut blocks = Self::default();
        let count: u64 = read_value(input)?;
        if count == 0 {
            return Ok(blocks);
        }
        let mut builder = Builder::default();
        let mut block = [0; BLOCK];
        let mut next = 0;
        for _ in 0..count {
            let start = input.position;
            let (index, len): (u64, u64) = read_value(input)?;
            // Check before growing the bitmap. Keys must also be sorted.
            if len != BLOCK_SIZE || index < next || index >= size.div_ceil(BLOCK_SIZE) {
                return Err(invalid("invalid block in checkpoint"));
            }
            input.read_exact(&mut block)?;
            // Extending a file must never reveal stale bytes past EOF.
            let used = (size - index * BLOCK_SIZE).min(BLOCK_SIZE) as usize;
            if block[used..].iter().any(|&b| b != 0) {
                return Err(invalid("data past the end of a file"));
            }
            builder.record(index, start, input.position, &block);
            blocks.insert(index);
            next = index + 1;
        }
        if let Some(groups) = builder.finish() {
            store.index.insert(ino, groups);
        }
        Ok(blocks)
    }
}
