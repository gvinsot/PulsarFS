//! The script `deploy/pulsarfs-node` below a temporary root directory. Its
//! commands for the system are simulated, but keys, versions and journals are
//! real. `tests/deployment.sh` checks the same on real machines.
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_pulsarfs");
const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/pulsarfs-node");

#[test]
fn local_docker_launcher_reopens_both_copies_after_driver_failure() {
    let home = tempfile::tempdir().unwrap();
    let release = home.path().join("release");
    fs::create_dir(&release).unwrap();
    std::os::unix::fs::symlink(BIN, release.join("pulsarfs")).unwrap();
    // Use real storage services. Replace the build and privileged calls,
    // including the foreground driver, in this shell only.
    let run = |action: &str, security: &str| {
        Command::new("sh")
            .arg("-c")
            .arg(
                r#"
cargo() { test "$*" = "build --locked --release"; }
sudo() {
    case "$1" in
        test|mkdir) return 0 ;;
        docker) echo "linux [$SECURITY]" ;;
        */pulsarfs)
            test "$2" = docker
            test "$4" = /srv/pulsarfs-local
            if [ "$ACTION" = write ]; then
                "$1" create "$3" /note
                "$1" write "$3" /note 0 persistent
                return 42
            fi
            "$1" cat "$3" /note ;;
        *) return 1 ;;
    esac
}
. scripts/docker-local.sh
"#,
            )
            .env("HOME", home.path())
            .env("CARGO_TARGET_DIR", home.path())
            .env("ACTION", action)
            .env("SECURITY", security)
            .output()
            .unwrap()
    };
    for option in ["name=rootless", "name=userns"] {
        let out = run("write", option);
        assert!(String::from_utf8_lossy(&out.stderr).contains("rootful Docker"));
        assert!(!home.path().join(".pulsarfs-local").exists());
    }
    let first = run("write", "");
    assert_eq!(first.status.code(), Some(42), "{first:?}");
    let second = run("read", "");
    assert!(second.status.success(), "{second:?}");
    assert_eq!(second.stdout, b"persistent");
}

/// `systemctl` only writes down what it would do, and remembers what runs.
const SYSTEMCTL: &str = r#"
echo "$*" >> "$PULSARFS_TEST_ROOT/calls"
running=$PULSARFS_TEST_ROOT/running
touch "$running"
units=$PULSARFS_TEST_ROOT/etc/systemd/system
command=$1
shift
now=no
names=""
for arg in "$@"; do
    case $arg in --now) now=yes ;; -*) ;; *) names="$names $arg" ;; esac
done
for name in $names; do
    case $command in
        is-active) grep -qx "$name" "$running"; exit ;;
        start | restart) grep -qx "$name" "$running" || echo "$name" >> "$running" ;;
        enable) mkdir -p "$units/multi-user.target.wants"
            ln -sf "../$name" "$units/multi-user.target.wants/$name" ;;
        disable) rm -f "$units/multi-user.target.wants/$name" ;;
    esac
    if [ "$command" = stop ] || [ "$now" = yes ]; then
        grep -vx "$name" "$running" > "$running.new"
        mv "$running.new" "$running"
    fi
done
exit 0
"#;

/// One container uses a volume while the file `container` exists.
const DOCKER: &str = r#"
case $1 in
    ps) test ! -e "$PULSARFS_TEST_ROOT/no-docker" || exit 1
        test ! -e "$PULSARFS_TEST_ROOT/container" || echo c1 ;;
    inspect) echo " local  pulsarfs " ;;
    *) echo "linux []" ;;
esac
"#;

const TOOLS: [(&str, &str); 10] = [
    ("systemctl", SYSTEMCTL),
    ("useradd", "exit 0"),
    ("chown", "exit 0"),
    ("pkill", "exit 1"),
    ("systemd-tmpfiles", "exit 0"),
    ("docker", DOCKER),
    ("runuser", "shift 3; exec \"$@\""),
    // The user of the test owns everything.
    (
        "id",
        "if [ \"$1\" = -u ] && [ $# = 1 ]; then echo 0; else exec /usr/bin/id -u; fi",
    ),
    ("stat", "echo ext2/ext3"),
    ("sshd", "echo allowstreamlocalforwarding yes"),
];

struct Machine {
    tmp: TempDir,
}

impl Machine {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let machine = Self { tmp };
        for dir in [
            "bin",
            "site",
            "etc/ssh",
            "etc/systemd/system",
            "etc/tmpfiles.d",
            "etc/modules-load.d",
            "run/systemd/system",
            "usr/local/bin",
            "var/lib",
        ] {
            fs::create_dir_all(machine.path(dir)).unwrap();
        }
        for (name, body) in TOOLS {
            let path = machine.path("bin").join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let key = machine.path("etc/ssh/ssh_host_ed25519_key");
        let made = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(key)
            .status();
        assert!(made.unwrap().success());
        machine.site("site.conf", "CLUSTER=test\nDOCKER=no\n");
        machine.site(
            "hosts",
            "recovery=automatic\nm1 roles=data,witness\nm2 roles=data # second\nm3\n",
        );
        // Any other public keys.
        let own = machine.ok(&["keys", "m1", "10.0.0.1"]);
        let peer = |name: &str, fill: &str| {
            let key = |end: &str| format!("AAAAC3NzaC1lZDI1NTE5AAAA{}{end}", fill.repeat(42));
            format!("{name} {name}.example 2222 {} {}\n", key("A"), key("B"))
        };
        let peers = [own, peer("m2", "x"), peer("m3", "y")].concat();
        machine.site("peers", &peers);
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn site(&self, name: &str, text: &str) {
        fs::write(self.path("site").join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn run(&self, args: &[&str]) -> Output {
        let path = std::env::var("PATH").unwrap();
        let path = format!("{}:{path}:/usr/sbin", self.path("bin").display());
        Command::new("sh")
            .arg(SCRIPT)
            .args(args)
            .current_dir(self.tmp.path())
            .env("PATH", path)
            .env("PULSARFS_TEST_ROOT", self.tmp.path())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {error}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn refused(&self, args: &[&str], text: &str) {
        let out = self.run(args);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(error.contains(text), "{args:?}: {error}");
    }

    fn install(&self) {
        self.ok(&["install", "site", "m1", BIN]);
    }

    fn version(&self, link: &str) -> Option<PathBuf> {
        fs::read_link(self.path("usr/local/lib/pulsarfs").join(link)).ok()
    }

    /// Another executable with the same behavior, except for `diagnose`.
    fn other_version(&self, name: &str, diagnose: &str) -> String {
        let path = self.path(name);
        let text = format!(
            "#!/bin/sh\nif [ \"$1\" = diagnose ]; then {diagnose}; fi\nexec {BIN} \"$@\"\n"
        );
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().into()
    }

    /// Everything that an installation writes, with its time.
    fn files(&self) -> Vec<(PathBuf, i64, i64, u64)> {
        let mut files = Vec::new();
        let mut dirs = ["etc", "usr", "var"].map(|dir| self.path(dir)).to_vec();
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = path.symlink_metadata().unwrap();
                if meta.is_dir() {
                    dirs.push(path);
                } else if meta.is_file() {
                    files.push((path, meta.mtime(), meta.mtime_nsec(), meta.ino()));
                }
            }
        }
        files.sort();
        files
    }

    fn mode(&self, name: &str) -> u32 {
        let meta = self.path(name).metadata();
        meta.unwrap_or_else(|e| panic!("{name}: {e}")).mode() & 0o7777
    }
}

#[test]
fn a_second_installation_changes_nothing() {
    let m = Machine::new();
    m.install();
    assert_eq!(m.mode("etc/pulsarfs/ssh/id_ed25519"), 0o600);
    assert_eq!(m.mode("var/lib/pulsarfs/instance"), 0o700);
    let login = m.read("var/lib/pulsarfs-ssh/.ssh/authorized_keys");
    assert_eq!(login.lines().count(), 2);
    for line in login.lines() {
        // Neither a shell nor TCP, and only one socket.
        assert!(line.starts_with("restrict,port-forwarding,"), "{line}");
        assert!(line.contains(r#"permitopen="[/run/pulsarfs/gate/cluster.sock]:*""#));
        assert!(line.contains(r#"command="/bin/false""#), "{line}");
    }
    let known = m.read("etc/pulsarfs/ssh/m2.known");
    assert!(known.starts_with("m2 ssh-ed25519 AAAA"), "{known}");
    let connection = m.read("etc/pulsarfs/ssh/m2.conf");
    assert!(connection.contains("StrictHostKeyChecking yes"));

    let (before, calls) = (m.files(), m.read("calls"));
    m.install();
    m.ok(&["install", "site", "m1"]);
    assert_eq!(m.files(), before);
    let again = m.read("calls")[calls.len()..].to_string();
    assert!(
        !again.contains("restart") && !again.contains("stop"),
        "{again}"
    );
    assert!(!again.contains("daemon-reload"), "{again}");
}

#[test]
fn a_new_list_only_changes_the_affected_connections() {
    let m = Machine::new();
    m.install();
    let (hosts, peers) = (m.read("site/hosts"), m.read("site/peers"));
    let calls = m.read("calls").len();
    m.site("hosts", &hosts.replace("m3\n", ""));
    m.site("peers", &peers.replace("m2.example", "10.0.0.2"));
    m.ok(&["install", "site", "m1"]);
    let new = m.read("calls")[calls..].to_string();
    assert!(new.contains("restart pulsarfs-tunnel@m2.service"), "{new}");
    assert!(
        new.contains("disable --now pulsarfs-tunnel@m3.service"),
        "{new}"
    );
    assert!(!new.contains("restart pulsarfs-instance"), "{new}");
    assert!(!m.path("etc/pulsarfs/ssh/m3.conf").exists());
    let login = m.read("var/lib/pulsarfs-ssh/.ssh/authorized_keys");
    assert!(login.contains(" m2") && !login.contains(" m3"), "{login}");
}

#[test]
fn mistakes_are_refused_before_any_change() {
    let m = Machine::new();
    let install = ["install", "site", "m1", BIN];
    let peers = m.read("site/peers");
    m.refused(&["install", "site", "m1"], "needs BINARY");
    m.refused(&["install", "site", "m9", BIN], "m9 is not in");
    m.refused(&["install", "site", "m1", "/bin/true"], "too old");
    for (name, text, error) in [
        ("site.conf", "CLUSTER=a b\n", "unexpected line"),
        (
            "site.conf",
            "CLUSTER=test\nDIR=/srv/../etc\n",
            "invalid path",
        ),
        (
            "site.conf",
            "CLUSTER=test\nDIR=/srv/a\nMOUNT=/srv/a/b\n",
            "must be separate",
        ),
        ("hosts", "m1\nm4\n", "m4 is in"),
        ("peers", "m1 a 22 b c\n", "Ed25519 public keys"),
        (
            "peers",
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
            "private key",
        ),
    ] {
        let old = m.read(&format!("site/{name}"));
        m.site(name, text);
        m.refused(&install, error);
        m.site(name, &old);
    }
    m.site(
        "peers",
        &format!("{peers}{}", peers.lines().next().unwrap()),
    );
    m.refused(&install, "twice");
    // The line of this machine has the key of another one.
    let key = |line: usize| peers.lines().nth(line).unwrap().rsplit(' ').next().unwrap();
    m.site("peers", &peers.replace(key(0), &key(1).replace('x', "z")));
    m.refused(&install, "not the one of this machine");
    assert!(!m.path("etc/pulsarfs/node.conf").exists());
    assert!(!m.path("var/lib/pulsarfs/instance").exists());
}

#[test]
fn a_machine_keeps_its_cluster_and_never_replaces_a_lost_directory() {
    let m = Machine::new();
    m.install();
    let conf = m.read("site/site.conf");
    m.site("site.conf", &conf.replace("test", "other"));
    m.refused(&["install", "site", "m1"], "CLUSTER=test, not other");
    m.site("site.conf", &conf);
    // For example, the disk is not mounted.
    let dir = m.path("var/lib/pulsarfs/instance");
    fs::rename(&dir, m.path("away")).unwrap();
    m.refused(&["install", "site", "m1", BIN], "lost its identity");
    assert!(!dir.exists());
}

#[test]
fn the_driver_shows_its_mount_to_docker_and_starts_before_it() {
    let m = Machine::new();
    fs::create_dir(m.path("dev")).unwrap();
    // The check of /dev/fuse needs a character device.
    std::os::unix::fs::symlink("/dev/null", m.path("dev/fuse")).unwrap();
    m.site("site.conf", "CLUSTER=test\nMOUNT=/srv/volumes\n");
    m.install();
    let unit = m.read("etc/systemd/system/pulsarfs-docker.service");
    assert!(unit.contains("\nBefore=docker.service\n"));
    assert!(unit.contains("docker --pool test /var/lib/pulsarfs/instance/pool /srv/volumes\n"));
    for option in [
        "ProtectSystem=",
        "PrivateTmp=",
        "ProtectHome=",
        "PrivateDevices=",
    ] {
        assert!(
            !unit.lines().any(|line| line.starts_with(option)),
            "{option}"
        );
    }
    // Docker must never be necessary for the storage.
    for name in ["pulsarfs-instance.service", "pulsarfs-tunnel@.service"] {
        let unit = m.read(&format!("etc/systemd/system/{name}"));
        assert!(!unit.contains("docker.service"), "{name}");
        assert!(unit.contains("\nProtectSystem=strict\n"), "{name}");
    }
    // Containers of this start of the computer still use a volume.
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let state = |boot: &str, mounts: &str| {
        let text = format!(r#"{{"boot":"{}","mounts":[{mounts}]}}"#, boot.trim());
        fs::write(m.path("srv/volumes.state/state.json"), text).unwrap();
    };
    fs::create_dir_all(m.path("srv/volumes.state")).unwrap();
    fs::write(m.path("no-docker"), "").unwrap();
    state(&boot, r#"{"volume":"v"}"#);
    m.refused(&["stop"], "containers use volumes");
    state("earlier", r#"{"volume":"v"}"#);
    m.ok(&["stop"]);
    // Docker knows better: the driver has missed the end of a container.
    fs::remove_file(m.path("no-docker")).unwrap();
    state(&boot, r#"{"volume":"v","id":"[1]"}"#);
    fs::write(m.path("container"), "").unwrap();
    m.refused(&["stop"], "containers use volumes");
    assert!(m.read("srv/volumes.state/state.json").contains("[1]"));
    fs::remove_file(m.path("container")).unwrap();
    m.ok(&["stop"]);
    let saved = m.read("srv/volumes.state/state.json");
    assert!(saved.ends_with(r#""mounts":[]}"#), "{saved}");
    assert!(saved.contains(boot.trim()), "{saved}");
}

#[test]
fn an_interrupted_upgrade_continues_and_can_be_reverted() {
    let m = Machine::new();
    m.install();
    let first = m.version("current").unwrap();
    let other = m.other_version("new", ":");
    m.ok(&["install", "site", "m1", &other]);
    let second = m.version("next").unwrap();
    assert_eq!(m.version("current").unwrap(), first);
    // A running service is never replaced.
    m.refused(&["start"], "stop` first");
    m.ok(&["stop"]);
    assert!(m.path("etc/pulsarfs/stopped").exists());

    // The power fails between the two links.
    let lib = m.path("usr/local/lib/pulsarfs");
    std::os::unix::fs::symlink(&first, lib.join("previous")).unwrap();
    m.ok(&["start"]);
    assert_eq!(m.version("current").unwrap(), second);
    assert_eq!(m.version("previous").unwrap(), first);
    assert_eq!(m.version("next"), None);
    assert!(!m.path("etc/pulsarfs/stopped").exists());

    // The same between the last link and the end.
    m.ok(&["stop"]);
    std::os::unix::fs::symlink(&second, lib.join("next")).unwrap();
    m.ok(&["start"]);
    assert_eq!(m.version("previous").unwrap(), first);

    m.refused(&["rollback"], "stop` first");
    m.ok(&["stop"]);
    m.ok(&["rollback"]);
    m.ok(&["start"]);
    assert_eq!(m.version("current").unwrap(), first);
    assert_eq!(m.version("previous").unwrap(), second);
}

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Write to a copy in the directory of the stopped instance.
fn write_copy(m: &Machine, text: &str) {
    let dir = m.path("var/lib/pulsarfs/instance/data");
    let peer = m.path("peer");
    let serve = |args: &[&Path]| {
        let mut command = Command::new(BIN);
        command.args(args).stderr(Stdio::null());
        Service(command.spawn().unwrap())
    };
    let _replica = serve(&[Path::new("replica"), &peer, Path::new("test")]);
    let _primary = serve(&[
        Path::new("primary"),
        &dir,
        Path::new("test"),
        &peer.join("replica.sock"),
    ]);
    let begun = Instant::now();
    let api = dir.join("api.sock");
    let run = |args: [&str; 2]| {
        let mut command = Command::new(BIN);
        command.arg(args[0]).arg(&api).arg(args[1]);
        command.stderr(Stdio::null()).stdout(Stdio::null());
        command.status().unwrap().success()
    };
    while !run(["mkdir", text]) {
        assert!(begun.elapsed() < Duration::from_secs(20), "no write");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_rollback_never_loses_a_confirmed_change() {
    let m = Machine::new();
    // The old version cannot read what the new one has written.
    let old = m.other_version("old", "exit 1");
    m.ok(&["install", "site", "m1", &old]);
    m.ok(&["stop"]);
    write_copy(&m, "before");
    let before = m.ok(&["backup"]);
    let before = before.trim();
    m.ok(&["install", "site", "m1", BIN]);
    m.ok(&["start"]);
    m.ok(&["stop"]);
    m.refused(&["rollback"], "cannot read data");

    // Make the old version readable again, to reach the other checks.
    let old = m
        .path("usr/local/lib/pulsarfs")
        .join(m.version("previous").unwrap());
    fs::write(
        old.join("pulsarfs"),
        format!("#!/bin/sh\nexec {BIN} \"$@\"\n"),
    )
    .unwrap();
    m.ok(&["rollback", before]);
    let kept = |m: &Machine| {
        let names = fs::read_dir(m.path("var/lib/pulsarfs")).unwrap();
        let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
        names
            .filter(|name| name.starts_with("instance.kept-"))
            .count()
    };
    // Another machine could still refuse, so nothing has changed yet.
    assert_eq!(kept(&m), 0);
    m.ok(&["start"]);
    assert_eq!(kept(&m), 1);
    m.ok(&["stop"]);
    // The power fails between the two renames.
    m.ok(&["rollback", before]);
    let dir = m.path("var/lib/pulsarfs/instance");
    fs::rename(&dir, m.path("var/lib/pulsarfs/instance.restore")).unwrap();
    m.ok(&["start"]);
    assert_eq!(kept(&m), 1);
    assert!(dir.join("instance").exists());
    m.ok(&["stop"]);
    // The new version has confirmed one more change.
    write_copy(&m, "after");
    m.refused(&["rollback", before], "would lose confirmed changes");
    assert_eq!(kept(&m), 1);
    m.ok(&["rollback"]);
}
