//! Random access to the block maps already encoded in a checkpoint.
//!
//! Each nonempty word of the allocation bitmap covers at most 64 consecutive
//! records in the image. Keep the range and a checksum for that group, even
//! as individual blocks move to the working directory. The image is immutable.
use super::BLOCK_SIZE;
use crate::rpc::invalid;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;

const WIDTH: u64 = u64::BITS as u64;

/// Count bytes on the decoder's side of any buffering. The same offsets
/// apply to a local checkpoint and to an incoming stream saved under a new
/// header. Neither path needs a second pass over the image.
pub struct Positioned<T> {
    pub inner: T,
    pub position: u64,
}

impl<T: Read> Read for Positioned<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.position += n as u64;
        Ok(n)
    }
}

impl<T: Write> Write for Positioned<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.position += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(super) struct Group {
    word: u32,
    len: u32,
    offset: u64,
    shared: u64,
    digest: blake3::Hash,
}

/// Stored in order, omitting holes even for very sparse files.
#[derive(Default)]
pub(super) struct Groups(Vec<Group>);

#[derive(Default)]
pub(super) struct Builder {
    groups: Groups,
    hash: blake3::Hasher,
}

impl Builder {
    pub fn record(&mut self, index: u64, start: u64, end: u64, data: &[u8]) {
        let word = (index / WIDTH) as u32;
        let groups = &mut self.groups.0;
        if groups.last().is_none_or(|g| g.word != word) {
            if let Some(last) = groups.last_mut() {
                last.digest = self.hash.finalize();
                self.hash.reset();
            }
            groups.push(Group {
                word,
                offset: start,
                len: 0,
                shared: 0,
                digest: blake3::Hash::from_bytes([0; 32]),
            });
        }
        let group = groups.last_mut().unwrap();
        group.shared |= 1 << (index % WIDTH);
        group.len = (end - group.offset) as u32;
        self.hash.update(&index.to_le_bytes());
        self.hash.update(data);
    }

    pub fn finish(mut self) -> Option<Groups> {
        self.groups.0.last_mut()?.digest = self.hash.finalize();
        // Even a single-block file would otherwise keep space for four groups.
        self.groups.0.shrink_to_fit();
        Some(self.groups)
    }
}

impl Groups {
    pub fn shared(&self, index: u64) -> Option<&Group> {
        let word = (index / WIDTH) as u32;
        let slot = self.0.binary_search_by_key(&word, |g| g.word).ok()?;
        let group = &self.0[slot];
        (group.shared & (1 << (index % WIDTH)) != 0).then_some(group)
    }

    /// Stop consulting the image for [first, end). This only happens when
    /// a change settles, so rolling back a staged change needs no index undo.
    pub fn discard(&mut self, first: u64, end: u64) {
        let start = self
            .0
            .partition_point(|g| u64::from(g.word) < first / WIDTH);
        for group in &mut self.0[start..] {
            let base = u64::from(group.word) * WIDTH;
            if base >= end {
                break;
            }
            let from = first.saturating_sub(base);
            let to = (end - base).min(WIDTH);
            group.shared &= !((u64::MAX << from) & (u64::MAX >> (WIDTH - to)));
        }
        // A truncate can return most of the quota to another file.
        while self.0.last().is_some_and(|g| g.shared == 0) {
            self.0.pop();
        }
        if self.0.capacity() > 2 * self.0.len() + 64 {
            self.0.shrink_to_fit();
        }
    }
}

/// A read or a compaction walks a file in order. Decode each group once,
/// retaining only its encoded bytes and the locations of its payloads.
#[derive(Default)]
pub(super) struct Cache {
    word: Option<u32>,
    bytes: Vec<u8>,
    offsets: Vec<usize>,
}

impl Cache {
    pub fn block(&mut self, file: &File, group: &Group, index: u64) -> io::Result<&[u8]> {
        if self.word != Some(group.word) {
            self.load(file, group)?;
        }
        let start = self.offsets[(index % WIDTH) as usize];
        Ok(&self.bytes[start..start + BLOCK_SIZE as usize])
    }

    fn load(&mut self, file: &File, group: &Group) -> io::Result<()> {
        self.word = None;
        self.bytes.resize(group.len as usize, 0);
        file.read_exact_at(&mut self.bytes, group.offset)?;
        self.offsets.resize(WIDTH as usize, 0);
        let mut hash = blake3::Hasher::new();
        let mut input = self.bytes.as_slice();
        while !input.is_empty() {
            let ((index, block), rest) =
                postcard::take_from_bytes::<(u64, &[u8])>(input).map_err(invalid)?;
            if index / WIDTH != u64::from(group.word) || block.len() != BLOCK_SIZE as usize {
                return Err(invalid("invalid shared checkpoint block"));
            }
            self.offsets[(index % WIDTH) as usize] = self.bytes.len() - rest.len() - block.len();
            hash.update(&index.to_le_bytes());
            hash.update(block);
            input = rest;
        }
        if hash.finalize() != group.digest {
            return Err(invalid("shared checkpoint data changed"));
        }
        self.word = Some(group.word);
        Ok(())
    }
}
