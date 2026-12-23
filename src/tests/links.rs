use super::*;
use crate::fs::{EXTRA_LINKS, INODES};

fn link(ino: u64, parent: u64, name: &[u8]) -> Change {
    Change::Link {
        ino,
        entry: entry(parent, name),
    }
}

fn unlink(parent: u64, name: &[u8]) -> Change {
    Change::Remove {
        entry: entry(parent, name),
        dir: false,
    }
}

#[test]
fn links_share_an_inode_and_only_the_last_unlink_removes_access_by_name() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap();
    t.apply(truncate(CAPACITY), 2).unwrap();
    t.apply(create(ROOT, b"d", true), 3).unwrap();
    let Reply::Attr(attr) = t.apply(link(2, 3, b"\xff"), 4).unwrap() else {
        panic!("expected link attributes")
    };
    assert_eq!(
        (attr.ino, attr.links, attr.size, attr.mtime),
        (2, 2, CAPACITY, 2)
    );
    let dir = stat(&t, 3);
    assert_eq!((dir.links, dir.mtime), (2, 4));
    assert!(matches!(
        t.query(Request::Sync),
        Ok(Reply::Usage {
            bytes: CAPACITY,
            inodes: 3
        })
    ));

    let rename = |no_replace| Change::Rename {
        from: entry(ROOT, b"f"),
        to: entry(3, b"\xff"),
        no_replace,
    };
    assert_eq!(t.apply(rename(true), 5).unwrap_err(), libc::EEXIST);
    t.apply(rename(false), 5).unwrap(); // Same inode, both names survive.
    assert_eq!(stat(&t, 2).links, 2);
    t.apply(unlink(ROOT, b"f"), 6).unwrap();
    assert_eq!(stat(&t, 2).links, 1);
    t.apply(unlink(3, b"\xff"), 7).unwrap();
    assert_eq!(stat(&t, 2).links, 0);
    t.apply(write(Some(CAPACITY - 4), b"open"), 8).unwrap();
    assert_eq!(data(t.query(read(CAPACITY - 4)).unwrap()), b"open");
    assert_eq!(
        t.apply(link(2, ROOT, b"back"), 9).unwrap_err(),
        libc::ENOENT
    );
    assert!(t.valid());
}

#[test]
fn invalid_links_leave_the_tree_unchanged() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap();
    let before = rpc::encode(&t).unwrap();
    for (change, error) in [
        (link(ROOT, ROOT, b"dir"), libc::EPERM),
        (link(99, ROOT, b"missing"), libc::ENOENT),
        (link(2, ROOT, b"f"), libc::EEXIST),
        (link(2, ROOT, b".."), libc::EINVAL),
        (link(2, ROOT, &[1; 256]), libc::ENAMETOOLONG),
        (link(2, 2, b"child"), libc::ENOTDIR),
        (link(2, 99, b"child"), libc::ENOENT),
    ] {
        assert_eq!(t.apply(change, 2).unwrap_err(), error);
        assert_eq!(rpc::encode(&t).unwrap(), before);
    }
}

#[test]
fn link_budget_is_shared_reusable_and_keeps_listings_in_one_frame() {
    let mut t = Tree::new();
    let name = |i| format!("{i:0255}");
    t.apply(create(ROOT, name(0).as_bytes(), false), 1).unwrap();
    for i in 1..=EXTRA_LINKS {
        t.apply(link(2, ROOT, name(i).as_bytes()), 2).unwrap();
    }
    for i in 2..INODES {
        t.apply(create(ROOT, name(EXTRA_LINKS + i).as_bytes(), false), 3)
            .unwrap();
    }
    assert_eq!(
        t.apply(link(3, ROOT, b"extra"), 4).unwrap_err(),
        libc::ENOSPC
    );
    assert_eq!(stat(&t, 3).links, 1);
    assert!(t.valid());
    let listing = t.query(Request::List(ROOT));
    assert!(listing.is_ok());
    assert!(rpc::encode(&listing).unwrap().len() <= rpc::MAX_FRAME);
    t.apply(unlink(ROOT, name(0).as_bytes()), 5).unwrap();
    t.apply(link(3, ROOT, b"extra"), 6).unwrap();
    assert_eq!(stat(&t, 3).links, 2);
    assert!(t.valid());
}
