//! A checkpoint replaces the mandatory volume marker, so a missing checkpoint
//! can never be mistaken for an empty journal. The role stays in the header.
//! The body includes the retained digests for checking a restored replica
//! before sending it any file contents.
//! Versions 2 and 3 store checksum || postcard(history, tree).
//! PulsarFS/3 extends the old file/directory flag with a symbolic link tag
//! and target. PulsarFS/4 prefixes the body with a zero byte (impossible
//! for a nonempty history) and the nonzero number of retired inodes.
//! PulsarFS/5 uses two zeros, the first retained sequence and the retired
//! count. PulsarFS/6 adds a third zero and the active lock table. The first
//! sequence can also be zero there, but never one. PulsarFS/7 therefore puts a
//! one before the same fields, and adds the limits of each volume to the tree.
//! PulsarFS/8 repeats that one, and adds the owner of each inode to the tree.
//! PulsarFS/9 repeats it once more, and adds the Docker nodes after the locks.
//! These prefixes identify the format even without the role header.
//!
//! Images are as large as the allocated data, so every path streams them:
//! compaction, transfers and loading. Each path indexes the same bytes
//! in place, keeping a handle to the file that contains them.
use super::{Digest, History, LIVE, PARTIAL, Volume};
use crate::fs::{Positioned, Store, Tree};
use crate::locks::Table;
use crate::rpc::{decode, encode, invalid, read_value};
use rustix::fs::{FallocateFlags, fallocate};
use rustix::io::Errno;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

// The digest history stays in memory. At this length (128 MiB), compaction
// requires a limit on it. The size of the file contents does not matter.
const MAX_DIGESTS: usize = 4 * 1024 * 1024;
const BUFFER: usize = 1024 * 1024;
// Write back large images in steps, so that no single fsync outlasts the
// peer's timeout and dirty pages stay limited.
const SYNC_INTERVAL: usize = 64 * 1024 * 1024;

pub(super) struct Checkpoint {
    seq: u64,
    digest: Digest,
    header: String,
}

fn header_len(identity: &str) -> usize {
    // All versions have the same header length for this pair and role.
    "PulsarFS/1 ".len() + identity.len()
}

fn open_format(dir: &Path, identity: &str) -> io::Result<(Vec<u8>, File)> {
    let mut file = File::open(dir.join("format"))?;
    let mut header = vec![0; header_len(identity)];
    file.read_exact(&mut header)?;
    Ok((header, file))
}

pub(super) fn check_header(dir: &Path, identity: &str) -> io::Result<()> {
    let (header, _) = open_format(dir, identity)?;
    if !header.starts_with(b"PulsarFS/") || !header.ends_with(format!(" {identity}").as_bytes()) {
        return Err(invalid("wrong volume format, pair or role"));
    }
    Ok(())
}

/// Hash the body of an image while it is written to the pending checkpoint.
struct Sink {
    hash: blake3::Hasher,
    file: Option<File>,
    unsynced: usize,
}

impl Sink {
    fn new(seed: &Digest, file: Option<File>) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(seed);
        Self {
            hash,
            file,
            unsynced: 0,
        }
    }

    fn digest(&self) -> Digest {
        *self.hash.finalize().as_bytes()
    }
}

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.hash.update(bytes);
        if let Some(file) = &mut self.file {
            file.write_all(bytes)?;
            self.unsynced += bytes.len();
            if self.unsynced >= SYNC_INTERVAL {
                file.sync_data()?;
                self.unsynced = 0;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Copy everything the decoder consumes to a sink.
struct Tee<'a, R> {
    input: R,
    sink: &'a mut Sink,
}

impl<R: Read> Read for Tee<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let len = self.input.read(buffer)?;
        self.sink.write_all(&buffer[..len])?;
        Ok(len)
    }
}

/// The exact image published by this process, verified while it is read:
/// a consumer must only accept the data after end-of-file without an error.
pub struct Image {
    // Already checked against the digest published by this process.
    prefix: io::Cursor<Digest>,
    file: File,
    hash: blake3::Hasher,
    /// Length of the whole stream.
    pub len: u64,
}

impl Image {
    pub fn digest(&self) -> Digest {
        *self.prefix.get_ref()
    }
}

/// An image that arrives in pieces. The file has the layout of a checkpoint
/// without its header, so its length says how much has arrived.
pub struct Partial {
    file: File,
    path: PathBuf,
    pub done: u64,
    pub total: u64,
    unsynced: usize,
}

impl Partial {
    /// Do not keep a full disk full: the votes of this copy need some space.
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() as u64 > self.total - self.done {
            return Err(invalid("checkpoint longer than announced"));
        }
        self.unsynced += bytes.len();
        let mut result = self.file.write_all(bytes);
        if result.is_ok() && self.unsynced >= SYNC_INTERVAL {
            self.unsynced = 0;
            result = self.file.sync_data();
        }
        if let Err(e) = result {
            fs::remove_file(&self.path)?;
            return Err(no_space(self.total, &e));
        }
        self.done += bytes.len() as u64;
        Ok(())
    }
}

fn no_space(total: u64, e: &io::Error) -> io::Error {
    io::Error::new(
        e.kind(),
        format!("cannot store the checkpoint of {total} bytes: {e}"),
    )
}

/// The fields before the tree.
pub(super) struct Prefix {
    layout: u8,
    retired: u64,
    locks: Table,
    pub(super) history: History,
}

impl Read for Image {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let len = self.prefix.read(buffer)?;
        if len != 0 {
            return Ok(len);
        }
        let len = self.file.read(buffer)?;
        self.hash.update(&buffer[..len]);
        if len == 0
            && !buffer.is_empty()
            && self.hash.finalize().as_bytes() != self.prefix.get_ref()
        {
            return Err(invalid("checkpoint changed during replay"));
        }
        Ok(len)
    }
}

fn version(first: u64, tree: &Tree) -> u8 {
    if !tree.locks.nodes.is_empty() {
        9
    } else if tree.has_owners() {
        8
    } else if tree.has_volumes() {
        7
    } else if !tree.locks.is_empty() {
        6
    } else if first != 0 {
        5
    } else if tree.retired != 0 {
        4
    } else if tree.has_symlinks() {
        3
    } else {
        2
    }
}

/// Read the history of an image. The caller checks the digest of the image.
pub(super) fn read_prefix(input: &mut impl Read, seed: &Digest) -> io::Result<Prefix> {
    let (mut first, mut retired, mut locks) = (0u64, 0u64, Table::default());
    // Versions 2 and 3 have the same layout.
    let mut layout = 3;
    let tag: u8 = read_value(input)?;
    // Without a prefix, this byte already belongs to the digest count.
    let mut count = &[tag][..];
    if tag == 0 {
        count = &[];
        layout = 4;
        retired = read_value(input)?;
    }
    if tag == 0 && retired == 0 {
        layout = 5;
        first = read_value(input)?;
        if first == 0 {
            layout = 6;
            first = read_value(input)?;
            if first == 1 {
                layout = 7;
                first = read_value(input)?;
                if first == 1 {
                    layout = 8;
                    first = read_value(input)?;
                    if first == 1 {
                        layout = 9;
                        first = read_value(input)?;
                    }
                }
            }
        }
        if first == 1 {
            return Err(invalid("invalid first retained sequence"));
        }
        retired = read_value(input)?;
        if layout >= 6 {
            locks = read_value(input)?;
        }
        if layout >= 9 {
            // The stream decoder cannot borrow strings, so nest the bytes.
            let nodes: Vec<u8> = read_value(input)?;
            locks.nodes = decode(&nodes)?;
        }
    }
    let count: usize = read_value(&mut count.chain(&mut *input))?;
    if count == 0 || count > MAX_DIGESTS || first.checked_add(count as u64 - 1).is_none() {
        return Err(invalid("invalid checkpoint digest history"));
    }
    let mut digests = Vec::new();
    for _ in 0..count {
        let mut digest = [0; 32];
        input.read_exact(&mut digest)?;
        digests.push(digest);
    }
    if first == 0 && digests[0] != *seed {
        return Err(invalid("invalid checkpoint digest history"));
    }
    Ok(Prefix {
        layout,
        retired,
        locks,
        history: History { first, digests },
    })
}

impl Volume {
    pub fn base(&self) -> u64 {
        self.checkpoint.as_ref().map_or(0, |c| c.seq)
    }

    fn checkpoint(&self, seq: u64, first: u64, digest: Digest, tree: &Tree) -> Checkpoint {
        let version = version(first, tree);
        Checkpoint {
            seq,
            digest,
            header: format!("PulsarFS/{version} {}", self.identity),
        }
    }

    pub(super) fn load_format(&mut self) -> io::Result<()> {
        let (header, file) = open_format(&self.dir, &self.identity)?;
        let legacy = format!("PulsarFS/1 {}", self.identity);
        if header == legacy.as_bytes() && file.metadata()?.len() == header.len() as u64 {
            return Ok(());
        }
        let (checkpoint, history, tree, _) = self.decode_image(&file, file.try_clone()?, None)?;
        if header != checkpoint.header.as_bytes() {
            return Err(invalid("wrong volume format, pair or role"));
        }
        self.accept(checkpoint, history, tree);
        Ok(())
    }

    fn accept(&mut self, checkpoint: Checkpoint, history: History, tree: Tree) {
        self.checkpoint = Some(checkpoint);
        self.history = history;
        self.tree = tree;
        self.live = 1 - self.live;
        self.confirmed = None;
        self.hidden = false;
    }

    /// Decode an image and pin its local backing file. During a transfer this
    /// is the pending output file, which only lacks its final header.
    fn decode_image(
        &self,
        mut input: impl Read,
        backing: File,
        mut output: Option<File>,
    ) -> io::Result<(Checkpoint, History, Tree, Option<File>)> {
        let mut digest = [0; 32];
        input.read_exact(&mut digest)?;
        if let Some(file) = &mut output {
            file.write_all(&vec![0; header_len(&self.identity)])?;
            file.write_all(&digest)?;
        }
        let mut sink = Sink::new(&self.seed, output);
        let mut body = BufReader::with_capacity(
            BUFFER,
            Tee {
                input,
                sink: &mut sink,
            },
        );
        let input = &mut Positioned {
            inner: &mut body,
            position: (header_len(&self.identity) + digest.len()) as u64,
        };
        let Prefix {
            layout,
            retired,
            locks,
            history,
        } = read_prefix(input, &self.seed)?;
        let first = history.first;
        if !history.extends(&self.history) {
            return Err(invalid("checkpoint does not extend local history"));
        }
        let store = Store::backed(&self.dir.join(LIVE[1 - self.live]), backing)?;
        let mut tree = Tree::load(input, store, layout)?;
        if input.read(&mut [0])? != 0 {
            return Err(invalid("trailing bytes"));
        }
        drop(body);
        if sink.digest() != digest {
            return Err(invalid("checkpoint checksum mismatch"));
        }
        tree.retired = retired;
        tree.locks = locks;
        if version(first, &tree).max(3) != layout
            || !tree.valid_successor(&self.tree, history.last() - self.history.last())
        {
            return Err(invalid("invalid checkpoint tree"));
        }
        let checkpoint = self.checkpoint(history.last(), first, digest, &tree);
        Ok((checkpoint, history, tree, sink.file))
    }

    /// Only send the exact image published here, even if the file changed
    /// while the service was running.
    pub fn image(&self) -> io::Result<Image> {
        self.head()?;
        // The journal suffix may already contain the first symbolic link.
        // Verify against the published header, independent of the live tree.
        let checkpoint = self
            .checkpoint
            .as_ref()
            .ok_or_else(|| invalid("missing checkpoint"))?;
        let (header, mut file) = open_format(&self.dir, &self.identity)?;
        let mut digest = [0; 32];
        file.read_exact(&mut digest)?;
        if header != checkpoint.header.as_bytes() || digest != checkpoint.digest {
            return Err(invalid("checkpoint changed during replay"));
        }
        Ok(Image {
            len: file.metadata()?.len() - header.len() as u64,
            prefix: io::Cursor::new(digest),
            file,
            hash: Sink::new(&self.seed, None).hash,
        })
    }

    /// Write a new recovery point next to the current one. Running out of
    /// disk space here must leave the volume usable.
    fn write_pending<T>(
        &mut self,
        write: impl FnOnce(&Self, File) -> io::Result<T>,
    ) -> io::Result<T> {
        self.head()?;
        let temp = self.dir.join(".pending");
        let file = File::create_new(&temp).inspect_err(|_| self.poisoned = true)?;
        let result = write(self, file);
        if result.is_err() && fs::remove_file(temp).is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Publish the staged recovery point before unlinking the covered records.
    /// After an I/O failure, reopen the volume to resolve the rename and
    /// finish any interrupted cleanup before allowing further operations.
    fn publish(&mut self, name: &str) -> io::Result<()> {
        let last = self.head()?.seq;
        self.poisoned = true;
        fs::rename(self.dir.join(name), self.dir.join("format"))?;
        self.lock.sync_all()?;
        for previous in self.base()..last {
            fs::remove_file(self.path(previous + 1))?;
        }
        // What remains of another transfer is now out of date.
        match fs::remove_file(self.dir.join(PARTIAL)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
        self.lock.sync_all()?;
        self.poisoned = false;
        Ok(())
    }

    fn write_image(&self, seq: u64, first: u64, mut file: File) -> io::Result<(Checkpoint, Store)> {
        let digests = self.history.since(first);
        let header = header_len(&self.identity);
        file.write_all(&vec![0; header + size_of::<Digest>()])?;
        let mut store = Store::backed(&self.dir.join(LIVE[1 - self.live]), file.try_clone()?)?;
        let mut out = Positioned {
            inner: BufWriter::with_capacity(BUFFER, Sink::new(&self.seed, Some(file))),
            position: (header + size_of::<Digest>()) as u64,
        };
        let retired = self.tree.retired;
        let locks = &self.tree.locks;
        let version = version(first, &self.tree);
        if version == 9 {
            let prefix = (0u8, 0u8, 0u8, 1u8, 1u8, 1u8, first, retired, locks);
            out.write_all(&encode(&prefix)?)?;
            out.write_all(&encode(&encode(&locks.nodes)?)?)?;
        } else if version == 8 {
            let prefix = (0u8, 0u8, 0u8, 1u8, 1u8, first, retired, locks);
            out.write_all(&encode(&prefix)?)?;
        } else if version == 7 {
            out.write_all(&encode(&(0u8, 0u8, 0u8, 1u8, first, retired, locks))?)?;
        } else if !locks.is_empty() {
            out.write_all(&encode(&(0u8, 0u8, 0u8, first, retired, locks))?)?;
        } else if first != 0 {
            out.write_all(&encode(&(0u8, 0u8, first, retired))?)?;
        } else if retired != 0 {
            out.write_all(&encode(&(0u8, retired))?)?;
        }
        out.write_all(&encode(&digests.len())?)?;
        for digest in digests {
            out.write_all(digest)?;
        }
        self.tree.save(&mut out, version, &mut store)?;
        let sink = out.inner.into_inner().map_err(|e| e.into_error())?;
        let checkpoint = self.checkpoint(seq, first, sink.digest(), &self.tree);
        let file = sink.file.unwrap();
        file.write_all_at(&checkpoint.digest, header as u64)?;
        seal(&file, &checkpoint)?;
        Ok((checkpoint, store))
    }

    pub fn compact(&mut self, keep: Option<NonZeroU64>) -> io::Result<()> {
        let seq = self.head()?.seq;
        if self.tree.staged() || self.hidden {
            return Err(io::Error::other("last change is not confirmed"));
        }
        // Keep the legacy format until at least one real change is omitted.
        // A larger limit cannot recover digests discarded by a previous run.
        let first = match keep {
            Some(n) if n.get() < seq => self.history.first.max(seq - n.get() + 1),
            _ => self.history.first,
        };
        if self.base() == seq {
            if seq != 0 {
                // On a retry, confirm the previous publication is still readable.
                io::copy(&mut self.image()?, &mut io::sink())?;
            }
            if first == self.history.first {
                return Ok(());
            }
        }
        if !self.tree.valid() {
            return Err(invalid("invalid checkpoint tree"));
        }
        if self.history.since(first).len() > MAX_DIGESTS {
            return Err(invalid("digest history too long, use --keep-digests"));
        }
        let (checkpoint, store) =
            self.write_pending(|volume, file| volume.write_image(seq, first, file))?;
        self.publish(".pending")?;
        self.checkpoint = Some(checkpoint);
        self.tree.replace_store(store);
        self.live = 1 - self.live;
        // Only release memory after the new marker and its directory are durable.
        self.history.retain_from(first);
        Ok(())
    }

    pub fn install(&mut self, image: impl Read) -> io::Result<()> {
        let (checkpoint, history, tree) = self.write_pending(|volume, file| {
            let (checkpoint, history, tree, file) =
                volume.decode_image(image, file.try_clone()?, Some(file))?;
            seal(&file.unwrap(), &checkpoint)?;
            Ok((checkpoint, history, tree))
        })?;
        self.publish(".pending")?;
        self.accept(checkpoint, history, tree);
        Ok(())
    }

    /// Continue to receive this image, or start again if the last attempt
    /// was for another one. Reserve the space first: a full disk must show
    /// before the transfer, not at its end.
    pub fn partial(&self, digest: &Digest, total: u64) -> io::Result<Partial> {
        self.head()?;
        let path = self.dir.join(PARTIAL);
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let header = header_len(&self.identity) as u64;
        let mut known = Digest::default();
        let same = file.read_exact_at(&mut known, header).is_ok() && known == *digest;
        let mut done = file.metadata()?.len().saturating_sub(header);
        let reserve = || -> io::Result<()> {
            let len = header
                .checked_add(total)
                .ok_or_else(|| invalid("invalid checkpoint length"))?;
            match fallocate(&file, FallocateFlags::KEEP_SIZE, 0, len) {
                Ok(()) | Err(Errno::OPNOTSUPP | Errno::NOSYS) => Ok(()),
                Err(e) => Err(e.into()),
            }
        };
        if !same || done > total {
            file.set_len(0)?;
            file.set_len(header)?;
            done = 0;
        }
        if let Err(e) = reserve() {
            fs::remove_file(&path)?;
            return Err(no_space(total, &e));
        }
        file.seek(io::SeekFrom::End(0))?;
        Ok(Partial {
            file,
            path,
            done,
            total,
            unsynced: 0,
        })
    }

    /// Verify the whole image, from the first byte, before it replaces the
    /// current recovery point. A damaged one starts again from nothing.
    pub fn finish(&mut self, mut partial: Partial) -> io::Result<()> {
        if partial.done != partial.total {
            return Err(invalid("incomplete checkpoint"));
        }
        let file = &mut partial.file;
        file.seek(io::SeekFrom::Start(header_len(&self.identity) as u64))?;
        let decoded = self.decode_image(&*file, file.try_clone()?, None);
        let (checkpoint, history, tree, _) = match decoded {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                fs::remove_file(&partial.path)?;
                return Err(e);
            }
            result => result?,
        };
        seal(file, &checkpoint)?;
        self.publish(PARTIAL)?;
        self.accept(checkpoint, history, tree);
        Ok(())
    }

    /// Start a new copy from a checkpoint file of the same pair.
    pub fn import(&mut self, checkpoint: &Path) -> io::Result<()> {
        let mut file = File::open(checkpoint)?;
        let header = read_header(&mut file)?;
        let pair = self.identity.split(' ').next().unwrap();
        if header.split(' ').nth(1) != Some(pair) {
            return Err(invalid("not a checkpoint of this pair"));
        }
        if header.starts_with("PulsarFS/1 ") {
            return Err(invalid(
                "this volume was never compacted, it has no checkpoint",
            ));
        }
        self.install(file)
    }
}

/// Read `PulsarFS/VERSION PAIR ROLE`, for any pair and role.
pub(super) fn read_header(file: &mut File) -> io::Result<String> {
    let mut header = Vec::new();
    let mut byte = [0];
    loop {
        file.read_exact(&mut byte)?;
        if byte == *b"\n" {
            break;
        }
        header.push(byte[0]);
        if header.len() > 128 {
            return Err(invalid("not a PulsarFS volume"));
        }
    }
    let header = String::from_utf8(header).map_err(invalid)?;
    if !header.starts_with("PulsarFS/") || header.split(' ').count() != 3 {
        return Err(invalid("not a PulsarFS volume"));
    }
    Ok(header)
}

/// The version in the header is only known after the whole tree.
fn seal(file: &File, checkpoint: &Checkpoint) -> io::Result<()> {
    file.write_all_at(checkpoint.header.as_bytes(), 0)?;
    file.sync_all()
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
        let mut body = encode(&(0u8, 0u8, first, 0u64, digests)).unwrap();
        body.extend(Tree::new().encoded(5));
        [super::checksum(&seed, &body).as_slice(), &body].concat()
    };
    for (first, count) in [(0, 2), (1, 2), (2, 0), (u64::MAX, 2)] {
        assert!(volume.install(image(first, count).as_slice()).is_err());
        assert_eq!(volume.head().unwrap().seq, 0);
    }

    // At the last representable sequence a restart still works, but another
    // record cannot wrap around to sequence zero or mutate the live tree.
    volume.install(image(u64::MAX, 1).as_slice()).unwrap();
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
