use super::*;
use crate::fs::{Entry, Ids, ROOT};
use crate::lease::Token;
use crate::mandate::Degraded;
use std::os::unix::net::UnixListener;
use std::thread;
use tempfile::tempdir;

pub(crate) fn identity(member: Id, term: u64) -> Reply {
    Reply::Identity {
        pair: "pair".into(),
        member,
        status: Status {
            primary: Some(member),
            role: "primary".into(),
            term,
            seq: 10,
            confirmed: Some(10),
            access: Access::Write,
            copies: 2,
            unreplicated: 0,
            degraded: Degraded::Off,
            transfer: None,
            disk: None,
            reason: String::new(),
        },
    }
}

// One tunnel endpoint. Record whether it received a file operation after
// discovery. Dropping the stream after that operation simulates a lost reply.
pub(crate) fn endpoint(
    path: &Path,
    hello: Reply,
    reply: Option<Reply>,
) -> thread::JoinHandle<Option<Request>> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).unwrap();
    thread::spawn(move || {
        let stream = listener.accept().unwrap().0;
        configure(&stream, 3).unwrap();
        assert!(matches!(
            decode(&receive(&stream).unwrap()).unwrap(),
            Request::Discover
        ));
        let answer = |reply| {
            let result: fs::Result<Reply> = Ok(reply);
            send(&stream, &encode(&result).unwrap()).unwrap();
        };
        answer(hello);
        let request = decode(&receive(&stream).ok()?).unwrap();
        if let Some(reply) = reply {
            answer(reply);
        }
        Some(request)
    })
}

#[test]
fn discovery_rejects_foreign_conflicting_and_regressing_mandates() {
    let tmp = tempdir().unwrap();
    let [a, b] = ["a", "b"].map(|name| tmp.path().join(name));
    let api = Client::elected("pair", &a, &b).unwrap();
    let foreign = endpoint(&a, identity(Id::A, 10), None);
    assert!(
        Client::elected("other", &a, &b)
            .unwrap()
            .call(Request::Stat(ROOT))
            .is_err()
    );
    assert!(foreign.join().unwrap().is_none());
    let swapped = endpoint(&a, identity(Id::B, 10), None);
    assert!(api.call(Request::Stat(ROOT)).is_err());
    assert!(swapped.join().unwrap().is_none());

    let left = endpoint(&a, identity(Id::A, 4), None);
    let right = endpoint(&b, identity(Id::B, 4), None);
    assert!(api.call(Request::Stat(ROOT)).is_err());
    assert!(left.join().unwrap().is_none() && right.join().unwrap().is_none());

    let old = endpoint(&a, identity(Id::A, 4), None);
    let current = endpoint(&b, identity(Id::B, 5), Some(Reply::Done));
    api.call(Request::Sync).unwrap();
    assert!(old.join().unwrap().is_none());
    assert!(matches!(current.join().unwrap(), Some(Request::Sync)));

    // The old primary is now the only reachable endpoint.
    let old = endpoint(&a, identity(Id::A, 4), None);
    let e = api.election.as_ref().unwrap();
    assert!(e.route(Instant::now() + BUDGET, false).unwrap().is_none());
    assert!(old.join().unwrap().is_none());
    let conflict = endpoint(&a, identity(Id::A, 5), None);
    let error = api.clone().call(Request::Sync).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ESTALE));
    assert!(conflict.join().unwrap().is_none());
}

#[test]
fn lost_replies_do_not_repeat_creates_appends_or_renames() {
    let tmp = tempdir().unwrap();
    let [a, b] = ["a", "b"].map(|name| tmp.path().join(name));
    let api = Client::elected("pair", &a, &b).unwrap();
    let entry = |name| Entry {
        parent: ROOT,
        name: vec![name],
    };
    for request in [
        Request::Lease(
            Token {
                session: 42,
                turn: 1,
            },
            Action::Create {
                entry: entry(b'x'),
                mode: 0o600,
                owner: Ids::current().unwrap(),
            },
        ),
        Request::Change(Change::Write {
            ino: 2,
            offset: None,
            data: vec![1],
        }),
        Request::Change(Change::Rename {
            from: entry(b'x'),
            to: entry(b'y'),
            no_replace: false,
        }),
    ] {
        let sent = encode(&request).unwrap();
        let server = endpoint(&a, identity(Id::A, 1), None);
        let error = api.call(request).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert_eq!(encode(&server.join().unwrap().unwrap()).unwrap(), sent);
    }
}

#[test]
fn a_silent_tunnel_does_not_block_the_other_copy() {
    let tmp = tempdir().unwrap();
    let [a, b] = ["a", "b"].map(|name| tmp.path().join(name));
    let silent = UnixListener::bind(&a).unwrap();
    let current = endpoint(&b, identity(Id::B, 2), Some(Reply::Done));
    let api = Client::elected("pair", &a, &b).unwrap();
    let start = Instant::now();
    api.call(Request::Sync).unwrap();
    assert!(start.elapsed() < 4 * PROBE);
    assert!(current.join().unwrap().is_some());
    drop(silent);
}

#[test]
fn retry_a_lost_read_and_an_explicitly_unexecuted_change() {
    for rejected in [false, true] {
        let tmp = tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|name| tmp.path().join(name));
        let api = Client::elected("pair", &a, &b).unwrap();
        let initial = endpoint(&a, identity(Id::A, 1), Some(Reply::Done));
        api.call(Request::Sync).unwrap();
        initial.join().unwrap();

        // Start on the cached primary. Only the second attempt should
        // discover B. A refuses the change or loses the reply to the read.
        let first = endpoint(&a, identity(Id::A, 1), rejected.then_some(Reply::Reroute));
        let second = endpoint(&b, identity(Id::B, 2), Some(Reply::Done));
        let request = if rejected {
            Request::Change(Change::Write {
                ino: 2,
                offset: None,
                data: vec![1],
            })
        } else {
            Request::Read {
                ino: 2,
                offset: 0,
                size: 1,
            }
        };
        let expected = encode(&request).unwrap();
        api.call(request).unwrap();
        for server in [first, second] {
            assert_eq!(encode(&server.join().unwrap().unwrap()).unwrap(), expected);
        }
    }
}

#[test]
fn existing_client_discovers_the_replacement_through_the_witness() {
    let dir = tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    let via = dir.path().join("b.via-c");
    let client = Client::elected("pair", &a, &b).unwrap();
    let first = endpoint(&a, identity(Id::A, 10), Some(Reply::Done));
    client.call(Request::Sync).unwrap();
    assert!(matches!(first.join().unwrap(), Some(Request::Sync)));
    let wrong = endpoint(&via, identity(Id::A, 11), None);
    assert!(client.call(Request::Sync).is_err());
    assert!(wrong.join().unwrap().is_none());
    let replacement = endpoint(&via, identity(Id::B, 11), Some(Reply::Done));
    client.call(Request::Sync).unwrap();
    assert!(matches!(replacement.join().unwrap(), Some(Request::Sync)));
}

#[test]
fn a_session_request_contains_no_other_one() {
    let inner = || Request::As(1, Box::new(Request::Discover));
    // The next request on the same thread is not affected.
    for _ in 0..2 {
        let nested = encode(&Request::As(2, Box::new(inner()))).unwrap();
        assert!(decode::<Request>(&nested).is_err());
        let valid = encode(&inner()).unwrap();
        assert!(decode::<Request>(&valid).is_ok());
    }
    // This many levels would overflow the stack.
    let mut deep = encode(&inner()).unwrap();
    let head = deep[..2].to_vec();
    deep = head.repeat(2_000_000);
    assert!(decode::<Request>(&deep).is_err());
}

#[test]
fn only_a_host_that_may_store_data_can_be_primary() {
    let tmp = tempdir().unwrap();
    let [h1, h3] = ["h1", "h3"].map(|name| tmp.path().join(name));
    for dir in [&h1, &h3] {
        std::fs::create_dir(dir).unwrap();
    }
    let file = tmp.path().join("pool");
    let list = |role: &str| {
        let text = format!("h1 h1 data,arbiter h1\nh2 h2 data h2\nh3 h3 {role} h3\n");
        std::fs::write(&file, text).unwrap();
    };
    let write = || {
        Request::Change(Change::Write {
            ino: 2,
            offset: None,
            data: vec![1],
        })
    };
    list("arbiter");
    let api = Client::pooled("pair", &file).unwrap();
    let socket = h3.join("api.sock");
    let rogue = UnixListener::bind(&socket).unwrap();
    rogue.set_nonblocking(true).unwrap();
    let untouched = |rogue: &UnixListener| {
        let error = rogue.accept().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    };
    // Nobody else answers, and the arbiter is not even asked.
    let unreachable = || {
        let election = api.election.as_ref().unwrap();
        [false, true].into_iter().all(|scan| {
            let route = election.route(Instant::now() + BUDGET, scan);
            route.unwrap().is_none()
        })
    };
    assert!(unreachable());
    untouched(&rogue);
    // Its higher term does not hide the real primary either.
    let real = endpoint(&h1.join("api.sock"), identity(Id::A, 1), Some(Reply::Done));
    api.call(write()).unwrap();
    assert!(real.join().unwrap().is_some());
    untouched(&rogue);

    // A change of the list also counts for a client that already runs.
    drop(rogue);
    list("data,arbiter");
    let promoted = endpoint(&socket, identity(Id::B, 2), Some(Reply::Done));
    api.call(write()).unwrap();
    assert!(promoted.join().unwrap().is_some());
    list("arbiter");
    std::fs::remove_file(&socket).unwrap();
    let rogue = UnixListener::bind(&socket).unwrap();
    rogue.set_nonblocking(true).unwrap();
    assert!(unreachable());
    untouched(&rogue);
}
