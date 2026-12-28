//! Each published record is immutable. Its digest commits to the previous
//! prefix and to the exact bytes replayed on either node.
mod checkpoint;
pub mod diagnosis;

use crate::fs::{Change, Reply, Request, Store, Tree};
use crate::locks::{Mounts, Table};
use crate::rpc::{MAX_FRAME, decode, encode, invalid};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub use checkpoint::Image;

pub type Digest = [u8; 32];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    pub seq: u64,
    digest: Digest,
}

/// Consecutive digests from `first` through the live head. Compaction may
/// discard old checkpoint digests, but never those needed to replay the logs.
struct History {
    first: u64,
    digests: Vec<Digest>,
}

impl History {
    fn last(&self) -> u64 {
        // Loading a checkpoint and appending records both check for overflow.
        self.first + (self.digests.len() as u64 - 1)
    }

    fn since(&self, seq: u64) -> &[Digest] {
        debug_assert!((self.first..=self.last()).contains(&seq));
        &self.digests[(seq - self.first) as usize..]
    }

    fn retain_from(&mut self, first: u64) {
        if first != self.first {
            let skip = (first - self.first) as usize;
            self.digests.drain(..skip);
            self.digests.shrink_to_fit();
            self.first = first;
        }
    }

    /// Require the local head and every other digest available on both sides
    /// to match. The image checksum separately binds an empty volume to its pair.
    fn extends(&self, local: &Self) -> bool {
        let last = local.last();
        let start = self.first.max(local.first);
        self.last() > last
            && (last == 0 || (start <= last && self.since(start).starts_with(local.since(start))))
    }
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
    seed: Digest,
    history: History,
    tree: Tree,
    // Which of the two working directories holds the blocks of `tree`.
    live: usize,
    // Sequence last known to be durable on both nodes. Unknown after a
    // restart: the final record may never have been acknowledged.
    confirmed: Option<u64>,
    // The tree does not include the last record, which is still uncertain.
    hidden: bool,
    poisoned: bool,
}

// Rebuilt at each start. Installing a checkpoint fills the unused one first,
// so that a failed transfer leaves the current contents untouched.
const LIVE: [&str; 2] = [".live-0", ".live-1"];

/// The part of a checkpoint that has arrived. It survives a restart, so that
/// the same transfer can continue.
const PARTIAL: &str = ".transfer";

/// Present once votes decide the role of a volume.
pub const MANDATE: &str = "mandate";
const MEMBER_FILES: [&str; 8] = [
    ".ha",
    "reserved",
    MANDATE,
    "mandate.new",
    "proof",
    "proof.new",
    "peer.sock",
    "submit.sock",
];

fn remove_live(dir: &Path) -> io::Result<()> {
    for name in LIVE {
        match fs::remove_dir_all(dir.join(name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
    }
    Ok(())
}

fn checksum(previous: &Digest, bytes: &[u8]) -> Digest {
    let mut hash = blake3::Hasher::new();
    hash.update(previous);
    hash.update(bytes);
    *hash.finalize().as_bytes()
}

/// Whether an existing volume has never stored a change.
pub fn is_blank(dir: &Path) -> io::Result<bool> {
    // A volume without a checkpoint only has the header.
    let mut start = Vec::new();
    File::open(dir.join("format"))?
        .take(256)
        .read_to_end(&mut start)?;
    if !start.starts_with(b"PulsarFS/1 ") || !start.ends_with(b"\n") {
        return Ok(false);
    }
    for entry in fs::read_dir(dir)? {
        if entry?.file_name().as_encoded_bytes().ends_with(b".log") {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_log(dir: &Path, seq: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(dir.join(format!("{seq:016x}.log")))?
        .take(MAX_FRAME as u64 + 1)
        .read_to_end(&mut data)?;
    if data.len() > MAX_FRAME {
        return Err(invalid("oversized journal record"));
    }
    Ok(data)
}

/// Read a record that must connect these two consecutive digests.
fn read_record(dir: &Path, seq: u64, digests: &[Digest]) -> io::Result<Vec<u8>> {
    let bytes = read_log(dir, seq)?;
    let (digest, body) = bytes
        .split_at_checked(32)
        .ok_or_else(|| invalid("truncated record"))?;
    if digest != digests[1] || checksum(&digests[0], body) != digests[1] {
        return Err(invalid("journal changed during replay"));
    }
    Ok(bytes)
}

/// Everything that another copy lacks, readable without the volume. The
/// files do not change, and only a compaction removes them. That needs both
/// copies, so it cannot run while one of them is behind.
pub struct Source {
    dir: PathBuf,
    pub image: Option<Image>,
    /// The other copy has this change, or gets it with the checkpoint.
    pub first: u64,
    digests: Vec<Digest>,
}

impl Source {
    pub fn last(&self) -> u64 {
        self.first + (self.digests.len() as u64 - 1)
    }

    pub fn head(&self, seq: u64) -> Head {
        Head {
            seq,
            digest: self.digests[(seq - self.first) as usize],
        }
    }

    pub fn record(&self, seq: u64) -> io::Result<Vec<u8>> {
        let index = (seq - self.first) as usize;
        read_record(&self.dir, seq, &self.digests[index - 1..])
    }

    /// Bytes to send.
    pub fn len(&self) -> io::Result<u64> {
        let mut len = self.image.as_ref().map_or(0, |image| image.len);
        for previous in self.first..self.last() {
            len += fs::metadata(self.dir.join(format!("{:016x}.log", previous + 1)))?.len();
        }
        Ok(len)
    }
}

impl Volume {
    pub fn open(dir: &Path, pair: &str, role: &str) -> io::Result<Self> {
        Self::open_inner(dir, pair, Some(role), true)
    }

    /// Open a copy whose role is decided by votes. The role in the header only
    /// records how the volume was created: it never changes, so a promotion
    /// does not have to touch the recovery point.
    pub fn open_member(dir: &Path, pair: &str) -> io::Result<Self> {
        Self::open_inner(dir, pair, None, true)
    }

    /// Take the same exclusive lock as the service. A typo in a maintenance
    /// command must never initialize a new volume.
    pub fn open_existing_primary(dir: &Path, pair: &str) -> io::Result<Self> {
        Self::open_inner(dir, pair, Some("primary"), false)
    }

    fn open_inner(dir: &Path, pair: &str, role: Option<&str>, create: bool) -> io::Result<Self> {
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
        let member = role.is_none();
        if !member && dir.join(MANDATE).try_exists()? {
            return Err(invalid(
                "votes decide the role of this volume, use `pulsarfs node`",
            ));
        }
        let role = role.unwrap_or_else(|| {
            let created = |role| checkpoint::check_header(dir, &format!("{pair} {role}\n")).is_ok();
            if !fresh && created("primary") {
                "primary"
            } else {
                "replica"
            }
        });
        let identity = format!("{pair} {role}\n");
        let format = format!("PulsarFS/1 {identity}");
        if fresh {
            let mut file = File::create_new(&marker)?;
            file.write_all(format.as_bytes())?;
            file.sync_all()?;
            lock.sync_all()?;
            File::open(dir.canonicalize()?.parent().unwrap())?.sync_all()?;
        }

        // Only delete the previous working copy from a verified volume.
        checkpoint::check_header(dir, &identity)?;
        remove_live(dir)?;
        let seed = *blake3::hash(format!("PulsarFS/1 {pair}").as_bytes()).as_bytes();
        let mut volume = Self {
            dir: dir.into(),
            lock,
            identity,
            checkpoint: None,
            seed,
            history: History {
                first: 0,
                digests: vec![seed],
            },
            tree: Tree::with_store(Store::create(&dir.join(LIVE[0]))?),
            live: 0,
            confirmed: None,
            hidden: false,
            poisoned: false,
        };
        if !fresh {
            volume.load_format()?;
            // A crash may have left a renamed checkpoint awaiting directory
            // sync. Make it durable before removing any records it covers.
            volume.lock.sync_all()?;
        }
        let base = volume.base();
        let mut count = 0;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            match entry.file_name().to_str() {
                Some("format" | "api.sock" | "replica.sock" | PARTIAL) => (),
                Some(name) if name == LIVE[volume.live] => (),
                Some(name) if member && MEMBER_FILES.contains(&name) => (),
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
        let last = base
            .checked_add(count)
            .ok_or_else(|| invalid("journal sequence overflow"))?;
        for previous in base..last {
            let bytes = volume.read(previous + 1)?;
            let digest = volume.stage(&bytes)?.0;
            volume.tree.settle()?;
            volume.history.digests.push(digest);
        }
        // Seal any publish interrupted after link() and before the directory sync.
        volume.lock.sync_all()?;
        Ok(volume)
    }

    fn path(&self, seq: u64) -> PathBuf {
        self.dir.join(format!("{seq:016x}.log"))
    }

    fn read(&self, seq: u64) -> io::Result<Vec<u8>> {
        read_log(&self.dir, seq)
    }

    /// What a copy that ends at this change needs to reach the local head.
    pub fn source(&self, seq: u64) -> io::Result<Source> {
        let last = self.head()?.seq;
        let base = self.base();
        let (image, first) = if seq < base {
            (Some(self.image()?), base)
        } else {
            (None, seq.min(last))
        };
        Ok(Source {
            dir: self.dir.clone(),
            image,
            first,
            digests: self.history.since(first).to_vec(),
        })
    }

    pub fn head(&self) -> io::Result<Head> {
        if self.poisoned {
            return Err(io::Error::other("volume I/O failure, restart required"));
        }
        Ok(Head {
            seq: self.history.last(),
            digest: *self.history.digests.last().unwrap(),
        })
    }

    /// Never discard a divergent history, even if the other copy is longer.
    pub fn check_prefix(&self, head: &Head) -> io::Result<()> {
        let last = self.head()?.seq;
        if !self.retains(head.seq) {
            return Err(invalid(format!(
                "replica sequence {} predates the first retained digest ({})",
                head.seq, self.history.first
            )));
        }
        let expected = if head.seq == 0 {
            self.seed
        } else if head.seq <= last {
            self.history.since(head.seq)[0]
        } else {
            return Err(invalid("replica is ahead"));
        };
        if expected != head.digest {
            return Err(invalid("replica is divergent or from another pair"));
        }
        Ok(())
    }

    pub fn record(&self, seq: u64) -> io::Result<Vec<u8>> {
        if seq <= self.base() || seq > self.head()?.seq {
            return Err(invalid("record outside journal suffix"));
        }
        read_record(&self.dir, seq, self.history.since(seq - 1))
    }

    /// Whether the volume was created or last used with the fixed primary role.
    pub fn was_primary(&self) -> bool {
        self.identity.ends_with(" primary\n")
    }

    /// Whether this record directly follows the local head.
    pub fn is_next(&self, bytes: &[u8]) -> io::Result<bool> {
        let head = self.head()?;
        Ok(bytes
            .split_at_checked(32)
            .is_some_and(|(digest, body)| digest == checksum(&head.digest, body)))
    }

    /// Check that the files still contain the history verified at startup.
    /// Checkpoint blocks are too large for this: each read verifies them.
    pub fn verify(&self) -> io::Result<()> {
        if self.base() != 0 {
            self.image()?;
        }
        for seq in self.base()..self.head()?.seq {
            self.record(seq + 1)?;
        }
        Ok(())
    }

    /// Whether the digest at this sequence is still available for a check.
    pub fn retains(&self, seq: u64) -> bool {
        seq == 0 || seq >= self.history.first
    }

    /// The last change known to be durable on both nodes.
    pub fn confirmed(&self) -> Option<Head> {
        self.confirmed.map(|seq| Head {
            seq,
            digest: self.history.since(seq)[0],
        })
    }

    /// Logical size of all volumes, to scale maintenance timeouts.
    pub fn bytes(&self) -> u64 {
        self.tree.bytes()
    }

    pub fn volume_names(&self) -> Vec<Vec<u8>> {
        self.tree.volume_names()
    }

    pub fn has_lock_sessions(&self) -> bool {
        !self.tree.locks.is_empty()
    }

    /// Sessions and Docker nodes.
    pub fn table(&self) -> &Table {
        &self.tree.locks
    }

    pub fn existing(&self, mounts: Mounts) -> Mounts {
        self.tree.existing(mounts)
    }

    pub fn removes_volume(&self, change: &Change) -> bool {
        self.tree.removes_volume(change)
    }

    pub fn query(&self, request: Request) -> io::Result<Reply> {
        let seq = self.head()?.seq;
        if self.tree.staged() || self.hidden {
            return Err(io::Error::other("last change is not confirmed"));
        }
        self.query_at(seq, request)
    }

    /// Record that the replica has acknowledged the current head. Only now
    /// update the block store, after restoring a change that was hidden.
    pub fn confirm(&mut self) -> io::Result<()> {
        let seq = self.head()?.seq;
        if self.hidden {
            let record: Record = decode(&self.record(seq)?[32..])?;
            self.tree
                .stage(record.change, record.time)
                .map_err(io::Error::from_raw_os_error)?;
            self.hidden = false;
        }
        self.settle()?;
        self.confirmed = Some(seq);
        Ok(())
    }

    pub fn has_confirmed(&self) -> bool {
        self.confirmed.is_some()
    }

    /// Whether the tree is exactly the state confirmed by both nodes.
    pub fn has_confirmed_head(&self) -> bool {
        !self.hidden && self.confirmed == Some(self.history.last())
    }

    /// Whether the tree lacks a change that the journal already contains.
    pub fn is_behind(&self) -> bool {
        self.hidden
    }

    /// Answer without any local change whose replication is still uncertain.
    pub fn query_confirmed(&mut self, request: Request) -> io::Result<Reply> {
        let head = self.head()?.seq; // Fails after a disk error.
        let seq = self
            .confirmed
            .ok_or_else(|| io::Error::other("no confirmed state since startup"))?;
        // Each change requires the confirmation of all earlier ones, so at
        // most one can be missing.
        if seq != head && !self.hidden {
            self.tree.rollback();
            self.hidden = true;
        }
        self.query_at(seq, request)
    }

    fn query_at(&self, seq: u64, request: Request) -> io::Result<Reply> {
        if let Request::History = request {
            return Ok(Reply::History {
                seq,
                checkpoint: self.base(),
                // Sequence zero identifies the pair, not a change.
                first_digest: if seq == 0 {
                    0
                } else {
                    self.history.first.max(1)
                },
            });
        }
        self.tree
            .query(request)
            .map_err(io::Error::from_raw_os_error)
    }

    /// Unlinked inodes that still count against the quota.
    pub fn unlinked(&self) -> impl Iterator<Item = u64> {
        self.tree.unlinked()
    }

    /// Highest inode number ever assigned.
    pub fn issued(&self) -> io::Result<u64> {
        self.tree
            .issued()
            .ok_or_else(|| invalid("inode number overflow"))
    }

    pub fn prepare(&self, change: Change, time: u64) -> io::Result<Vec<u8>> {
        let body = encode(&Record { time, change })?;
        let mut bytes = checksum(&self.head()?.digest, &body).to_vec();
        bytes.extend(body);
        Ok(bytes)
    }

    /// Stage a record in the tree only.
    fn stage(&mut self, bytes: &[u8]) -> io::Result<(Digest, Reply)> {
        if self.tree.staged() || self.hidden {
            return Err(io::Error::other("last change is not confirmed"));
        }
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
            .stage(record.change, record.time)
            .map_err(io::Error::from_raw_os_error)?;
        Ok((expected, reply))
    }

    /// Finish the staged change. A partial update of the block store fences
    /// the volume until a replay rebuilds it.
    fn settle(&mut self) -> io::Result<()> {
        self.tree.settle().inspect_err(|e| {
            eprintln!("block store: {e}");
            self.poisoned = true;
        })
    }

    /// Append a record that needs no confirmation, on the replica.
    pub fn append(&mut self, bytes: &[u8]) -> io::Result<Reply> {
        let reply = self.append_unconfirmed(bytes)?;
        self.settle()?;
        self.confirmed = None;
        Ok(reply)
    }

    /// Append a record on the primary. confirm() must follow once the replica
    /// has it. Until then, query_confirmed() still shows the previous state.
    pub fn append_unconfirmed(&mut self, bytes: &[u8]) -> io::Result<Reply> {
        if bytes.len() > MAX_FRAME {
            return Err(invalid("oversized record"));
        }
        let seq = self
            .head()?
            .seq
            .checked_add(1)
            .ok_or_else(|| invalid("journal sequence overflow"))?;
        let (digest, reply) = self.stage(bytes)?;
        // Once the in-memory state changes, a local disk error must fence it
        // off from *all* requests until a fresh replay determines what made it.
        self.poisoned = true;
        let temp = self.dir.join(".pending");
        let mut file = File::create_new(&temp)?;
        if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            // Usually a full disk. Nothing was published, so take it back.
            fs::remove_file(temp)?;
            self.tree.rollback();
            self.poisoned = false;
            return Err(e);
        }
        fs::hard_link(&temp, self.path(seq))?;
        fs::remove_file(temp)?;
        self.lock.sync_all()?;
        self.history.digests.push(digest);
        self.poisoned = false;
        Ok(reply)
    }
}
