use super::*;
use crate::locks::{EOF, Lock, Owner, Table};
use std::num::NonZeroU64;

fn exclusive(flock: bool) -> Lock {
    Lock {
        write: true,
        pid: 123,
        ..Lock::whole(Owner {
            ino: 2,
            flock,
            kernel: 99,
        })
    }
}

#[test]
fn owners_are_scoped_by_session_inode_and_family() {
    let mut t = Table::default();
    t.open(1).unwrap();
    t.open(2).unwrap();
    let lock = exclusive(true);
    t.set(1, 1, lock, false).unwrap();
    assert_eq!(t.conflict(1, lock).unwrap(), None);
    assert_eq!(t.conflict(2, lock).unwrap(), Some(lock));
    let mut other = lock;
    other.owner.kernel += 1;
    assert_eq!(t.conflict(1, other).unwrap(), Some(lock));
    other.owner.ino += 1;
    t.set(2, 1, other, false).unwrap();
    t.set(2, 2, exclusive(false), false).unwrap();
    assert_eq!(t.set(2, 3, lock, false).unwrap_err(), libc::EAGAIN);
    t.close(1).unwrap();
    t.set(2, 4, lock, false).unwrap();
    assert_eq!(t.set(1, 5, lock, true).unwrap_err(), libc::ESTALE);
    assert_eq!(t.set(2, 3, lock, true).unwrap_err(), libc::ESTALE);
    assert_eq!(
        t.conflict(
            2,
            Lock {
                owner: Owner {
                    kernel: 100,
                    ..lock.owner
                },
                ..lock
            }
        )
        .unwrap(),
        Some(lock)
    );
    assert!(t.valid(|_| true));
}

#[test]
fn replacement_merges_splits_and_preserves_a_failed_upgrade() {
    let mut t = Table::default();
    t.open(1).unwrap();
    t.open(2).unwrap();
    let all = exclusive(false);
    let read = Lock {
        start: 5,
        end: 9,
        write: false,
        ..all
    };
    t.set(1, 1, all, false).unwrap();
    t.set(1, 2, read, false).unwrap();
    t.set(2, 1, read, false).unwrap();
    assert_eq!(t.conflict(2, all).unwrap(), Some(Lock { end: 4, ..all }));
    assert_eq!(t.set(1, 3, all, false).unwrap_err(), libc::EAGAIN);
    assert_eq!(
        t.conflict(
            2,
            Lock {
                write: true,
                ..read
            }
        )
        .unwrap(),
        Some(read)
    );
    assert_eq!(
        t.conflict(2, Lock { start: EOF, ..all }).unwrap(),
        Some(Lock { start: 10, ..all })
    );
    t.set(2, 2, all, true).unwrap();
    t.set(
        1,
        4,
        Lock {
            write: true,
            ..read
        },
        false,
    )
    .unwrap();
    assert_eq!(t.conflict(2, all).unwrap(), Some(all));
    t.set(1, 5, read, true).unwrap();
    t.set(
        2,
        3,
        Lock {
            write: true,
            ..read
        },
        false,
    )
    .unwrap();
    assert_eq!(
        t.set(
            1,
            6,
            Lock {
                end: EOF + 1,
                ..all
            },
            false
        )
        .unwrap_err(),
        libc::EINVAL
    );
    assert!(t.valid(|_| true));
}

#[test]
fn grants_survive_lost_ack_restart_checkpoint_transfer_and_compaction() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let open = || Volume::open(&dir, "pair", "primary").unwrap();
    let mut a = open();
    let mut b = Volume::open(&tmp.path().join("b"), "pair", "replica").unwrap();
    let socket = tmp.path().join("test.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        for _ in 0..3 {
            service::replica(&mut b, &listener.accept().unwrap().0).unwrap();
        }
        let client = listener.accept().unwrap().0;
        rpc::send(&client, &rpc::encode(&b.head().unwrap()).unwrap()).unwrap();
        b.append(&rpc::receive(&client).unwrap()).unwrap();
        drop(client);
        // An incompatible request after restart must still fail.
        service::replica(&mut b, &listener.accept().unwrap().0).unwrap();
        b
    });
    let run = |a: &mut Volume, request| service::execute(a, &Link::Fixed(socket.clone()), request);
    run(&mut a, Request::Change(create(ROOT, b"f", false))).unwrap();
    let mut session = || match run(&mut a, Request::OpenLocks).unwrap() {
        Reply::Session(id) => id,
        _ => panic!("missing session"),
    };
    let (one, two) = (session(), session());
    let lock = exclusive(false);
    let grant = |id| Change::SetLock {
        id,
        serial: 1,
        lock,
        unlock: false,
    };
    let error = run(&mut a, Request::Change(grant(one))).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    drop(a);
    let mut a = open();
    let error = run(&mut a, Request::Change(grant(two))).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EAGAIN));
    assert_eq!(a.head().unwrap(), peer.join().unwrap().head().unwrap());
    for keep in [None, NonZeroU64::new(1)] {
        a.compact(keep).unwrap();
        drop(a);
        a = open();
        let other = tmp.path().join(format!("backup-{keep:?}"));
        let mut replica = Volume::open(&other, "pair", "replica").unwrap();
        replica.install(image(&a).as_slice()).unwrap();
        for volume in [&a, &replica] {
            assert!(matches!(volume.query(Request::GetLock { id: two, lock }),
                Ok(Reply::Conflict(Some(found))) if found == lock));
        }
    }
    commit(&mut a, Change::CloseLocks(one));
    commit(&mut a, grant(two));
    commit(&mut a, Change::Reclaim);
    assert!(!a.has_lock_sessions());
    assert_eq!(
        a.query(Request::GetLock { id: two, lock })
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ESTALE)
    );
}

#[test]
fn expiring_an_open_file_lease_cannot_transfer_a_lock() {
    use crate::lease::{Action, LEASE, Token};
    use crate::service::Primary;

    let tmp = tempdir().unwrap();
    let socket = tmp.path().join("replica.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut b = Volume::open(&tmp.path().join("b"), "pair", "replica").unwrap();
    let peer = thread::spawn(move || {
        for _ in 0..8 {
            service::replica(&mut b, &listener.accept().unwrap().0).unwrap();
        }
        b
    });
    let a = Volume::open(&tmp.path().join("a"), "pair", "primary").unwrap();
    let mut p = Primary::new(a, Link::Fixed(socket.clone())).unwrap();
    p.request(Request::Change(create(ROOT, b"f", false)))
        .unwrap();
    let mut session = || match p.request(Request::OpenLocks).unwrap() {
        Reply::Session(id) => id,
        _ => panic!("missing session"),
    };
    let (a, b) = (session(), session());
    let token = Token {
        session: a,
        turn: 1,
    };
    p.request(Request::Lease(token, Action::Renew([2].into())))
        .unwrap();
    let grant = |id| {
        Request::Change(Change::SetLock {
            id,
            serial: 1,
            lock: exclusive(true),
            unlock: false,
        })
    };
    p.request(grant(a)).unwrap();
    for _ in 0..100 {
        p.reclaim(LEASE);
    }
    assert_eq!(
        p.request(grant(b)).unwrap_err().raw_os_error(),
        Some(libc::EAGAIN)
    );
    p.request(Request::Change(Change::Remove {
        entry: entry(ROOT, b"f"),
        dir: false,
    }))
    .unwrap();
    p.reclaim(LEASE);
    p.request(Request::Compact(None)).unwrap();
    let replica = peer.join().unwrap();
    assert_eq!(
        replica.query(Request::Stat(2)).unwrap_err().raw_os_error(),
        Some(libc::ENOENT)
    );
}

#[test]
fn exclusion_frees_one_session_and_outlasts_its_delayed_requests() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap(); // 2
    for id in [1, 2] {
        t.apply(Change::OpenLocks(id), 1).unwrap();
    }
    let grant = |id, serial| Change::SetLock {
        id,
        serial,
        lock: exclusive(true),
        unlock: false,
    };
    t.apply(grant(1, 1), 1).unwrap();
    // A refused or uncertain exclusion changes nothing.
    assert_eq!(t.apply(Change::Fence(3), 2).unwrap_err(), libc::ENOENT);
    t.stage(Change::Fence(1), 2).unwrap();
    t.rollback();
    assert_eq!(t.apply(grant(2, 1), 2).unwrap_err(), libc::EAGAIN);

    let old = |request| Request::As(1, Box::new(request));
    t.query(old(Request::Stat(2))).unwrap();
    t.apply(Change::Fence(1), 3).unwrap();
    t.apply(grant(2, 1), 3).unwrap();
    assert_eq!(t.query(old(Request::Stat(2))).unwrap_err(), libc::ESTALE);
    assert_eq!(t.apply(grant(1, 2), 3).unwrap_err(), libc::ESTALE);
    assert_eq!(t.apply(Change::CloseLocks(1), 3).unwrap_err(), libc::ESTALE);
    assert!(t.valid());
}

#[test]
fn docker_nodes_survive_checkpoints_and_protect_their_volumes() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let mut v = Volume::open(&dir, "pair", "primary").unwrap();
    commit(&mut v, create(ROOT, b".pulsarfs-docker", true)); // 2
    commit(&mut v, create(2, b"app", true)); // 3
    commit(&mut v, create(2, b"other", true)); // 4
    let enroll = |previous, session| Change::Enroll {
        node: 9,
        previous,
        session,
        name: "host".into(),
    };
    let refused = |v: &mut Volume, change| {
        let bytes = v.prepare(change, 1).unwrap();
        v.append(&bytes).unwrap_err().raw_os_error().unwrap()
    };
    commit(&mut v, Change::OpenLocks(5));
    commit(&mut v, enroll(None, 5));
    let mounts = |list: &[u64]| Change::Mounts {
        node: 9,
        // A container of a removed volume does not count.
        mounts: list.iter().map(|&ino| (ino, "id".to_string())).collect(),
    };
    commit(&mut v, mounts(&[3, 77]));
    let remove = |name: &[u8]| Change::Remove {
        entry: entry(2, name),
        dir: true,
    };
    let rename = |from: Entry, to: Entry| Change::Rename {
        from,
        to,
        no_replace: false,
    };
    // The driver restarts. A late duplicate cannot take the node back.
    commit(&mut v, Change::OpenLocks(6));
    commit(&mut v, enroll(Some(5), 6));
    commit(&mut v, enroll(Some(5), 6));
    commit(&mut v, Change::OpenLocks(7));
    assert_eq!(refused(&mut v, enroll(Some(5), 7)), libc::ESTALE);
    assert!(!v.table().contains(5));

    for keep in [None, NonZeroU64::new(1)] {
        v.compact(keep).unwrap();
        drop(v);
        let header = fs::read(dir.join("format")).unwrap();
        assert!(header.starts_with(b"PulsarFS/9 "));
        v = Volume::open(&dir, "pair", "primary").unwrap();
        let mut replica =
            Volume::open(&tmp.path().join(format!("{keep:?}")), "pair", "replica").unwrap();
        replica.install(image(&v).as_slice()).unwrap();
        for v in [&mut v, &mut replica] {
            let node = &v.table().nodes[&9];
            assert_eq!((node.session, node.name.as_str()), (6, "host"));
            assert_eq!(node.mounts, [(3, "id".to_string())].into());
            assert_eq!(refused(v, remove(b"app")), libc::EBUSY);
            let away = rename(entry(2, b"app"), entry(ROOT, b"x"));
            assert_eq!(refused(v, away), libc::EBUSY);
            let over = rename(entry(2, b"other"), entry(2, b"app"));
            assert_eq!(refused(v, over), libc::EBUSY);
            let namespace = rename(entry(ROOT, b".pulsarfs-docker"), entry(ROOT, b"x"));
            assert_eq!(refused(v, namespace), libc::EBUSY);
        }
    }
    let leave = Change::Leave {
        node: 9,
        session: 6,
    };
    assert_eq!(refused(&mut v, leave), libc::EBUSY);
    // Excluding the node ends its session and its use of the volume.
    commit(&mut v, Change::Fence(9));
    assert!(!v.table().contains(6) && v.table().contains(7));
    commit(&mut v, remove(b"app"));
}
