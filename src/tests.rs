mod checkpoint;
mod lease;
mod links;
mod locks;
mod mandate;
mod mount;
mod outage;
mod owners;
mod reclaim;
mod seats;
mod symlinks;
mod volumes;

use crate::fs::{
    Attr, BLOCK_SIZE, CAPACITY, Change, Entry, Ids, MAX_IO, New, Positioned, ROOT, Reply, Request,
    Seek, Store, Tree,
};
use crate::journal::Volume;
use crate::service::Link;
use crate::{rpc, service};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;
use tempfile::tempdir;

/// An arbitrary user for tests in which the owner does not matter.
const OWNER: Ids = Ids { uid: 20, gid: 30 };

/// An empty block store in a temporary directory, which it removes itself.
fn store() -> Store {
    let dir = tempdir().unwrap().keep();
    fs::remove_dir(&dir).unwrap();
    Store::create(&dir).unwrap()
}

impl Tree {
    pub fn encoded(&self, version: u8) -> Vec<u8> {
        let mut out = Positioned {
            inner: Vec::new(),
            position: 0,
        };
        self.save(&mut out, version, &mut store()).unwrap();
        out.inner
    }

    pub fn new() -> Self {
        Self::with_store(store())
    }

    /// Make a change final at once, like the replica does.
    fn apply(&mut self, change: Change, now: u64) -> Result<Reply, i32> {
        let reply = self.stage(change, now)?;
        self.settle().unwrap();
        Ok(reply)
    }
}

fn bytes(t: &Tree) -> Vec<u8> {
    t.encoded(8)
}

fn image(v: &Volume) -> Vec<u8> {
    let mut bytes = Vec::new();
    v.image().unwrap().read_to_end(&mut bytes).unwrap();
    bytes
}

fn list(ino: u64, after: Option<Vec<u8>>) -> Request {
    Request::List { ino, after }
}

fn entry(parent: u64, name: &[u8]) -> Entry {
    Entry {
        parent,
        name: name.to_vec(),
    }
}

fn create(parent: u64, name: &[u8], dir: bool) -> Change {
    Change::Create {
        entry: entry(parent, name),
        dir,
        mode: 0o700,
    }
}

fn write(offset: Option<u64>, data: &[u8]) -> Change {
    Change::Write {
        ino: 2,
        offset,
        data: data.to_vec(),
    }
}

fn read(offset: u64) -> Request {
    Request::Read {
        ino: 2,
        offset,
        size: MAX_IO as u32,
    }
}

fn data(reply: Reply) -> Vec<u8> {
    let Reply::Data(bytes) = reply else {
        panic!("expected data")
    };
    bytes
}

fn stat(t: &Tree, ino: u64) -> Attr {
    let Reply::Attr(attr) = t.query(Request::Stat(ino)).unwrap() else {
        panic!("expected attributes")
    };
    attr
}

fn truncate(size: u64) -> Change {
    Change::Set {
        ino: 2,
        size: Some(size),
        mode: None,
        mtime: None,
    }
}

fn punch(offset: u64, length: u64) -> Change {
    Change::Punch {
        ino: 2,
        offset,
        length,
    }
}

#[test]
fn binary_sparse_write_truncate_append_and_overflow() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"\xff", false), 1).unwrap();
    t.apply(write(Some(3), b"xyz"), 2).unwrap();
    t.apply(write(Some(4), &[255]), 3).unwrap();
    t.apply(write(None, b"!"), 4).unwrap();
    assert_eq!(data(t.query(read(0)).unwrap()), b"\0\0\0x\xffz!");
    assert_eq!(
        t.apply(write(Some(u64::MAX), b"x"), 5).unwrap_err(),
        libc::EFBIG
    );
    assert_eq!(
        t.apply(write(Some(CAPACITY), b"x"), 6).unwrap_err(),
        libc::EFBIG
    );
    assert!(data(t.query(read(u64::MAX)).unwrap()).is_empty());
    for size in [4, 6] {
        t.apply(truncate(size), 7).unwrap();
    }
    assert_eq!(data(t.query(read(3)).unwrap()), b"x\0\0");
}

#[test]
fn holes_use_no_blocks_but_count_toward_the_logical_quota() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"big", false), 1).unwrap();
    t.apply(create(ROOT, b"other", false), 1).unwrap();
    t.apply(truncate(CAPACITY), 2).unwrap();
    assert_eq!(stat(&t, 2).blocks, 0);
    t.apply(write(Some(CAPACITY - 1), b"x"), 3).unwrap();
    assert_eq!(stat(&t, 2).blocks, 8);
    assert_eq!(data(t.query(read(CAPACITY - 3)).unwrap()), b"\0\0x");
    t.apply(punch(CAPACITY - BLOCK_SIZE, BLOCK_SIZE), 4)
        .unwrap();
    assert_eq!(stat(&t, 2).blocks, 0);
    assert!(matches!(
        t.query(Request::Sync),
        Ok(Reply::Usage {
            bytes: CAPACITY,
            inodes: 3
        })
    ));

    let grow_other = || Change::Write {
        ino: 3,
        offset: None,
        data: vec![1],
    };
    assert_eq!(t.apply(grow_other(), 5).unwrap_err(), libc::ENOSPC);
    let other = stat(&t, 3);
    assert_eq!((other.size, other.blocks, other.mtime), (0, 0, 1));
    t.apply(truncate(CAPACITY - 1), 6).unwrap();
    t.apply(grow_other(), 7).unwrap();
}

#[test]
fn unaligned_punch_and_truncate_never_reveal_old_data() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap();
    let b = BLOCK_SIZE;
    t.apply(write(Some(b - 2), &vec![7; b as usize + 4]), 2)
        .unwrap();
    assert_eq!(stat(&t, 2).blocks, 24);
    t.apply(punch(b - 1, b + 2), 3).unwrap();
    let attr = stat(&t, 2);
    assert_eq!((attr.size, attr.blocks, attr.mtime), (2 * b + 2, 16, 3));
    let mut expected = vec![0; b as usize + 4];
    expected[0] = 7;
    expected[b as usize + 3] = 7;
    assert_eq!(data(t.query(read(b - 2)).unwrap()), expected);
    t.apply(truncate(b - 2), 4).unwrap();
    t.apply(truncate(3 * b), 5).unwrap();
    assert_eq!(stat(&t, 2).blocks, 8);
    assert_eq!(data(t.query(read(0)).unwrap()), vec![0; 3 * b as usize]);
    t.apply(truncate(0), 6).unwrap();
    assert_eq!(stat(&t, 2).blocks, 0);
}

#[test]
fn seek_reports_contiguous_blocks_holes_and_eof() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap();
    let b = BLOCK_SIZE;
    t.apply(write(Some(2 * b - 1), b"\0x"), 2).unwrap();
    let seek = |t: &Tree, offset, whence| {
        t.query(Request::Seek {
            ino: 2,
            offset,
            whence,
        })
        .map(|reply| {
            let Reply::Offset(pos) = reply else {
                panic!("expected offset")
            };
            pos
        })
    };
    assert_eq!(seek(&t, 1, Seek::Hole), Ok(1));
    assert_eq!(seek(&t, 1, Seek::Data), Ok(b));
    assert_eq!(seek(&t, b + 1, Seek::Data), Ok(b + 1));
    assert_eq!(seek(&t, b, Seek::Hole), Ok(2 * b + 1));
    for whence in [Seek::Hole, Seek::Data] {
        assert_eq!(seek(&t, 2 * b + 1, whence), Err(libc::ENXIO));
        assert_eq!(seek(&t, u64::MAX, whence), Err(libc::ENXIO));
    }
    t.apply(truncate(4 * b), 3).unwrap();
    assert_eq!(seek(&t, b, Seek::Hole), Ok(3 * b));
    assert_eq!(seek(&t, 3 * b, Seek::Data), Err(libc::ENXIO));
}

#[test]
fn invalid_or_out_of_range_punch_preserves_the_file() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap();
    t.apply(write(None, b"ok"), 2).unwrap();
    assert_eq!(t.apply(punch(0, 0), 3).unwrap_err(), libc::EINVAL);
    assert_eq!(t.apply(punch(1, u64::MAX), 3).unwrap_err(), libc::EFBIG);
    for (ino, error) in [(ROOT, libc::EISDIR), (3, libc::ENOENT)] {
        let change = Change::Punch {
            ino,
            offset: 0,
            length: 1,
        };
        assert_eq!(t.apply(change, 3).unwrap_err(), error);
    }
    t.apply(punch(2, 1), 4).unwrap();
    assert_eq!(stat(&t, 2).mtime, 2);
    assert_eq!(data(t.query(read(0)).unwrap()), b"ok");
    t.apply(punch(0, u64::MAX), 5).unwrap();
    assert_eq!(stat(&t, 2).blocks, 0);
    assert_eq!(data(t.query(read(0)).unwrap()), b"\0\0");
}

#[test]
fn namespace_checks_are_atomic() {
    let mut t = Tree::new();
    for invalid in [b"".as_slice(), b".", b"..", b"a/b", b"\0"] {
        assert_eq!(
            t.apply(create(ROOT, invalid, false), 1).unwrap_err(),
            libc::EINVAL
        );
    }
    assert_eq!(
        t.apply(create(ROOT, &[1; 256], false), 1).unwrap_err(),
        libc::ENAMETOOLONG
    );
    t.apply(create(ROOT, b"d", true), 1).unwrap();
    t.apply(create(2, b"sub", true), 2).unwrap();
    assert_eq!(
        t.apply(create(ROOT, b"d", false), 3).unwrap_err(),
        libc::EEXIST
    );
    assert_eq!(
        t.apply(
            Change::Remove {
                entry: entry(ROOT, b"d"),
                dir: true
            },
            3
        )
        .unwrap_err(),
        libc::ENOTEMPTY
    );
    let cycle = Change::Rename {
        from: entry(ROOT, b"d"),
        to: entry(3, b"loop"),
        no_replace: false,
    };
    assert_eq!(t.apply(cycle, 4).unwrap_err(), libc::EINVAL);
    let Reply::Attr(attr) = t.query(Request::Lookup(entry(ROOT, b"d"))).unwrap() else {
        panic!()
    };
    assert_eq!((attr.ino, attr.links), (2, 3));
}

#[test]
fn rename_over_existing_file_keeps_open_inode() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"old", false), 1).unwrap();
    t.apply(write(None, b"old contents"), 1).unwrap();
    t.apply(create(ROOT, b"tmp", false), 2).unwrap();
    let rename = |no_replace| Change::Rename {
        from: entry(ROOT, b"tmp"),
        to: entry(ROOT, b"old"),
        no_replace,
    };
    assert_eq!(t.apply(rename(true), 3).unwrap_err(), libc::EEXIST);
    t.apply(rename(false), 3).unwrap();
    assert_eq!(data(t.query(read(0)).unwrap()), b"old contents");
    let Reply::Attr(attr) = t.query(Request::Lookup(entry(ROOT, b"old"))).unwrap() else {
        panic!()
    };
    assert_eq!(attr.ino, 3);
    assert_eq!(
        t.query(Request::Lookup(entry(ROOT, b"tmp"))).unwrap_err(),
        libc::ENOENT
    );
}

fn commit(volume: &mut Volume, change: Change) {
    let bytes = volume.prepare(change, 42).unwrap();
    volume.append(&bytes).unwrap();
}

#[test]
fn replay_discards_staging_and_rejects_bad_records_or_gaps() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary");
    let mut v = open().unwrap();
    assert!(open().is_err(), "second writer");
    commit(&mut v, create(ROOT, b"file", false));
    commit(&mut v, write(None, &[0, 255]));
    let head = v.head().unwrap();
    drop(v);
    assert!(Volume::open(&dir, "other", "primary").is_err());
    assert!(Volume::open(&dir, "test", "replica").is_err());
    fs::write(dir.join(".pending"), b"incomplete").unwrap();
    let v = open().unwrap();
    assert!(!dir.join(".pending").exists());
    assert_eq!(v.head().unwrap(), head);
    assert_eq!(data(v.query(read(0)).unwrap()), &[0, 255]);
    drop(v);
    let path = dir.join("0000000000000001.log");
    let mut bytes = fs::read(&path).unwrap();
    bytes[33] ^= 1;
    fs::write(&path, bytes).unwrap();
    assert!(open().is_err());
    fs::write(&path, b"incomplete").unwrap();
    assert!(open().is_err());
    fs::remove_file(path).unwrap();
    assert!(open().is_err());
}

#[test]
fn failed_publish_fences_the_volume_until_replay() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary").unwrap();
    let mut v = open();
    fs::write(dir.join(".pending"), b"occupied").unwrap();
    let bytes = v.prepare(create(ROOT, b"f", false), 42).unwrap();
    assert!(v.append(&bytes).is_err());
    assert!(v.query(Request::Stat(2)).is_err());
    assert!(v.head().is_err());
    drop(v);
    assert_eq!(open().head().unwrap().seq, 0);
}

#[test]
fn divergent_foreign_and_ahead_histories_are_refused() {
    let tmp = tempdir().unwrap();
    let new = |name, pair| Volume::open(&tmp.path().join(name), pair, "replica").unwrap();
    let mut a = new("a", "pair");
    let mut b = new("b", "pair");
    assert!(
        a.check_prefix(&new("c", "another").head().unwrap())
            .is_err()
    );
    commit(&mut b, create(ROOT, b"b", false));
    assert!(a.check_prefix(&b.head().unwrap()).is_err());
    commit(&mut a, create(ROOT, b"a", false));
    assert!(a.check_prefix(&b.head().unwrap()).is_err());
    let before = a.head().unwrap();
    assert!(a.append(&b.record(1).unwrap()).is_err());
    assert_eq!(a.head().unwrap(), before);
}

#[test]
fn missing_and_lost_ack_recover_without_duplicate_append() {
    for persist_before_disconnect in [false, true] {
        let tmp = tempdir().unwrap();
        let mut a = Volume::open(&tmp.path().join("a"), "pair", "primary").unwrap();
        let mut b = Volume::open(&tmp.path().join("b"), "pair", "replica").unwrap();
        commit(&mut a, create(ROOT, b"f", false));
        b.append(&a.record(1).unwrap()).unwrap();
        let socket = tmp.path().join("test.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let peer = thread::spawn(move || {
            let client = listener.accept().unwrap().0;
            rpc::send(&client, &rpc::encode(&b.head().unwrap()).unwrap()).unwrap();
            let bytes = rpc::receive(&client).unwrap();
            if persist_before_disconnect {
                b.append(&bytes).unwrap();
            }
            drop(client);
            let client = listener.accept().unwrap().0;
            service::replica(&mut b, &client).unwrap();
            b
        });
        let result = service::execute(
            &mut a,
            &Link::Fixed(socket.clone()),
            Request::Change(write(None, b"once")),
        );
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
        drop(a);
        let mut a = Volume::open(&tmp.path().join("a"), "pair", "primary").unwrap();
        service::execute(&mut a, &Link::Fixed(socket.clone()), Request::Sync).unwrap();
        let b = peer.join().unwrap();
        assert_eq!(a.head().unwrap(), b.head().unwrap());
        assert_eq!(data(b.query(read(0)).unwrap()), b"once");
    }
}

#[test]
fn framing_rejects_oversize_bad_version_and_trailing_bytes() {
    for header in [
        b"PF14\xff\xff\xff\xff",
        b"PFS9\0\0\0\0",
        b"PFS8\0\0\0\0",
        b"PFS7\0\0\0\0",
        b"PFS6\0\0\0\0",
        b"PFS5\0\0\0\0",
        b"PFS4\0\0\0\0",
        b"PFS3\0\0\0\0",
        b"PFS2\0\0\0\0",
        b"PFS1\0\0\0\0",
    ] {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(header).unwrap();
        assert!(rpc::receive(&server).is_err());
    }
    let mut bytes = rpc::encode(&Request::Sync).unwrap();
    bytes.push(0);
    assert!(rpc::decode::<Request>(&bytes).is_err());
}
