use super::Driver;
use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use tempfile::tempdir;

#[test]
fn docker_discovers_a_shared_namespace_across_driver_instances() {
    let tmp = tempdir().unwrap();
    let mut a = Driver::open(tmp.path()).unwrap();
    let mut b = Driver::open(tmp.path()).unwrap();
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
    let mut restart = Driver::open(tmp.path()).unwrap();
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
    let mut driver = Driver::open(tmp.path()).unwrap();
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
    let mut driver = Driver::open(tmp.path()).unwrap();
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
    let mut driver = Driver::open(tmp.path()).unwrap();
    let body = br#"{"Name":"shared","ID":"container"}"#;
    driver.request("/VolumeDriver.Create", body).unwrap();
    driver.request("/VolumeDriver.Mount", body).unwrap();
    fs::rename(&driver.root, tmp.path().join("detached")).unwrap();
    fs::create_dir(&driver.root).unwrap();
    assert!(driver.request("/VolumeDriver.Create", body).is_err());
    assert!(driver.root.read_dir().unwrap().next().is_none());
    driver.request("/VolumeDriver.Unmount", body).unwrap();
    assert!(driver.users.is_empty());
}
