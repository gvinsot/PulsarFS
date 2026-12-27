use super::*;
use crate::fs::Limits;
use std::num::NonZeroU64;

const MIB: u64 = 1024 * 1024;

fn volume(name: &[u8], bytes: u64, inodes: u64) -> Change {
    Change::Volume {
        entry: entry(ROOT, name),
        mode: 0o700,
        limits: Limits { bytes, inodes },
    }
}

fn resize(ino: u64, size: u64) -> Change {
    Change::Set {
        ino,
        size: Some(size),
        mode: None,
        mtime: None,
    }
}

fn rename(from: Entry, to: Entry) -> Change {
    Change::Rename {
        from,
        to,
        no_replace: false,
    }
}

fn remove(parent: u64, name: &[u8], dir: bool) -> Change {
    Change::Remove {
        entry: entry(parent, name),
        dir,
    }
}

/// (volume, bytes, inodes, byte limit, inode limit)
fn usage(t: &Tree, ino: u64) -> (u64, u64, u64, u64, u64) {
    let Reply::Volume {
        root,
        limits,
        bytes,
        inodes,
    } = t.query(Request::Volume(ino)).unwrap()
    else {
        panic!("expected volume")
    };
    (root, bytes, inodes, limits.bytes, limits.inodes)
}

#[test]
fn volumes_have_independent_byte_and_inode_limits() {
    let mut t = Tree::new();
    t.apply(volume(b"a", 100 * MIB, 3), 1).unwrap(); // 2
    t.apply(volume(b"b", 10, 5000), 1).unwrap(); // 3
    t.apply(create(2, b"d", true), 2).unwrap(); // 4
    t.apply(create(4, b"f", false), 2).unwrap(); // 5
    assert_eq!(
        t.apply(create(4, b"g", false), 2).unwrap_err(),
        libc::ENOSPC
    );
    t.apply(resize(5, 100 * MIB), 3).unwrap();
    assert_eq!(
        t.apply(resize(5, 100 * MIB + 1), 3).unwrap_err(),
        libc::EFBIG
    );
    assert_eq!(usage(&t, 5), (2, 100 * MIB, 3, 100 * MIB, 3));

    t.apply(create(3, b"f", false), 4).unwrap(); // 6
    t.apply(create(3, b"g", false), 4).unwrap(); // 7
    t.apply(resize(6, 9), 4).unwrap();
    assert_eq!(t.apply(resize(7, 2), 4).unwrap_err(), libc::ENOSPC);
    t.apply(resize(7, 1), 4).unwrap();
    assert_eq!(usage(&t, 3), (3, 10, 3, 10, 5000));
    // The root volume keeps its original limits and pays for neither.
    assert_eq!(usage(&t, ROOT), (ROOT, 0, 1, CAPACITY, 4096));
    t.apply(create(ROOT, b"r", false), 5).unwrap(); // 8
    t.apply(resize(8, CAPACITY), 5).unwrap();
    assert!(t.valid());
}

#[test]
fn links_and_renames_cannot_move_an_inode_to_another_volume() {
    let mut t = Tree::new();
    t.apply(volume(b"a", MIB, 10), 1).unwrap(); // 2
    t.apply(volume(b"b", MIB, 10), 1).unwrap(); // 3
    t.apply(create(2, b"f", false), 1).unwrap(); // 4
    t.apply(create(2, b"d", true), 1).unwrap(); // 5
    let before = bytes(&t);
    for change in [
        Change::Link {
            ino: 4,
            entry: entry(3, b"f"),
        },
        rename(entry(2, b"f"), entry(3, b"f")),
        rename(entry(2, b"f"), entry(ROOT, b"f")),
        rename(entry(2, b"d"), entry(3, b"d")),
        rename(entry(ROOT, b"a"), entry(3, b"a")),
    ] {
        assert_eq!(t.apply(change, 2).unwrap_err(), libc::EXDEV);
        assert_eq!(bytes(&t), before);
    }
    // Within a volume, and for the name of the volume itself, both work.
    t.apply(rename(entry(2, b"f"), entry(5, b"g")), 3).unwrap();
    t.apply(rename(entry(ROOT, b"a"), entry(ROOT, b"c")), 3)
        .unwrap();
    assert_eq!(usage(&t, 4).0, 2);
    assert!(t.valid());
}

#[test]
fn limits_can_change_but_not_below_the_current_use() {
    let mut t = Tree::new();
    let limit = |ino, bytes, inodes| Change::Limit {
        ino,
        limits: Limits { bytes, inodes },
    };
    t.apply(volume(b"a", 100, 3), 1).unwrap(); // 2
    t.apply(create(2, b"f", false), 1).unwrap(); // 3
    t.apply(resize(3, 100), 1).unwrap();
    for (ino, bytes, inodes, error) in [
        (2, 99, 3, libc::ENOSPC),
        (2, 100, 1, libc::ENOSPC),
        (2, 0, 3, libc::EINVAL),
        (2, u64::MAX, 3, libc::EINVAL),
        (2, 100, u64::MAX, libc::EINVAL),
        (3, 100, 3, libc::EINVAL),
        (9, 100, 3, libc::ENOENT),
    ] {
        assert_eq!(t.apply(limit(ino, bytes, inodes), 2).unwrap_err(), error);
    }
    assert_eq!(
        t.apply(volume(b"b", u64::MAX, 1), 2).unwrap_err(),
        libc::EINVAL
    );
    t.apply(limit(2, 200, 2), 3).unwrap();
    t.apply(resize(3, 200), 3).unwrap();
    assert_eq!(
        t.apply(create(2, b"g", false), 3).unwrap_err(),
        libc::ENOSPC
    );
    t.apply(limit(ROOT, 1024 * MIB, 10_000), 4).unwrap();
    assert_eq!(usage(&t, ROOT), (ROOT, 0, 1, 1024 * MIB, 10_000));
    assert!(t.valid());
}

#[test]
fn reclaim_frees_a_removed_volume_and_keeps_links_in_the_others() {
    let mut t = Tree::new();
    t.apply(volume(b"a", MIB, 10), 1).unwrap(); // 2
    t.apply(volume(b"b", MIB, 10), 1).unwrap(); // 3
    t.apply(create(2, b"f", false), 1).unwrap(); // 4
    t.apply(resize(4, 7), 1).unwrap();
    t.apply(create(3, b"d", true), 1).unwrap(); // 5
    t.apply(create(3, b"f", false), 1).unwrap(); // 6
    t.apply(
        Change::Link {
            ino: 6,
            entry: entry(5, b"l"),
        },
        1,
    )
    .unwrap();
    assert_eq!(
        t.apply(remove(ROOT, b"a", true), 2).unwrap_err(),
        libc::ENOTEMPTY
    );
    t.apply(remove(2, b"f", false), 2).unwrap();
    t.apply(remove(ROOT, b"a", true), 2).unwrap();
    t.apply(remove(5, b"l", false), 2).unwrap();
    t.apply(remove(3, b"d", true), 2).unwrap();
    assert_eq!(usage(&t, 4), (2, 7, 2, MIB, 10));
    assert!(t.valid());
    t.apply(Change::Reclaim, 3).unwrap();
    assert!(t.valid());
    assert_eq!(t.query(Request::Volume(4)).unwrap_err(), libc::ENOENT);
    assert_eq!(usage(&t, 6), (3, 0, 2, MIB, 10));
    t.apply(remove(3, b"f", false), 4).unwrap();
    assert!(t.valid());
}

#[test]
fn listing_pages_resume_after_a_deleted_name() {
    let mut t = Tree::new();
    t.apply(volume(b"v", MIB, 5001), 1).unwrap();
    let name = |i| format!("{i:0200}").into_bytes();
    for i in 0..5000 {
        t.apply(create(2, &name(i), false), 1).unwrap();
    }
    let mut names = Vec::new();
    let (mut after, mut pages) = (None, 0);
    loop {
        let reply = t.query(list(2, after.take()));
        assert!(rpc::encode(&reply).unwrap().len() < rpc::MAX_FRAME / 4);
        let Ok(Reply::Entries(page, more)) = reply else {
            panic!("expected entries")
        };
        pages += 1;
        // Deleting everything seen so far must not skip later names.
        for (name, _, _) in page {
            if name != b"." && name != b".." {
                t.apply(remove(2, &name, false), 2).unwrap();
            }
            names.push(name);
        }
        if !more {
            break;
        }
        after = names.last().cloned();
    }
    assert!(pages > 2);
    assert_eq!(&names[..2], [b".".to_vec(), b"..".to_vec()]);
    assert!(names[2..].iter().cloned().eq((0..5000).map(name)));
}

#[test]
fn block_store_matches_a_byte_array_across_random_operations() {
    // xorshift: reproducible without another dependency.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    const MAX: u64 = 70 * BLOCK_SIZE; // Spans two words of the bitmap.
    let tmp = tempdir().unwrap();
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap();
    let mut model = Vec::new();
    for step in 1..=1500u64 {
        // Aligned positions are the interesting ones, so favor them.
        let mut position = || match random(3) {
            0 => random(MAX),
            1 => random(70) * BLOCK_SIZE,
            _ => (random(69) + 1) * BLOCK_SIZE - 1,
        };
        let (x, y, op) = (position(), position(), random(4));
        let (from, to) = (x.min(y), x.max(y) + 1);
        match op {
            0 | 1 => {
                let to = to.min(from + 3 * BLOCK_SIZE);
                let data = vec![step as u8 | 1; (to - from) as usize];
                t.apply(write(Some(from), &data), 2).unwrap();
                model.resize(model.len().max(to as usize), 0);
                model[from as usize..to as usize].copy_from_slice(&data);
            }
            2 => {
                t.apply(truncate(x), 2).unwrap();
                model.resize(x as usize, 0);
            }
            _ => {
                t.apply(punch(from, to - from), 2).unwrap();
                let len = model.len();
                model[len.min(from as usize)..len.min(to as usize)].fill(0);
            }
        }
        assert_eq!(data(t.query(read(0)).unwrap()), model, "step {step}");
        if step % 100 == 0 {
            // The same contents and allocation must survive a checkpoint.
            let image = bytes(&t);
            let blocks = stat(&t, 2).blocks;
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&image).unwrap();
            let store = Store::backed(&tmp.path().join(step.to_string()), file).unwrap();
            let mut input = Positioned {
                inner: image.as_slice(),
                position: 0,
            };
            t = Tree::load(&mut input, store, 8).unwrap();
            assert!(t.valid());
            assert_eq!(bytes(&t), image);
            assert_eq!(stat(&t, 2).blocks, blocks);
        }
    }
}

#[test]
fn volumes_survive_checkpoints_and_replay() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary");
    let mut v = open().unwrap();
    commit(&mut v, create(ROOT, b"f", false));
    commit(&mut v, volume(b"v", 200 * MIB, 5000));
    v.compact(None).unwrap();
    let marker = fs::read(dir.join("format")).unwrap();
    assert!(marker.starts_with(b"PulsarFS/7 test primary\n"));
    commit(&mut v, create(3, b"big", false));
    commit(&mut v, resize(4, 200 * MIB));
    drop(v);

    let mut v = open().unwrap();
    assert!(v.prepare(create(3, b"x", false), 1).is_ok());
    let over = v.prepare(resize(4, 200 * MIB + 1), 1).unwrap();
    assert!(v.append(&over).is_err());
    assert_eq!(v.head().unwrap().seq, 4); // A refused change is not fatal.
    v.compact(NonZeroU64::new(1)).unwrap();
    drop(v);
    let v = open().unwrap();
    assert!(matches!(
        v.query(Request::Volume(4)),
        Ok(Reply::Volume { root: 3, bytes, inodes: 2, .. }) if bytes == 200 * MIB
    ));
    assert!(matches!(
        v.query(Request::History),
        Ok(Reply::History {
            seq: 4,
            checkpoint: 4,
            first_digest: 4
        })
    ));
    drop(v);

    // The same tree cannot claim to be in an older format.
    let mut marker = fs::read(dir.join("format")).unwrap();
    marker[9] = b'5';
    fs::write(dir.join("format"), marker).unwrap();
    assert!(open().is_err());
}

#[test]
fn block_store_failure_fences_the_volume_until_a_rebuild() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary").unwrap();
    let mut v = open();
    commit(&mut v, create(ROOT, b"f", false));
    commit(&mut v, write(None, b"kept"));
    fs::remove_dir_all(dir.join(".live-0")).unwrap();
    assert!(v.query(read(0)).is_err());
    assert!(v.head().is_ok()); // A failed read changes nothing.
    let bytes = v.prepare(write(None, b" too"), 1).unwrap();
    assert!(v.append(&bytes).is_err());
    assert!(v.head().is_err());
    assert!(v.query_confirmed(read(0)).is_err());
    drop(v);
    // The journal already had the record, so the replay completes it.
    let v = open();
    assert_eq!(v.head().unwrap().seq, 3);
    assert_eq!(data(v.query(read(0)).unwrap()), b"kept too");
}

#[test]
fn leftover_blocks_are_rebuilt_but_never_deleted_from_a_foreign_directory() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let mut v = Volume::open(&dir, "test", "primary").unwrap();
    commit(&mut v, create(ROOT, b"f", false));
    commit(&mut v, write(None, b"data"));
    drop(v);
    // A killed process leaves its working copies behind.
    for name in [".live-0", ".live-1"] {
        fs::create_dir(dir.join(name)).unwrap();
        fs::write(dir.join(name).join("0000000000000002"), b"stale").unwrap();
    }
    assert!(Volume::open(&dir, "other", "primary").is_err());
    assert!(dir.join(".live-1/0000000000000002").exists());
    let v = Volume::open(&dir, "test", "primary").unwrap();
    assert_eq!(data(v.query(read(0)).unwrap()), b"data");
    assert!(!dir.join(".live-1").exists());
}

/// Everything that a rollback must restore.
fn state(t: &Tree) -> (Vec<u8>, u64, Vec<u8>, String) {
    let locks = rpc::encode(&t.locks).unwrap();
    let quota = format!("{:?}", t.query(Request::Quota).unwrap());
    (bytes(t), t.retired, locks, quota)
}

#[test]
fn rollback_restores_the_tree_for_every_kind_of_change() {
    use crate::locks::{Lock, Owner};
    let mut t = Tree::new();
    let check = |t: &mut Tree, change: Change| {
        let copy = |c: &Change| rpc::decode::<Change>(&rpc::encode(c).unwrap()).unwrap();
        let before = state(t);
        t.stage(copy(&change), 5).unwrap();
        assert!(t.staged());
        t.rollback();
        assert!(!t.staged());
        assert_eq!(state(t), before, "{change:?}");
        assert!(t.valid(), "{change:?}");
        t.apply(change, 5).unwrap();
        assert!(t.valid());
        assert_ne!(state(t), before);
    };
    let write = |offset, len: u64| Change::Write {
        ino: 3,
        offset: Some(offset),
        data: vec![7; len as usize],
    };
    let link = |ino, parent, name: &[u8]| Change::Link {
        ino,
        entry: entry(parent, name),
    };
    let lock = Lock {
        write: true,
        ..Lock::whole(Owner {
            ino: 3,
            flock: true,
            kernel: 1,
        })
    };
    for change in [
        volume(b"v", 1024 * MIB, 100), // 2
        create(2, b"f", false),        // 3
        write(10, 5),
        write(300 * BLOCK_SIZE - 1, 2 * BLOCK_SIZE),
        write(3, 4),
        resize(3, 299 * BLOCK_SIZE + 5),
        resize(3, 10 * BLOCK_SIZE + 1),
        resize(3, 900 * BLOCK_SIZE),
        write(700 * BLOCK_SIZE, 70 * BLOCK_SIZE),
        Change::Punch {
            ino: 3,
            offset: 690 * BLOCK_SIZE + 1,
            length: 90 * BLOCK_SIZE,
        },
        link(3, 2, b"g"),
        create(2, b"d", true), // 4
        link(3, 4, b"h"),
        create(4, b"x", false), // 5
        rename(entry(4, b"x"), entry(2, b"g")),
        Change::Symlink {
            entry: entry(ROOT, b"s"), // 6
            target: b"v/f".to_vec(),
        },
        Change::Make {
            entry: entry(2, b"o"), // 7
            new: New::File,
            mode: 0o600,
            owner: OWNER,
        },
        Change::SetAttr {
            ino: 7,
            size: Some(9),
            mode: Some(0o1640),
            mtime: Some(3),
            uid: Some(1),
            gid: None,
            unowned: None,
        },
        Change::SetAttr {
            ino: 3, // Without an owner so far.
            size: None,
            mode: None,
            mtime: None,
            uid: None,
            gid: Some(4),
            unowned: Some(OWNER),
        },
        remove(2, b"o", false),
        Change::Limit {
            ino: 2,
            limits: Limits {
                bytes: 5 * MIB,
                inodes: 9,
            },
        },
        Change::OpenLocks(8),
        Change::SetLock {
            id: 8,
            serial: 1,
            lock,
            unlock: false,
        },
        remove(4, b"h", false),
        remove(2, b"d", true),
        remove(2, b"f", false),
        Change::Purge {
            inodes: [3, 4].into(),
        },
        remove(2, b"g", false),
        remove(ROOT, b"v", true),
        Change::Reclaim,
    ] {
        check(&mut t, change);
    }
    assert_eq!(t.query(Request::Volume(2)).unwrap_err(), libc::ENOENT);
}

#[test]
fn removed_volume_outlasts_its_open_files() {
    let mut t = Tree::new();
    t.apply(volume(b"v", MIB, 10), 1).unwrap(); // 2
    t.apply(create(2, b"f", false), 1).unwrap(); // 3
    t.apply(remove(2, b"f", false), 2).unwrap();
    t.apply(remove(ROOT, b"v", true), 2).unwrap();
    // The file is still open: its quota keeps the volume alive.
    let purge = |inodes: &[u64]| Change::Purge {
        inodes: inodes.iter().copied().collect(),
    };
    assert_eq!(t.unlinked().collect::<Vec<_>>(), [3]);
    assert_eq!(t.apply(purge(&[2]), 3).unwrap_err(), libc::EBUSY);
    t.apply(resize(3, MIB), 3).unwrap();
    assert_eq!(t.apply(resize(3, MIB + 1), 3).unwrap_err(), libc::EFBIG);
    t.apply(purge(&[3]), 4).unwrap();
    assert_eq!(t.unlinked().collect::<Vec<_>>(), [2]);
    t.apply(purge(&[2]), 4).unwrap();
    assert!(t.valid() && !t.has_volumes());
}

#[test]
fn unconfirmed_change_is_hidden_then_restored_from_the_journal() {
    let tmp = tempdir().unwrap();
    let mut v = Volume::open(&tmp.path().join("v"), "test", "primary").unwrap();
    commit(&mut v, create(ROOT, b"f", false));
    commit(&mut v, write(None, &[1; 5000]));
    v.confirm().unwrap();
    for change in [write(Some(4000), &[2; 9000]), truncate(10), punch(0, 4096)] {
        let old = data(v.query(read(0)).unwrap());
        let seq = v.head().unwrap().seq;
        let bytes = v.prepare(change, 3).unwrap();
        v.append_unconfirmed(&bytes).unwrap();
        // Repeated reads must not roll back twice, and nothing else can start.
        for _ in 0..2 {
            assert_eq!(data(v.query_confirmed(read(0)).unwrap()), old);
        }
        assert!(v.query(read(0)).is_err());
        assert!(v.compact(None).is_err());
        let next = v.prepare(write(None, b"x"), 3).unwrap();
        assert!(v.append_unconfirmed(&next).is_err());
        assert_eq!(v.head().unwrap().seq, seq + 1);

        v.confirm().unwrap();
        let new = data(v.query(read(0)).unwrap());
        assert_ne!(new, old);
        assert_eq!(data(v.query_confirmed(read(0)).unwrap()), new);
    }
    // The live tree now matches a full replay.
    let live = data(v.query(read(0)).unwrap());
    drop(v);
    let v = Volume::open(&tmp.path().join("v"), "test", "primary").unwrap();
    assert_eq!(data(v.query(read(0)).unwrap()), live);
}
