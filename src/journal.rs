//! Each published record is immutable. Its digest commits to the previous
//! prefix and to the exact bytes replayed on either node.
mod checkpoint;

use crate::fs::{Change, Reply, Request, Tree};
use crate::rpc::{MAX_FRAME, decode, encode, invalid};
pub use checkpoint::MAX_CHECKPOINT;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

type Digest = [u8; 32];

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Head {
    pub seq: u64,
    digest: Digest,
}

#[derive(Serialize, Deserialize)]
struct Record {
    time: u64,
    change: Change,
}

pub struct Volume {
    dir: PathBuf,
    lock: File,
    identity: String,
    checkpoint: Option<checkpoint::Checkpoint>,
    history: Vec<Digest>,
    tree: Tree,
    poisoned: bool,
}

fn checksum(previous: &Digest, bytes: &[u8]) -> Digest {
    let mut hash = blake3::Hasher::new();
    hash.update(previous);
    hash.update(bytes);
    *hash.finalize().as_bytes()
}

impl Volume {
    pub fn open(dir: &Path, pair: &str, role: &str) -> io::Result<Self> {
        Self::open_inner(dir, pair, role, true)
    }

    /// Take the same exclusive lock as the service. A typo in a maintenance
    /// command must never initialize a new volume.
    pub fn open_existing_primary(dir: &Path, pair: &str) -> io::Result<Self> {
        Self::open_inner(dir, pair, "primary", false)
    }

    fn open_inner(dir: &Path, pair: &str, role: &str, create: bool) -> io::Result<Self> {
        if pair.is_empty()
            || pair.len() > 64
            || !pair
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err(invalid("invalid pair identifier"));
        }
        let fresh = create
            && match fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => true,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
                Err(e) => return Err(e),
            };
        let lock = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)?;
        lock.try_lock().map_err(|e| match e {
            fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "volume already in use, stop the service before maintenance",
            ),
            fs::TryLockError::Error(e) => e,
        })?;
        if lock.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(invalid("volume must be private (0700)"));
        }
        let marker = dir.join("format");
        let identity = format!("{pair} {role}\n");
        let format = format!("PulsarFS/1 {identity}");
        if fresh {
            let mut file = File::create_new(&marker)?;
            file.write_all(format.as_bytes())?;
            file.sync_all()?;
            lock.sync_all()?;
            File::open(dir.canonicalize()?.parent().unwrap())?.sync_all()?;
        }

        let mut volume = Self {
            dir: dir.into(),
            lock,
            identity,
            checkpoint: None,
            history: vec![*blake3::hash(format!("PulsarFS/1 {pair}").as_bytes()).as_bytes()],
            tree: Tree::new(),
            poisoned: false,
        };
        if !fresh {
            volume.load_format(&format)?;
            // A crash may have left a renamed checkpoint awaiting directory
            // sync. Make it durable before removing any records it covers.
            volume.lock.sync_all()?;
        }
        let base = volume.base();
        let mut count = 0;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            match entry.file_name().to_str() {
                Some("format" | "api.sock" | "replica.sock") => (),
                Some(".pending") => fs::remove_file(entry.path())?,
                Some(file) if file.ends_with(".log") && entry.file_type()?.is_file() => {
                    let seq =
                        u64::from_str_radix(file.trim_end_matches(".log"), 16).map_err(invalid)?;
                    if seq == 0 || file != format!("{seq:016x}.log") {
                        return Err(invalid("unexpected log name"));
                    }
                    if seq <= base {
                        fs::remove_file(entry.path())?;
                    } else {
                        count += 1;
                    }
                }
                _ => return Err(invalid("unexpected volume entry")),
            }
        }
        // The entire suffix after the checkpoint must be consecutive.
        for seq in base + 1..=base + count {
            let bytes = volume.read(seq)?;
            let digest = volume.apply(&bytes)?.0;
            volume.history.push(digest);
        }
        // Seal any publish interrupted after link() and before the directory sync.
        volume.lock.sync_all()?;
        Ok(volume)
    }

    fn path(&self, seq: u64) -> PathBuf {
        self.dir.join(format!("{seq:016x}.log"))
    }

    fn read(&self, seq: u64) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        File::open(self.path(seq))?
            .take(MAX_FRAME as u64 + 1)
            .read_to_end(&mut data)?;
        if data.len() > MAX_FRAME {
            return Err(invalid("oversized journal record"));
        }
        Ok(data)
    }

    pub fn head(&self) -> io::Result<Head> {
        if self.poisoned {
            return Err(io::Error::other("volume I/O failure, restart required"));
        }
        Ok(Head {
            seq: (self.history.len() - 1) as u64,
            digest: *self.history.last().unwrap(),
        })
    }

    /// Never discard a divergent history, even if the other copy is longer.
    pub fn check_prefix(&self, head: &Head) -> io::Result<()> {
        if head.seq > self.head()?.seq || self.history[head.seq as usize] != head.digest {
            return Err(invalid("replica is ahead, divergent or from another pair"));
        }
        Ok(())
    }

    pub fn record(&self, seq: u64) -> io::Result<Vec<u8>> {
        if seq <= self.base() || seq > self.head()?.seq {
            return Err(invalid("record outside journal suffix"));
        }
        let bytes = self.read(seq)?;
        let index = seq as usize;
        let (digest, body) = bytes
            .split_at_checked(32)
            .ok_or_else(|| invalid("truncated record"))?;
        if digest != self.history[index]
            || checksum(&self.history[index - 1], body) != self.history[index]
        {
            return Err(invalid("journal changed during replay"));
        }
        Ok(bytes)
    }

    pub fn query(&self, request: Request) -> io::Result<Reply> {
        self.head()?;
        self.tree
            .query(request)
            .map_err(io::Error::from_raw_os_error)
    }

    pub fn prepare(&self, change: Change, time: u64) -> io::Result<Vec<u8>> {
        let body = encode(&Record { time, change })?;
        let mut bytes = checksum(&self.head()?.digest, &body).to_vec();
        bytes.extend(body);
        Ok(bytes)
    }

    fn apply(&mut self, bytes: &[u8]) -> io::Result<(Digest, Reply)> {
        let (digest, body) = bytes
            .split_at_checked(32)
            .ok_or_else(|| invalid("truncated record"))?;
        let expected = checksum(&self.head()?.digest, body);
        if digest != expected {
            return Err(invalid("journal checksum mismatch"));
        }
        let record: Record = decode(body)?;
        let reply = self
            .tree
            .apply(record.change, record.time)
            .map_err(io::Error::from_raw_os_error)?;
        Ok((expected, reply))
    }

    pub fn append(&mut self, bytes: &[u8]) -> io::Result<Reply> {
        if bytes.len() > MAX_FRAME {
            return Err(invalid("oversized record"));
        }
        let (digest, reply) = self.apply(bytes)?;
        // Once the in-memory state changes, a local disk error must fence it
        // off from *all* requests until a fresh replay determines what made it.
        self.poisoned = true;
        let temp = self.dir.join(".pending");
        let mut file = File::create_new(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::hard_link(&temp, self.path(self.history.len() as u64))?;
        fs::remove_file(temp)?;
        self.lock.sync_all()?;
        self.history.push(digest);
        self.poisoned = false;
        Ok(reply)
    }
}
