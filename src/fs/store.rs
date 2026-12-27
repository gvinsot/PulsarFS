//! Unchanged blocks live in the open checkpoint. Each inode can also have
//! one sparse host file for blocks written since the checkpoint.
//!
//! This directory is only a working copy. Each start rebuilds it from the
//! checkpoint and the journal, so it needs neither fsync nor crash recovery.
//! The allocation bitmaps in `Blocks` say which blocks are meaningful. Anything
//! else found in these files, for example after an unsupported hole punch, is
//! ignored and overwritten when the block is allocated.
use super::BLOCK_SIZE;
use super::shared::{Cache, Group, Groups};
use rustix::fs::{FallocateFlags, fallocate};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::{Path, PathBuf};

pub enum Operation {
    Write { offset: u64, data: Vec<u8> },
    Truncate { len: u64 },
    Punch { offset: u64, len: u64 },
    Remove,
}

pub struct Store {
    dir: PathBuf,
    checkpoint: Option<File>,
    pub(super) index: BTreeMap<u64, Groups>,
}

impl Store {
    pub fn create(dir: &Path) -> io::Result<Self> {
        fs::DirBuilder::new().mode(0o700).create(dir)?;
        Ok(Self {
            dir: dir.into(),
            checkpoint: None,
            index: BTreeMap::new(),
        })
    }

    /// Pin the exact file being indexed, including across the publication
    /// rename. All accesses use positioned reads, independent of the stream.
    pub fn backed(dir: &Path, file: File) -> io::Result<Self> {
        let mut store = Self::create(dir)?;
        store.checkpoint = Some(file);
        Ok(store)
    }

    fn path(&self, ino: u64) -> PathBuf {
        self.dir.join(format!("{ino:016x}"))
    }

    pub(super) fn reader(&self, ino: u64) -> Reader<'_> {
        Reader {
            store: self,
            ino,
            live: None,
            groups: self.index.get(&ino),
            cache: Cache::default(),
        }
    }

    fn write(&self, ino: u64, offset: u64, data: &[u8]) -> io::Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path(ino))?;
        // A partial overwrite must preserve both untouched edges. Newly
        // allocated blocks already arrive padded with zeros from Blocks.
        let end = offset + data.len() as u64;
        if let Some(groups) = self.index.get(&ino) {
            let mut cache = Cache::default();
            let first = offset / BLOCK_SIZE;
            let last = (end - 1) / BLOCK_SIZE;
            let mut copy = |index| -> io::Result<()> {
                if let Some(group) = groups.shared(index) {
                    let block = cache.block(self.checkpoint.as_ref().unwrap(), group, index)?;
                    file.write_all_at(block, index * BLOCK_SIZE)?;
                }
                Ok(())
            };
            let partial_head = !offset.is_multiple_of(BLOCK_SIZE);
            if partial_head {
                copy(first)?;
            }
            if !end.is_multiple_of(BLOCK_SIZE) && (first != last || !partial_head) {
                copy(last)?;
            }
        }
        file.write_all_at(data, offset)
    }

    pub fn run(&mut self, ino: u64, operation: Operation) -> io::Result<()> {
        let (first, end) = match operation {
            Operation::Write { offset, data } => {
                self.write(ino, offset, &data)?;
                (
                    offset / BLOCK_SIZE,
                    (offset + data.len() as u64).div_ceil(BLOCK_SIZE),
                )
            }
            Operation::Truncate { len } => {
                self.if_present(ino, |file| file.set_len(len))?;
                (len / BLOCK_SIZE, u64::MAX)
            }
            Operation::Punch { offset, len } => {
                self.if_present(ino, |file| Self::punch(file, offset, len))?;
                (offset / BLOCK_SIZE, (offset + len) / BLOCK_SIZE)
            }
            Operation::Remove => {
                self.index.remove(&ino);
                return self.remove(ino);
            }
        };
        if let Some(groups) = self.index.get_mut(&ino) {
            groups.discard(first, end);
        }
        Ok(())
    }

    /// A file containing only checkpoint blocks has no working copy.
    fn if_present(&self, ino: u64, apply: impl FnOnce(File) -> io::Result<()>) -> io::Result<()> {
        match OpenOptions::new().write(true).open(self.path(ino)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => apply(result?),
        }
    }

    /// Release host space where the backing file system supports it.
    fn punch(file: File, offset: u64, len: u64) -> io::Result<()> {
        let flags = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
        match fallocate(file, flags, offset, len) {
            Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS) => Ok(()),
            result => Ok(result?),
        }
    }

    fn remove(&self, ino: u64) -> io::Result<()> {
        match fs::remove_file(self.path(ino)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

pub(super) struct Reader<'a> {
    store: &'a Store,
    ino: u64,
    live: Option<File>,
    groups: Option<&'a Groups>,
    cache: Cache,
}

impl<'a> Reader<'a> {
    fn shared(&self, index: u64) -> Option<&'a Group> {
        self.groups?.shared(index)
    }

    /// Called only on allocated ranges. Coalesce consecutive live blocks
    /// into one read, opening the working file only if we actually need it.
    pub fn read_exact_at(&mut self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let index = offset / BLOCK_SIZE;
            let within = (offset % BLOCK_SIZE) as usize;
            let mut len = buf.len().min(BLOCK_SIZE as usize - within);
            if let Some(group) = self.shared(index) {
                let file = self.store.checkpoint.as_ref().unwrap();
                let block = self.cache.block(file, group, index)?;
                buf[..len].copy_from_slice(&block[within..within + len]);
            } else {
                if self.groups.is_none() {
                    len = buf.len();
                } else {
                    while len < buf.len()
                        && self.shared((offset + len as u64) / BLOCK_SIZE).is_none()
                    {
                        len = buf.len().min(len + BLOCK_SIZE as usize);
                    }
                }
                if self.live.is_none() {
                    self.live = Some(File::open(self.store.path(self.ino))?);
                }
                self.live
                    .as_ref()
                    .unwrap()
                    .read_exact_at(&mut buf[..len], offset)?;
            }
            offset += len as u64;
            buf = &mut buf[len..];
        }
        Ok(())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // The next start also removes whatever remains after a crash.
        let _ = fs::remove_dir_all(&self.dir);
    }
}
