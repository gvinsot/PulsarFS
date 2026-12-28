//! Compare the journals of two stopped copies without changing any file. The
//! service never merges or discards a different history, so an operator needs
//! to see where it starts and what it contains.
use super::checkpoint::{read_header, read_prefix};
use super::{Digest, History, Record, checksum, read_log};
use crate::fs::Change;
use crate::rpc::{decode, invalid};
use std::fmt::Write;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Do not flood the terminal with the whole branch.
const SHOWN: usize = 100;

struct Entry {
    seq: u64,
    time: u64,
    kind: String,
    // Whether the record only concerns sessions, locks or mounts.
    session: bool,
}

struct Copy {
    history: History,
    base: u64,
    // The records after the checkpoint.
    records: Vec<Entry>,
    damage: Option<String>,
}

fn read_checkpoint(dir: &Path, pair: &str, seed: &Digest) -> io::Result<Option<History>> {
    let mut file = File::open(dir.join("format"))?;
    let header = read_header(&mut file)?;
    if header.split(' ').nth(1) != Some(pair) {
        return Err(invalid("this volume belongs to another pair"));
    }
    if header.starts_with("PulsarFS/1 ") {
        return Ok(None);
    }
    let mut digest = Digest::default();
    file.read_exact(&mut digest)?;
    let body = file.stream_position()?;
    let mut hash = blake3::Hasher::new();
    hash.update(seed);
    hash.update_reader(&file)?;
    if *hash.finalize().as_bytes() != digest {
        return Err(invalid("damaged checkpoint"));
    }
    file.seek(SeekFrom::Start(body))?;
    let prefix = read_prefix(&mut BufReader::new(file), seed)?;
    Ok(Some(prefix.history))
}

/// Drivers and mounts write these records just by starting and stopping. No
/// file, attribute or limit depends on them.
fn only_session(change: &Change) -> bool {
    matches!(
        change,
        Change::OpenLocks(_)
            | Change::CloseLocks(_)
            | Change::SetLock { .. }
            | Change::Fence(_)
            | Change::Enroll { .. }
            | Change::Mounts { .. }
            | Change::Leave { .. }
    )
}

/// The kind of a change, without names or contents.
fn describe(seq: u64, body: &[u8]) -> io::Result<Entry> {
    let record: Record = decode(body)?;
    let mut text = format!("{:?}", record.change);
    let end = text.find(|c: char| !c.is_alphanumeric());
    text.truncate(end.unwrap_or(text.len()));
    Ok(Entry {
        seq,
        time: record.time,
        kind: text,
        session: only_session(&record.change),
    })
}

fn read_copy(dir: &Path, pair: &str) -> io::Result<Copy> {
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(dir)?;
    lock.try_lock_shared().map_err(|_| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("{} is in use, stop its service first", dir.display()),
        )
    })?;
    let seed = *blake3::hash(format!("PulsarFS/1 {pair}").as_bytes()).as_bytes();
    let history = read_checkpoint(dir, pair, &seed)?;
    let mut copy = Copy {
        base: history.as_ref().map_or(0, History::last),
        history: history.unwrap_or(History {
            first: 0,
            digests: vec![seed],
        }),
        records: Vec::new(),
        damage: None,
    };
    loop {
        let seq = copy.history.last() + 1;
        let previous = *copy.history.digests.last().unwrap();
        let next = read_log(dir, seq).and_then(|bytes| {
            let (digest, body) = bytes
                .split_at_checked(32)
                .ok_or_else(|| invalid("truncated record"))?;
            if digest != checksum(&previous, body) {
                return Err(invalid("checksum mismatch"));
            }
            Ok((digest.try_into().unwrap(), describe(seq, body)?))
        });
        match next {
            Ok((digest, entry)) => {
                copy.history.digests.push(digest);
                copy.records.push(entry);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => {
                copy.damage = Some(format!("record {seq}: {e}"));
                return Ok(copy);
            }
        }
    }
    // A later record without its predecessor cannot be replayed.
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(seq) = name.to_str().and_then(|n| n.strip_suffix(".log"))
            && u64::from_str_radix(seq, 16).is_ok_and(|seq| seq > copy.history.last())
        {
            copy.damage = Some(format!("record {} is missing", copy.history.last() + 1));
        }
    }
    Ok(copy)
}

/// The last change that both histories contain, if they still can tell.
fn common(a: &History, b: &History) -> Option<u64> {
    let first = a.first.max(b.first);
    let last = a.last().min(b.last());
    if first > last {
        return None;
    }
    let pairs = a.since(first).iter().zip(b.since(first));
    let equal = pairs.take_while(|(a, b)| a == b).count() as u64;
    (equal != 0).then(|| first + equal - 1)
}

/// Whether both copies contain the same files, although one may have more
/// records. Records in a checkpoint and after a damage cannot be examined.
fn files(copies: &[(&Path, Copy)], end: u64) -> &'static str {
    let mut own = copies.iter().flat_map(|(_, copy)| &copy.records);
    if copies
        .iter()
        .any(|(_, copy)| copy.damage.is_some() || copy.base > end)
    {
        "unknown"
    } else if own.all(|entry| entry.seq <= end || entry.session) {
        "equal"
    } else {
        "different"
    }
}

pub fn report(dir: &Path, other: Option<&Path>, pair: &str) -> io::Result<String> {
    let mut out = String::new();
    let mut copies = Vec::new();
    for dir in std::iter::once(dir).chain(other) {
        let copy = read_copy(dir, pair)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
        let head = copy.history.digests.last().unwrap();
        let head: String = head[..8].iter().map(|b| format!("{b:02x}")).collect();
        let _ = writeln!(
            out,
            "dir={:?} seq={} checkpoint={} first_digest={} head={head} damage={:?}",
            dir,
            copy.history.last(),
            copy.base,
            copy.history.first,
            copy.damage.as_deref().unwrap_or("none"),
        );
        copies.push((dir, copy));
    }
    let [(_, a), (_, b)] = copies.as_slice() else {
        return Ok(out);
    };
    let Some(end) = common(&a.history, &b.history) else {
        out += "common=unknown relation=unknown files=unknown\n";
        return Ok(out);
    };
    let relation = match (a.history.last() > end, b.history.last() > end) {
        (false, false) => "identical",
        (true, false) => "second-is-older",
        (false, true) => "first-is-older",
        (true, true) => "divergent",
    };
    let files = files(&copies, end);
    let _ = writeln!(out, "common={end} relation={relation} files={files}");
    for (dir, copy) in &copies {
        let own: Vec<_> = copy.records.iter().filter(|r| r.seq > end).collect();
        for entry in own.iter().take(SHOWN) {
            let _ = writeln!(
                out,
                "only={dir:?} seq={} time={} change={}",
                entry.seq,
                entry.time / 1_000_000_000,
                entry.kind
            );
        }
        if own.len() > SHOWN {
            let _ = writeln!(out, "only={dir:?} more={}", own.len() - SHOWN);
        }
    }
    Ok(out)
}
