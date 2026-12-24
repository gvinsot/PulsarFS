use super::*;

#[test]
fn first_symlink_upgrades_only_the_checkpoint_that_contains_it() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("v");
    let open = || Volume::open(&dir, "test", "primary");
    let marker = dir.join("format");
    let mut v = open().unwrap();
    commit(&mut v, create(ROOT, b"f", false));
    v.compact().unwrap();
    let old = v.image().unwrap();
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
    assert_eq!(v.image().unwrap(), old);
    assert_eq!(data(v.query(Request::Readlink(3)).unwrap()), b"./\xff");
    v.compact().unwrap();
    let image = v.image().unwrap();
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
    v.compact().unwrap();
    assert!(v.image().unwrap().len() < 2 * BLOCK_SIZE as usize);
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
    v.compact().unwrap();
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
    assert!(v.compact().is_err());
    assert!(v.head().is_err());
    drop(v);

    let mut v = open().unwrap();
    assert_eq!(v.base(), 0);
    assert_eq!(data(v.query(read(0)).unwrap()), b"once");
    v.compact().unwrap();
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
    a.compact().unwrap();
    let mut image = a.image().unwrap();
    assert!(b.install(&image[..image.len() - 1]).is_err());
    commit(&mut b, create(ROOT, b"b", false));
    let before = b.head().unwrap();
    assert!(a.check_prefix(&before).is_err());
    assert!(b.install(&image).is_err());
    assert_eq!(b.head().unwrap(), before);
    assert!(b.record(1).is_ok());

    let marker = dir.join("format");
    *image.last_mut().unwrap() ^= 1;
    fs::write(
        &marker,
        [b"PulsarFS/2 test primary\n".as_slice(), &image].concat(),
    )
    .unwrap();
    assert!(a.image().is_err());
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
    a.compact().unwrap();
    assert!(a.image().unwrap().len() > rpc::MAX_FRAME);
    commit(&mut a, write(None, b"tail"));
    let socket = tmp.path().join("replica.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        let client = listener.accept().unwrap().0;
        service::replica(&mut b, &client).unwrap();
    });
    service::execute(&mut a, &socket, Request::Sync).unwrap();
    peer.join().unwrap();
    let b = open();
    assert_eq!(a.head().unwrap(), b.head().unwrap());
    assert_eq!(a.image().unwrap(), b.image().unwrap());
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
    let before = b.head().unwrap();
    commit(&mut a, write(None, b"data"));
    a.compact().unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    let peer = thread::spawn(move || {
        assert!(service::replica(&mut b, &server).is_err());
    });
    rpc::receive(&client).unwrap();
    rpc::send(&client, b"I").unwrap();
    rpc::send(&client, &a.image().unwrap()).unwrap();
    drop(client); // Even a complete image needs an explicit end frame.
    peer.join().unwrap();
    let b = open();
    assert_eq!(b.head().unwrap(), before);
    assert!(b.record(1).is_ok());
    assert!(data(b.query(read(0)).unwrap()).is_empty());
}

#[test]
fn compact_retries_after_the_replica_loses_its_ack() {
    let tmp = tempdir().unwrap();
    let mut a = Volume::open(&tmp.path().join("a"), "test", "primary").unwrap();
    let mut b = Volume::open(&tmp.path().join("b"), "test", "replica").unwrap();
    commit(&mut a, create(ROOT, b"f", false));
    b.append(&a.record(1).unwrap()).unwrap();
    let socket = tmp.path().join("replica.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        let client = listener.accept().unwrap().0;
        rpc::send(&client, &rpc::encode(&b.head().unwrap()).unwrap()).unwrap();
        assert_eq!(rpc::receive(&client).unwrap(), b"C");
        b.compact().unwrap();
        drop(client);
        let client = listener.accept().unwrap().0;
        service::replica(&mut b, &client).unwrap();
        b
    });
    assert!(service::execute(&mut a, &socket, Request::Compact).is_err());
    assert!(a.record(1).is_ok());
    service::execute(&mut a, &socket, Request::Compact).unwrap();
    let b = peer.join().unwrap();
    assert_eq!(a.head().unwrap(), b.head().unwrap());
    assert_eq!(a.image().unwrap(), b.image().unwrap());
}
