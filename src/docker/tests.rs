use super::{Driver, Local, Volumes, configuration};
use crate::fs::{Attr, Change, Entry, Ids, Kind, Limits, NAMESPACE, ROOT, Reply, Request};
use crate::journal::Volume;
use crate::rpc;
use crate::service::{Link, Primary};
use serde_json::json;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use tempfile::{TempDir, tempdir};

fn directory(ino: u64) -> Reply {
    Reply::Attr(Attr {
        ino,
        kind: Kind::Directory,
        size: 0,
        blocks: 0,
        mode: 0o700,
        mtime: 0,
        links: 1,
        owner: None,
    })
}

type Rights = Arc<Mutex<Vec<(u16, Ids)>>>;

/// A real primary and replica. Without FUSE, directories in `dir` stand in
/// for the mount, so translate their inode numbers.
struct Cluster {
    tmp: TempDir,
    api: PathBuf,
    primary: Arc<Mutex<Primary>>,
    // Initial rights of each requested volume.
    asked: Rights,
}

impl Cluster {
    fn new() -> Self {
        let tmp = tempdir().unwrap();
        let dir = tmp.path();
        let replica = dir.join("replica.sock");
        let peer = UnixListener::bind(&replica).unwrap();
        let mut copy = Volume::open(&dir.join("b"), "test", "replica").unwrap();
        thread::spawn(move || {
            for stream in peer.incoming() {
                let _ = crate::service::replica(&mut copy, &stream.unwrap());
            }
        });
        let volume = Volume::open(&dir.join("a"), "test", "primary").unwrap();
        let mut primary = Primary::new(volume, Link::Fixed(replica)).unwrap();
        let root = dir.join(NAMESPACE);
        fs::create_dir(&root).unwrap();
        let namespace = Change::Create {
            entry: Entry {
                parent: ROOT,
                name: NAMESPACE.into(),
            },
            dir: true,
            mode: 0o700,
        };
        let Reply::Attr(attr) = primary.request(Request::Change(namespace)).unwrap() else {
            panic!("expected attributes")
        };
        let api = dir.join("api.sock");
        let listener = UnixListener::bind(&api).unwrap();
        let cluster = Self {
            tmp,
            api,
            primary: Arc::new(Mutex::new(primary)),
            asked: Rights::default(),
        };
        let (primary, asked) = (Arc::clone(&cluster.primary), Arc::clone(&cluster.asked));
        // Local and real inode numbers.
        let mut inodes = vec![(root.metadata().unwrap().ino(), attr.ino)];
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let request = rpc::decode(&rpc::receive(&stream).unwrap()).unwrap();
                let mut primary = primary.lock().unwrap();
                let reply = proxy(&mut primary, &root, &mut inodes, &asked, request)
                    .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO));
                drop(primary);
                rpc::send(&stream, &rpc::encode(&reply).unwrap()).unwrap();
            }
        });
        cluster
    }

    fn path(&self) -> &Path {
        self.tmp.path()
    }

    /// Start the driver of a node, on the same or a later boot.
    fn boot(&self, node: &str, boot: &str) -> Driver {
        self.open(node, boot, Volumes::All).unwrap()
    }

    fn open(&self, node: &str, boot: &str, volumes: Volumes) -> std::io::Result<Driver> {
        let dir = self.path();
        let state = Local::open(&dir.join(node), "machine".into(), boot.into()).unwrap();
        let api = rpc::Client::fixed(&self.api).unwrap();
        Driver::open(api, dir, &fs::File::open(dir).unwrap(), state, volumes)
    }

    fn driver(&self, node: &str) -> Driver {
        self.boot(node, "boot")
    }

    /// Changes fail while the replica is offline, but reads continue.
    fn online(&self, online: bool) {
        let (on, off) = (self.path().join("replica.sock"), self.path().join("off"));
        let (from, to) = if online { (off, on) } else { (on, off) };
        fs::rename(from, to).unwrap();
    }

    /// A new primary only has the replicated state.
    fn promote(&self) {
        self.primary.lock().unwrap().promoted().unwrap();
    }

    fn sessions(&self) -> Vec<crate::locks::Info> {
        match self
            .primary
            .lock()
            .unwrap()
            .request(Request::Sessions(None))
        {
            Ok(Reply::Sessions(list)) => list,
            other => panic!("{other:?}"),
        }
    }

    fn fence(&self, id: u128) {
        let fence = Request::Change(Change::Fence(id));
        self.primary.lock().unwrap().request(fence).unwrap();
    }
}

fn proxy(
    primary: &mut Primary,
    root: &Path,
    inodes: &mut Vec<(u64, u64)>,
    asked: &Rights,
    request: Request,
) -> std::io::Result<Reply> {
    let real = |ino| inodes.iter().find(|i| i.0 == ino).map_or(u64::MAX, |i| i.1);
    let (session, mut request) = match request {
        Request::As(id, request) => (Some(id), *request),
        request => (None, request),
    };
    let mut made = None;
    let mut removed = None;
    match &mut request {
        Request::Lookup(entry) if entry.parent != ROOT => entry.parent = real(entry.parent),
        Request::Volume(ino)
        | Request::Sessions(Some(ino))
        | Request::Change(Change::SetAttr { ino, .. }) => *ino = real(*ino),
        Request::Report { mounts, .. } => {
            *mounts = std::mem::take(mounts)
                .into_iter()
                .map(|(ino, id)| (real(ino), id))
                .collect();
        }
        Request::Change(Change::Make {
            entry, mode, owner, ..
        }) => {
            entry.parent = real(entry.parent);
            asked.lock().unwrap().push((*mode, *owner));
            made = Some((root.join(str::from_utf8(&entry.name).unwrap()), *mode));
        }
        // A directory from before volumes had limits.
        Request::Change(Change::Create { entry, mode, .. }) => {
            entry.parent = real(entry.parent);
            made = Some((root.join(str::from_utf8(&entry.name).unwrap()), *mode));
        }
        Request::Change(Change::Remove { entry, .. }) => {
            entry.parent = real(entry.parent);
            removed = Some(root.join(str::from_utf8(&entry.name).unwrap()));
        }
        _ => (),
    }
    // Only this side knows the files that a container would create.
    if removed
        .as_ref()
        .is_some_and(|path| path.read_dir().is_ok_and(|mut dir| dir.next().is_some()))
    {
        return Err(std::io::Error::from_raw_os_error(libc::ENOTEMPTY));
    }
    let mut reply = primary.request(match session {
        Some(id) => Request::As(id, Box::new(request)),
        None => request,
    })?;
    if let (Some((path, mode)), Reply::Attr(attr)) = (made, &reply) {
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode.into())).unwrap();
        // The local file system can use a number again.
        let ino = path.metadata().unwrap().ino();
        inodes.retain(|i| i.0 != ino);
        inodes.push((ino, attr.ino));
    }
    if let Some(path) = removed {
        fs::remove_dir(path).unwrap();
    }
    let local = |ino| inodes.iter().find(|i| i.1 == ino).map_or(ROOT, |i| i.0);
    match &mut reply {
        Reply::Attr(attr) => attr.ino = local(attr.ino),
        Reply::Volume { root, .. } => *root = local(*root),
        _ => (),
    }
    Ok(reply)
}

fn send(driver: &mut Driver, method: &str, name: &str, id: &str) -> std::io::Result<()> {
    let body = json!({"Name": name, "ID": id}).to_string();
    driver
        .request(&format!("/VolumeDriver.{method}"), body.as_bytes())
        .map(|_| ())
}

fn discovery_reply(listener: &UnixListener, result: crate::fs::Result<Reply>) -> Request {
    let (stream, _) = listener.accept().unwrap();
    let request = rpc::decode(&rpc::receive(&stream).unwrap()).unwrap();
    rpc::send(&stream, &rpc::encode(&result).unwrap()).unwrap();
    request
}

#[test]
fn limit_never_resolves_the_name_again_if_the_volume_disappears() {
    let tmp = tempdir().unwrap();
    let socket = tmp.path().join("api.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let limits = Limits {
        bytes: 1024,
        inodes: 20,
    };
    let server = thread::spawn(move || {
        let respond = |result| discovery_reply(&listener, result);
        assert!(matches!(respond(Ok(directory(2))), Request::Lookup(entry)
            if entry.parent == ROOT && entry.name == NAMESPACE.as_bytes()));
        assert!(matches!(respond(Ok(directory(3))), Request::Lookup(entry)
            if entry.parent == 2 && entry.name == b"app"));
        let quota = Reply::Volume {
            root: 3,
            limits: Limits::default(),
            bytes: 0,
            inodes: 1,
        };
        assert!(matches!(respond(Ok(quota)), Request::Volume(3)));
        // The name can now point at another inode. Only the original was verified.
        assert!(matches!(respond(Err(libc::ENOENT)),
            Request::Change(Change::Limit { ino: 3, limits: requested }) if requested == limits));
    });
    let api = rpc::Client::fixed(&socket).unwrap();
    let error = super::limit(&api, "app=3".as_ref(), limits).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
    server.join().unwrap();
}

#[test]
fn access_sends_one_change_for_the_original_directory_even_if_it_disappears() {
    let tmp = tempdir().unwrap();
    let socket = tmp.path().join("api.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let respond = |result| discovery_reply(&listener, result);
        assert!(matches!(respond(Ok(directory(2))), Request::Lookup(entry)
            if entry.parent == ROOT && entry.name == NAMESPACE.as_bytes()));
        assert!(matches!(respond(Ok(directory(3))), Request::Lookup(entry)
            if entry.parent == 2 && entry.name == b"app"));
        // The name is now free for reuse. Never retry by path.
        assert!(matches!(
            respond(Err(libc::ENOENT)),
            Request::Change(Change::SetAttr {
                ino: 3,
                uid: Some(111),
                gid: Some(222),
                mode: Some(0o2750),
                size: None,
                mtime: None,
                unowned: None,
            })
        ));
    });
    let api = rpc::Client::fixed(&socket).unwrap();
    let owner = Ids { uid: 111, gid: 222 };
    let error = super::access(&api, "app=3".as_ref(), owner, 0o2750).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
    server.join().unwrap();
}

#[test]
fn json_report_rejects_replacement_between_a_page_and_the_directory_lookup() {
    let tmp = tempdir().unwrap();
    let socket = tmp.path().join("api.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let respond = |reply| discovery_reply(&listener, Ok(reply));
        assert!(matches!(respond(directory(2)), Request::Lookup(_)));
        let entries = vec![(b"app".to_vec(), 3, Kind::Directory)];
        assert!(matches!(
            respond(Reply::Entries(entries, false)),
            Request::List { ino: 2, .. }
        ));
        assert!(matches!(respond(directory(4)), Request::Lookup(entry)
            if entry.parent == 2 && entry.name == b"app"));
    });
    let mut out = Vec::new();
    let api = rpc::Client::fixed(&socket).unwrap();
    let error = super::discover(&api, &["--json".into()], &mut out).unwrap_err();
    assert!(error.to_string().contains("app changed"));
    assert!(out.is_empty());
    server.join().unwrap();
}

#[test]
fn json_report_stays_empty_if_a_listed_volume_disappears() {
    let tmp = tempdir().unwrap();
    let socket = tmp.path().join("api.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let respond = |result| discovery_reply(&listener, result);
        assert!(matches!(respond(Ok(directory(2))), Request::Lookup(_)));
        let entries = vec![
            (b"app".to_vec(), 3, Kind::Directory),
            (b"gone".to_vec(), 4, Kind::Directory),
        ];
        assert!(matches!(
            respond(Ok(Reply::Entries(entries, false))),
            Request::List { ino: 2, .. }
        ));
        let quota = Reply::Volume {
            root: 3,
            limits: Limits::default(),
            bytes: 0,
            inodes: 1,
        };
        assert!(matches!(respond(Ok(directory(3))), Request::Lookup(_)));
        assert!(matches!(respond(Ok(quota)), Request::Volume(3)));
        assert!(matches!(respond(Ok(directory(4))), Request::Lookup(_)));
        assert!(matches!(respond(Err(libc::ENOENT)), Request::Volume(4)));
    });
    let mut out = Vec::new();
    let api = rpc::Client::fixed(&socket).unwrap();
    let error = super::discover(&api, &["--json".into()], &mut out).unwrap_err();
    assert!(error.to_string().contains("gone"));
    assert!(out.is_empty());
    server.join().unwrap();
}

#[test]
fn discovery_continues_after_an_entire_page_of_non_volume_names() {
    let tmp = tempdir().unwrap();
    let socket = tmp.path().join("api.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let respond = |reply| discovery_reply(&listener, Ok(reply));
        assert!(matches!(respond(directory(2)), Request::Lookup(entry)
            if entry.parent == ROOT && entry.name == NAMESPACE.as_bytes()));
        let first = vec![
            (b".".to_vec(), 2, Kind::Directory),
            (b"..".to_vec(), ROOT, Kind::Directory),
            (b"alias".to_vec(), 3, Kind::Symlink),
            (b"b\xff".to_vec(), 4, Kind::Directory),
        ];
        assert!(matches!(
            respond(Reply::Entries(first, true)),
            Request::List {
                ino: 2,
                after: None
            }
        ));
        let last = vec![(b"docs".to_vec(), 5, Kind::Directory)];
        assert!(matches!(respond(Reply::Entries(last, false)),
            Request::List { ino: 2, after: Some(name) } if name == b"b\xff"));
    });
    let mut out = Vec::new();
    super::discover(&rpc::Client::fixed(&socket).unwrap(), &[], &mut out).unwrap();
    assert_eq!(out, b"docs=5\n");
    server.join().unwrap();
}

#[test]
fn attachment_requires_an_explicit_unambiguous_selection() {
    let default = Path::new("/run/docker/plugins/pulsarfs.sock");
    let (plugin, volumes) = configuration(&[]).unwrap();
    assert_eq!(plugin, default);
    assert!(matches!(volumes, Volumes::All));
    let args = ["custom.sock".into()];
    let (plugin, volumes) = configuration(&args).unwrap();
    assert_eq!(plugin, Path::new("custom.sock"));
    assert!(matches!(volumes, Volumes::All));
    let args = ["--attach", "one=15", "two=16"].map(Into::into);
    let (plugin, volumes) = configuration(&args).unwrap();
    assert_eq!(plugin, default);
    assert!(matches!(volumes, Volumes::Attached(pins) if pins["one"] == 15 && pins["two"] == 16));
    let args = ["custom.sock", "--attach", "v=9"].map(Into::into);
    assert_eq!(configuration(&args).unwrap().0, Path::new("custom.sock"));

    for args in [
        "--attach",
        "plugin --attach",
        "plugin v=9",
        "--attach v",
        "--attach ../v=5",
        "--attach v=0",
        "--attach v=bad",
        "--attach v=7 v=8",
    ] {
        let args: Vec<_> = args.split_whitespace().map(Into::into).collect();
        assert!(configuration(&args).is_err(), "{args:?}");
    }
}

#[test]
fn attached_driver_only_serves_the_selected_volumes_and_never_removes_them() {
    let cluster = Cluster::new();
    let mut a = cluster.driver("node-a");
    for name in ["notes", "photos-2", "other"] {
        send(&mut a, "Create", name, "").unwrap();
    }
    let binding = |name: &str| {
        let ino = a.root.join(name).metadata().unwrap().ino();
        format!("{name}={ino}").into()
    };
    let args = ["--attach".into(), binding("notes"), binding("photos-2")];
    let mut b = cluster
        .open("node-b", "boot", configuration(&args).unwrap().1)
        .unwrap();
    let mut names: Vec<_> = b.request("/VolumeDriver.List", b"").unwrap()["Volumes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["Name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names, ["notes", "photos-2"]);
    for name in ["other", "new"] {
        for method in ["Create", "Mount", "Get", "Path", "Remove"] {
            assert!(send(&mut b, method, name, "id").is_err(), "{method}");
        }
    }
    assert!(a.root.join("other").is_dir());
    assert!(!a.root.join("new").exists());
    let conflict = br#"{"Name":"notes","Opts":{"size":"10G"}}"#;
    assert!(b.request("/VolumeDriver.Create", conflict).is_err());
    for name in ["notes", "photos-2"] {
        for method in ["Create", "Get", "Path", "Mount"] {
            send(&mut b, method, name, "id").unwrap();
        }
        assert!(send(&mut a, "Remove", name, "").is_err());
        send(&mut b, "Unmount", name, "id").unwrap();
        assert!(send(&mut b, "Remove", name, "").is_err());
        send(&mut a, "Remove", name, "").unwrap();
    }
    assert_eq!(cluster.asked.lock().unwrap().len(), 3);
}

#[test]
fn a_new_selection_can_release_containers_from_the_previous_driver() {
    let cluster = Cluster::new();
    let mut a = cluster.driver("node-a");
    for name in ["notes", "photos"] {
        send(&mut a, "Create", name, "").unwrap();
    }
    let mut b = cluster.driver("node-b");
    send(&mut b, "Mount", "notes", "old").unwrap();
    drop(b);

    let ino = a.root.join("photos").metadata().unwrap().ino();
    let pins = [("photos".to_string(), ino)].into();
    let mut b = cluster
        .open("node-b", "boot", Volumes::Attached(pins))
        .unwrap();
    b.tick();
    assert!(send(&mut b, "Mount", "notes", "new").is_err());
    assert!(send(&mut a, "Remove", "notes", "").is_err());
    cluster.online(false);
    send(&mut b, "Unmount", "notes", "old").unwrap();
    cluster.online(true);
    b.tick();
    send(&mut a, "Remove", "notes", "").unwrap();
    send(&mut b, "Mount", "photos", "new").unwrap();
}

#[test]
fn attaching_never_recreates_a_missing_volume_or_follows_its_replacement() {
    let cluster = Cluster::new();
    let mut a = cluster.driver("node-a");
    send(&mut a, "Create", "notes", "").unwrap();
    // Keep the old directory open so the test file system cannot reuse its inode.
    let old = fs::File::open(a.root.join("notes")).unwrap();
    let ino = old.metadata().unwrap().ino();
    let attach = |node| {
        let pins = [("notes".to_string(), ino)].into();
        cluster.open(node, "boot", Volumes::Attached(pins))
    };
    let mut b = attach("node-b").unwrap();
    send(&mut a, "Remove", "notes", "").unwrap();
    assert!(attach("node-c").is_err());
    assert!(send(&mut b, "Create", "notes", "").is_err());
    assert!(!a.root.join("notes").exists());
    send(&mut a, "Create", "notes", "").unwrap();
    assert!(attach("node-c").is_err());
    for method in ["Create", "Get", "Path", "Mount", "Remove", "List"] {
        assert!(send(&mut b, method, "notes", "id").is_err(), "{method}");
    }
    assert!(b.local.is_empty());
    send(&mut a, "Get", "notes", "").unwrap();
    assert_eq!(cluster.asked.lock().unwrap().len(), 2);
}

#[test]
fn attaching_does_not_create_the_docker_namespace() {
    let cluster = Cluster::new();
    let path = cluster.path().join(NAMESPACE);
    fs::remove_dir(&path).unwrap();
    let pins = [("notes".to_string(), 3)].into();
    assert!(
        cluster
            .open("node", "boot", Volumes::Attached(pins))
            .is_err()
    );
    assert!(!path.exists());
}

#[test]
fn volume_in_use_cannot_be_removed_from_any_node() {
    let cluster = Cluster::new();
    let mut a = cluster.driver("node-a");
    let mut b = cluster.driver("node-b");
    b.tick();
    send(&mut a, "Create", "empty", "").unwrap();
    for _ in 0..2 {
        send(&mut a, "Mount", "empty", "one").unwrap();
        send(&mut a, "Mount", "empty", "two").unwrap();
    }
    let error = send(&mut b, "Remove", "empty", "").unwrap_err().to_string();
    assert!(error.starts_with("volume in use on "), "{error}");
    assert!(error.contains(&format!("{:032x}", a.local.node)), "{error}");

    // The driver stops without any cleanup, and starts again.
    let node = a.local.node;
    drop(a);
    assert!(send(&mut b, "Remove", "empty", "").is_err());
    let mut a = cluster.driver("node-a");
    assert_eq!(a.local.node, node);
    assert!(send(&mut b, "Remove", "empty", "").is_err());
    a.tick();
    assert!(send(&mut b, "Remove", "empty", "").is_err());
    cluster.promote();
    assert!(send(&mut b, "Remove", "empty", "").is_err());

    // Docker can repeat each unmount. Only the last container counts.
    for _ in 0..2 {
        send(&mut a, "Unmount", "empty", "one").unwrap();
        send(&mut a, "Unmount", "empty", "unknown").unwrap();
        assert!(send(&mut b, "Remove", "empty", "").is_err());
    }
    // This one reaches Docker, but not the primary.
    cluster.online(false);
    send(&mut a, "Unmount", "empty", "two").unwrap();
    assert!(send(&mut b, "Remove", "empty", "").is_err());
    drop(a);
    cluster.online(true);
    assert!(send(&mut b, "Remove", "empty", "").is_err());
    let mut a = cluster.driver("node-a");
    a.tick();
    send(&mut b, "Remove", "empty", "").unwrap();
    send(&mut b, "Remove", "empty", "").unwrap();
    assert!(!a.root.join("empty").exists());
}

#[test]
fn unrecorded_mount_blocks_removal_until_every_node_has_reported() {
    let cluster = Cluster::new();
    let mut a = cluster.driver("node-a");
    let mut b = cluster.driver("node-b");
    send(&mut a, "Create", "app", "").unwrap();
    // A node that is not registered cannot use a volume during an outage.
    cluster.online(false);
    assert!(send(&mut a, "Mount", "app", "id").is_err());
    assert!(a.local.is_empty());
    cluster.online(true);
    a.tick();
    b.tick();

    // A registered one can: the service moves, and reads its data.
    cluster.online(false);
    send(&mut a, "Mount", "app", "id").unwrap();
    assert!(a.dirty);
    // The primary changes before the container is recorded.
    cluster.promote();
    cluster.online(true);
    let error = send(&mut b, "Remove", "app", "").unwrap_err().to_string();
    assert!(error.starts_with("cannot verify"), "{error}");
    assert!(error.contains(&format!("{:032x}", a.local.node)), "{error}");
    a.tick();
    assert!(!a.dirty);
    let error = send(&mut b, "Remove", "app", "").unwrap_err().to_string();
    assert!(error.starts_with("volume in use on "), "{error}");
    send(&mut a, "Unmount", "app", "id").unwrap();
    send(&mut b, "Remove", "app", "").unwrap();
}

#[test]
fn lost_node_needs_an_exclusion_and_cannot_return_unnoticed() {
    let cluster = Cluster::new();
    let mut a = cluster.driver("node-a");
    let mut b = cluster.driver("node-b");
    send(&mut a, "Create", "app", "").unwrap();
    send(&mut a, "Mount", "app", "id").unwrap();
    b.tick();
    // Time alone changes nothing.
    for _ in 0..100 {
        let mut primary = cluster.primary.lock().unwrap();
        primary.reclaim(crate::lease::LEASE);
    }
    assert!(send(&mut b, "Remove", "app", "").is_err());
    let list = cluster.sessions();
    let lost = list.iter().find(|s| s.mounts == 1).unwrap();
    assert!(lost.silent.unwrap() >= 60 && lost.open);
    cluster.fence(a.local.node);
    send(&mut b, "Remove", "app", "").unwrap();
    send(&mut b, "Create", "app", "").unwrap();

    // The node wakes up. Its driver must start again to be known.
    let error = send(&mut a, "Mount", "app", "new").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ESTALE));
    a.tick();
    send(&mut a, "Unmount", "app", "id").unwrap();
    drop(a);
    let mut a = cluster.driver("node-a");
    send(&mut a, "Mount", "app", "new").unwrap();
    assert!(send(&mut b, "Remove", "app", "").is_err());

    // No container survives a restart of the computer.
    drop(a);
    let mut a = cluster.boot("node-a", "next boot");
    assert!(a.local.is_empty());
    a.tick();
    send(&mut b, "Remove", "app", "").unwrap();
    // An idle node does not block others after a clean stop.
    a.leave();
    drop(a);
    cluster.promote();
    send(&mut b, "Create", "app", "").unwrap();
    send(&mut b, "Remove", "app", "").unwrap();
}

#[test]
fn local_state_is_private_to_one_driver_and_never_guessed() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("state");
    let open = |machine: &str| Local::open(&dir, machine.into(), "boot".into());
    let local = open("one").unwrap();
    assert!(open("one").is_err());
    let node = local.node;
    drop(local);
    // Another computer started from the same disk image.
    let copy = open("two").unwrap();
    assert_ne!(copy.node, node);
    drop(copy);
    fs::write(dir.join("state.json"), b"{").unwrap();
    assert!(open("two").is_err());
}

#[test]
fn volume_options_set_limits_and_never_silently_differ() {
    let cluster = Cluster::new();
    let tmp = &cluster.tmp;
    let mut driver = cluster.driver("node");
    let mut create = |name: &str, opts: serde_json::Value| {
        let body = json!({"Name": name, "Opts": opts}).to_string();
        driver.request("/VolumeDriver.Create", body.as_bytes())
    };
    create("big", json!({"size": "10G", "inodes": "100000"})).unwrap();
    // Docker repeats requests, with or without the options.
    create("big", json!({"size": "10240m"})).unwrap();
    create("big", json!({})).unwrap();
    assert!(create("big", json!({"size": "20G"})).is_err());
    assert!(create("big", json!({"inodes": "5"})).is_err());
    create("default", json!(null)).unwrap();
    create("default", json!({"size": "64M", "inodes": "4096"})).unwrap();
    for opts in [
        json!({"size": "0"}),
        json!({"size": ""}),
        json!({"size": "-1"}),
        json!({"size": "2T"}),
        json!({"size": "99999999999T"}),
        json!({"inodes": "0"}),
        json!({"inodes": "1K"}),
    ] {
        assert!(create("bad", opts).is_err());
    }
    // A directory from before volumes had limits still works without options.
    let root = tmp.path().join(".pulsarfs-docker");
    let old = Change::Create {
        entry: Entry {
            parent: root.metadata().unwrap().ino(),
            name: b"old".into(),
        },
        dir: true,
        mode: 0o700,
    };
    rpc::call(&cluster.api, Request::Change(old)).unwrap();
    create("old", json!({})).unwrap();
    assert!(create("old", json!({"size": "64M"})).is_err());
    assert!(!root.join("bad").exists());

    let old = driver
        .request("/VolumeDriver.Get", br#"{"Name":"old"}"#)
        .unwrap();
    assert_eq!(old["Volume"]["Status"]["shared_quota"], true);
    assert_eq!(old["Volume"]["Status"]["quota_root"], ROOT);
    let status = &old["Volume"]["Status"];
    assert_eq!(status.get("uid"), Some(&serde_json::Value::Null));
    assert_eq!(status.get("gid"), Some(&serde_json::Value::Null));
    assert_eq!(status["mode"], "0700");

    // Recording 0:0 is a change even if a root mount already displays it.
    let binding = format!("old={}", status["ino"]);
    let api = rpc::Client::fixed(&cluster.api).unwrap();
    super::access(&api, binding.as_ref(), Ids { uid: 0, gid: 0 }, 0o700).unwrap();
    let updated = driver
        .request("/VolumeDriver.Get", br#"{"Name":"old"}"#)
        .unwrap();
    let status = &updated["Volume"]["Status"];
    assert_eq!(status["uid"], 0);
    assert_eq!(status["gid"], 0);
    assert_eq!(status["quota_root"], ROOT);
}

#[test]
fn volume_options_set_initial_rights_only_once() {
    let cluster = Cluster::new();
    let (tmp, asked) = (&cluster.tmp, &cluster.asked);
    let mut driver = cluster.driver("node");
    let mut create = |name: &str, opts: serde_json::Value| {
        let body = json!({"Name": name, "Opts": opts}).to_string();
        driver.request("/VolumeDriver.Create", body.as_bytes())
    };
    let app = json!({"uid": "1000", "gid": "1001", "mode": "1770"});
    create("app", app.clone()).unwrap();
    create("root", json!({})).unwrap();
    let rights = |mode, uid, gid| (mode, Ids { uid, gid });
    let expected = [rights(0o1770, 1000, 1001), rights(0o700, 0, 0)];
    assert_eq!(*asked.lock().unwrap(), expected);

    // Change the mode on the primary and mirror it on the mock mount.
    let path = tmp.path().join(".pulsarfs-docker/app");
    let binding = format!("app={}", path.metadata().unwrap().ino());
    let api = rpc::Client::fixed(&cluster.api).unwrap();
    super::access(&api, binding.as_ref(), expected[0].1, 0o750).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).unwrap();
    create("app", app).unwrap();
    assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o750);
    assert_eq!(asked.lock().unwrap().len(), 2);

    for opts in [
        json!({"uid": "alice"}),
        json!({"uid": "-1"}),
        json!({"gid": "4294967295"}),
        json!({"gid": ""}),
        json!({"mode": "rwx"}),
        json!({"mode": "0800"}),
        json!({"mode": "10000"}),
    ] {
        assert!(create("bad", opts).is_err());
    }
    let info = driver
        .request("/VolumeDriver.Get", br#"{"Name":"app"}"#)
        .unwrap();
    let status = &info["Volume"]["Status"];
    assert_eq!(status["uid"], 1000);
    assert_eq!(status["gid"], 1001);
    assert_eq!(status["mode"], "0750");
}

#[test]
fn docker_discovers_a_shared_namespace_across_driver_instances() {
    let cluster = Cluster::new();
    let mut a = cluster.driver("node-a");
    let mut b = cluster.driver("node-b");
    assert_eq!(
        a.request("/Plugin.Activate", b"").unwrap(),
        json!({"Implements": ["VolumeDriver"]})
    );
    assert_eq!(
        b.request("/VolumeDriver.Capabilities", b"").unwrap()["Capabilities"]["Scope"],
        "global"
    );

    let body = br#"{"Name":"lab_shared-1.0","Opts":{"size":"10G","inodes":"100000"}}"#;
    assert!(a.request("/VolumeDriver.Get", body).is_err());
    a.request("/VolumeDriver.Create", body).unwrap();
    let volume = b.request("/VolumeDriver.Get", body).unwrap()["Volume"].clone();
    assert_eq!(volume["Name"], "lab_shared-1.0");
    let path = a.root.join("lab_shared-1.0");
    assert_eq!(volume["Mountpoint"], json!(path));
    let ino = path.metadata().unwrap().ino();
    assert_eq!(
        volume["Status"],
        json!({
            "ino": ino, "quota_root": ino, "shared_quota": false,
            "uid": 0, "gid": 0, "mode": "0700",
            "bytes": 0, "inodes": 1, "max_bytes": 10_u64 << 30, "max_inodes": 100000
        })
    );
    fs::write(path.join("note"), b"keep me").unwrap();
    b.request("/VolumeDriver.Create", body).unwrap();
    // Docker's list stays lightweight. Only Get needs quota information.
    assert_eq!(
        b.request("/VolumeDriver.List", b"").unwrap()["Volumes"],
        json!([{"Name": "lab_shared-1.0", "Mountpoint": path}])
    );
    drop(a);
    let mut restart = cluster.driver("node-a");
    assert_eq!(
        restart.request("/VolumeDriver.Path", body).unwrap()["Mountpoint"],
        json!(path)
    );
    assert!(restart.request("/VolumeDriver.Remove", body).is_err());
    assert_eq!(fs::read(path.join("note")).unwrap(), b"keep me");
}

#[test]
fn mount_retries_do_not_leak_references_or_release_other_containers() {
    let cluster = Cluster::new();
    let mut driver = cluster.driver("node");
    let a = br#"{"Name":"shared","ID":"container-a"}"#;
    let b = br#"{"Name":"shared","ID":"container-b"}"#;
    assert!(driver.request("/VolumeDriver.Mount", a).is_err());
    driver.request("/VolumeDriver.Create", a).unwrap();
    for body in [a, a, b] {
        let reply = driver.request("/VolumeDriver.Mount", body).unwrap();
        assert_eq!(reply["Mountpoint"], json!(driver.root.join("shared")));
    }
    for _ in 0..2 {
        driver.request("/VolumeDriver.Unmount", a).unwrap();
        assert!(driver.request("/VolumeDriver.Remove", a).is_err());
    }
    driver.request("/VolumeDriver.Unmount", b).unwrap();
    driver.request("/VolumeDriver.Remove", a).unwrap();
    driver.request("/VolumeDriver.Remove", a).unwrap();
    assert!(driver.request("/VolumeDriver.Path", a).is_err());
    assert!(driver.root.read_dir().unwrap().next().is_none());
}

#[test]
fn reject_paths_unsupported_options_and_non_directories() {
    let cluster = Cluster::new();
    let tmp = &cluster.tmp;
    let mut driver = cluster.driver("node");
    for name in [
        "",
        ".",
        "..",
        ".secret",
        "../escape",
        "/tmp",
        "a/b",
        "a\0b",
        &"x".repeat(256),
    ] {
        let body = json!({"Name":name}).to_string();
        assert!(
            driver
                .request("/VolumeDriver.Create", body.as_bytes())
                .is_err()
        );
    }
    let opts = br#"{"Name":"test","Opts":{"path":"/tmp"}}"#;
    assert!(driver.request("/VolumeDriver.Create", opts).is_err());
    assert!(driver.request("/VolumeDriver.Create", b"bad JSON").is_err());
    assert!(driver.root.read_dir().unwrap().next().is_none());

    symlink(tmp.path(), driver.root.join("link")).unwrap();
    fs::write(driver.root.join("file"), b"data").unwrap();
    for name in ["link", "file"] {
        let body = json!({"Name":name}).to_string();
        for method in [
            "/VolumeDriver.Create",
            "/VolumeDriver.Path",
            "/VolumeDriver.Mount",
        ] {
            assert!(driver.request(method, body.as_bytes()).is_err());
        }
    }
    assert_eq!(
        driver.request("/VolumeDriver.List", b"").unwrap()["Volumes"],
        json!([])
    );
}

#[test]
fn replaced_mount_never_receives_local_writes_but_unmount_still_works() {
    let cluster = Cluster::new();
    let tmp = &cluster.tmp;
    let mut driver = cluster.driver("node");
    let body = br#"{"Name":"shared","ID":"container"}"#;
    driver.request("/VolumeDriver.Create", body).unwrap();
    driver.request("/VolumeDriver.Mount", body).unwrap();
    fs::rename(&driver.root, tmp.path().join("detached")).unwrap();
    fs::create_dir(&driver.root).unwrap();
    assert!(driver.request("/VolumeDriver.Create", body).is_err());
    assert!(driver.root.read_dir().unwrap().next().is_none());
    fs::create_dir(driver.root.join("shared")).unwrap();
    for method in ["Get", "List", "Path", "Mount", "Remove"] {
        assert!(
            driver
                .request(&format!("/VolumeDriver.{method}"), body)
                .is_err()
        );
    }
    assert!(driver.root.join("shared").is_dir());
    driver.request("/VolumeDriver.Unmount", body).unwrap();
    assert!(driver.local.is_empty());
}

#[test]
fn redeploy_uses_the_named_volume_in_read_only_mode_or_refuses() {
    use crate::mandate::{Access, Id};
    use crate::rpc::tests::{endpoint, identity};

    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join(".pulsarfs-docker/app");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("note"), b"keep").unwrap();
    let ino = path.metadata().unwrap().ino();
    let b = dir.join("b.sock");
    let api = rpc::Client::elected("pair", &dir.join("absent"), &b).unwrap();
    let local = Local::open(&dir.join("state"), "machine".into(), "boot".into()).unwrap();
    let mut driver =
        Driver::open(api, dir, &fs::File::open(dir).unwrap(), local, Volumes::All).unwrap();
    let serve = |reply| {
        let mut hello = identity(Id::B, 8);
        if let Reply::Identity { status, .. } = &mut hello {
            status.access = Access::Read;
            status.copies = 1;
        }
        endpoint(&b, hello, reply)
    };
    let body = br#"{"Name":"app","ID":"new-node"}"#;
    let server = serve(Some(Reply::Volume {
        root: ino,
        limits: Limits::default(),
        bytes: 4,
        inodes: 2,
    }));
    driver.request("/VolumeDriver.Create", body).unwrap();
    assert!(matches!(server.join().unwrap(), Some(Request::Volume(id)) if id == ino));
    let server = serve(Some(directory(ino)));
    let mounted = driver.request("/VolumeDriver.Path", body).unwrap();
    assert_eq!(mounted["Mountpoint"], json!(path));
    assert!(matches!(server.join().unwrap(), Some(Request::Lookup(entry)) if entry.name == b"app"));
    assert_eq!(fs::read(path.join("note")).unwrap(), b"keep");

    let server = serve(None);
    let error = driver
        .request("/VolumeDriver.Create", br#"{"Name":"missing"}"#)
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EROFS));
    assert!(server.join().unwrap().is_none());

    let server = serve(Some(directory(ino + 1)));
    assert!(driver.request("/VolumeDriver.Path", body).is_err());
    server.join().unwrap();
    let server = endpoint(&b, identity(Id::A, 9), None);
    assert!(driver.request("/VolumeDriver.Mount", body).is_err());
    assert!(server.join().unwrap().is_none());
}
