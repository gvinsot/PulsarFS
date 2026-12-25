use super::*;
use crate::fs::INODES;

fn remove(parent: u64, name: &[u8], dir: bool) -> Change {
    Change::Remove {
        entry: entry(parent, name),
        dir,
    }
}

#[test]
fn reclaim_preserves_hard_links_and_frees_replaced_files_directories_and_symlinks() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"old", false), 1).unwrap();
    t.apply(truncate(CAPACITY - 1), 2).unwrap();
    t.apply(write(Some(0), b"open"), 3).unwrap();
    t.apply(create(ROOT, b"tmp", false), 4).unwrap();
    t.apply(
        Change::Rename {
            from: entry(ROOT, b"tmp"),
            to: entry(ROOT, b"old"),
            no_replace: false,
        },
        5,
    )
    .unwrap();
    t.apply(create(ROOT, b"d", true), 6).unwrap();
    t.apply(
        Change::Link {
            ino: 3,
            entry: entry(4, b"alias"),
        },
        7,
    )
    .unwrap();
    t.apply(remove(4, b"alias", false), 8).unwrap();
    t.apply(remove(ROOT, b"d", true), 9).unwrap();
    t.apply(
        Change::Symlink {
            entry: entry(ROOT, b"s"),
            target: b"x".to_vec(),
        },
        10,
    )
    .unwrap();
    t.apply(remove(ROOT, b"s", false), 11).unwrap();
    assert!(matches!(
        t.query(Request::Quota),
        Ok(Reply::Quota {
            bytes: CAPACITY,
            inodes: 5,
            unlinked_bytes: CAPACITY,
            unlinked_inodes: 3,
        })
    ));
    let grow = || Change::Write {
        ino: 3,
        offset: None,
        data: vec![1],
    };
    assert_eq!(t.apply(grow(), 12).unwrap_err(), libc::ENOSPC);
    assert_eq!(&data(t.query(read(0)).unwrap())[..4], b"open");
    t.apply(Change::Reclaim, 13).unwrap();
    assert!(t.valid());
    assert_eq!(t.query(read(0)).unwrap_err(), libc::ENOENT);
    assert_eq!(
        t.apply(write(None, b"stale"), 14).unwrap_err(),
        libc::ENOENT
    );
    assert_eq!(stat(&t, 3).links, 1);
    assert_eq!(stat(&t, ROOT).mtime, 11);
    t.apply(grow(), 15).unwrap();
    assert!(matches!(
        t.query(Request::Quota),
        Ok(Reply::Quota {
            bytes: 1,
            inodes: 2,
            unlinked_bytes: 0,
            unlinked_inodes: 0,
        })
    ));
}

#[test]
fn reclaim_releases_slots_without_reusing_inode_numbers() {
    let mut t = Tree::new();
    for _ in 2..=INODES {
        t.apply(create(ROOT, b"f", false), 1).unwrap();
        t.apply(remove(ROOT, b"f", false), 2).unwrap();
    }
    let new_file = || create(ROOT, b"new", false);
    assert_eq!(t.apply(new_file(), 3).unwrap_err(), libc::ENOSPC);
    t.apply(Change::Reclaim, 4).unwrap();
    t.apply(Change::Reclaim, 5).unwrap();
    let Reply::Attr(file) = t.apply(new_file(), 6).unwrap() else {
        panic!("missing new file");
    };
    assert_eq!(file.ino, INODES + 1);
    assert!(t.valid());
    assert_eq!(t.query(Request::Stat(INODES)).unwrap_err(), libc::ENOENT);
}

#[test]
fn checkpoint_cannot_roll_back_or_overflow_the_inode_allocator() {
    let mut previous = Tree::new();
    previous.apply(create(ROOT, b"f", false), 1).unwrap();
    previous.apply(remove(ROOT, b"f", false), 2).unwrap();
    let mut next = Tree::new();
    assert!(!next.valid_successor(&previous, 1));
    next.retired = 1;
    assert!(next.valid_successor(&previous, 1));
    next.retired = 3;
    assert!(!next.valid_successor(&previous, 1));
    next.retired = u64::MAX;
    assert!(!next.valid_successor(&previous, 1));
}
