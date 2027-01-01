//! End-to-end tests use separate, abruptly stopped processes and real volumes.
//! No /dev/fuse, privilege or network access required.
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Barrier;
use std::thread;
use tempfile::tempdir;

const BIN: &str = env!("CARGO_BIN_EXE_pulsarfs");

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(root: &Path, args: &[&str]) -> Server {
    let child = Command::new(BIN)
        .current_dir(root)
        .args(args)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Server(child);
    let mut line = String::new();
    BufReader::new(server.0.stderr.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.starts_with(args[0]), "startup failed: {line}");
    server
}

fn replica(root: &Path) -> Server {
    start(root, &["replica", "b", "lab"])
}

fn primary(root: &Path) -> Server {
    start(root, &["primary", "a", "lab", "b/replica.sock"])
}

fn reclaim(root: &Path, dir: &str, peer: &str) -> Output {
    Command::new(BIN)
        .current_dir(root)
        .args(["reclaim", dir, "lab", peer])
        .output()
        .unwrap()
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(root)
        .arg(args[0])
        .arg("a/api.sock")
        .args(&args[1..])
        .output()
        .unwrap()
}

fn ok(root: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(root, args);
    assert!(
        out.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn feed(root: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(BIN)
        .current_dir(root)
        .arg(args[0])
        .arg("a/api.sock")
        .args(&args[1..])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A refused write closes the pipe early.
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

fn peak_memory(server: &Server) -> u64 {
    let status = fs::read_to_string(format!("/proc/{}/status", server.0.id())).unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        / 1024
}

fn logs(root: &Path, name: &str) -> Vec<Vec<u8>> {
    let mut paths: Vec<_> = fs::read_dir(root.join(name))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "log"))
        .collect();
    paths.sort();
    paths.iter().map(|p| fs::read(p).unwrap()).collect()
}

#[test]
fn docker_volumes_lists_only_bindable_directories_and_checks_saved_inodes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    let list = ["docker-volumes"];
    assert!(ok(root, &list).is_empty());
    // Discovery must not create the namespace or follow it through a link.
    ok(root, &["mkdir", "/elsewhere"]);
    ok(root, &["mkdir", "/elsewhere/decoy"]);
    ok(root, &["symlink", "/elsewhere", "/.pulsarfs-docker"]);
    assert!(!run(root, &list).status.success());
    assert!(!run(root, &["docker-volumes", "decoy"]).status.success());
    ok(root, &["rm", "/.pulsarfs-docker"]);
    ok(root, &["mkdir", "/.pulsarfs-docker"]);
    ok(root, &["volume", "/.pulsarfs-docker/photos-2"]);
    // Older volumes are ordinary directories with shared limits.
    ok(root, &["mkdir", "/.pulsarfs-docker/Notes_1.log"]);
    ok(root, &["mkdir", "/.pulsarfs-docker/hidden\nfake=42"]);
    ok(root, &["create", "/.pulsarfs-docker/file"]);
    ok(root, &["symlink", "photos-2", "/.pulsarfs-docker/link"]);
    let binding = |name: &str| {
        let path = format!("/.pulsarfs-docker/{name}");
        let ino = String::from_utf8(ok(root, &["stat", &path, "ino"])).unwrap();
        format!("{name}={}", ino.trim())
    };
    let notes = binding("Notes_1.log");
    let photos = binding("photos-2");
    let before = logs(root, "a");
    assert_eq!(ok(root, &list), format!("{notes}\n{photos}\n").as_bytes());
    assert_eq!(
        ok(root, &["docker-volumes", &photos, "Notes_1.log"]),
        format!("{photos}\n{notes}\n").as_bytes()
    );
    for bad in [
        "missing",
        "link",
        "file",
        "../elsewhere",
        "photos-2",
        "photos-2=0",
    ] {
        let output = run(root, &["docker-volumes", &photos, bad]);
        assert!(!output.status.success(), "{bad}");
        assert!(output.stdout.is_empty(), "{bad}");
    }
    assert_eq!(logs(root, "a"), before);

    drop(a);
    let _a = primary(root);
    assert_eq!(
        ok(root, &["docker-volumes", &photos]),
        format!("{photos}\n").as_bytes()
    );
    ok(root, &["rmdir", "/.pulsarfs-docker/photos-2"]);
    ok(root, &["volume", "/.pulsarfs-docker/photos-2"]);
    let replaced = run(root, &["docker-volumes", &notes, &photos]);
    assert!(!replaced.status.success());
    assert!(replaced.stdout.is_empty());
    assert!(String::from_utf8_lossy(&replaced.stderr).contains("photos-2 changed"));
    let new = binding("photos-2");
    assert_ne!(photos, new);
    drop(b);
    assert_eq!(ok(root, &list), format!("{notes}\n{new}\n").as_bytes());
}

#[test]
fn docker_volume_json_reports_live_usage_and_distinguishes_shared_quotas() {
    use serde_json::{Value, json};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let _a = primary(root);
    let list = ["docker-volumes", "--json"];
    assert_eq!(ok(root, &list), b"[]\n");
    ok(root, &["mkdir", "/.pulsarfs-docker"]);
    ok(root, &["mkdir", "/.pulsarfs-docker/old"]);
    ok(root, &["create", "/outside"]);
    ok(root, &["write", "/outside", "0", "shared"]);
    ok(root, &["volume", "/.pulsarfs-docker/app", "1K", "5"]);
    ok(root, &["chown", "/.pulsarfs-docker/app", "501:502"]);
    ok(root, &["chmod", "/.pulsarfs-docker/app", "750"]);
    ok(root, &["create", "/.pulsarfs-docker/app/data"]);
    ok(root, &["write", "/.pulsarfs-docker/app/data", "0", "hello"]);
    ok(root, &["symlink", "app", "/.pulsarfs-docker/link"]);
    let ino = |name| {
        let path = format!("/.pulsarfs-docker/{name}");
        serde_json::from_slice::<u64>(&ok(root, &["stat", &path, "ino"])).unwrap()
    };
    let app = ino("app");
    let pin = format!("app={app}");
    let before = logs(root, "a");
    let report: Value = serde_json::from_slice(&ok(root, &list)).unwrap();
    assert_eq!(report.as_array().unwrap().len(), 2);
    assert_eq!(
        report[0],
        json!({
            "name": "app", "ino": app, "quota_root": app, "shared_quota": false,
            "uid": 501, "gid": 502, "mode": "0750",
            "bytes": 5, "inodes": 2, "max_bytes": 1024, "max_inodes": 5
        })
    );
    assert_eq!(report[1]["name"], "old");
    assert_eq!(report[1]["ino"], ino("old"));
    assert_eq!(report[1]["quota_root"], 1);
    assert_eq!(report[1]["shared_quota"], true);
    assert_eq!(report[1]["bytes"], 6 + "app".len());
    let selected = ok(root, &["docker-volumes", "--json", "old", &pin]);
    assert_eq!(
        serde_json::from_slice::<Value>(&selected).unwrap(),
        json!([report[1], report[0]])
    );
    for bad in ["missing", "link", "app", "old=1", "--json"] {
        let out = run(root, &["docker-volumes", "--json", &pin, bad]);
        assert!(!out.status.success(), "{bad}");
        assert!(out.stdout.is_empty(), "{bad}");
    }
    assert_eq!(logs(root, "a"), before);

    ok(root, &["limit", "/.pulsarfs-docker/app", "2K", "10"]);
    ok(root, &["append", "/.pulsarfs-docker/app/data", "!"]);
    drop(b);
    let selected = ok(root, &["docker-volumes", "--json", &pin]);
    let report: Value = serde_json::from_slice(&selected).unwrap();
    assert_eq!(report[0]["bytes"], 6);
    assert_eq!(report[0]["max_bytes"], 2048);
    assert_eq!(report[0]["max_inodes"], 10);
}

#[test]
fn docker_limit_changes_only_the_pinned_volume_and_survives_restart() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    let app = "/.pulsarfs-docker/app";
    let file = "/.pulsarfs-docker/app/data";
    ok(root, &["mkdir", "/.pulsarfs-docker"]);
    ok(root, &["volume", app, "5", "2"]);
    ok(root, &["create", file]);
    ok(root, &["append", file, "hello"]);
    ok(root, &["mkdir", "/.pulsarfs-docker/old"]);
    ok(root, &["symlink", "app", "/.pulsarfs-docker/link"]);
    let binding = |name| String::from_utf8(ok(root, &["docker-volumes", name])).unwrap();
    let app_pin = binding("app");
    let pin = app_pin.trim();
    let old = binding("old");
    let link = pin.replace("app=", "link=");
    let before = logs(root, "a");
    for (target, bytes, inodes, reason) in [
        ("app", "1K", "3", "NAME=INO"),
        (old.trim(), "1K", "3", "shared quota"),
        (&link, "1K", "3", "not a PulsarFS directory"),
        (pin, "4", "3", "current usage"),
        (pin, "1K", "1", "current usage"),
    ] {
        let out = run(root, &["docker-limit", target, bytes, inodes]);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(reason),
            "{out:?}"
        );
    }
    assert_eq!(logs(root, "a"), before);
    assert!(!run(root, &["append", file, "!"]).status.success());
    let other = "/.pulsarfs-docker/app/extra";
    assert!(!run(root, &["create", other]).status.success());

    let resize = ["docker-limit", pin, "1K", "3"];
    ok(root, &resize);
    ok(root, &resize);
    assert_eq!(logs(root, "a").len(), before.len() + 1);
    ok(root, &["append", file, "!"]);
    ok(root, &["create", other]);
    ok(root, &["docker-limit", pin, "6", "3"]);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    drop(a);
    drop(b);

    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["cat", file]), b"hello!");
    assert_eq!(
        ok(root, &["quota", app]),
        b"bytes=6 inodes=3 max_bytes=6 max_inodes=3\n"
    );
    ok(root, &["mv", app, "/saved"]);
    ok(root, &["volume", app]);
    let before = logs(root, "a");
    let stale = run(root, &resize);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("app changed"));
    assert_eq!(logs(root, "a"), before);
}

#[test]
fn docker_access_changes_only_the_verified_directory_in_one_record() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    let app = "/.pulsarfs-docker/app";
    let file = "/.pulsarfs-docker/app/data";
    ok(root, &["mkdir", "/.pulsarfs-docker"]);
    ok(root, &["volume", app, "1K", "5"]);
    ok(root, &["create", file]);
    ok(root, &["chown", file, "111:222"]);
    ok(root, &["append", file, "hello"]);
    ok(root, &["symlink", "app", "/.pulsarfs-docker/link"]);
    let binding = String::from_utf8(ok(root, &["docker-volumes", "app"])).unwrap();
    let pin = binding.trim();
    let link = pin.replace("app=", "link=");
    let before = logs(root, "a");
    for (target, owner, mode) in [
        ("app", "1000:1001", "750"),
        (&link, "1000:1001", "750"),
        ("app=0", "1000:1001", "750"),
        (pin, "1000", "750"),
        (pin, "-1:2", "750"),
        (pin, "1000:4294967295", "750"),
        (pin, "1000:1001", "0800"),
        (pin, "1000:1001", "10000"),
    ] {
        let out = run(root, &["docker-access", target, owner, mode]);
        assert!(!out.status.success(), "{target} {owner} {mode}");
    }
    assert_eq!(logs(root, "a"), before);

    let change = ["docker-access", pin, "1000:1001", "2750"];
    assert!(ok(root, &change).is_empty());
    ok(root, &change);
    assert_eq!(logs(root, "a").len(), before.len() + 1);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    drop(a);
    drop(b);

    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["stat", app, "owner"]), b"1000:1001\n");
    assert_eq!(ok(root, &["stat", app, "mode"]), b"2750\n");
    assert_eq!(ok(root, &["stat", file, "owner"]), b"111:222\n");
    assert_eq!(ok(root, &["stat", file, "mode"]), b"600\n");
    assert_eq!(ok(root, &["cat", file]), b"hello");
    assert_eq!(
        ok(root, &["quota", app]),
        b"bytes=5 inodes=2 max_bytes=1024 max_inodes=5\n"
    );
    ok(root, &["mv", app, "/saved"]);
    ok(root, &["volume", app]);
    let before = logs(root, "a");
    let stale = run(root, &change);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("app changed"));
    assert_eq!(logs(root, "a"), before);
}

#[test]
fn docker_client_manages_local_volumes_without_sudo_ssh_or_a_driver() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("release")).unwrap();
    symlink(BIN, root.join("release/pulsarfs")).unwrap();
    let launch = |args: &[&str]| {
        Command::new("sh")
            .arg("-c")
            .arg(
                r#"
cargo() { test "$*" = "build --locked --release"; }
sudo() { exit 90; }
ssh() { exit 91; }
. scripts/docker-local.sh
"#,
            )
            .arg("sh")
            .args(args)
            .env("HOME", root)
            .env("CARGO_TARGET_DIR", root)
            .output()
            .unwrap()
    };
    for args in [
        "--list host extra",
        "--list -bad",
        "--list --json host extra",
        "--list --json -bad",
        "--limit app=3 1K",
        "--limit app 1K 10",
        "--limit app=3 1K 10 -bad",
        "--limit app=3 1K 10 host extra",
        "--access app=3 1000:1001",
        "--access app 1000:1001 750",
        "--access app=3 1000:1001 750 -bad",
        "--access app=3 1000:1001 750 host extra",
        "--connect host",
        "--connect host ../name",
        "--connect host name=",
        "--connect host name=1=2",
    ] {
        let out = launch(&args.split_whitespace().collect::<Vec<_>>());
        assert_eq!(out.status.code(), Some(1), "{args}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("docker-local:"));
    }
    let _b = replica(root);
    let _a = primary(root);
    ok(root, &["mkdir", "/.pulsarfs-docker"]);
    ok(root, &["volume", "/.pulsarfs-docker/app"]);
    fs::create_dir(root.join(".pulsarfs-local")).unwrap();
    symlink(root.join("a"), root.join(".pulsarfs-local/primary")).unwrap();
    let listed = launch(&["--list"]);
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(listed.stdout, ok(root, &["docker-volumes", "app"]));
    let binding = String::from_utf8(listed.stdout).unwrap();
    let resized = launch(&["--limit", binding.trim(), "2M", "42"]);
    assert!(resized.status.success(), "{resized:?}");
    let changed = launch(&["--access", binding.trim(), "123:456", "0750"]);
    assert!(changed.status.success(), "{changed:?}");
    assert_eq!(
        ok(root, &["stat", "/.pulsarfs-docker/app", "owner"]),
        b"123:456\n"
    );
    assert_eq!(
        ok(root, &["stat", "/.pulsarfs-docker/app", "mode"]),
        b"750\n"
    );
    assert_eq!(
        ok(root, &["quota", "/.pulsarfs-docker/app"]),
        b"bytes=0 inodes=1 max_bytes=2097152 max_inodes=42\n"
    );
    let report = launch(&["--list", "--json"]);
    assert!(report.status.success(), "{report:?}");
    assert_eq!(
        report.stdout,
        ok(root, &["docker-volumes", "--json", "app"])
    );
}

#[test]
fn docker_client_attaches_only_an_existing_remote_volume_and_closes_the_tunnel() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let _b = replica(root);
    let a = primary(root);
    ok(root, &["mkdir", "/.pulsarfs-docker"]);
    ok(root, &["volume", "/.pulsarfs-docker/notes"]);
    ok(root, &["volume", "/.pulsarfs-docker/photos-2"]);
    ok(root, &["create", "/.pulsarfs-docker/notes/check"]);
    ok(
        root,
        &["write", "/.pulsarfs-docker/notes/check", "0", "shared"],
    );

    // Replace the SSH forward with a symlink to the real primary. Simulate
    // the privileged driver publishing its socket after reading through it.
    fs::create_dir(root.join("release")).unwrap();
    symlink(BIN, root.join("release/pulsarfs")).unwrap();
    let driver = root.join("driver");
    fs::write(
        &driver,
        r#"#!/bin/sh
set -eu
test "$1" = docker
test "$("$HOME/release/pulsarfs" cat "$2" /.pulsarfs-docker/notes/check)" = shared
test "$5" = --attach
api=$2
plugin=$4
shift 5
test "$#" = "$COUNT"
for binding do
    name=${binding%=*}
    ino=$("$HOME/release/pulsarfs" stat "$api" "/.pulsarfs-docker/$name" ino)
    test "$binding" = "$name=$ino"
done
mv "$HOME/ready" "$plugin"
attempts=0
while [ ! -f "$HOME/attached" ]; do
    attempts=$((attempts + 1))
    test "$attempts" -lt 100
    sleep 0.05
done
"#,
    )
    .unwrap();
    fs::set_permissions(driver, fs::Permissions::from_mode(0o700)).unwrap();
    let launch = |action: &[&str], volumes: &[&str], refused: &str| {
        let names: Vec<_> = volumes
            .iter()
            .map(|arg| arg.split('=').next().unwrap())
            .collect();
        let _socket = UnixListener::bind(root.join("ready")).unwrap();
        let out = Command::new("sh")
            .arg("-c")
            .arg(
                r#"
cargo() { test "$*" = "build --locked --release"; }
ssh() {
    case "$1" in
        -T) echo "$HOME/a/api.sock" ;;
        -S) case "$4" in
            forward) ln -s "${6#*:}" "${6%%:*}" ;;
            exit) echo "$2" > "$HOME/closed" ;;
        esac ;;
    esac
}
docker() {
    test "$1 $2 $3 $4" = "volume create --driver pulsarfs"
    echo "$5" >> "$HOME/requests"
    if [ "$5" = "$REFUSED" ]; then return 42; fi
    if [ "$5" = "$LAST" ]; then touch "$HOME/attached"; fi
}
sudo() {
    if [ "$COUNT" = 0 ]; then exit 90; fi
    case "$1" in
        test|mkdir) return 0 ;;
        docker) echo "linux []" ;;
        sh) (
            test "$5" = /srv/pulsarfs-client
            api=$4
            shift 6
            set -- "$HOME/driver" "$api" "$HOME/mount" "$HOME/plugin" "$@"
            . scripts/docker-attach.sh
        ) ;;
        *) return 1 ;;
    esac
}
. scripts/docker-local.sh
"#,
            )
            .arg("sh")
            .args(action)
            .arg("alice@machine-a")
            .args(volumes)
            .env("HOME", root)
            .env("CARGO_TARGET_DIR", root)
            .env("REFUSED", refused)
            .env("COUNT", volumes.len().to_string())
            .env("LAST", names.last().copied().unwrap_or_default())
            .output()
            .unwrap();
        let closed = fs::read_to_string(root.join("closed")).unwrap_or_else(|_| panic!("{out:?}"));
        assert!(!Path::new(closed.trim()).parent().unwrap().exists());
        assert!(!root.join(".pulsarfs-local").exists());
        if volumes.is_empty() || (!out.status.success() && refused.is_empty()) {
            assert!(root.join("ready").exists());
            assert!(!root.join("requests").exists());
        } else {
            let requests = fs::read_to_string(root.join("requests")).unwrap();
            assert_eq!(requests.lines().collect::<Vec<_>>(), names);
        }
        for name in ["ready", "plugin", "closed", "attached", "requests"] {
            let _ = fs::remove_file(root.join(name));
        }
        out
    };
    let run_client = |volumes: &[&str], refused: &str| launch(&["--connect"], volumes, refused);
    let listed = launch(&["--list"], &[], "");
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(listed.stdout, ok(root, &["docker-volumes"]));
    let report = launch(&["--list", "--json"], &[], "");
    assert!(report.status.success(), "{report:?}");
    assert_eq!(report.stdout, ok(root, &["docker-volumes", "--json"]));
    let listed = String::from_utf8(listed.stdout).unwrap();
    let photos = listed
        .lines()
        .find(|line| line.starts_with("photos-2="))
        .unwrap();
    let resize = ["--limit", photos, "1G", "2000"];
    let resized = launch(&resize, &[], "");
    assert!(resized.status.success(), "{resized:?}");
    let access = ["--access", photos, "123:456", "0750"];
    let changed = launch(&access, &[], "");
    assert!(changed.status.success(), "{changed:?}");
    let report = launch(&["--list", "--json"], &[], "");
    assert!(report.status.success(), "{report:?}");
    let volumes: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(volumes[1]["name"], "photos-2");
    assert_eq!(volumes[1]["uid"], 123);
    assert_eq!(volumes[1]["gid"], 456);
    assert_eq!(volumes[1]["mode"], "0750");
    assert_eq!(
        ok(root, &["quota", "/.pulsarfs-docker/photos-2"]),
        b"bytes=0 inodes=1 max_bytes=1073741824 max_inodes=2000\n"
    );
    let missing = run_client(&["notes", "missing"], "");
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Cannot reach volume missing"));
    let refused = run_client(&["notes", "photos-2"], "photos-2");
    assert_eq!(refused.status.code(), Some(42), "{refused:?}");
    assert!(refused.stdout.is_empty());
    let connected = run_client(&["notes"], "");
    assert!(connected.status.success(), "{connected:?}");
    assert_eq!(connected.stdout, b"PulsarFS ready: notes\n");
    let both = run_client(&["notes", photos], "");
    assert!(both.status.success(), "{both:?}");
    assert_eq!(
        both.stdout,
        b"PulsarFS ready: notes\nPulsarFS ready: photos-2\n"
    );
    ok(root, &["rmdir", "/.pulsarfs-docker/photos-2"]);
    ok(root, &["volume", "/.pulsarfs-docker/photos-2"]);
    for action in [&resize, &access] {
        let stale = launch(action, &[], "");
        assert!(!stale.status.success());
        assert!(String::from_utf8_lossy(&stale.stderr).contains("photos-2 changed"));
    }
    let stale = run_client(&["notes", photos], "");
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("photos-2 changed"));
    assert!(stale.stdout.is_empty());
    drop(a);
    for action in [&["--list"][..], &["--list", "--json"][..]] {
        let offline = launch(action, &[], "");
        assert!(!offline.status.success());
        assert!(offline.stdout.is_empty());
    }
}

#[test]
fn exclusive_create_has_one_winner_and_concurrent_appends_are_preserved() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let _b = replica(root);
    let _a = primary(root);
    let barrier = Barrier::new(12);
    thread::scope(|s| {
        let workers: Vec<_> = (0..12)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    run(root, &["create", "lock"])
                })
            })
            .collect();
        let mut winners = 0;
        for handle in workers {
            let out = handle.join().unwrap();
            if out.status.success() {
                winners += 1;
            } else {
                assert!(String::from_utf8_lossy(&out.stderr).contains("AlreadyExists"));
            }
        }
        assert_eq!(winners, 1);
    });
    let letters = b"abcdefghijkl";
    thread::scope(|s| {
        for letter in letters {
            s.spawn(move || ok(root, &["append", "lock", &char::from(*letter).to_string()]));
        }
    });
    let mut bytes = ok(root, &["cat", "/lock"]);
    bytes.sort();
    assert_eq!(bytes, letters);
    assert_eq!(logs(root, "a").len(), 13);
    assert_eq!(logs(root, "a"), logs(root, "b"));
}

#[test]
fn partition_refuses_changes_then_restart_replays_and_catches_up_a_prefix() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["mkdir", "docs"]);
    ok(root, &["create", "/docs/note"]);
    ok(root, &["write", "/docs/note", "1", "data"]);
    ok(root, &["mv", "docs/note", "/result"]);
    ok(root, &["rmdir", "docs"]);
    ok(root, &["sync"]);
    let before = logs(root, "a");
    assert_eq!(before, logs(root, "b"));
    drop(b);
    for args in [&["create", "missing"][..], &["sync"]] {
        assert!(!run(root, args).status.success());
    }
    assert_eq!(before, logs(root, "a"));
    drop(a);
    // After a restart, A cannot tell whether B acknowledged its last record.
    let a = primary(root);
    assert!(!run(root, &["cat", "result"]).status.success());
    drop(a);
    // Simulate restoring B from a backup at sequence 2.
    // Record 6 frees the deleted directory.
    for seq in 3..=6 {
        fs::remove_file(root.join(format!("b/{seq:016x}.log"))).unwrap();
    }
    let _a = primary(root);
    let _b = replica(root);
    assert_eq!(ok(root, &["ls", "/"]), b"result\n");
    assert_eq!(ok(root, &["cat", "/result"]), b"\0data");
    assert_eq!(before, logs(root, "b"));
    ok(root, &["rm", "result"]);
    assert_eq!(logs(root, "a"), logs(root, "b"));
}

#[test]
fn primary_serves_confirmed_data_until_the_replica_returns() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let _a = primary(root);
    ok(root, &["mkdir", "docs"]);
    ok(root, &["create", "docs/note"]);
    ok(root, &["write", "docs/note", "0", "confirmed"]);
    ok(root, &["sync"]);
    let ino = ok(root, &["stat", "docs/note", "ino"]);
    let before = logs(root, "a");
    drop(b);

    // Two clients open (resolve), list and read through the primary.
    let read_from_two_clients = || {
        let barrier = Barrier::new(2);
        thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    barrier.wait();
                    assert_eq!(ok(root, &["stat", "docs/note", "ino"]), ino);
                    assert_eq!(ok(root, &["ls", "docs"]), b"note\n");
                    assert_eq!(ok(root, &["cat", "docs/note"]), b"confirmed");
                });
            }
        });
    };
    read_from_two_clients();
    for args in [
        &["append", "docs/note", "lost"][..],
        &["create", "docs/lost"],
        &["mv", "docs/note", "lost"],
        &["rm", "docs/note"],
        &["compact"],
        &["sync"],
    ] {
        let out = run(root, args);
        assert!(!out.status.success(), "{args:?} succeeded without B");
        assert!(String::from_utf8_lossy(&out.stderr).contains("code: 5"));
    }
    read_from_two_clients();
    assert_eq!(logs(root, "a"), before);
    assert_eq!(logs(root, "b"), before);

    // The first change after B returns needs no manual step or restart.
    let b = replica(root);
    ok(root, &["append", "docs/note", "!"]);
    assert_eq!(ok(root, &["cat", "docs/note"]), b"confirmed!");
    assert_eq!(logs(root, "a").len(), before.len() + 1);
    assert_eq!(logs(root, "a"), logs(root, "b"));

    // The new change is part of the confirmed state in the next outage.
    drop(b);
    assert_eq!(ok(root, &["cat", "docs/note"]), b"confirmed!");
}

#[test]
fn sparse_ranges_survive_restart_and_replica_catch_up() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["create", "f"]);
    ok(root, &["truncate", "f", "12288"]);
    assert_eq!(ok(root, &["stat", "f"]), b"size=12288 blocks=0\n");
    ok(root, &["write", "f", "4095", "ab"]);
    ok(root, &["write", "f", "8192", "cd"]);
    assert_eq!(ok(root, &["stat", "f"]), b"size=12288 blocks=24\n");
    assert!(!run(root, &["punch", "f", "0", "0"]).status.success());
    ok(root, &["punch", "f", "4096", "4096"]);
    let expected = logs(root, "a");
    assert_eq!(expected.len(), 5);
    assert_eq!(expected, logs(root, "b"));
    drop(a);
    drop(b);

    // Restore the replica to the state just before deallocation.
    fs::remove_file(root.join("b/0000000000000005.log")).unwrap();
    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["stat", "f"]), b"size=12288 blocks=16\n");
    assert_eq!(ok(root, &["seek", "f", "1", "hole"]), b"4096\n");
    assert_eq!(ok(root, &["seek", "f", "4096", "data"]), b"8192\n");
    let mut bytes = vec![0; 12288];
    bytes[4095] = b'a';
    bytes[8192..8194].copy_from_slice(b"cd");
    assert_eq!(ok(root, &["cat", "f"]), bytes);
    assert_eq!(expected, logs(root, "a"));
    assert_eq!(expected, logs(root, "b"));
}

#[test]
fn compact_both_journals_restart_and_restore_an_older_replica() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["compact"]); // An empty journal needs no checkpoint.
    ok(root, &["create", "f"]);
    let old_marker = fs::read(root.join("b/format")).unwrap();
    let first = logs(root, "b").remove(0);
    let block = "x".repeat(4096);
    for _ in 0..4 {
        ok(root, &["write", "f", "4096", &block]);
    }
    let before: usize = logs(root, "a").iter().map(Vec::len).sum();
    ok(root, &["compact"]);
    ok(root, &["compact"]); // A retry must not advance the journal.
    for name in ["a", "b"] {
        assert!(logs(root, name).is_empty());
        assert!(fs::read(root.join(name).join("format")).unwrap().len() < before);
    }
    ok(root, &["append", "f", "!"]);
    assert!(root.join("a/0000000000000006.log").exists());
    drop(a);
    drop(b);

    // Restore B from a backup that predates the first compaction.
    fs::remove_file(root.join("b/0000000000000006.log")).unwrap();
    fs::write(root.join("b/format"), old_marker).unwrap();
    fs::write(root.join("b/0000000000000001.log"), first).unwrap();
    let a = primary(root);
    assert!(!run(root, &["compact"]).status.success());
    assert_eq!(logs(root, "a").len(), 1);
    let b = replica(root);
    ok(root, &["sync"]);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    ok(root, &["compact"]);
    drop(a);
    drop(b);

    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["seek", "f", "0", "data"]), b"4096\n");
    let mut expected = vec![0; 4096];
    expected.extend_from_slice(block.as_bytes());
    expected.push(b'!');
    assert_eq!(ok(root, &["cat", "f"]), expected);
    assert!(logs(root, "a").is_empty());
    assert!(logs(root, "b").is_empty());
}

#[test]
fn limited_history_rejects_an_old_backup_then_recovers_at_the_boundary() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    let marker = root.join("b/format");
    let initial = fs::read(&marker).unwrap();
    let history = || ok(root, &["history"]);
    assert_eq!(history(), b"seq=0 checkpoint=0 first_digest=0\n");
    ok(root, &["create", "f"]);
    for data in ["a", "b", "c", "d"] {
        ok(root, &["append", "f", data]);
    }
    let records = logs(root, "b");
    for count in ["0", "-1", "x", "18446744073709551616"] {
        assert!(
            !run(root, &["compact", "--keep-digests", count])
                .status
                .success()
        );
    }
    assert_eq!(history(), b"seq=5 checkpoint=0 first_digest=1\n");
    assert_eq!(logs(root, "b"), records);
    ok(root, &["compact"]);
    let full = fs::read(&marker).unwrap();
    assert!(full.starts_with(b"PulsarFS/8 "));
    let compact = ["compact", "--keep-digests", "3"];
    ok(root, &compact);
    let limited = fs::read(&marker).unwrap();
    assert!(limited.len() < full.len());
    assert_eq!(
        limited.strip_prefix(b"PulsarFS/8 lab replica\n").unwrap(),
        fs::read(root.join("a/format"))
            .unwrap()
            .strip_prefix(b"PulsarFS/8 lab primary\n")
            .unwrap()
    );
    ok(root, &compact);
    ok(root, &["compact", "--keep-digests", "100"]);
    assert_eq!(fs::read(&marker).unwrap(), limited);
    assert_eq!(history(), b"seq=5 checkpoint=5 first_digest=3\n");
    ok(root, &["append", "f", "!"]);
    drop(a);
    drop(b);

    // Restore B to sequence 2. A cannot verify this backup and must not
    // install its checkpoint, advance either journal or process the append.
    fs::remove_file(root.join("b/0000000000000006.log")).unwrap();
    fs::write(&marker, &initial).unwrap();
    fs::write(root.join("b/0000000000000001.log"), &records[0]).unwrap();
    fs::write(root.join("b/0000000000000002.log"), &records[1]).unwrap();
    let b = replica(root);
    let a = primary(root);
    assert!(!run(root, &["append", "f", "lost"]).status.success());
    assert_eq!(fs::read(&marker).unwrap(), initial);
    assert_eq!(logs(root, "b"), &records[..2]);
    assert_eq!(logs(root, "a").len(), 1);
    drop(b);

    // Sequence 3 is the oldest retained digest. A sends the checkpoint and
    // record 6, then the next change must still be numbered 7 on both nodes.
    fs::write(root.join("b/0000000000000003.log"), &records[2]).unwrap();
    let b = replica(root);
    assert_eq!(history(), b"seq=6 checkpoint=5 first_digest=3\n");
    assert_eq!(fs::read(&marker).unwrap(), limited);
    assert_eq!(ok(root, &["cat", "f"]), b"abcd!");
    ok(root, &["append", "f", "?"]);
    assert!(root.join("b/0000000000000007.log").exists());
    assert_eq!(logs(root, "a"), logs(root, "b"));
    ok(root, &compact);
    drop(a);
    drop(b);

    // An empty replica of the same pair can always start from the checkpoint.
    fs::rename(root.join("b"), root.join("backup")).unwrap();
    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(history(), b"seq=7 checkpoint=7 first_digest=5\n");
    assert_eq!(ok(root, &["cat", "f"]), b"abcd!?");
    assert_eq!(
        fs::read(marker).unwrap(),
        fs::read(root.join("backup/format")).unwrap()
    );
}

#[test]
fn hard_links_survive_replay_checkpoint_transfer_and_replacement() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    let old_marker = fs::read(root.join("b/format")).unwrap();
    ok(root, &["mkdir", "d"]);
    ok(root, &["create", "f"]);
    ok(root, &["ln", "f", "d/alias"]);
    assert!(!run(root, &["ln", "f", "d/alias"]).status.success());
    assert!(!run(root, &["ln", "d", "other"]).status.success());
    assert_eq!(logs(root, "a").len(), 3);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    drop(a);
    drop(b);

    let b = replica(root);
    let a = primary(root);
    let ino = ok(root, &["stat", "f", "ino"]);
    assert_eq!(ok(root, &["stat", "d/alias", "ino"]), ino);
    assert_eq!(ok(root, &["stat", "f", "links"]), b"2\n");
    ok(root, &["append", "d/alias", "shared"]);
    assert_eq!(ok(root, &["cat", "f"]), b"shared");
    ok(root, &["compact"]);
    drop(a);
    drop(b);

    // B must install the checkpoint containing both names before it can
    // replay a rename that replaces one of them with an unrelated inode.
    fs::write(root.join("b/format"), old_marker).unwrap();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["create", "other"]);
    ok(root, &["mv", "other", "d/alias"]);
    assert_eq!(ok(root, &["stat", "f", "links"]), b"1\n");
    assert_eq!(ok(root, &["stat", "f", "ino"]), ino);
    assert_ne!(ok(root, &["stat", "d/alias", "ino"]), ino);
    ok(root, &["rm", "d/alias"]);
    ok(root, &["rmdir", "d"]);
    ok(root, &["compact"]);
    drop(a);
    drop(b);

    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["cat", "f"]), b"shared");
    assert_eq!(ok(root, &["ls", "/"]), b"f\n");
}

#[test]
fn symbolic_links_survive_replay_and_checkpoint_transfer() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    let old_marker = fs::read(root.join("b/format")).unwrap();
    ok(root, &["mkdir", "docs"]);
    ok(root, &["symlink", "/docs", "dir"]);
    ok(root, &["symlink", "../note", "dir/current"]);
    assert_eq!(ok(root, &["readlink", "docs/current"]), b"../note\n");
    assert_eq!(ok(root, &["stat", "dir/current"]), b"size=7 blocks=0\n");
    assert!(!run(root, &["cat", "dir/current"]).status.success());
    assert!(
        !run(root, &["symlink", "other", "dir/current"])
            .status
            .success()
    );
    assert_eq!(logs(root, "a").len(), 3);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    drop(a);
    drop(b);

    let b = replica(root);
    let a = primary(root);
    ok(root, &["create", "note"]);
    ok(root, &["append", "dir/current", "shared"]);
    assert_eq!(ok(root, &["cat", "note"]), b"shared");
    ok(root, &["ln", "dir/current", "docs/alias"]);
    assert_eq!(ok(root, &["stat", "docs/current", "links"]), b"2\n");
    assert_eq!(ok(root, &["stat", "note", "links"]), b"1\n");
    ok(root, &["compact"]);
    ok(root, &["mv", "docs/current", "dir/last"]);
    drop(a);
    drop(b);

    // Restore B from before the links existed. It needs both the checkpoint
    // and the subsequent rename to apply the next unlink.
    fs::write(root.join("b/format"), old_marker).unwrap();
    fs::remove_file(root.join("b/0000000000000007.log")).unwrap();
    let b = replica(root);
    let a = primary(root);
    assert_eq!(ok(root, &["readlink", "dir/last"]), b"../note\n");
    assert_eq!(ok(root, &["cat", "docs/alias"]), b"shared");
    assert_eq!(logs(root, "a"), logs(root, "b"));
    ok(root, &["rm", "dir/last"]);
    ok(root, &["rm", "dir"]);
    drop(a);
    drop(b);

    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["ls", "/"]), b"docs\nnote\n");
    assert_eq!(ok(root, &["readlink", "docs/alias"]), b"../note\n");
    assert_eq!(ok(root, &["cat", "note"]), b"shared");
}

#[test]
fn reclaim_requires_exclusive_access_and_a_matching_replica() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["create", "f"]);
    // A restarted primary waits for its clients before it frees older inodes.
    drop(a);
    let a = primary(root);
    ok(root, &["rm", "f"]);
    ok(root, &["sync"]);
    let before = logs(root, "a");
    let active = reclaim(root, "a", "b/replica.sock");
    assert!(!active.status.success());
    assert!(String::from_utf8_lossy(&active.stderr).contains("volume already in use"));
    assert!(!reclaim(root, "typo", "b/replica.sock").status.success());
    assert!(!root.join("typo").exists());
    // A client cannot bypass the lock with a raw PF14 request. Postcard
    // tags 0 and 8 encode Request::Change(Change::Reclaim).
    let mut client = UnixStream::connect(root.join("a/api.sock")).unwrap();
    client.write_all(b"PF14\0\0\0\x02\0\x08").unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    let error = postcard::to_stdvec(&Err::<(), _>(libc::EPERM)).unwrap();
    assert_eq!(response.strip_prefix(b"PF14\0\0\0\x02").unwrap(), error);
    drop(a);
    drop(b);
    assert!(!reclaim(root, "a", "b/replica.sock").status.success());
    let _wrong = start(root, &["replica", "c", "other"]);
    assert!(!reclaim(root, "a", "c/replica.sock").status.success());
    assert_eq!(logs(root, "a"), before);
    assert_eq!(logs(root, "b"), before);
    assert!(logs(root, "c").is_empty());
}

#[test]
fn reclaim_survives_replay_retry_and_checkpoint_transfer() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let reclaim = || {
        let out = reclaim(root, "a", "b/replica.sock");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let b = replica(root);
    let a = primary(root);
    ok(root, &["create", "live"]);
    ok(root, &["append", "live", "data"]);
    ok(root, &["ln", "live", "alias"]);
    ok(root, &["symlink", "alias", "link"]);
    ok(root, &["create", "old"]);
    ok(root, &["truncate", "old", "67108855"]);
    // A restarted primary waits for its clients before it frees older inodes.
    drop(a);
    let a = primary(root);
    ok(root, &["rm", "old"]);
    ok(root, &["compact"]);
    assert_eq!(
        ok(root, &["quota"]),
        b"bytes=67108864 inodes=4 unlinked_bytes=67108855 unlinked_inodes=1\n"
    );
    assert!(!run(root, &["append", "live", "!"]).status.success());
    let old_marker = fs::read(root.join("b/format")).unwrap();
    drop(a);
    assert_eq!(reclaim(), b"reclaimed_bytes=67108855 reclaimed_inodes=1\n");
    assert_eq!(logs(root, "a").len(), 1);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    drop(b);

    // Retry with only the primary's copy of the reclamation record.
    fs::remove_file(root.join("b/0000000000000008.log")).unwrap();
    let b = replica(root);
    assert_eq!(reclaim(), b"reclaimed_bytes=0 reclaimed_inodes=0\n");
    assert_eq!(logs(root, "a").len(), 1);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    let a = primary(root);
    assert_eq!(
        ok(root, &["quota"]),
        b"bytes=9 inodes=3 unlinked_bytes=0 unlinked_inodes=0\n"
    );
    ok(root, &["compact"]);
    assert!(
        fs::read(root.join("a/format"))
            .unwrap()
            .starts_with(b"PulsarFS/8 ")
    );
    drop(a);
    drop(b);

    // Restore B to the checkpoint with the unlinked file. Even though the
    // highest inode disappeared, both allocators must skip its number.
    fs::write(root.join("b/format"), old_marker).unwrap();
    let _b = replica(root);
    let _a = primary(root);
    ok(root, &["create", "next"]);
    assert_eq!(ok(root, &["stat", "next", "ino"]), b"5\n");
    ok(root, &["append", "next", "ok"]);
    ok(root, &["append", "link", "!"]);
    assert_eq!(ok(root, &["cat", "live"]), b"data!");
    assert_eq!(ok(root, &["stat", "alias", "links"]), b"2\n");
    ok(root, &["compact"]);
    let a = fs::read(root.join("a/format")).unwrap();
    let b = fs::read(root.join("b/format")).unwrap();
    assert_eq!(
        a.strip_prefix(b"PulsarFS/8 lab primary\n").unwrap(),
        b.strip_prefix(b"PulsarFS/8 lab replica\n").unwrap()
    );
}

#[test]
fn deleted_file_stays_readable_until_closed_then_frees_both_copies() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut b = replica(root);
    let mut a = primary(root);
    let empty = b"bytes=0 inodes=1 unlinked_bytes=0 unlinked_inodes=0\n";
    for _ in 0..2 {
        ok(root, &["create", "big"]);
        ok(root, &["write", "big", "67108860", "tail"]);
        // `cat` keeps the file open while the pipe is full.
        let mut reader = Command::new(BIN)
            .current_dir(root)
            .args(["cat", "a/api.sock", "big"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = reader.stdout.take().unwrap();
        let mut first = [1; 4096];
        out.read_exact(&mut first).unwrap();
        ok(root, &["rm", "big"]);
        assert_eq!(
            ok(root, &["quota"]),
            b"bytes=67108864 inodes=2 unlinked_bytes=67108864 unlinked_inodes=1\n"
        );
        ok(root, &["create", "next"]);
        assert!(!run(root, &["append", "next", "x"]).status.success());
        let mut rest = Vec::new();
        out.read_to_end(&mut rest).unwrap();
        assert_eq!(rest.len(), 67108864 - first.len());
        assert!(rest.ends_with(b"\0tail"));
        assert!(reader.wait().unwrap().success());

        // No command, restart or delay between the last close and the reuse.
        ok(root, &["truncate", "next", "67108864"]);
        ok(root, &["rm", "next"]);
        assert_eq!(ok(root, &["quota"]), empty);
        assert_eq!(logs(root, "a"), logs(root, "b"));
        drop(a);
        drop(b);
        b = replica(root);
        a = primary(root);
        assert_eq!(ok(root, &["quota"]), empty);
    }
    ok(root, &["compact"]);
    let (a, b) = ("PulsarFS/4 lab primary\n", "PulsarFS/4 lab replica\n");
    assert_eq!(
        fs::read(root.join("a/format"))
            .unwrap()
            .strip_prefix(a.as_bytes())
            .unwrap(),
        fs::read(root.join("b/format"))
            .unwrap()
            .strip_prefix(b.as_bytes())
            .unwrap()
    );
}

#[test]
fn owners_and_modes_are_the_same_on_both_copies_after_a_restart() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["volume", "app"]);
    let user = ok(root, &["stat", "app", "owner"]);
    ok(root, &["chown", "app", "1000:1001"]);
    ok(root, &["chmod", "app", "1770"]);
    ok(root, &["create", "app/f"]);
    for refused in [
        ["chown", "app", "1000"],
        ["chown", "app", "1000:4294967295"],
        ["chown", "app", "alice:users"],
        ["chmod", "app", "u+x"],
        ["chmod", "app", "17777"],
    ] {
        assert!(!run(root, &refused).status.success());
    }
    let check = || {
        assert_eq!(ok(root, &["stat", "/", "owner"]), b"none\n");
        assert_eq!(ok(root, &["stat", "app", "owner"]), b"1000:1001\n");
        assert_eq!(ok(root, &["stat", "app", "mode"]), b"1770\n");
        // A new file belongs to the caller.
        assert_eq!(ok(root, &["stat", "app/f", "owner"]), user);
        assert_eq!(ok(root, &["stat", "app/f", "mode"]), b"600\n");
    };
    check();
    assert_eq!(logs(root, "a"), logs(root, "b"));
    ok(root, &["compact"]);
    drop(a);
    drop(b);
    let _b = replica(root);
    let _a = primary(root);
    check();
    let copy = |name: &str, role: &str| {
        let format = fs::read(root.join(name).join("format")).unwrap();
        let header = format!("PulsarFS/8 lab {role}\n");
        format.strip_prefix(header.as_bytes()).unwrap().to_vec()
    };
    assert_eq!(copy("a", "primary"), copy("b", "replica"));
}

#[test]
fn wrong_pair_never_gets_a_copy_and_duplicate_process_cannot_take_over() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let _b = start(root, &["replica", "b", "other"]);
    let _a = primary(root);
    assert!(!run(root, &["create", "secret"]).status.success());
    let duplicate = Command::new(BIN)
        .current_dir(root)
        .args(["primary", "a", "lab", "b/replica.sock"])
        .output()
        .unwrap();
    assert!(!duplicate.status.success());
    assert!(logs(root, "a").is_empty());
    assert!(logs(root, "b").is_empty());
}

/// Acceptance test for quotas per volume. The primary answers for both nodes,
/// so compare B's own checkpoint and then start a fresh replica from it.
#[test]
fn a_full_volume_does_not_affect_another_after_compaction_and_restart() {
    const MIB: usize = 1024 * 1024;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    // 128 MiB in one file, 5,000 more files and the volume directory.
    ok(root, &["volume", "v1", "129M", "5002"]);
    ok(root, &["volume", "v2", "1G", "10000"]);
    // Every block is different, so misplaced ones cannot go unnoticed.
    let mut big = vec![0u8; 128 * MIB];
    for (i, block) in big.chunks_mut(4096).enumerate() {
        block.fill(i as u8);
        block[..8].copy_from_slice(&(i as u64).to_le_bytes());
    }
    ok(root, &["create", "v1/big"]);
    assert!(feed(root, &["append", "v1/big"], &big).status.success());
    // Starting the processes takes longer than the requests.
    let name = |i: usize| format!("v1/f{i:04}");
    thread::scope(|s| {
        for worker in 0..8 {
            s.spawn(move || {
                for i in (worker..5000).step_by(8) {
                    ok(root, &["create", &name(i)]);
                }
            });
        }
    });
    for i in [0, 2500, 4999] {
        ok(root, &["append", &name(i), &format!("file {i}")]);
    }

    let refused = |args: &[&str], input: &[u8]| {
        let out = feed(root, args, input);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(error.contains("StorageFull"), "{error}");
    };
    refused(&["create", "v1/one-more"], b"");
    refused(&["append", "v1/f0001"], &vec![1; MIB]);
    ok(root, &["create", "v2/f"]);
    assert!(
        feed(root, &["append", "v2/f"], &big[..3 * MIB])
            .status
            .success()
    );

    let check = || {
        assert_eq!(ok(root, &["cat", "v1/big"]), big);
        assert_eq!(ok(root, &["cat", "v2/f"]), &big[..3 * MIB]);
        for i in [0, 2500, 4999] {
            assert_eq!(ok(root, &["cat", &name(i)]), format!("file {i}").as_bytes());
        }
        let mut expected = String::from("big\n");
        for i in 0..5000 {
            expected += &format!("f{i:04}\n");
        }
        assert_eq!(ok(root, &["ls", "v1"]), expected.as_bytes());
        [
            ok(root, &["quota", "v1/big"]),
            ok(root, &["quota", "v2"]),
            ok(root, &["quota", "/"]),
            ok(root, &["quota"]),
        ]
        .map(|line| String::from_utf8(line).unwrap())
    };
    let counters = check();
    let v1 = 128 * MIB + "file 0file 2500file 4999".len();
    assert_eq!(
        counters[0],
        format!(
            "bytes={v1} inodes=5002 max_bytes={} max_inodes=5002\n",
            129 * MIB
        )
    );
    assert_eq!(
        counters[1],
        format!(
            "bytes={} inodes=2 max_bytes=1073741824 max_inodes=10000\n",
            3 * MIB
        )
    );
    assert_eq!(
        counters[2],
        "bytes=0 inodes=1 max_bytes=67108864 max_inodes=4096\n"
    );

    ok(root, &["compact"]);
    assert_eq!(check(), counters);
    // The full 131 MiB should be readable on both nodes without a second
    // copy in either working directory, including after a fresh transfer.
    let check_shared = || {
        for node in ["a", "b"] {
            let mut active = 0;
            for name in [".live-0", ".live-1"] {
                let path = root.join(node).join(name);
                if path.exists() {
                    active += 1;
                    assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{path:?}");
                }
            }
            assert_eq!(active, 1);
        }
    };
    check_shared();
    let same_checkpoints = || {
        let a = fs::read(root.join("a/format")).unwrap();
        let b = fs::read(root.join("b/format")).unwrap();
        assert!(a.len() > 128 * MIB);
        assert!(
            a.strip_prefix(b"PulsarFS/8 lab primary\n").unwrap()
                == b.strip_prefix(b"PulsarFS/8 lab replica\n").unwrap()
        );
    };
    same_checkpoints();
    for server in [&a, &b] {
        let peak = peak_memory(server);
        assert!(peak < 64, "{peak} MiB");
    }
    drop(a);
    drop(b);

    let b = replica(root);
    let a = primary(root);
    assert_eq!(check(), counters);
    check_shared();
    refused(&["create", "v1/one-more"], b"");
    ok(root, &["append", "v2/f", ""]);
    drop(b);

    // A new B can only get this state from the transferred checkpoint.
    fs::rename(root.join("b"), root.join("old")).unwrap();
    let b = replica(root);
    assert_eq!(check(), counters);
    check_shared();
    same_checkpoints();
    ok(root, &["create", "v2/g"]);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    // Raising the limit takes effect immediately and survives a restart.
    ok(root, &["limit", "v1", "200M", "6000"]);
    ok(root, &["create", "v1/one-more"]);
    for server in [&a, &b] {
        let peak = peak_memory(server);
        assert!(peak < 64, "{peak} MiB");
    }
    drop(a);
    drop(b);
    let _b = replica(root);
    let _a = primary(root);
    assert!(
        String::from_utf8(ok(root, &["quota", "v1"]))
            .unwrap()
            .ends_with("inodes=5003 max_bytes=209715200 max_inodes=6000\n")
    );
}

#[test]
fn operator_lists_and_excludes_one_session() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let _b = replica(root);
    let _a = primary(root);
    // Postcard tag 13 encodes Request::OpenLocks, as sent by a mount.
    let open = || {
        let mut client = UnixStream::connect(root.join("a/api.sock")).unwrap();
        client.write_all(b"PF14\0\0\0\x01\x0d").unwrap();
        client.read_to_end(&mut Vec::new()).unwrap();
    };
    let list = || {
        let text = String::from_utf8(ok(root, &["sessions"])).unwrap();
        text.lines().map(String::from).collect::<Vec<_>>()
    };
    assert!(list().is_empty());
    open();
    open();
    let before = list();
    assert_eq!(before.len(), 2);
    let id = |line: &str| {
        let session = line.strip_prefix("session=").unwrap();
        session.split_once(' ').unwrap().0.to_string()
    };
    let rest = " node=none host=\"\" locks=0 mounts=0 last_seen=unknown verified=-";
    assert_eq!(before[0], format!("session={}{rest}", id(&before[0])));

    ok(root, &["fence", &id(&before[0])]);
    assert_eq!(list(), before[1..]);
    // A typing error must not look like a success.
    for wrong in [id(&before[0]).as_str(), "0", "x", "none"] {
        assert!(!feed(root, &["fence", wrong], b"").status.success());
    }
    assert_eq!(list(), before[1..]);
}
