//! Exercise the real deployment script and CLI with disposable SSH hosts.
//! Only the OS inventory, SSH transport and service manager are simulated.
mod lab;
use lab::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use tempfile::tempdir;

struct Hosts(PathBuf);
impl Drop for Hosts {
    fn drop(&mut self) {
        for unit in ["node", "peer", "witness", "preload"] {
            let pid = self.0.join(format!("{unit}.pid"));
            if let Ok(id) = fs::read_to_string(pid) {
                let _ = Command::new("kill").arg(id.trim()).status();
            }
        }
    }
}

fn hosts(c: &Cluster, survivor: &str) -> Hosts {
    let bin = c.path("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(BIN, bin.join("pulsarfs")).unwrap();
    let script = |name: &str, text: &str| {
        let path = bin.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{text}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    fs::write(c.path("forward.py"), include_bytes!("lab/forward.py")).unwrap();
    script(
        "cat",
        r#"if [ "${1-}" = /etc/machine-id ]; then
        case "$HOST" in
            C) echo cccccccccccccccccccccccccccccccc;;
            D) echo dddddddddddddddddddddddddddddddd;;
            E) echo eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee;;
            *) echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa;;
        esac
    else exec /bin/cat "$@"; fi"#,
    );
    script("findmnt", r#"echo "${DISK_OVERRIDE:-$HOST}""#);
    script("df", r#"echo "disk 1000 100 ${FREE:-9999999999}""#);
    script(
        "ssh",
        r#"shift 4
        export HOST=$1 HOME=$LAB/home-$1
        exec sh -c "$2""#,
    );
    script(
        "systemctl",
        r#"
        case "$2" in enable|disable) ;; *) exit 0;; esac
        unit=$4
        kind=${unit#pulsarfs-}
        kind=${kind%%-*}
        pid="$LAB/$kind.pid"
        if [ "$2" = disable ]; then
            if [ -f "$pid" ]; then
                kill "$(cat "$pid")" 2>/dev/null || true
                rm "$pid"
            fi
            exit 0
        fi
        if [ -f "$pid" ] && kill -0 "$(cat "$pid")" 2>/dev/null; then exit 0; fi
        args=$(sed -n 's/^ExecStart=//p' "$HOME/.config/systemd/user/$unit")
        set -- $args
        if [ "$1" = ssh ]; then
            shift
            set -- python3 "$LAB/forward.py" "$@"
        fi
        "$@" </dev/null >>"$LAB/units.log" 2>&1 &
        echo $! >"$pid"
    "#,
    );
    let cfg = serde_json::json!({
        "source":c.path(survivor),
        "witness":{"host":"C","dir":c.path("c")},
        "targets":[{"host":"D","dir":c.path("fresh"),"machine":"dddddddddddddddddddddddddddddddd","uuid":"d"}]
    });
    fs::write(c.path("plan"), cfg.to_string()).unwrap();
    Hosts(c.path(""))
}

fn replace(c: &Cluster, lost: &str) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(c.root.path())
        .args(["node", "replace", lost, "D", "--config", "plan"])
        .env("LAB", c.path(""))
        .env("HOST", "S")
        .env("HOME", c.path("home-S"))
        .env("PATH", format!("{}:/usr/bin:/bin", c.path("bin").display()))
        .env("PULSARFS_FAILPOINT", c.path("target.fail"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn result(c: &Cluster, out: Output) -> String {
    assert!(
        out.status.success(),
        "{out:?}\n{}\n{:?}",
        c.logs(),
        fs::read_to_string(c.path("units.log"))
    );
    String::from_utf8(out.stdout).unwrap()
}

fn run(lost: &'static str, degraded: bool) {
    let mut c = Cluster::at(tempdir().unwrap());
    let primary = c.writable();
    let survivor = other(lost);
    let _hosts = hosts(&c, survivor);
    c.ok(primary, &["volume", "notes", "8M", "100"]);
    c.ok(primary, &["create", "notes/file"]);
    c.ok(primary, &["chmod", "notes/file", "640"]);
    c.ok(primary, &["append", "notes/file", "before"]);
    c.ok(primary, &["compact"]);
    if degraded {
        c.ok(primary, &["degraded", "allow", "1h"]);
    }
    c.proven_after_compaction();
    c.stop(lost);
    let old = c.journal(lost);
    c.wait(survivor, "copies=1");
    if degraded {
        c.ok(survivor, &["append", "notes/file", "!"]);
    } else {
        c.refused(survivor, &["append", "notes/file", "?"]);
    }
    let dry = result(&c, replace(&c, lost).arg("--dry-run").output().unwrap());
    assert!(
        dry.contains("notes") && dry.contains("required=") && !c.path("fresh").exists(),
        "{dry}"
    );
    if !degraded {
        let fail = replace(&c, lost).env("FREE", "1").output().unwrap();
        assert!(
            String::from_utf8_lossy(&fail.stderr).contains("insufficient space"),
            "{fail:?}"
        );
        let fail = replace(&c, lost)
            .env("DISK_OVERRIDE", "D")
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&fail.stderr).contains("independent"),
            "{fail:?}"
        );
        fs::create_dir(c.path("fresh")).unwrap();
        fs::set_permissions(c.path("fresh"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(c.path("fresh/foreign"), "keep").unwrap();
        let fail = replace(&c, lost).output().unwrap();
        assert!(
            String::from_utf8_lossy(&fail.stderr).contains("foreign"),
            "{fail:?}"
        );
        assert_eq!(fs::read(c.path("fresh/foreign")).unwrap(), b"keep");
        fs::remove_file(c.path("fresh/foreign")).unwrap();
        assert_eq!(c.ok(survivor, &["cat", "notes/file"]), "before");
    }

    let first = replace(&c, lost).spawn().unwrap();
    let second = replace(&c, lost).spawn().unwrap();
    let outputs = [first, second].map(|child| result(&c, child.wait_with_output().unwrap()));
    assert!(outputs.iter().any(|o| o.contains("in progress")));
    for out in outputs {
        assert!(
            out.contains("copies=2 synchronous") && out.contains("lag=0"),
            "{out}"
        );
    }
    let new = "fresh/node";
    c.ok(survivor, &["append", "notes/file", "after"]);
    assert_eq!(c.journal(survivor), c.journal(new));
    c.stop("c");
    c.ok(survivor, &["append", "notes/file", "C"]);
    c.start("c");
    c.proven_after_compaction();
    c.stop(survivor);
    c.start(lost);
    c.wait(new, "role=primary");
    assert!(!c.status(lost).contains("role=primary"));
    assert_eq!(c.journal(lost), old);
    let api = format!("c/.ha/{lost}.api");
    let read = Command::new(BIN)
        .current_dir(c.root.path())
        .args(["cat", &api, "notes/file"])
        .output()
        .unwrap();
    assert_eq!(
        result(&c, read),
        if degraded {
            "before!afterC"
        } else {
            "beforeafterC"
        }
    );
    assert_eq!(c.ok(new, &["stat", "notes/file", "mode"]).trim(), "640");
    c.start(survivor);
    c.wait(new, "copies=2");
    c.ok(new, &["append", "notes/file", "D"]);
    assert_eq!(c.journal(survivor), c.journal(new));
}

#[test]
fn replace_a_strict() {
    run("a", false)
}
#[test]
fn replace_b_degraded() {
    run("b", true)
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_command_and_target_resume_the_same_disk() {
    let mut c = Cluster::at(tempdir().unwrap());
    let primary = c.writable();
    let lost = other(primary);
    let _hosts = hosts(&c, primary);
    c.ok(primary, &["create", "file"]);
    c.ok(primary, &["append", "file", "data"]);
    c.ok(primary, &["compact"]);
    c.ok(primary, &["degraded", "allow", "1h"]);
    c.stop(lost);
    c.wait(primary, "copies=1");
    c.arm("target", "received");
    let out = replace(&c, lost).output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    let disk = fs::read(c.path("fresh/disk")).unwrap();
    assert!(c.path("fresh/node/.transfer").exists(), "{out:?}");
    c.ok(primary, &["append", "file", "during"]);
    fs::remove_file(c.path("target.fail")).unwrap();
    fs::remove_file(c.path("node.pid")).unwrap();
    result(&c, replace(&c, lost).output().unwrap());
    assert_eq!(fs::read(c.path("fresh/disk")).unwrap(), disk);
    assert_eq!(c.journal(primary), c.journal("fresh/node"));
    assert!(
        fs::read_to_string(c.path("units.log"))
            .unwrap()
            .contains("resumes at byte")
    );
}

#[test]
fn existing_instance_client_uses_its_witness_connection_after_both_original_hosts_stop() {
    let c = Cluster {
        root: tempdir().unwrap(),
        a: None,
        b: None,
        witness: None,
    };
    fs::write(
        c.path("hosts"),
        "a roles=data\nb roles=data\nc roles=witness\nclient\n",
    )
    .unwrap();
    let mut servers = std::collections::BTreeMap::new();
    for host in ["a", "b", "c", "client"] {
        std::os::unix::fs::symlink(
            format!("{host}/cluster.sock"),
            c.path(&format!("{host}.sock")),
        )
        .unwrap();
        let process = Command::new(BIN)
            .current_dir(c.root.path())
            .args(["instance", host, "lab", host, "hosts", "."])
            .env("PULSARFS_MACHINE", host)
            .stderr(fs::File::create(c.path(&format!("{host}.err"))).unwrap())
            .spawn()
            .unwrap();
        servers.insert(host, Server(process));
    }
    let deadline = std::time::Instant::now() + PATIENCE;
    let primary = loop {
        if let Some(id) = ["a", "b"]
            .into_iter()
            .find(|id| c.status(&format!("{id}/data")).contains("copies=2"))
        {
            break id;
        }
        assert!(std::time::Instant::now() < deadline, "{}", c.logs());
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let lost = other(primary);
    let source = format!("{primary}/data");
    let _hosts = hosts(&c, &source);
    let mut cfg: serde_json::Value =
        serde_json::from_slice(&fs::read(c.path("plan")).unwrap()).unwrap();
    cfg["witness"]["dir"] = serde_json::json!(c.path("c/witness"));
    fs::write(c.path("plan"), cfg.to_string()).unwrap();
    c.ok(&source, &["create", "f"]);
    servers.remove(lost);
    c.wait(&source, "copies=1");
    result(&c, replace(&c, lost).output().unwrap());
    c.ok(&source, &["append", "f", "new"]);
    c.proven_after_compaction();
    servers.remove(primary);
    c.wait("fresh/node", "role=primary");
    for api in [
        format!("client/{lost}.sock.via-c"),
        "client/submit.sock".into(),
    ] {
        let out = Command::new(BIN)
            .current_dir(c.root.path())
            .args(["cat", &api, "f"])
            .output()
            .unwrap();
        assert_eq!(result(&c, out), "new");
    }
}

fn manage(c: &Cluster, action: &str) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(c.root.path())
        .args(["node", action, "D", "--config", "plan"])
        .env("LAB", c.path(""))
        .env("HOST", "S")
        .env("HOME", c.path("home-S"))
        .env("PATH", format!("{}:/usr/bin:/bin", c.path("bin").display()))
        .stdin(Stdio::null());
    if action == "prepare" {
        cmd.args(["--preload", "8M"]);
    }
    cmd.output().unwrap()
}

#[test]
fn removing_a_managed_reserve_revokes_it_and_stops_its_services() {
    let c = Cluster::at(tempdir().unwrap());
    let primary = c.writable();
    let _hosts = hosts(&c, primary);
    result(&c, manage(&c, "prepare"));
    result(&c, manage(&c, "remove"));
    result(&c, manage(&c, "remove"));
    for kind in ["node", "preload", "witness"] {
        assert!(!c.path(&format!("{kind}.pid")).exists());
    }
    let list = Command::new(BIN)
        .current_dir(c.root.path())
        .args(["standby", "status", "c/witness.sock", "lab"])
        .output()
        .unwrap();
    assert!(result(&c, list).is_empty());
    assert!(c.path("fresh/node/standby").is_file());
    c.ok(primary, &["create", "still-writable"]);
}

#[test]
fn managed_reserve_survives_loss_of_the_preparing_host() {
    let mut c = Cluster::at(tempdir().unwrap());
    let primary = c.writable();
    let survivor = other(primary);
    let _hosts = hosts(&c, primary);
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["append", "f", "before"]);
    c.ok(primary, &["compact"]);
    result(&c, manage(&c, "prepare"));
    let disk = fs::read(c.path("fresh/disk")).unwrap();
    result(&c, manage(&c, "prepare"));
    assert_eq!(disk, fs::read(c.path("fresh/disk")).unwrap());
    assert!(!c.path("fresh/node/api.sock").exists());
    let deadline = std::time::Instant::now() + PATIENCE;
    while !result(&c, manage(&c, "check")).contains("preparation=ready") {
        assert!(std::time::Instant::now() < deadline, "{}", c.logs());
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // Stop only the preload route, as if its originating machine failed.
    let pid = fs::read_to_string(c.path("preload.pid")).unwrap();
    Command::new("kill").arg(pid.trim()).status().unwrap();
    fs::remove_file(c.path("preload.pid")).unwrap();
    c.ok(primary, &["append", "f", "!"]);
    c.proven_after_compaction();
    c.stop(primary);
    c.wait(survivor, "role=primary");
    let mut cfg: serde_json::Value =
        serde_json::from_slice(&fs::read(c.path("plan")).unwrap()).unwrap();
    cfg["source"] = serde_json::json!(c.path(survivor));
    fs::write(c.path("plan"), cfg.to_string()).unwrap();
    let output = result(&c, replace(&c, primary).output().unwrap());
    assert!(
        output.contains("incremental catch-up") && output.contains("copies=2 synchronous"),
        "{output}"
    );
    result(&c, replace(&c, primary).output().unwrap());
    c.stop(survivor);
    c.wait("fresh/node", "role=primary");
    assert_eq!(c.ok("fresh/node", &["cat", "f"]), "before!");
    replace_from_promoted_reserve(&mut c, survivor, cfg);
}

// D is now the primary. Bring its peer back for preparation, then
// replace that peer from D without moving any sockets or data.
fn replace_from_promoted_reserve(c: &mut Cluster, survivor: &str, mut cfg: serde_json::Value) {
    c.start(survivor);
    c.wait("fresh/node", "copies=2");
    let root = c.path("");
    let lab = root.join("second");
    fs::create_dir(&lab).unwrap();
    fs::copy(c.path("forward.py"), lab.join("forward.py")).unwrap();
    let _next_hosts = Hosts(lab.clone());
    cfg["source"] = serde_json::json!(c.path("fresh/node"));
    cfg["targets"][0] = serde_json::json!({
        "host":"E", "dir":c.path("unused"), "machine":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", "uuid":"e"
    });
    fs::write(c.path("plan"), cfg.to_string()).unwrap();
    let on_d = |args: &[&str]| {
        let out = Command::new(BIN)
            .current_dir(&root)
            .arg("node")
            .args(args)
            .args(["--config", "plan"])
            .env("LAB", &lab)
            .env("HOST", "D")
            .env("HOME", lab.join("home-D"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} {out:?} {:?}",
            fs::read_to_string(lab.join("units.log"))
        );
        String::from_utf8(out.stdout).unwrap()
    };
    on_d(&["prepare", "E"]);
    on_d(&["check", "E"]);
    on_d(&["remove", "E"]);
    assert!(!lab.join("preload.pid").exists());
    cfg["targets"][0]["dir"] = serde_json::json!(c.path("next"));
    fs::write(c.path("plan"), cfg.to_string()).unwrap();
    on_d(&["prepare", "E", "--preload", "8M"]);
    let deadline = std::time::Instant::now() + PATIENCE;
    while !on_d(&["check", "E"]).contains("preparation=ready") {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    c.ok("fresh/node", &["append", "f", "again"]);
    c.stop(survivor);
    c.wait("fresh/node", "copies=1");
    let replace_peer = ["replace", survivor, "E"];
    assert!(on_d(&replace_peer).contains("copies=2 synchronous"));
    assert!(on_d(&replace_peer).contains("copies=2 synchronous"));
    assert!(c.path("fresh/node/member/.ha/current").is_file());
    assert!(!c.path("fresh/node/.ha").exists());
    c.ok("fresh/node", &["append", "f", "!"]);
    assert_eq!(c.ok("fresh/node", &["cat", "f"]), "before!again!");
    let pid = fs::read_to_string(c.path("node.pid")).unwrap();
    assert!(
        Command::new("kill")
            .arg(pid.trim())
            .status()
            .unwrap()
            .success()
    );
    fs::remove_file(c.path("node.pid")).unwrap();
    c.wait("next/node", "role=primary");
    assert_eq!(c.ok("next/node", &["cat", "f"]), "before!again!");
}
