use super::Driver;
use crate::fs::{Attr, Change, Ids, Kind, Limits, New, Reply, Request};
use crate::rpc;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use tempfile::tempdir;

fn driver_at(api: &Path, dir: &Path) -> std::io::Result<Driver> {
    Driver::open(rpc::Client::fixed(api)?, dir, &fs::File::open(dir)?)
}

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

/// Stand in for the primary: create volumes as directories in `tmp`, where a
/// real driver would see them through the mount.
fn api(tmp: &Path) -> PathBuf {
    recording_api(tmp, Arc::default())
}

type Rights = Arc<Mutex<Vec<(u16, Ids)>>>;

/// Also record the initial rights of each requested volume.
fn recording_api(tmp: &Path, asked: Rights) -> PathBuf {
    let socket = tmp.join("api.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let root = tmp.join(".pulsarfs-docker");
    thread::spawn(move || {
        let mut volumes = HashMap::<u64, Limits>::new();
        for peer in listener.incoming() {
            let peer = peer.unwrap();
            let reply = match rpc::decode(&rpc::receive(&peer).unwrap()).unwrap() {
                Request::Change(Change::Make {
                    entry,
                    new: New::Volume(limits),
                    mode,
                    owner,
                }) => {
                    assert_eq!(entry.parent, root.metadata().unwrap().ino());
                    let path = root.join(str::from_utf8(&entry.name).unwrap());
                    // Only root could apply the owner here.
                    asked.lock().unwrap().push((mode, owner));
                    fs::create_dir(&path)
                        .map(|()| {
                            let rights = fs::Permissions::from_mode(mode.into());
                            fs::set_permissions(&path, rights).unwrap();
                            volumes.insert(path.metadata().unwrap().ino(), limits);
                            Reply::Done
                        })
                        .map_err(|e| e.raw_os_error().unwrap())
                }
                Request::Lookup(entry) => {
                    let path = root.join(str::from_utf8(&entry.name).unwrap());
                    path.symlink_metadata()
                        .map(|m| directory(m.ino()))
                        .map_err(|e| e.raw_os_error().unwrap())
                }
                Request::Volume(ino) => Ok(Reply::Volume {
                    root: if volumes.contains_key(&ino) { ino } else { 1 },
                    limits: volumes.get(&ino).copied().unwrap_or_default(),
                    bytes: 0,
                    inodes: 1,
                }),
                other => panic!("unexpected request {other:?}"),
            };
            rpc::send(&peer, &rpc::encode(&reply).unwrap()).unwrap();
        }
    });
    socket
}

#[test]
fn volume_options_set_limits_and_never_silently_differ() {
    let tmp = tempdir().unwrap();
    let mut driver = driver_at(&api(tmp.path()), tmp.path()).unwrap();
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
    fs::create_dir(root.join("old")).unwrap();
    create("old", json!({})).unwrap();
    assert!(create("old", json!({"size": "64M"})).is_err());
    assert!(!root.join("bad").exists());
}

#[test]
fn volume_options_set_initial_rights_only_once() {
    let tmp = tempdir().unwrap();
    let asked = Rights::default();
    let api = recording_api(tmp.path(), Arc::clone(&asked));
    let mut driver = driver_at(&api, tmp.path()).unwrap();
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

    // The application changed the mode. Its next node repeats the request.
    let path = tmp.path().join(".pulsarfs-docker/app");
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
}

#[test]
fn docker_discovers_a_shared_namespace_across_driver_instances() {
    let tmp = tempdir().unwrap();
    let api = api(tmp.path());
    let mut a = driver_at(&api, tmp.path()).unwrap();
    let mut b = driver_at(&api, tmp.path()).unwrap();
    assert_eq!(
        a.request("/Plugin.Activate", b"").unwrap(),
        json!({"Implements": ["VolumeDriver"]})
    );
    assert_eq!(
        b.request("/VolumeDriver.Capabilities", b"").unwrap()["Capabilities"]["Scope"],
        "global"
    );

    let body = br#"{"Name":"lab_shared-1.0","Opts":{}}"#;
    assert!(a.request("/VolumeDriver.Get", body).is_err());
    a.request("/VolumeDriver.Create", body).unwrap();
    let volume = b.request("/VolumeDriver.Get", body).unwrap()["Volume"].clone();
    assert_eq!(volume["Name"], "lab_shared-1.0");
    let path = a.root.join("lab_shared-1.0");
    assert_eq!(volume["Mountpoint"], json!(path));
    fs::write(path.join("note"), b"keep me").unwrap();
    b.request("/VolumeDriver.Create", body).unwrap();
    assert_eq!(
        b.request("/VolumeDriver.List", b"").unwrap()["Volumes"],
        json!([volume])
    );
    let mut restart = driver_at(&api, tmp.path()).unwrap();
    assert_eq!(
        restart.request("/VolumeDriver.Path", body).unwrap()["Mountpoint"],
        json!(path)
    );
    assert!(restart.request("/VolumeDriver.Remove", body).is_err());
    assert_eq!(fs::read(path.join("note")).unwrap(), b"keep me");
}

#[test]
fn mount_retries_do_not_leak_references_or_release_other_containers() {
    let tmp = tempdir().unwrap();
    let api = api(tmp.path());
    let mut driver = driver_at(&api, tmp.path()).unwrap();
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
    let tmp = tempdir().unwrap();
    let api = api(tmp.path());
    let mut driver = driver_at(&api, tmp.path()).unwrap();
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
    let tmp = tempdir().unwrap();
    let api = api(tmp.path());
    let mut driver = driver_at(&api, tmp.path()).unwrap();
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
    assert!(driver.users.is_empty());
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
    let mut driver = Driver::open(api, dir, &fs::File::open(dir).unwrap()).unwrap();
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
    let mounted = driver.request("/VolumeDriver.Mount", body).unwrap();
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
