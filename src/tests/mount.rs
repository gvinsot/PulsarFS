//! Drives the FUSE adapter with raw kernel messages over a socket pair. This
//! covers opens and releases on two mounts without /dev/fuse or privileges.
#[cfg(debug_assertions)]
mod ha;
mod pool;

use super::*;
use crate::mount;
use crate::service::Primary;
use fuser::{Config, Session, SessionACL};
use std::net::Shutdown;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::time::{Duration, Instant};

const GETATTR: u32 = 3;
const SETATTR: u32 = 4;
const SYMLINK: u32 = 6;
const MKDIR: u32 = 9;
const UNLINK: u32 = 10;
const STATFS: u32 = 17;
const OPENDIR: u32 = 27;
const READDIR: u32 = 28;
const RELEASEDIR: u32 = 29;
const OPEN: u32 = 14;
const READ: u32 = 15;
const WRITE: u32 = 16;
const RELEASE: u32 = 18;
const INIT: u32 = 26;
const LOOKUP: u32 = 1;
const CREATE: u32 = 35;

struct Kernel {
    socket: UnixDatagram,
    server: UnixDatagram,
    // The process that makes the system calls.
    user: Ids,
    thread: Option<thread::JoinHandle<()>>,
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

fn id(reply: &[u8]) -> u64 {
    u64::from_ne_bytes(reply[..8].try_into().unwrap())
}

fn rights(reply: &[u8]) -> (u32, u32, u32) {
    let [mode, _, uid, gid] =
        [76, 80, 84, 88].map(|at| u32::from_ne_bytes(reply[at..at + 4].try_into().unwrap()));
    (mode & 0o7777, uid, gid)
}

impl Kernel {
    fn mount(api: &Path) -> Self {
        Self::connect(&rpc::Client::fixed(api).unwrap())
    }

    fn connect(api: &rpc::Client) -> Self {
        let (socket, server) = UnixDatagram::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let fs = mount::filesystem(api).unwrap();
        let fd = server.try_clone().unwrap().into();
        let thread = thread::spawn(move || {
            let session = Session::from_fd(fs, fd, SessionACL::All, Config::default()).unwrap();
            // Shutdown below ends the session, possibly with an error.
            let _ = session.run();
        });
        let kernel = Self {
            socket,
            server,
            user: Ids::current().unwrap(),
            thread: Some(thread),
        };
        // Protocol 7.31, all original capability flags.
        let mut init = words(&[7, 31, 65536, 0x3fff_ffff]);
        init.resize(64, 0);
        kernel.call(INIT, 0, &init).unwrap();
        kernel
    }

    fn call(&self, opcode: u32, node: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let Ids { uid, gid } = self.user;
        let mut message = words(&[40 + body.len() as u32, opcode]);
        message.extend(7u64.to_ne_bytes());
        message.extend(node.to_ne_bytes());
        message.extend(words(&[uid, gid, 1, 0]));
        message.extend(body);
        self.socket.send(&message).unwrap();
        let mut reply = vec![0; 65536];
        let len = self.socket.recv(&mut reply).unwrap();
        assert_eq!(&reply[..4], (len as u32).to_ne_bytes());
        match i32::from_ne_bytes(reply[4..8].try_into().unwrap()) {
            0 => Ok(reply[16..len].to_vec()),
            error => Err(-error),
        }
    }

    fn create(&self, name: &str) -> u64 {
        let mut body = words(&[libc::O_RDWR as u32, 0o100600, 0, 0]);
        body.extend(name.as_bytes());
        body.push(0);
        id(&self.call(CREATE, ROOT, &body).unwrap())
    }

    fn mkdir(&self, name: &str, mode: u32) -> u64 {
        let mut body = words(&[mode, 0]);
        body.extend(name.as_bytes());
        body.push(0);
        id(&self.call(MKDIR, ROOT, &body).unwrap())
    }

    /// Permission bits, user and group in a reply with attributes.
    fn rights(&self, ino: u64) -> (u32, u32, u32) {
        rights(&self.call(GETATTR, ino, &[0; 16]).unwrap())
    }

    fn setattr(&self, ino: u64, valid: u32, [mode, uid, gid]: [u32; 3]) -> (u32, u32, u32) {
        let mut body = vec![0; 88];
        body[..4].copy_from_slice(&valid.to_ne_bytes());
        for (at, value) in [(68, mode), (76, uid), (80, gid)] {
            body[at..at + 4].copy_from_slice(&value.to_ne_bytes());
        }
        rights(&self.call(SETATTR, ino, &body).unwrap())
    }

    fn lookup(&self, name: &str) -> Result<u64, i32> {
        self.call(LOOKUP, ROOT, format!("{name}\0").as_bytes())
            .map(|reply| id(&reply))
    }

    fn open(&self, ino: u64) -> Result<u64, i32> {
        self.call(OPEN, ino, &words(&[0, 0]))
            .map(|reply| id(&reply))
    }

    fn read(&self, ino: u64, size: u32) -> Result<Vec<u8>, i32> {
        let mut body = vec![0; 40];
        body[..8].copy_from_slice(&ino.to_ne_bytes());
        body[16..20].copy_from_slice(&size.to_ne_bytes());
        self.call(READ, ino, &body)
    }

    fn write(&self, ino: u64, offset: u64, bytes: &[u8]) {
        let mut body = vec![0; 40];
        body[..8].copy_from_slice(&ino.to_ne_bytes());
        body[8..16].copy_from_slice(&offset.to_ne_bytes());
        body[16..20].copy_from_slice(&(bytes.len() as u32).to_ne_bytes());
        body[32..36].copy_from_slice(&libc::O_RDWR.to_ne_bytes());
        body.extend_from_slice(bytes);
        let reply = self.call(WRITE, ino, &body).unwrap();
        assert_eq!(&reply[..4], (bytes.len() as u32).to_ne_bytes());
    }

    fn release(&self, ino: u64) {
        let mut body = vec![0; 24];
        body[..8].copy_from_slice(&ino.to_ne_bytes());
        self.call(RELEASE, ino, &body).unwrap();
    }

    fn unlink(&self, name: &str) {
        self.call(UNLINK, ROOT, format!("{name}\0").as_bytes())
            .unwrap();
    }

    /// Total and free blocks, total and free inodes.
    fn statfs(&self, ino: u64) -> [u64; 4] {
        let reply = self.call(STATFS, ino, &[]).unwrap();
        [0, 8, 24, 32].map(|at| id(&reply[at..]))
    }

    /// Names and the offset after each of them.
    fn readdir(&self, ino: u64, handle: u64, offset: u64) -> Result<Vec<(Vec<u8>, u64)>, i32> {
        let mut body = vec![0; 40];
        body[..8].copy_from_slice(&handle.to_ne_bytes());
        body[8..16].copy_from_slice(&offset.to_ne_bytes());
        body[16..20].copy_from_slice(&4096u32.to_ne_bytes());
        let reply = self.call(READDIR, ino, &body)?;
        let mut names = Vec::new();
        let mut at = 0;
        while at < reply.len() {
            let len = u32::from_ne_bytes(reply[at + 16..at + 20].try_into().unwrap()) as usize;
            let name = reply[at + 24..at + 24 + len].to_vec();
            names.push((name, id(&reply[at + 8..])));
            at += (24 + len).next_multiple_of(8);
        }
        Ok(names)
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        let _ = self.server.shutdown(Shutdown::Both);
        let _ = self.thread.take().unwrap().join();
    }
}

fn usage(api: &Path) -> (u64, u64) {
    let Reply::Usage { bytes, inodes } = rpc::call(api, Request::Sync).unwrap() else {
        panic!("expected usage")
    };
    (bytes, inodes)
}

/// Services on threads that end with the test process.
fn pair(dir: &Path) -> std::path::PathBuf {
    let socket = dir.join("replica.sock");
    let peer = UnixListener::bind(&socket).unwrap();
    let mut copy = Volume::open(&dir.join("b"), "test", "replica").unwrap();
    thread::spawn(move || {
        while let Ok((client, _)) = peer.accept() {
            let _ = service::replica(&mut copy, &client);
        }
    });
    let api = dir.join("api.sock");
    let listener = UnixListener::bind(&api).unwrap();
    let volume = Volume::open(&dir.join("a"), "test", "primary").unwrap();
    let primary = Primary::new(volume, Link::Fixed(socket.clone())).unwrap();
    thread::spawn(move || primary.run(listener));
    api
}

#[test]
fn open_mounts_share_changes_to_an_unlinked_file_across_compactions() {
    let tmp = tempdir().unwrap();
    let api = pair(tmp.path());
    let a = Kernel::mount(&api);
    let b = Kernel::mount(&api);
    let ino = a.create("shared");
    let mut expected = vec![b'x'; 3 * BLOCK_SIZE as usize];
    a.write(ino, 0, &expected);
    b.open(ino).unwrap();
    b.unlink("shared");
    rpc::call(&api, Request::Compact(None)).unwrap();
    let read = || b.read(ino, (3 * BLOCK_SIZE) as u32).unwrap();
    assert_eq!(read(), expected);

    // The middle block becomes private to the working file. Both neighbors
    // still come from the checkpoint, including on the other mount.
    let at = BLOCK_SIZE as usize + 7;
    a.write(ino, at as u64, b"new");
    expected[at..at + 3].copy_from_slice(b"new");
    assert_eq!(read(), expected);
    a.release(ino);
    rpc::call(&api, Request::Compact(None)).unwrap();
    assert_eq!(read(), expected);
    b.release(ino);
    assert_eq!(usage(&api), (0, 1));
}

#[test]
fn file_deleted_on_one_mount_is_freed_after_the_last_release_on_the_other() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    let api = pair(dir);
    let a = Kernel::mount(&api);
    let b = Kernel::mount(&api);
    for _ in 0..2 {
        // Fill the volume from B.
        let ino = b.create("big");
        for (offset, data) in [(0, b"head".as_slice()), (CAPACITY - 1, b"\0")] {
            let change = Change::Write {
                ino,
                offset: Some(offset),
                data: data.to_vec(),
            };
            rpc::call(&api, Request::Change(change)).unwrap();
        }
        b.release(ino);
        // Two descriptors on A share one inode.
        assert_eq!(a.lookup("big"), Ok(ino));
        a.open(ino).unwrap();
        a.open(ino).unwrap();
        b.unlink("big");
        a.release(ino);
        assert_eq!(a.read(ino, 4).unwrap(), b"head");
        assert_eq!(usage(&api), (CAPACITY, 2));

        a.release(ino);
        assert_eq!(usage(&api), (0, 1));
        // A path lookup that lost the race must be retried by the kernel.
        assert_eq!(a.open(ino), Err(libc::ESTALE));
        assert_eq!(a.read(ino, 4), Err(libc::ESTALE));
        assert_eq!(a.call(GETATTR, ino, &[0; 16]), Err(libc::ESTALE));
        assert_eq!(a.lookup("big"), Err(libc::ENOENT));

        let next = b.create("next");
        let change = Change::Set {
            ino: next,
            size: Some(CAPACITY),
            mode: None,
            mtime: None,
        };
        rpc::call(&api, Request::Change(change)).unwrap();
        b.unlink("next");
        assert_eq!(usage(&api), (CAPACITY, 2));
        b.release(next);
        assert_eq!(usage(&api), (0, 1));
    }

    // Unmounting ends the session at once instead of after the lease.
    let ino = b.create("left open");
    a.unlink("left open");
    assert_eq!(b.read(ino, 1).unwrap(), b"");
    drop(b);
    let start = Instant::now();
    while usage(&api) != (0, 1) {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn each_volume_reports_its_own_space_and_lists_all_names_on_both_mounts() {
    let tmp = tempdir().unwrap();
    let api = pair(tmp.path());
    let call = |change| rpc::call(&api, Request::Change(change)).unwrap();
    for (name, bytes, inodes) in [(b"v1", 100 * BLOCK_SIZE, 500), (b"v2", 9 * BLOCK_SIZE, 10)] {
        call(Change::Volume {
            entry: entry(ROOT, name),
            mode: 0o700,
            limits: crate::fs::Limits { bytes, inodes },
        });
    }
    let name = |i| format!("{i:0100}").into_bytes();
    for i in 0..300 {
        call(create(2, &name(i), false)); // Inode 4 is the first file.
    }
    call(Change::Write {
        ino: 4,
        offset: None,
        data: vec![1; BLOCK_SIZE as usize + 1],
    });

    let kernels = [Kernel::mount(&api), Kernel::mount(&api)];
    for kernel in &kernels {
        // Any inode answers for the volume that contains it.
        assert_eq!(kernel.statfs(2), [100, 98, 500, 199]);
        assert_eq!(kernel.statfs(4), [100, 98, 500, 199]);
        assert_eq!(kernel.statfs(3), [9, 9, 10, 9]);
        assert_eq!(kernel.statfs(ROOT), [16384, 16384, 4096, 4095]);
        assert_eq!(kernel.call(STATFS, 999, &[]), Err(libc::ENOENT));
    }

    // Delete each name from B as soon as A returns it, like `rm -r`.
    let [a, b] = &kernels;
    let handle = id(&a.call(OPENDIR, 2, &[0; 8]).unwrap());
    let mut offset = 0;
    let mut names = Vec::new();
    loop {
        let page = a.readdir(2, handle, offset).unwrap();
        let Some(&(_, last)) = page.last() else { break };
        offset = last;
        for (name, _) in page {
            if !name.starts_with(b".") {
                b.call(UNLINK, 2, &[&name[..], b"\0"].concat()).unwrap();
                names.push(name);
            }
        }
    }
    assert!(names.into_iter().eq((0..300).map(name)));
    // Rewinding shows the current contents, and closing drops the listing.
    let left: Vec<_> = a
        .readdir(2, handle, 0)
        .unwrap()
        .into_iter()
        .map(|e| e.0)
        .collect();
    assert_eq!(left, [b".".to_vec(), b"..".to_vec()]);
    let mut body = [0; 24];
    body[..8].copy_from_slice(&handle.to_ne_bytes());
    a.call(RELEASEDIR, 2, &body).unwrap();
    assert_eq!(a.readdir(2, handle, 0), Err(libc::EBADF));
}

#[test]
fn both_mounts_report_the_owner_that_the_kernel_chose() {
    const MODE: u32 = 1;
    const UID: u32 = 2;
    const GID: u32 = 4;
    let tmp = tempdir().unwrap();
    let api = pair(tmp.path());
    let mut a = Kernel::mount(&api);
    let b = Kernel::mount(&api);
    let own = Ids::current().unwrap();
    // The mount's own user stands in where no owner is recorded.
    assert_eq!(b.rights(ROOT), (0o700, own.uid, own.gid));

    a.user = Ids {
        uid: 1000,
        gid: 1001,
    };
    let file = a.create("private");
    let link = id(&a.call(SYMLINK, ROOT, b"link\0private\0").unwrap());
    let dir = a.mkdir("tmp", 0o1777);
    for kernel in [&a, &b] {
        assert_eq!(kernel.rights(file), (0o600, 1000, 1001));
        assert_eq!(kernel.rights(link), (0o777, 1000, 1001));
        assert_eq!(kernel.rights(dir), (0o1777, 1000, 1001));
    }

    // The kernel only sends changes that it allows to the caller.
    let changed = b.setattr(file, MODE | GID, [0o2640, 9, 50]);
    assert_eq!(changed, (0o2640, 1000, 50));
    b.setattr(file, UID, [0, 2000, 9]);
    assert_eq!(a.rights(file), (0o2640, 2000, 50));
    // Claiming an unowned inode keeps the group that the caller saw.
    a.setattr(ROOT, UID, [0, 1000, 9]);
    assert_eq!(b.rights(ROOT), (0o700, 1000, own.gid));
}
