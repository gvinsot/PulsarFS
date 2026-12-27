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
    p.reclaim(LEASE);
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
