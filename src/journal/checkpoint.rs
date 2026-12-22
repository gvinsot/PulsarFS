//! A checkpoint replaces the mandatory volume marker, so a missing checkpoint
//! can never be mistaken for an empty journal. The role stays in the header.
//! The body is identical on both nodes and includes all historical digests
//! for checking a restored replica before sending it any file contents.
//! PulsarFS/2 layout after the header: checksum || postcard(history, tree).
//! Changes to the serialized tree layout require a new format version.
use super::{Digest, Volume, checksum};
use crate::fs::Tree;
use crate::rpc::{decode, invalid};
use std::fs::{self, File};
use std::io::{self, Read, Write};

// 64 MiB logical data, partial blocks, inode metadata and digest history.
// Bound both disk reads and aggregate network transfers, independent of framing.
pub const MAX_CHECKPOINT: usize = 128 * 1024 * 1024;

impl Volume {
    pub fn base(&self) -> u64 {
        self.checkpoint.map_or(0, |(seq, _)| seq)
    }

    fn read_format(&self) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let mut file = File::open(self.dir.join("format"))?;
        // Both versions have the same header length for this pair and role.
        let mut header = vec![0; self.header.len()];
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
        if header != self.header.as_bytes() {
            return Err(invalid("wrong volume format, pair or role"));
        }
        let (digest, history, tree) = self.decode_image(&image)?;
        self.checkpoint = Some(((history.len() - 1) as u64, digest));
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
        let (history, tree): (Vec<Digest>, Tree) = decode(&image[32..])?;
        if history.len() <= self.history.len() || !history.starts_with(&self.history) {
            return Err(invalid("checkpoint does not extend local history"));
        }
        if !tree.valid() {
            return Err(invalid("invalid checkpoint tree"));
        }
        Ok((digest, history, tree))
    }

    /// Only send the exact image published here, even if the file changed
    /// while the service was running.
    pub fn image(&self) -> io::Result<Vec<u8>> {
        self.head()?;
        let (header, bytes) = self.read_format()?;
        if header != self.header.as_bytes() {
            return Err(invalid("missing checkpoint header"));
        }
        if Some(self.verify_image(&bytes)?) != self.checkpoint.map(|(_, digest)| digest) {
            return Err(invalid("checkpoint changed during replay"));
        }
        Ok(bytes)
    }

    /// Publish the new recovery point before unlinking the covered records.
    /// After an I/O failure, reopen the volume to resolve the rename and
    /// finish any interrupted cleanup before allowing further operations.
    fn publish(&mut self, image: &[u8], seq: u64, digest: Digest) -> io::Result<()> {
        let last = self.head()?.seq;
        self.poisoned = true;
        let temp = self.dir.join(".pending");
        let mut file = File::create_new(&temp)?;
        file.write_all(self.header.as_bytes())?;
        file.write_all(image)?;
        file.sync_all()?;
        fs::rename(temp, self.dir.join("format"))?;
        self.lock.sync_all()?;
        for covered in self.base() + 1..=last {
            fs::remove_file(self.path(covered))?;
        }
        self.lock.sync_all()?;
        self.checkpoint = Some((seq, digest));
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
        postcard::to_io(&(&self.history, &self.tree), &mut image).map_err(invalid)?;
        if image.len() > MAX_CHECKPOINT {
            return Err(invalid("oversized checkpoint"));
        }
        let digest = checksum(&self.history[0], &image[32..]);
        image[..32].copy_from_slice(&digest);
        self.publish(&image, seq, digest)
    }

    pub fn install(&mut self, image: &[u8]) -> io::Result<()> {
        let (digest, history, tree) = self.decode_image(image)?;
        self.publish(image, (history.len() - 1) as u64, digest)?;
        self.history = history;
        self.tree = tree;
        Ok(())
    }
}
