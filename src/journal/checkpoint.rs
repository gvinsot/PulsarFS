//! A checkpoint replaces the mandatory volume marker, so a missing checkpoint
//! can never be mistaken for an empty journal. The role stays in the header.
//! The body is identical on both nodes and includes all historical digests
//! for checking a restored replica before sending it any file contents.
//! Versions 2 and 3 store checksum || postcard(history, tree).
//! PulsarFS/3 extends the old file/directory flag with a symbolic link tag
//! and target. PulsarFS/4 prefixes the body with a zero byte (impossible
//! for a nonempty history) and the number of retired inodes. This also
//! identifies the format during transfer, which omits the role header.
use super::{Digest, Volume, checksum};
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

    fn checkpoint(&self, seq: u64, digest: Digest, tree: &Tree) -> Checkpoint {
        let version = if tree.retired != 0 {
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
        let (digest, history, tree) = self.decode_image(&image)?;
        let checkpoint = self.checkpoint((history.len() - 1) as u64, digest, &tree);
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
        let expected = checksum(&self.history[0], body);
        if digest != expected {
            return Err(invalid("checkpoint checksum mismatch"));
        }
        Ok(expected)
    }

    fn decode_image(&self, image: &[u8]) -> io::Result<(Digest, Vec<Digest>, Tree)> {
        let digest = self.verify_image(image)?;
        let body = &image[32..];
        let (history, tree): (Vec<Digest>, Tree) = if let Some(rest) = body.strip_prefix(&[0]) {
            let (retired, history, mut tree): (NonZeroU64, _, Tree) = decode(rest)?;
            tree.retired = retired.get();
            (history, tree)
        } else {
            decode(body)?
        };
        if history.len() <= self.history.len() || !history.starts_with(&self.history) {
            return Err(invalid("checkpoint does not extend local history"));
        }
        if !tree.valid_successor(&self.tree, (history.len() - self.history.len()) as u64) {
            return Err(invalid("invalid checkpoint tree"));
        }
        Ok((digest, history, tree))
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
        for covered in self.base() + 1..=last {
            fs::remove_file(self.path(covered))?;
        }
        self.lock.sync_all()?;
        self.checkpoint = Some(checkpoint);
        self.poisoned = false;
        Ok(())
    }

    pub fn compact(&mut self) -> io::Result<()> {
        let seq = self.head()?.seq;
        if self.base() == seq {
            if seq != 0 {
                // On a retry, confirm the previous publication is still readable.
                self.image()?;
            }
            return Ok(());
        }
        if !self.tree.valid() {
            return Err(invalid("invalid checkpoint tree"));
        }
        if self.history.len() > MAX_CHECKPOINT / size_of::<Digest>() {
            return Err(invalid("oversized checkpoint"));
        }
        let mut image = vec![0; 32];
        if self.tree.retired != 0 {
            image.push(0);
            postcard::to_io(&self.tree.retired, &mut image).map_err(invalid)?;
        }
        postcard::to_io(&(&self.history, &self.tree), &mut image).map_err(invalid)?;
        if image.len() > MAX_CHECKPOINT {
            return Err(invalid("oversized checkpoint"));
        }
        let digest = checksum(&self.history[0], &image[32..]);
        image[..32].copy_from_slice(&digest);
        self.publish(&image, self.checkpoint(seq, digest, &self.tree))
    }

    pub fn install(&mut self, image: &[u8]) -> io::Result<()> {
        let (digest, history, tree) = self.decode_image(image)?;
        let checkpoint = self.checkpoint((history.len() - 1) as u64, digest, &tree);
        self.publish(image, checkpoint)?;
        self.history = history;
        self.tree = tree;
        Ok(())
    }
}
