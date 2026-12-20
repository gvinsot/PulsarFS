use crate::fs::{CAPACITY, Change, Entry, MAX_IO, ROOT, Reply, Request, Tree};
use crate::journal::Volume;
use crate::{rpc, service};
use std::fs;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;
use tempfile::tempdir;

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
        t.apply(
            Change::Set {
                ino: 2,
                size: Some(size),
                mode: None,
                mtime: None,
            },
            7,
        )
        .unwrap();
    }
    assert_eq!(data(t.query(read(3)).unwrap()), b"x\0\0");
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
        let result = service::execute(&mut a, &socket, Request::Change(write(None, b"once")));
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
        drop(a);
        let mut a = Volume::open(&tmp.path().join("a"), "pair", "primary").unwrap();
        service::execute(&mut a, &socket, Request::Sync).unwrap();
        let b = peer.join().unwrap();
        assert_eq!(a.head().unwrap(), b.head().unwrap());
        assert_eq!(data(b.query(read(0)).unwrap()), b"once");
    }
}

#[test]
fn framing_rejects_oversize_bad_version_and_trailing_bytes() {
    for header in [b"PFS1\xff\xff\xff\xff", b"PFS2\0\0\0\0"] {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(header).unwrap();
        assert!(rpc::receive(&server).is_err());
    }
    let mut bytes = rpc::encode(&Request::Sync).unwrap();
    bytes.push(0);
    assert!(rpc::decode::<Request>(&bytes).is_err());
}
