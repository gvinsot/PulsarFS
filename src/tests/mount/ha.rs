//! Exercise the real mount protocol against three killable services. No
//! /dev/fuse, Docker daemon or pre-installed pulsarfs binary is required.
use super::*;
use crate::mandate::{Access, Allowance};
use std::os::unix::fs::symlink;
use std::process::{Child, Command};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const FOLLOW: &str = "tests::mount::ha::two_mounts_follow_promotion";

fn start(dir: &Path, name: &str) -> Server {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", FOLLOW, "--nocapture"])
        .current_dir(dir)
        .env("PULSARFS_TEST_NODE", name)
        .env("PULSARFS_FAILPOINT", format!("{name}.fail"))
        .spawn()
        .unwrap();
    Server(child)
}

pub(super) fn append(client: &Kernel, ino: u64, n: u8) -> Result<(), i32> {
    let mut body = vec![0; 40];
    body[..8].copy_from_slice(&ino.to_ne_bytes());
    body[16..20].copy_from_slice(&1u32.to_ne_bytes());
    body[32..36].copy_from_slice(&(libc::O_RDWR | libc::O_APPEND).to_ne_bytes());
    body.push(n);
    let result = client.call(WRITE, ino, &body)?;
    assert_eq!(&result[..4], 1u32.to_ne_bytes());
    Ok(())
}

#[test]
fn two_mounts_follow_promotion() {
    if let Ok(name) = std::env::var("PULSARFS_TEST_NODE") {
        let args = match name.as_str() {
            "a" => vec!["node", "a", "pair", "a", "b/peer.sock", "c/witness.sock"],
            "b" => vec!["node", "b", "pair", "b", "a/peer.sock", "c/witness.sock"],
            _ => vec!["witness", "c", "pair"],
        };
        return service::run(args.into_iter().map(Into::into).collect()).unwrap();
    }
    let tmp = tempfile::tempdir_in("/dev/shm")
        .or_else(|_| tempdir())
        .unwrap();
    let dir = tmp.path();
    let _witness = start(dir, "c");
    let mut nodes = [start(dir, "a"), start(dir, "b")];
    let sockets = ["a", "b"].map(|name| dir.join(name).join("api.sock"));
    let tunnels = ["forward-a", "forward-b"].map(|name| dir.join(name));
    for (api, path) in sockets.iter().zip(&tunnels) {
        symlink(api, path).unwrap();
    }
    let writable = || {
        let start = Instant::now();
        loop {
            for (i, socket) in sockets.iter().enumerate() {
                if let Ok(Reply::Status(status)) = rpc::call(socket, Request::Status)
                    && status.access == Access::Write
                    && status.copies == 2
                {
                    return i;
                }
            }
            assert!(start.elapsed() < Duration::from_secs(30));
            thread::sleep(Duration::from_millis(50));
        }
    };
    let first = writable();
    let next = 1 - first;
    let connect = || rpc::Client::elected("pair", &tunnels[0], &tunnels[1]).unwrap();
    let x = Kernel::connect(&connect());
    let y = Kernel::connect(&connect());
    let ino = x.create("log");
    let open_write = |kernel: &Kernel| {
        kernel
            .call(OPEN, ino, &words(&[libc::O_RDWR as u32, 0]))
            .map(|reply| id(&reply))
    };
    assert_eq!(open_write(&y), Ok(ino));
    for n in 0..8 {
        let (writer, reader) = if n % 2 == 0 { (&x, &y) } else { (&y, &x) };
        append(writer, ino, n).unwrap();
        assert_eq!(reader.read(ino, 64).unwrap(), (0..=n).collect::<Vec<_>>());
    }

    // Crash between durable replication and the reply, then cut the tunnel.
    let old = ["a", "b"][first];
    let fail = dir.join(format!("{old}.fail"));
    fs::write(&fail, "replicated").unwrap();
    assert_eq!(append(&x, ino, 8), Err(libc::EIO));
    let deadline = Instant::now() + Duration::from_secs(5);
    while nodes[first].0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "primary did not crash");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(nodes[first].0.wait().unwrap().code(), Some(99));
    fs::remove_file(&fail).unwrap();
    fs::remove_file(&tunnels[first]).unwrap();
    thread::scope(|scope| {
        for client in [&x, &y] {
            scope.spawn(move || {
                assert_eq!(client.read(ino, 64).unwrap(), (0..=8).collect::<Vec<_>>())
            });
        }
    });
    assert_eq!(append(&y, ino, 9), Err(libc::EROFS));

    // A fresh worker can attach to this tree while a copy is offline.
    let fresh = Kernel::connect(&connect());
    assert_eq!(fresh.lookup("log"), Ok(ino));
    assert_eq!(open_write(&fresh), Err(libc::EROFS));
    assert_eq!(fresh.open(ino), Ok(ino));
    assert_eq!(fresh.read(ino, 64).unwrap(), (0..=8).collect::<Vec<_>>());
    fresh.release(ino);

    // HA 03 authorizes just two changes with the witness.
    rpc::call(
        &sockets[next],
        Request::Degraded(Some(Allowance {
            seconds: 60,
            changes: Some(2),
        })),
    )
    .unwrap();
    append(&y, ino, 9).unwrap();
    const FSYNC: u32 = 20;
    let mut sync = [0; 16];
    sync[..8].copy_from_slice(&ino.to_ne_bytes());
    y.call(FSYNC, ino, &sync).unwrap();
    assert_eq!(open_write(&fresh), Ok(ino));
    append(&fresh, ino, 10).unwrap();
    assert_eq!(append(&x, ino, 11), Err(libc::EROFS));
    assert_eq!(x.read(ino, 64).unwrap(), (0..=10).collect::<Vec<_>>());

    nodes[first] = start(dir, old);
    symlink(&sockets[first], &tunnels[first]).unwrap();
    assert_eq!(writable(), next);
    append(&x, ino, 11).unwrap();
    assert_eq!(y.read(ino, 64).unwrap(), (0..=11).collect::<Vec<_>>());
    x.release(ino);
    assert_eq!(x.read(ino, 64), Err(libc::ESTALE));
    assert_eq!(x.call(FSYNC, ino, &sync), Err(libc::ESTALE));
}

const SETLK: u32 = 32;

/// An exclusive lock on the whole file, or its release.
fn lock(client: &Kernel, ino: u64, flock: bool, typ: i16) -> Result<(), i32> {
    let mut body = Vec::new();
    // Handle, lock owner, first and last byte.
    for value in [ino, 77, 0, i64::MAX as u64] {
        body.extend(value.to_ne_bytes());
    }
    body.extend(words(&[typ as u32, 1, flock.into(), 0]));
    client.call(SETLK, ino, &body).map(|_| ())
}

const EXCLUSIVE: i16 = libc::F_WRLCK as i16;
const UNLOCK: i16 = libc::F_UNLCK as i16;

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(30), "no {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Each client has its own tunnels, so that one can disappear alone.
fn lock_survives_promotion_until_the_holder_is_excluded(flock: bool) {
    let tmp = tempfile::tempdir_in("/dev/shm")
        .or_else(|_| tempdir())
        .unwrap();
    let dir = tmp.path();
    let _witness = start(dir, "c");
    let mut nodes = [start(dir, "a"), start(dir, "b")].map(Some);
    let sockets = ["a", "b"].map(|name| dir.join(name).join("api.sock"));
    let status = |i: usize| match rpc::call(&sockets[i], Request::Status) {
        Ok(Reply::Status(status)) => Some(status),
        _ => None,
    };
    let primary = |access| {
        let mut found = 0;
        eventually("primary", || {
            (0..2).any(|i| {
                found = i;
                status(i).is_some_and(|s| s.access == access)
            })
        });
        found
    };
    let connect = |client: &str| {
        let paths = ["a", "b"].map(|name| dir.join(format!("{client}-{name}")));
        for (api, path) in sockets.iter().zip(&paths) {
            symlink(api, path).unwrap();
        }
        let api = rpc::Client::elected("pair", &paths[0], &paths[1]).unwrap();
        (Kernel::connect(&api), api, paths)
    };
    let first = primary(Access::Write);
    let (x, x_api, x_paths) = connect("x");
    let (y, y_api, _) = connect("y");
    let ino = x.create("f");
    y.open(ino).unwrap();
    lock(&x, ino, flock, EXCLUSIVE).unwrap();
    append(&x, ino, 1).unwrap();
    assert_eq!(lock(&y, ino, flock, EXCLUSIVE), Err(libc::EAGAIN));

    // Mount Y also belongs to a Docker driver.
    let entry = |parent, name: &str| Entry {
        parent,
        name: name.into(),
    };
    let namespace = x.mkdir(".pulsarfs-docker", 0o700);
    let volume = Change::Create {
        entry: entry(namespace, "app"),
        dir: true,
        mode: 0o700,
    };
    let Reply::Attr(volume) = y_api.call(Request::Change(volume)).unwrap() else {
        panic!("expected attributes")
    };
    let enroll = Change::Enroll {
        node: 5,
        previous: None,
        session: y_api.session().unwrap(),
        name: "host".into(),
    };
    y_api.call(Request::Change(enroll)).unwrap();
    let report = |serial, used: bool| {
        let mounts = used.then(|| (volume.ino, "container".to_string()));
        let mounts = mounts.into_iter().collect();
        match y_api.call(Request::Report { serial, mounts }) {
            Ok(Reply::Reported(recorded)) => recorded,
            other => panic!("{other:?}"),
        }
    };
    let remove = || {
        let entry = entry(namespace, "app");
        let change = Change::Remove { entry, dir: true };
        let result = x_api.call(Request::Change(change));
        result.map(|_| ()).map_err(|e| e.raw_os_error().unwrap())
    };
    assert!(report(1, false));

    // The new primary knows the lock, with one copy and with two.
    nodes[first] = None;
    let next = primary(Access::Read);
    assert_eq!(next, 1 - first);
    // A container starts now. Only this primary knows that it is missing.
    assert!(!report(2, true));
    assert!(lock(&y, ino, flock, EXCLUSIVE).is_err());
    nodes[first] = Some(start(dir, ["a", "b"][first]));
    assert_eq!(primary(Access::Write), next);
    assert_eq!(lock(&y, ino, flock, EXCLUSIVE), Err(libc::EAGAIN));

    assert_eq!(remove(), Err(libc::EBUSY)); // not yet verified
    assert!(report(3, true));
    assert_eq!(remove(), Err(libc::EBUSY)); // in use
    assert!(report(4, false));
    remove().unwrap();

    // The holder continues in the same session.
    append(&x, ino, 2).unwrap();
    lock(&x, ino, flock, UNLOCK).unwrap();
    lock(&y, ino, flock, EXCLUSIVE).unwrap();
    assert_eq!(lock(&x, ino, flock, EXCLUSIVE), Err(libc::EAGAIN));
    lock(&y, ino, flock, UNLOCK).unwrap();
    lock(&x, ino, flock, EXCLUSIVE).unwrap();

    // Losing contact does not free the lock.
    for path in &x_paths {
        fs::remove_file(path).unwrap();
    }
    assert!(append(&x, ino, 9).is_err());
    assert_eq!(lock(&y, ino, flock, EXCLUSIVE), Err(libc::EAGAIN));
    let sessions = || match rpc::call(&sockets[next], Request::Sessions(None)) {
        Ok(Reply::Sessions(list)) => list,
        other => panic!("{other:?}"),
    };
    let old = x_api.session().unwrap();
    assert!(sessions().iter().any(|s| s.session == old && s.locks == 1));

    // Only the exclusion does, without any effect on the other client.
    rpc::call(&sockets[next], Request::Change(Change::Fence(old))).unwrap();
    assert!(sessions().iter().all(|s| s.session != old));
    assert_eq!(sessions()[0].session, y_api.session().unwrap());
    lock(&y, ino, flock, EXCLUSIVE).unwrap();
    append(&y, ino, 3).unwrap();

    // The old holder wakes up. Its lock, writes and reads are all refused.
    let wake = || {
        for (api, path) in sockets.iter().zip(&x_paths) {
            let _ = symlink(api, path);
        }
    };
    wake();
    assert_eq!(append(&x, ino, 9), Err(libc::ESTALE));
    assert_eq!(x.read(ino, 64), Err(libc::ESTALE));
    assert_eq!(lock(&x, ino, flock, EXCLUSIVE), Err(libc::ESTALE));
    assert_eq!(y.read(ino, 64).unwrap(), [1, 2, 3]);

    // Another promotion does not bring the old session back.
    nodes[next] = None;
    assert_eq!(primary(Access::Read), first);
    assert_eq!(x.read(ino, 64), Err(libc::ESTALE));
    assert_eq!(y.read(ino, 64).unwrap(), [1, 2, 3]);
    nodes[next] = Some(start(dir, ["a", "b"][next]));
    assert_eq!(primary(Access::Write), first);
    assert_eq!(append(&x, ino, 9), Err(libc::ESTALE));
    append(&y, ino, 4).unwrap();
    lock(&y, ino, flock, UNLOCK).unwrap();
}

#[test]
fn flock_survives_promotion_until_the_holder_is_excluded() {
    lock_survives_promotion_until_the_holder_is_excluded(true);
}

#[test]
fn posix_lock_survives_promotion_until_the_holder_is_excluded() {
    lock_survives_promotion_until_the_holder_is_excluded(false);
}
