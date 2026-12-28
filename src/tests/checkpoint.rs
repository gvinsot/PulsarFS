use super::*;
use std::num::NonZeroU64;
use std::os::unix::fs::FileExt;

#[test]
fn shared_blocks_change_only_after_confirmation_and_survive_replay() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary").unwrap();
    let mut v = open();
    commit(&mut v, create(ROOT, b"f", false));
    let mut expected = vec![b'a'; 130 * BLOCK_SIZE as usize];
    commit(&mut v, write(None, &expected));
    v.confirm().unwrap();
    v.compact(None).unwrap();
    let checkpoint = image(&v);
    let live = dir.join(".live-1/0000000000000002");
    assert!(!live.exists());

    // Both partial edges are shared, on opposite sides of a group boundary.
    let start = 64 * BLOCK_SIZE - 2;
    let record = v.prepare(write(Some(start), b"edge"), 1).unwrap();
    v.append_unconfirmed(&record).unwrap();
    assert_eq!(data(v.query_confirmed(read(0)).unwrap()), expected);
    assert!(!live.exists());
    v.confirm().unwrap();
    expected[start as usize..start as usize + 4].copy_from_slice(b"edge");
    assert_eq!(data(v.query(read(0)).unwrap()), expected);
    assert_eq!(live.metadata().unwrap().len(), 65 * BLOCK_SIZE);

    // Whole blocks disappear without a copy. Partial edges and later writes
    // into the hole must never bring back the discarded checkpoint data.
    let from = BLOCK_SIZE + 1;
    let to = 4 * BLOCK_SIZE + 2;
    commit(&mut v, punch(from, to - from));
    expected[from as usize..to as usize].fill(0);
    commit(&mut v, write(Some(2 * BLOCK_SIZE + 3), b"x"));
    expected[2 * BLOCK_SIZE as usize + 3] = b'x';
    let cut = 128 * BLOCK_SIZE + 3;
    commit(&mut v, truncate(cut));
    commit(&mut v, truncate(expected.len() as u64));
    expected[cut as usize..].fill(0);
    assert_eq!(data(v.query(read(0)).unwrap()), expected);
    assert_eq!(image(&v), checkpoint);
    drop(v);

    let mut v = open();
    assert_eq!(data(v.query(read(0)).unwrap()), expected);
    v.compact(NonZeroU64::new(1)).unwrap();
    assert!(!live.exists());
    assert_eq!(data(v.query(read(0)).unwrap()), expected);
    drop(v);
    assert_eq!(data(open().query(read(0)).unwrap()), expected);
}

#[test]
fn damaged_shared_data_is_never_returned_or_published_in_a_new_checkpoint() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let mut v = Volume::open(&dir, "test", "primary").unwrap();
    commit(&mut v, create(ROOT, b"f", false));
    commit(&mut v, write(None, b"checkpoint payload"));
    v.compact(None).unwrap();
    let marker = dir.join("format");
    let bytes = fs::read(&marker).unwrap();
    let pos = bytes.windows(7).position(|w| w == b"payload").unwrap() as u64;
    let file = fs::OpenOptions::new().write(true).open(&marker).unwrap();
    commit(&mut v, write(Some(64 * BLOCK_SIZE), b"new"));
    file.write_all_at(b"X", pos).unwrap();
    assert_eq!(
        v.query(read(0)).unwrap_err().raw_os_error(),
        Some(libc::EIO)
    );
    assert!(v.compact(None).is_err());
    assert_eq!(v.base(), 2);
    assert!(v.record(3).is_ok());
    assert!(!dir.join(".pending").exists());
    assert_eq!(data(v.query(read(64 * BLOCK_SIZE)).unwrap()), b"new");

    file.write_all_at(b"p", pos).unwrap();
    v.compact(None).unwrap();
    assert!(data(v.query(read(0)).unwrap()).starts_with(b"checkpoint payload"));
    assert_eq!(data(v.query(read(64 * BLOCK_SIZE)).unwrap()), b"new");
}

#[test]
fn first_symlink_upgrades_only_the_checkpoint_that_contains_it() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary");
    let marker = dir.join("format");
    let mut v = open().unwrap();
    commit(&mut v, create(ROOT, b"f", false));
    v.compact(None).unwrap();
    let old = image(&v);
    assert!(
        fs::read(&marker)
            .unwrap()
            .starts_with(b"PulsarFS/2 test primary\n")
    );
    commit(
        &mut v,
        Change::Symlink {
            entry: entry(ROOT, b"s"),
            target: b"./\xff".to_vec(),
        },
    );
    drop(v);

    let mut v = open().unwrap();
    assert_eq!(image(&v), old);
    assert_eq!(data(v.query(Request::Readlink(3)).unwrap()), b"./\xff");
    v.compact(None).unwrap();
    let image = image(&v);
    assert!(
        fs::read(&marker)
            .unwrap()
            .starts_with(b"PulsarFS/3 test primary\n")
    );
    drop(v);
    assert_eq!(
        data(open().unwrap().query(Request::Readlink(3)).unwrap()),
        b"./\xff"
    );
    fs::write(
        &marker,
        [b"PulsarFS/2 test primary\n".as_slice(), &image].concat(),
    )
    .unwrap();
    assert!(open().is_err(), "symbolic link in a version 2 checkpoint");
}

#[test]
fn checkpoint_preserves_open_inodes_sparse_blocks_metadata_and_quota() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary").unwrap();
    let mut v = open();
    commit(&mut v, create(ROOT, b"old", false));
    commit(&mut v, write(Some(BLOCK_SIZE), b"\0"));
    commit(&mut v, truncate(CAPACITY));
    commit(&mut v, create(ROOT, b"\xff", true));
    commit(&mut v, create(3, b"new", false));
    commit(
        &mut v,
        Change::Rename {
            from: entry(3, b"new"),
            to: entry(ROOT, b"old"),
            no_replace: false,
        },
    );
    commit(
        &mut v,
        Change::Set {
            ino: 2,
            size: None,
            mode: Some(0o640),
            mtime: Some(123),
        },
    );
    let head = v.head().unwrap();
    v.compact(None).unwrap();
    assert!(image(&v).len() < 2 * BLOCK_SIZE as usize);
    drop(v);
    let mut v = open();
    assert_eq!(v.head().unwrap(), head);
    assert!(matches!(
        v.query(Request::Sync),
        Ok(Reply::Usage {
            bytes: CAPACITY,
            inodes: 4
        })
    ));
    assert!(matches!(
        v.query(Request::Stat(2)),
        Ok(Reply::Attr(Attr {
            links: 0,
            mode: 0o640,
            mtime: 123,
            blocks: 8,
            size: CAPACITY,
            ..
        }))
    ));
    assert!(matches!(
        v.query(Request::Lookup(entry(ROOT, b"\xff"))),
        Ok(Reply::Attr(Attr {
            ino: 3,
            kind: crate::fs::Kind::Directory,
            ..
        }))
    ));
    assert!(matches!(
        v.query(Request::Lookup(entry(ROOT, b"old"))),
        Ok(Reply::Attr(Attr { ino: 4, .. }))
    ));
    assert!(matches!(
        v.query(Request::Seek {
            ino: 2,
            offset: 0,
            whence: Seek::Data
        }),
        Ok(Reply::Offset(BLOCK_SIZE))
    ));
    commit(&mut v, write(Some(1), b"open"));
    v.compact(None).unwrap();
    drop(v);
    assert_eq!(&data(open().query(read(0)).unwrap())[..5], b"\0open");
}

#[test]
fn interrupted_compaction_recovers_on_both_sides_of_the_rename() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary");
    let mut v = open().unwrap();
    commit(&mut v, create(ROOT, b"f", false));
    commit(&mut v, write(None, b"once"));
    let second = v.record(2).unwrap();
    fs::write(dir.join(".pending"), b"incomplete").unwrap();
    assert!(v.compact(None).is_err());
    assert!(v.head().is_err());
    drop(v);

    let mut v = open().unwrap();
    assert_eq!(v.base(), 0);
    assert_eq!(data(v.query(read(0)).unwrap()), b"once");
    v.compact(None).unwrap();
    let marker = dir.join("format");
    let checkpoint = fs::read(&marker).unwrap();
    commit(&mut v, write(None, b"!"));
    drop(v);

    // The marker is durable, but only the first of two covered logs was removed.
    let leftover = dir.join("0000000000000002.log");
    fs::write(&leftover, second).unwrap();
    let mut v = open().unwrap();
    assert!(!leftover.exists());
    assert_eq!(v.base(), 2);
    assert_eq!(data(v.query(read(0)).unwrap()), b"once!");
    assert!(v.record(2).is_err());
    commit(&mut v, write(None, b"?"));
    drop(v);
    assert!(Volume::open(&dir, "test", "replica").is_err());
    assert!(Volume::open(&dir, "other", "primary").is_err());
    fs::remove_file(dir.join("0000000000000003.log")).unwrap();
    assert!(open().is_err(), "gap after the checkpoint");
    assert_eq!(fs::read(marker).unwrap(), checkpoint);
}

#[test]
fn checkpoint_rejects_corruption_and_cannot_replace_a_divergent_prefix() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let open = || Volume::open(&dir, "test", "primary");
    let mut a = open().unwrap();
    let mut b = Volume::open(&tmp.path().join("b"), "test", "replica").unwrap();
    commit(&mut a, create(ROOT, b"a", false));
    commit(&mut a, write(None, b"data"));
    a.compact(None).unwrap();
    let mut image = image(&a);
    assert!(b.install(&image[..image.len() - 1]).is_err());
    commit(&mut b, create(ROOT, b"b", false));
    let before = b.head().unwrap();
    assert!(a.check_prefix(&before).is_err());
    assert!(b.install(image.as_slice()).is_err());
    assert_eq!(b.head().unwrap(), before);
    assert!(b.record(1).is_ok());

    let marker = dir.join("format");
    *image.last_mut().unwrap() ^= 1;
    fs::write(
        &marker,
        [b"PulsarFS/2 test primary\n".as_slice(), &image].concat(),
    )
    .unwrap();
    assert!(std::io::copy(&mut a.image().unwrap(), &mut std::io::sink()).is_err());
    drop(a);
    assert!(open().is_err());
    fs::write(&marker, b"PulsarFS/2 test primary\n").unwrap();
    assert!(open().is_err());
    fs::remove_file(marker).unwrap();
    assert!(open().is_err());
}

#[test]
fn replica_installs_a_multi_frame_checkpoint_then_replays_the_suffix() {
    let tmp = tempdir().unwrap();
    let mut a = Volume::open(&tmp.path().join("a"), "test", "primary").unwrap();
    let open = || Volume::open(&tmp.path().join("b"), "test", "replica").unwrap();
    let mut b = open();
    commit(&mut a, create(ROOT, b"f", false));
    b.append(&a.record(1).unwrap()).unwrap();
    for byte in [1, 2] {
        commit(&mut a, write(None, &vec![byte; MAX_IO]));
    }
    a.compact(None).unwrap();
    assert!(image(&a).len() > rpc::MAX_FRAME);
    commit(&mut a, write(None, b"tail"));
    let socket = tmp.path().join("replica.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        let client = listener.accept().unwrap().0;
        service::replica(&mut b, &client).unwrap();
    });
    service::execute(&mut a, &Link::Fixed(socket.clone()), Request::Sync).unwrap();
    peer.join().unwrap();
    let b = open();
    assert_eq!(a.head().unwrap(), b.head().unwrap());
    assert_eq!(image(&a), image(&b));
    assert_eq!(a.record(4).unwrap(), b.record(4).unwrap());
    assert_eq!(data(b.query(read(MAX_IO as u64)).unwrap()), vec![2; MAX_IO]);
    assert_eq!(data(b.query(read(2 * MAX_IO as u64)).unwrap()), b"tail");
}

#[test]
fn interrupted_checkpoint_transfer_keeps_the_old_replica() {
    let tmp = tempdir().unwrap();
    let mut a = Volume::open(&tmp.path().join("a"), "test", "primary").unwrap();
    let open = || Volume::open(&tmp.path().join("b"), "test", "replica").unwrap();
    let mut b = open();
    commit(&mut a, create(ROOT, b"f", false));
    b.append(&a.record(1).unwrap()).unwrap();
    commit(&mut a, write(Some(BLOCK_SIZE), b"base"));
    b.append(&a.record(2).unwrap()).unwrap();
    b.compact(None).unwrap();
    commit(&mut a, write(Some(0), b"live"));
    b.append(&a.record(3).unwrap()).unwrap();
    let expected = data(b.query(read(0)).unwrap());
    let before = b.head().unwrap();
    commit(&mut a, write(None, b"data"));
    a.compact(None).unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    let peer = thread::spawn(move || {
        assert!(service::replica(&mut b, &server).is_err());
        b
    });
    rpc::receive(&client).unwrap();
    rpc::send(&client, b"I").unwrap();
    rpc::send(&client, &image(&a)).unwrap();
    drop(client); // Even a complete image needs an explicit end frame.
    let b = peer.join().unwrap();
    // Neither the pinned image nor the working file may be replaced.
    assert_eq!(data(b.query(read(0)).unwrap()), expected);
    drop(b);
    let b = open();
    assert_eq!(b.head().unwrap(), before);
    assert_eq!(b.base(), 2);
    assert!(b.record(3).is_ok());
    assert_eq!(data(b.query(read(0)).unwrap()), expected);
}

#[test]
fn compact_retries_after_the_replica_loses_its_ack() {
    retry_compact(None);
    retry_compact(NonZeroU64::new(1));
}

fn retry_compact(keep: Option<NonZeroU64>) {
    let tmp = tempdir().unwrap();
    let mut a = Volume::open(&tmp.path().join("a"), "test", "primary").unwrap();
    let mut b = Volume::open(&tmp.path().join("b"), "test", "replica").unwrap();
    commit(&mut a, create(ROOT, b"f", false));
    b.append(&a.record(1).unwrap()).unwrap();
    commit(&mut a, write(None, b"once"));
    b.append(&a.record(2).unwrap()).unwrap();
    let socket = tmp.path().join("replica.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        let client = listener.accept().unwrap().0;
        rpc::send(&client, &rpc::encode(&b.head().unwrap()).unwrap()).unwrap();
        assert_eq!(
            rpc::receive(&client).unwrap(),
            rpc::encode(&(b'C', keep)).unwrap()
        );
        b.compact(keep).unwrap();
        drop(client);
        let client = listener.accept().unwrap().0;
        service::replica(&mut b, &client).unwrap();
        b
    });
    assert!(
        service::execute(&mut a, &Link::Fixed(socket.clone()), Request::Compact(keep)).is_err()
    );
    assert!(a.record(1).is_ok());
    service::execute(&mut a, &Link::Fixed(socket.clone()), Request::Compact(keep)).unwrap();
    let b = peer.join().unwrap();
    assert_eq!(a.head().unwrap(), b.head().unwrap());
    assert_eq!(image(&a), image(&b));
}

#[test]
fn limited_checkpoint_requires_a_matching_retained_prefix_or_an_empty_replica() {
    let tmp = tempdir().unwrap();
    let replica = |name, pair| Volume::open(&tmp.path().join(name), pair, "replica").unwrap();
    let mut a = Volume::open(&tmp.path().join("a"), "test", "primary").unwrap();
    let mut b = replica("b", "test");
    commit(&mut a, create(ROOT, b"f", false));
    commit(&mut a, write(None, b"one"));
    commit(&mut a, write(None, b"two"));
    let second = a.record(2).unwrap();
    b.append(&a.record(1).unwrap()).unwrap();
    let before = b.head().unwrap();
    a.compact(NonZeroU64::new(2)).unwrap();
    let image = image(&a);

    // Both endpoints must refuse an unprovable prefix, even if it is genuine.
    assert!(a.check_prefix(&before).is_err());
    assert!(b.install(image.as_slice()).is_err());
    assert_eq!(b.head().unwrap(), before);
    assert!(b.record(1).is_ok());
    b.append(&second).unwrap();
    b.compact(NonZeroU64::new(1)).unwrap();
    a.check_prefix(&b.head().unwrap()).unwrap();
    b.install(image.as_slice()).unwrap();
    assert_eq!(b.head().unwrap(), a.head().unwrap());
    assert!(b.install(image.as_slice()).is_err(), "same sequence");

    let mut other = replica("other", "test");
    commit(&mut other, create(ROOT, b"f", false));
    commit(&mut other, write(None, b"different"));
    assert!(a.check_prefix(&other.head().unwrap()).is_err());
    assert!(other.install(image.as_slice()).is_err());
    assert_eq!(data(other.query(read(0)).unwrap()), b"different");
    let mut foreign = replica("foreign", "other");
    assert!(a.check_prefix(&foreign.head().unwrap()).is_err());
    assert!(foreign.install(image.as_slice()).is_err());
    let mut fresh = replica("fresh", "test");
    a.check_prefix(&fresh.head().unwrap()).unwrap();
    fresh.install(image.as_slice()).unwrap();
    assert_eq!(data(fresh.query(read(0)).unwrap()), b"onetwo");
}

#[test]
fn limited_checkpoint_preserves_retired_inodes_and_symlinks() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let open = || Volume::open(&dir, "test", "primary").unwrap();
    let mut a = open();
    commit(
        &mut a,
        Change::Symlink {
            entry: entry(ROOT, b"link"),
            target: b"next".to_vec(),
        },
    );
    commit(&mut a, create(ROOT, b"old", false));
    commit(
        &mut a,
        Change::Remove {
            entry: entry(ROOT, b"old"),
            dir: false,
        },
    );
    commit(&mut a, Change::Reclaim);
    a.compact(NonZeroU64::new(4)).unwrap();
    let old = fs::read(dir.join("format")).unwrap();
    assert!(old.starts_with(b"PulsarFS/4 "));
    a.compact(NonZeroU64::new(1)).unwrap();
    let limited = fs::read(dir.join("format")).unwrap();
    assert!(limited.starts_with(b"PulsarFS/5 "));
    assert!(limited.len() < old.len());
    drop(a);

    let mut a = open();
    assert_eq!(data(a.query(Request::Readlink(2)).unwrap()), b"next");
    commit(&mut a, create(ROOT, b"next", false));
    assert!(matches!(a.query(Request::Stat(4)), Ok(Reply::Attr(_))));
    assert!(a.record(5).is_ok());
    a.compact(None).unwrap();
    drop(a);
    let a = open();
    assert!(matches!(
        a.query(Request::History),
        Ok(Reply::History {
            seq: 5,
            checkpoint: 5,
            first_digest: 4
        })
    ));
}

#[test]
fn records_of_sessions_do_not_count_as_different_files() {
    use crate::journal::diagnosis::report;
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let kept = tmp.path().join("kept");
    let open = || Volume::open(&dir, "test", "primary").unwrap();
    let shows = |text: &str| {
        let report = report(&dir, Some(&kept), "test").unwrap();
        assert!(report.contains(text), "{report}");
    };
    let mut v = open();
    commit(&mut v, create(ROOT, b"f", false));
    drop(v);
    fs::create_dir(&kept).unwrap();
    for name in ["format", "0000000000000001.log"] {
        fs::copy(dir.join(name), kept.join(name)).unwrap();
    }
    shows("relation=identical files=equal");

    let mut v = open();
    commit(&mut v, Change::OpenLocks(5));
    commit(&mut v, Change::CloseLocks(5));
    drop(v);
    shows("relation=second-is-older files=equal");

    let mut v = open();
    commit(&mut v, write(None, b"new"));
    drop(v);
    shows("relation=second-is-older files=different");

    // The damage hides the write, which must not look like equal files.
    let last = dir.join("0000000000000004.log");
    let bytes = fs::read(&last).unwrap();
    fs::write(&last, &bytes[..bytes.len() - 1]).unwrap();
    shows("relation=second-is-older files=unknown");
    fs::write(&last, bytes).unwrap();

    // The checkpoint contains the write, but no longer shows it.
    open().compact(None).unwrap();
    shows("files=unknown");
}
