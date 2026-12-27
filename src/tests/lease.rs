use super::*;
use crate::lease::{Action, LEASE, Session, Token};
use crate::service::Primary;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Serve a replica volume for a number of connections, then return it.
fn peer(dir: &Path, connections: usize) -> thread::JoinHandle<Volume> {
    let mut volume = Volume::open(&dir.join("b"), "test", "replica").unwrap();
    let socket = dir.join("replica.sock");
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    thread::spawn(move || {
        for _ in 0..connections {
            let client = listener.accept().unwrap().0;
            service::replica(&mut volume, &client).unwrap();
        }
        volume
    })
}

fn primary(dir: &Path) -> Primary {
    let volume = Volume::open(&dir.join("a"), "test", "primary").unwrap();
    Primary::new(volume, Link::Fixed(dir.join("replica.sock"))).unwrap()
}

fn lease(p: &mut Primary, session: u128, turn: u64, action: Action) -> Result<Reply, i32> {
    p.request(Request::Lease(Token { session, turn }, action))
        .map_err(|e| e.raw_os_error().unwrap())
}

fn renew(p: &mut Primary, session: u128, turn: u64, open: &[u64]) {
    let open = open.iter().copied().collect();
    lease(p, session, turn, Action::Renew(open)).unwrap();
}

fn change(p: &mut Primary, change: Change) {
    p.request(Request::Change(change)).unwrap();
}

fn remove(name: &[u8]) -> Change {
    Change::Remove {
        entry: entry(ROOT, name),
        dir: false,
    }
}

fn exists(p: &mut Primary, ino: u64) -> bool {
    p.reclaim(Duration::ZERO);
    p.request(Request::Stat(ino)).is_ok()
}

#[test]
fn late_messages_and_unknown_sessions_never_drop_a_reference() {
    let tmp = tempdir().unwrap();
    let _b = peer(tmp.path(), usize::MAX);
    let mut p = primary(tmp.path());
    let new = Action::Create {
        entry: entry(ROOT, b"f"),
        mode: 0o600,
        owner: OWNER,
    };
    // Nothing may happen before the session is known.
    assert_eq!(
        lease(&mut p, 1, 1, new.clone()).unwrap_err(),
        libc::ENOTCONN
    );
    renew(&mut p, 1, 2, &[]);
    lease(&mut p, 1, 5, new).unwrap();
    renew(&mut p, 2, 1, &[]);
    lease(&mut p, 2, 2, Action::Open(2)).unwrap();
    change(&mut p, remove(b"f"));
    // Delayed messages from before the open.
    for action in [Action::Renew([].into()), Action::Close(2), Action::End] {
        assert_eq!(lease(&mut p, 1, 4, action).unwrap_err(), libc::ESTALE);
    }
    lease(&mut p, 2, 3, Action::Close(2)).unwrap();
    assert!(exists(&mut p, 2));
    for bad in [Change::Reclaim, Change::Purge { inodes: [2].into() }] {
        let error = p.request(Request::Change(bad)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }
    // A lost close is repaired by the next complete set.
    renew(&mut p, 1, 6, &[]);
    assert!(!exists(&mut p, 2));
    assert_eq!(
        lease(&mut p, 2, 4, Action::Open(2)).unwrap_err(),
        libc::ENOENT
    );
}

#[test]
fn silent_clients_expire_but_renewed_ones_keep_their_files() {
    let tmp = tempdir().unwrap();
    let _b = peer(tmp.path(), usize::MAX);
    let mut p = primary(tmp.path());
    for name in [b"a", b"b"] {
        change(&mut p, create(ROOT, name, false));
    }
    renew(&mut p, 1, 1, &[2]);
    renew(&mut p, 2, 1, &[3]);
    change(&mut p, remove(b"a"));
    change(&mut p, remove(b"b"));
    p.reclaim(LEASE / 2);
    renew(&mut p, 2, 2, &[3]);
    p.reclaim(LEASE / 2);
    assert!(!exists(&mut p, 2));
    assert!(exists(&mut p, 3));
    lease(&mut p, 2, 3, Action::End).unwrap();
    assert!(!exists(&mut p, 3));
}

#[test]
fn restarted_primary_waits_for_clients_before_freeing_older_inodes() {
    let tmp = tempdir().unwrap();
    let _b = peer(tmp.path(), usize::MAX);
    let mut p = primary(tmp.path());
    for name in [b"a", b"b"] {
        change(&mut p, create(ROOT, name, false));
    }
    renew(&mut p, 1, 1, &[2]);
    change(&mut p, remove(b"a"));
    change(&mut p, remove(b"b"));
    drop(p); // Before the unused inode was reclaimed.

    let mut p = primary(tmp.path());
    assert!(exists(&mut p, 2) && exists(&mut p, 3));
    // New inodes cannot be open in a session that is still unknown.
    change(&mut p, create(ROOT, b"c", false));
    change(&mut p, remove(b"c"));
    assert!(!exists(&mut p, 4));
    p.reclaim(LEASE / 2);
    assert_eq!(
        lease(&mut p, 1, 2, Action::Open(2)).unwrap_err(),
        libc::ENOTCONN
    );
    renew(&mut p, 1, 3, &[2]);
    p.reclaim(LEASE / 2);
    assert!(exists(&mut p, 2));
    assert!(!exists(&mut p, 3));
    lease(&mut p, 1, 4, Action::Close(2)).unwrap();
    assert!(!exists(&mut p, 2));
}

#[test]
fn reclamation_resumes_after_the_replica_returns() {
    let tmp = tempdir().unwrap();
    // One connection each for create, truncate and remove, then an outage.
    let b = peer(tmp.path(), 3);
    let mut p = primary(tmp.path());
    renew(&mut p, 1, 1, &[2]);
    change(&mut p, create(ROOT, b"f", false));
    change(&mut p, truncate(CAPACITY));
    change(&mut p, remove(b"f"));
    drop(b.join().unwrap());
    // The close is accepted without the replica, the space stays in use.
    lease(&mut p, 1, 2, Action::Close(2)).unwrap();
    p.reclaim(Duration::ZERO);
    let b = peer(tmp.path(), 2);
    p.reclaim(service::OUTAGE_RETRY);
    let usage = p.request(Request::Sync).unwrap();
    let copy = b.join().unwrap().query(Request::Sync).unwrap();
    for usage in [usage, copy] {
        assert!(matches!(
            usage,
            Reply::Usage {
                bytes: 0,
                inodes: 1
            }
        ));
    }
}

#[test]
fn purge_is_atomic_and_keeps_the_tree_valid() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"d", true), 1).unwrap();
    t.apply(create(2, b"sub", true), 1).unwrap();
    t.apply(create(2, b"f", false), 1).unwrap();
    let link = Change::Link {
        ino: 4,
        entry: entry(ROOT, b"f"),
    };
    t.apply(link, 2).unwrap();
    let move_back = Change::Link {
        ino: 4,
        entry: entry(2, b"g"),
    };
    t.apply(move_back, 2).unwrap();
    for (parent, name, dir) in [
        (2, b"sub".as_slice(), true),
        (2, b"f", false),
        (2, b"g", false),
        (ROOT, b"d", true),
    ] {
        let entry = entry(parent, name);
        t.apply(Change::Remove { entry, dir }, 3).unwrap();
    }
    let mut purge = |inodes: &[u64]| {
        let inodes = inodes.iter().copied().collect();
        let result = t.apply(Change::Purge { inodes }, 4).map(|_| ());
        assert!(t.valid());
        (result, t.unlinked().collect::<Vec<_>>())
    };
    assert_eq!(purge(&[2, 4]), (Err(libc::EBUSY), vec![2, 3]));
    assert_eq!(purge(&[2, 9]), (Err(libc::ENOENT), vec![2, 3]));
    // The nested directory is still open although its parent is freed.
    assert_eq!(purge(&[2]), (Ok(()), vec![3]));
    assert_eq!(purge(&[3]), (Ok(()), vec![]));
}

#[test]
fn client_reports_all_open_files_to_a_restarted_primary() {
    let tmp = tempdir().unwrap();
    let _b = peer(tmp.path(), usize::MAX);
    let server = Arc::new(Mutex::new(Some(primary(tmp.path()))));
    let api = tmp.path().join("api.sock");
    let listener = UnixListener::bind(&api).unwrap();
    let shared = Arc::clone(&server);
    thread::spawn(move || {
        for client in listener.incoming() {
            let client = client.unwrap();
            let request = rpc::decode(&rpc::receive(&client).unwrap()).unwrap();
            let mut primary = shared.lock().unwrap();
            let result = primary.as_mut().unwrap().request(request);
            let result = result.map_err(|e| e.raw_os_error().unwrap());
            rpc::send(&client, &rpc::encode(&result).unwrap()).unwrap();
        }
    });
    let session = Session::new(&api).unwrap();
    for name in [b"a", b"b"] {
        session.create(entry(ROOT, name), 0o600, OWNER).unwrap();
    }
    {
        let mut server = server.lock().unwrap();
        *server = None; // Release the volume before opening it again.
        let mut p = primary(tmp.path());
        change(&mut p, remove(b"a"));
        // Also skip the wait: only the reported references protect the file.
        p.reclaim(LEASE - Duration::from_nanos(1));
        *server = Some(p);
    }
    // This open is refused until the client has sent its complete set.
    session.open(3).unwrap();
    let elapse = |time| {
        let mut server = server.lock().unwrap();
        let p = server.as_mut().unwrap();
        p.reclaim(time);
        exists(p, 2)
    };
    assert!(elapse(Duration::from_nanos(1)));
    session.close(2);
    assert!(!elapse(Duration::ZERO));
}

#[test]
fn files_opened_during_an_outage_survive_an_uncertain_deletion() {
    let tmp = tempdir().unwrap();
    let _ = peer(tmp.path(), 1);
    let mut p = primary(tmp.path());
    change(&mut p, create(ROOT, b"f", false));
    renew(&mut p, 1, 1, &[]);
    let dir = tmp.path().to_owned();
    let socket = dir.join("replica.sock");
    fs::remove_file(&socket).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let outage = thread::spawn(move || {
        // Reopen the replica, but lose the acknowledgment of the deletion.
        let mut b = loop {
            match Volume::open(&dir.join("b"), "test", "replica") {
                Ok(volume) => break volume,
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        };
        let client = listener.accept().unwrap().0;
        rpc::send(&client, &rpc::encode(&b.head().unwrap()).unwrap()).unwrap();
        b.append(&rpc::receive(&client).unwrap()).unwrap();
    });
    assert!(p.request(Request::Change(remove(b"f"))).is_err());
    outage.join().unwrap();
    // The name is still visible in the confirmed state, so it can be opened.
    p.request(Request::Lookup(entry(ROOT, b"f"))).unwrap();
    lease(&mut p, 1, 2, Action::Open(2)).unwrap();

    let _b = peer(tmp.path(), usize::MAX);
    p.request(Request::Sync).unwrap();
    assert!(p.request(Request::Lookup(entry(ROOT, b"f"))).is_err());
    assert!(exists(&mut p, 2));
    lease(&mut p, 1, 3, Action::Close(2)).unwrap();
    assert!(!exists(&mut p, 2));
}
