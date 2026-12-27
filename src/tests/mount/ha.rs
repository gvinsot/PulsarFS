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

fn start(dir: &Path, name: &str) -> Server {
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::mount::ha::two_mounts_follow_promotion",
            "--nocapture",
        ])
        .current_dir(dir)
        .env("PULSARFS_TEST_NODE", name)
        .env("PULSARFS_FAILPOINT", format!("{name}.fail"))
        .spawn()
        .unwrap();
    Server(child)
}

fn append(client: &Kernel, ino: u64, n: u8) -> Result<(), i32> {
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
