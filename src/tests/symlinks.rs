use super::*;
use crate::fs::Kind;

fn symlink(parent: u64, name: &[u8], target: &[u8]) -> Change {
    Change::Symlink {
        entry: entry(parent, name),
        target: target.to_vec(),
    }
}

fn resolve(t: &Tree, path: &[u8], follow: bool) -> Result<u64, i32> {
    let Reply::Attr(attr) = t.query(Request::Resolve {
        path: path.to_vec(),
        follow,
    })?
    else {
        panic!("expected attributes")
    };
    Ok(attr.ino)
}

#[test]
fn dangling_link_preserves_target_bytes_and_rejects_file_io() {
    let mut t = Tree::new();
    let target = b".././dir//\xff";
    t.apply(symlink(ROOT, b"s", target), 1).unwrap();
    let a = stat(&t, 2);
    assert_eq!((a.kind, a.mode, a.links), (Kind::Symlink, 0o777, 1));
    assert_eq!((a.size, a.blocks), (target.len() as u64, 0));
    let Reply::Entries(entries) = t.query(Request::List(ROOT)).unwrap() else {
        panic!("expected directory entries")
    };
    assert_eq!(entries[2], (b"s".to_vec(), 2, Kind::Symlink));
    assert_eq!(data(t.query(Request::Readlink(2)).unwrap()), target);
    assert_eq!(t.query(Request::Readlink(ROOT)).unwrap_err(), libc::EINVAL);
    assert_eq!(resolve(&t, b"s", true), Err(libc::ENOENT));
    assert_eq!(resolve(&t, b"s", false), Ok(2));
    assert_eq!(t.query(read(0)).unwrap_err(), libc::ELOOP);
    let before = rpc::encode(&t).unwrap();
    for change in [write(None, b"x"), truncate(0), punch(0, 1)] {
        assert_eq!(t.apply(change, 2).unwrap_err(), libc::ELOOP);
    }
    let chmod = Change::Set {
        ino: 2,
        size: None,
        mode: Some(0),
        mtime: Some(3),
    };
    assert_eq!(t.apply(chmod, 3).unwrap_err(), libc::EOPNOTSUPP);
    assert_eq!(rpc::encode(&t).unwrap(), before);
    t.apply(create(ROOT, b"dir", true), 4).unwrap();
    t.apply(create(3, b"\xff", false), 5).unwrap();
    assert_eq!(resolve(&t, b"s", true), Ok(4));
    assert_eq!(resolve(&t, b"s/", false), Err(libc::ENOTDIR));
    assert_eq!(resolve(&t, b"s/..", true), Err(libc::ENOTDIR));
    assert!(t.valid());
}

#[test]
fn target_validation_and_logical_quota_are_atomic() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap();
    t.apply(truncate(CAPACITY - 1), 2).unwrap();
    let before = rpc::encode(&t).unwrap();
    for (change, errno) in [
        (symlink(ROOT, b"s", b""), libc::ENOENT),
        (symlink(ROOT, b"s", b"x\0y"), libc::EINVAL),
        (symlink(ROOT, b"s", &[1; 4096]), libc::ENAMETOOLONG),
        (symlink(ROOT, b"s", b"xx"), libc::ENOSPC),
        (symlink(ROOT, b"f", b"f"), libc::EEXIST),
        (symlink(2, b"s", b"f"), libc::ENOTDIR),
    ] {
        assert_eq!(t.apply(change, 3).unwrap_err(), errno);
        assert_eq!(rpc::encode(&t).unwrap(), before);
    }
    t.apply(symlink(ROOT, b"s", b"f"), 4).unwrap();
    assert!(matches!(
        t.query(Request::Sync),
        Ok(Reply::Usage {
            bytes: CAPACITY,
            inodes: 3
        })
    ));
    assert_eq!(t.apply(truncate(CAPACITY), 5).unwrap_err(), libc::ENOSPC);
    assert!(t.valid());
}

#[test]
fn relative_target_uses_the_directory_of_each_name() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"d", true), 1).unwrap();
    t.apply(create(ROOT, b"f", false), 2).unwrap();
    t.apply(create(2, b"f", false), 3).unwrap();
    t.apply(symlink(ROOT, b"s", b"f"), 4).unwrap();
    t.apply(
        Change::Link {
            ino: 5,
            entry: entry(2, b"s"),
        },
        5,
    )
    .unwrap();
    t.apply(symlink(2, b"abs", b"/../../s"), 6).unwrap();
    assert_eq!(resolve(&t, b"/s", true), Ok(3));
    assert_eq!(resolve(&t, b"/d/s", true), Ok(4));
    assert_eq!(resolve(&t, b"d/abs", true), Ok(3));
    assert_eq!(resolve(&t, b"/d/s", false), Ok(5));
    assert!(t.valid());
}

#[test]
fn traversal_limits_cover_intermediate_links_and_unconsumed_suffixes() {
    let mut t = Tree::new();
    t.apply(symlink(ROOT, b"s", b"."), 1).unwrap();
    t.apply(symlink(ROOT, b"loop", b"loop"), 2).unwrap();
    t.apply(symlink(ROOT, b"long", &[b'/'; 4095]), 3).unwrap();
    assert_eq!(resolve(&t, &b"s/".repeat(40), true), Ok(ROOT));
    assert_eq!(resolve(&t, &b"s/".repeat(41), true), Err(libc::ELOOP));
    assert_eq!(resolve(&t, b"loop", true), Err(libc::ELOOP));
    assert_eq!(resolve(&t, b"loop/s", false), Err(libc::ELOOP));
    assert_eq!(resolve(&t, b"long", true), Ok(ROOT));
    assert_eq!(resolve(&t, b"long/s", true), Err(libc::ENAMETOOLONG));
}
