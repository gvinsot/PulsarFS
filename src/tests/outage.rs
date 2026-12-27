use super::*;
use std::path::Path;
use std::time::Instant;

fn read_all(a: &mut Volume, socket: &Path, retry: &mut Option<Instant>) -> std::io::Result<Reply> {
    service::read(a, &Link::Fixed(socket.into()), retry, read(0))
}

#[test]
fn uncertain_changes_stay_hidden_until_the_replica_confirms_them() {
    let tmp = tempdir().unwrap();
    let mut a = Volume::open(&tmp.path().join("a"), "pair", "primary").unwrap();
    let mut b = Volume::open(&tmp.path().join("b"), "pair", "replica").unwrap();
    let socket = tmp.path().join("test.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        for _ in 0..2 {
            let client = listener.accept().unwrap().0;
            service::replica(&mut b, &client).unwrap();
        }
        // Persist the next change but lose its acknowledgment, then go offline.
        let client = listener.accept().unwrap().0;
        rpc::send(&client, &rpc::encode(&b.head().unwrap()).unwrap()).unwrap();
        b.append(&rpc::receive(&client).unwrap()).unwrap();
        drop(client);
        drop(listener.accept().unwrap());
        // The next connection is the synchronization after the outage.
        let client = listener.accept().unwrap().0;
        service::replica(&mut b, &client).unwrap();
        b
    });
    let execute =
        |a: &mut Volume, change| service::execute(a, &Link::Fixed(socket.clone()), change);
    execute(&mut a, Request::Change(create(ROOT, b"f", false))).unwrap();
    execute(&mut a, Request::Change(write(None, b"old"))).unwrap();
    let error = execute(&mut a, Request::Change(write(Some(0), b"new!"))).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    assert_eq!(a.head().unwrap().seq, 3);

    let mut retry = None;
    assert_eq!(data(read_all(&mut a, &socket, &mut retry).unwrap()), b"old");
    // Within the retry delay, reads do not contact the replica at all.
    assert!(retry.is_some());
    assert_eq!(data(read_all(&mut a, &socket, &mut retry).unwrap()), b"old");
    for (request, expected) in [(Request::Stat(2), 3), (Request::History, 2)] {
        let value = match service::read(&mut a, &Link::Fixed(socket.clone()), &mut retry, request)
            .unwrap()
        {
            Reply::Attr(attr) => attr.size,
            Reply::History { seq, .. } => seq,
            reply => panic!("unexpected {reply:?}"),
        };
        assert_eq!(value, expected);
    }

    // Once the delay expires, a read alone restores normal operation.
    retry = Some(Instant::now());
    assert_eq!(
        data(read_all(&mut a, &socket, &mut retry).unwrap()),
        b"new!"
    );
    assert!(retry.is_none());
    assert_eq!(a.head().unwrap(), peer.join().unwrap().head().unwrap());
}

#[test]
fn reads_require_a_confirmed_state_and_refuse_a_divergent_replica() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let mut a = Volume::open(&dir, "pair", "primary").unwrap();
    commit(&mut a, create(ROOT, b"f", false));
    let socket = tmp.path().join("test.sock");
    let mut retry = None;
    // This record exists only on the primary.
    assert!(read_all(&mut a, &socket, &mut retry).is_err());
    assert!(retry.is_none());

    a.confirm().unwrap();
    assert!(read_all(&mut a, &socket, &mut retry).is_ok());
    assert!(retry.take().is_some());
    let mut other = Volume::open(&tmp.path().join("b"), "other", "replica").unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        let _ = service::replica(&mut other, &listener.accept().unwrap().0);
    });
    let error = read_all(&mut a, &socket, &mut retry).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    assert!(retry.is_none());
    peer.join().unwrap();

    // A local disk failure also fences off the confirmed snapshot.
    fs::write(dir.join(".pending"), b"occupied").unwrap();
    let bytes = a.prepare(write(None, b"x"), 42).unwrap();
    assert!(a.append(&bytes).is_err());
    assert!(a.query_confirmed(read(0)).is_err());
}
