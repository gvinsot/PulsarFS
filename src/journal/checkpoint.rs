//! A checkpoint replaces the mandatory volume marker, so a missing checkpoint
//! can never be mistaken for an empty journal. The role stays in the header.
//! The body includes the retained digests for checking a restored replica
//! before sending it any file contents.
//! Versions 2 and 3 store checksum || postcard(history, tree).
//! PulsarFS/3 extends the old file/directory flag with a symbolic link tag
//! and target. PulsarFS/4 prefixes the body with a zero byte (impossible
//! for a nonempty history) and the nonzero number of retired inodes.
//! PulsarFS/5 uses two zeros, the first retained sequence and the retired
//! count. PulsarFS/6 adds a third zero and the active lock table.
//! These prefixes identify the format even without the role header.
use super::{Digest, History, Volume, checksum};
use crate::fs::Tree;
use crate::rpc::{decode, invalid};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::num::NonZeroU64;

// 64 MiB logical data, partial blocks, inode metadata and digest history.
// Bound both disk reads and aggregate network transfers, independent of framing.
pub const MAX_CHECKPOINT: usize = 128 * 1024 * 1024;

pub(super) struct Checkpoint {
    seq: u64,
    digest: Digest,
    header: String,
}

impl Volume {
    pub fn base(&self) -> u64 {
        self.checkpoint.as_ref().map_or(0, |c| c.seq)
    }

    fn checkpoint(&self, seq: u64, first: u64, digest: Digest, tree: &Tree) -> Checkpoint {
        let version = if !tree.locks.is_empty() {
            6
        } else if first != 0 {
            5
        } else if tree.retired != 0 {
            4
        } else if tree.has_symlinks() {
            3
        } else {
            2
        };
        Checkpoint {
            seq,
            digest,
            header: format!("PulsarFS/{version} {}", self.identity),
        }
    }

    fn read_format(&self) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let mut file = File::open(self.dir.join("format"))?;
        // All versions have the same header length for this pair and role.
        let mut header = vec![0; "PulsarFS/1 ".len() + self.identity.len()];
        file.read_exact(&mut header)?;
        let len = file.metadata()?.len().saturating_sub(header.len() as u64);
        if len > MAX_CHECKPOINT as u64 {
            return Err(invalid("oversized checkpoint"));
        }
        let mut image = Vec::with_capacity(len as usize);
        file.take(len + 1).read_to_end(&mut image)?;
        if image.len() as u64 != len {
            return Err(invalid("volume marker changed during read"));
        }
        Ok((header, image))
    }

    pub(super) fn load_format(&mut self, legacy: &str) -> io::Result<()> {
        let (header, image) = self.read_format()?;
        if header == legacy.as_bytes() && image.is_empty() {
            return Ok(());
        }
        let (checkpoint, history, tree) = self.decode_image(&image)?;
        if header != checkpoint.header.as_bytes() {
            return Err(invalid("wrong volume format, pair or role"));
        }
        self.checkpoint = Some(checkpoint);
        self.history = history;
        self.tree = tree;
        Ok(())
    }

    fn verify_image(&self, image: &[u8]) -> io::Result<Digest> {
        let (digest, body) = image
            .split_at_checked(32)
            .ok_or_else(|| invalid("truncated checkpoint"))?;
        let expected = checksum(&self.seed, body);
        if digest != expected {
            return Err(invalid("checkpoint checksum mismatch"));
        }
        Ok(expected)
    }

    fn decode_image(&self, image: &[u8]) -> io::Result<(Checkpoint, History, Tree)> {
        let digest = self.verify_image(image)?;
        let body = &image[32..];
        let (first, retired, digests, mut tree): (u64, u64, Vec<Digest>, Tree) = match body {
            [0, 0, 0, rest @ ..] => {
                let (first, retired, locks, digests, mut tree): (
                    _,
                    _,
                    crate::locks::Table,
                    _,
                    Tree,
                ) = decode(rest)?;
                if first == 1 || locks.is_empty() {
                    return Err(invalid("invalid lock checkpoint"));
                }
                tree.locks = locks;
                (first, retired, digests, tree)
            }
            [0, 0, rest @ ..] => {
                let (first, retired, digests, tree) = decode(rest)?;
                if first < 2 {
                    return Err(invalid("invalid first retained sequence"));
                }
                (first, retired, digests, tree)
            }
            [0, rest @ ..] => {
                let (retired, digests, tree): (NonZeroU64, _, _) = decode(rest)?;
                (0, retired.get(), digests, tree)
            }
            _ => {
                let (digests, tree) = decode(body)?;
                (0, 0, digests, tree)
            }
        };
        if digests.is_empty()
            || first.checked_add(digests.len() as u64 - 1).is_none()
            || (first == 0 && digests[0] != self.seed)
        {
            return Err(invalid("invalid checkpoint digest history"));
        }
        let history = History { first, digests };
        if !history.extends(&self.history) {
            return Err(invalid("checkpoint does not extend local history"));
        }
        tree.retired = retired;
        if !tree.valid_successor(&self.tree, history.last() - self.history.last()) {
            return Err(invalid("invalid checkpoint tree"));
        }
        let checkpoint = self.checkpoint(history.last(), first, digest, &tree);
        Ok((checkpoint, history, tree))
    }

    /// Only send the exact image published here, even if the file changed
    /// while the service was running.
    pub fn image(&self) -> io::Result<Vec<u8>> {
        self.head()?;
        // The journal suffix may already contain the first symbolic link.
        // Verify against the published header, independent of the live tree.
        let checkpoint = self
            .checkpoint
            .as_ref()
            .ok_or_else(|| invalid("missing checkpoint"))?;
        let (header, bytes) = self.read_format()?;
        if header != checkpoint.header.as_bytes() {
            return Err(invalid("missing checkpoint header"));
        }
        if self.verify_image(&bytes)? != checkpoint.digest {
            return Err(invalid("checkpoint changed during replay"));
        }
        Ok(bytes)
    }

    /// Publish the new recovery point before unlinking the covered records.
    /// After an I/O failure, reopen the volume to resolve the rename and
    /// finish any interrupted cleanup before allowing further operations.
    fn publish(&mut self, image: &[u8], checkpoint: Checkpoint) -> io::Result<()> {
        let last = self.head()?.seq;
        self.poisoned = true;
        let temp = self.dir.join(".pending");
        let mut file = File::create_new(&temp)?;
        file.write_all(checkpoint.header.as_bytes())?;
        file.write_all(image)?;
        file.sync_all()?;
        fs::rename(temp, self.dir.join("format"))?;
        self.lock.sync_all()?;
        for previous in self.base()..last {
            fs::remove_file(self.path(previous + 1))?;
        }
        self.lock.sync_all()?;
        self.checkpoint = Some(checkpoint);
        self.poisoned = false;
        Ok(())
    }

    pub fn compact(&mut self, keep: Option<NonZeroU64>) -> io::Result<()> {
        let seq = self.head()?.seq;
        // Keep the legacy format until at least one real change is omitted.
        // A larger limit cannot recover digests discarded by a previous run.
        let first = match keep {
            Some(n) if n.get() < seq => self.history.first.max(seq - n.get() + 1),
            _ => self.history.first,
        };
        if self.base() == seq {
            if seq != 0 {
                // On a retry, confirm the previous publication is still readable.
                self.image()?;
            }
            if first == self.history.first {
                return Ok(());
            }
        }
        if !self.tree.valid() {
            return Err(invalid("invalid checkpoint tree"));
        }
        let digests = self.history.since(first);
        if digests.len() > MAX_CHECKPOINT / size_of::<Digest>() {
            return Err(invalid("oversized checkpoint"));
        }
        let mut image = vec![0; 32];
        if !self.tree.locks.is_empty() {
            image.extend_from_slice(&[0, 0, 0]);
            postcard::to_io(&(first, self.tree.retired, &self.tree.locks), &mut image)
                .map_err(invalid)?;
        } else if first != 0 {
            image.extend_from_slice(&[0, 0]);
            postcard::to_io(&(first, self.tree.retired), &mut image).map_err(invalid)?;
        } else if self.tree.retired != 0 {
            image.push(0);
            postcard::to_io(&self.tree.retired, &mut image).map_err(invalid)?;
        }
        postcard::to_io(&(digests, &self.tree), &mut image).map_err(invalid)?;
        if image.len() > MAX_CHECKPOINT {
            return Err(invalid("oversized checkpoint"));
        }
        let digest = checksum(&self.seed, &image[32..]);
        image[..32].copy_from_slice(&digest);
        self.publish(&image, self.checkpoint(seq, first, digest, &self.tree))?;
        // Only release memory after the new marker and its directory are durable.
        self.history.retain_from(first);
        Ok(())
    }

    pub fn install(&mut self, image: &[u8]) -> io::Result<()> {
        let (checkpoint, history, tree) = self.decode_image(image)?;
        self.publish(image, checkpoint)?;
        self.history = history;
        self.tree = tree;
        Ok(())
    }
}

#[test]
fn limited_checkpoint_checks_sequence_ranges_before_publication() {
    use crate::fs::{Change, Entry, ROOT, Reply, Request};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("b");
    let open = || Volume::open(&dir, "test", "replica").unwrap();
    let mut volume = open();
    let seed = volume.seed;
    let image = |first: u64, count| {
        let digests = vec![[1u8; 32]; count];
        let body = crate::rpc::encode(&(0u8, 0u8, first, 0u64, digests, Tree::new())).unwrap();
        [checksum(&seed, &body).as_slice(), &body].concat()
    };
    for (first, count) in [(0, 2), (1, 2), (2, 0), (u64::MAX, 2)] {
        assert!(volume.install(&image(first, count)).is_err());
        assert_eq!(volume.head().unwrap().seq, 0);
    }

    // At the last representable sequence a restart still works, but another
    // record cannot wrap around to sequence zero or mutate the live tree.
    volume.install(&image(u64::MAX, 1)).unwrap();
    drop(volume);
    let mut volume = open();
    let head = volume.head().unwrap();
    assert_eq!(head.seq, u64::MAX);
    let change = Change::Create {
        entry: Entry {
            parent: ROOT,
            name: b"f".to_vec(),
        },
        dir: false,
        mode: 0o600,
    };
    let bytes = volume.prepare(change, 1).unwrap();
    assert!(volume.append(&bytes).is_err());
    assert_eq!(volume.head().unwrap(), head);
    assert!(matches!(
        volume.query(Request::Sync),
        Ok(Reply::Usage { inodes: 1, .. })
    ));
}
