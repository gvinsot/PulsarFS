//! Live file contents: one sparse host file per inode, never held in memory.
//!
//! This directory is only a working copy. Each start rebuilds it from the
//! checkpoint and the journal, so it needs neither fsync nor crash recovery.
//! The allocation bitmaps in `Blocks` say which blocks are meaningful. Anything
//! else found in these files, for example after an unsupported hole punch, is
//! ignored and overwritten when the block is allocated.
use rustix::fs::{FallocateFlags, fallocate};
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
}

impl Store {
    pub fn create(dir: &Path) -> io::Result<Self> {
        fs::DirBuilder::new().mode(0o700).create(dir)?;
        Ok(Self { dir: dir.into() })
    }

    fn path(&self, ino: u64) -> PathBuf {
        self.dir.join(format!("{ino:016x}"))
    }

    pub fn open(&self, ino: u64) -> io::Result<File> {
        File::open(self.path(ino))
    }

    pub fn open_write(&self, ino: u64) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path(ino))
    }

    pub fn run(&self, ino: u64, operation: Operation) -> io::Result<()> {
        match operation {
            Operation::Write { offset, data } => self.open_write(ino)?.write_all_at(&data, offset),
            Operation::Truncate { len } => self.open_write(ino)?.set_len(len),
            Operation::Punch { offset, len } => self.punch(ino, offset, len),
            Operation::Remove => self.remove(ino),
        }
    }

    /// Release host space where the backing file system supports it.
    fn punch(&self, ino: u64, offset: u64, len: u64) -> io::Result<()> {
        let flags = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
        match fallocate(self.open_write(ino)?, flags, offset, len) {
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

impl Drop for Store {
    fn drop(&mut self) {
        // The next start also removes whatever remains after a crash.
        let _ = fs::remove_dir_all(&self.dir);
    }
}
