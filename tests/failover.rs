//! Two copies and a witness as separate processes. The tests stop them at
//! exact steps, and check what the elected copy shows and accepts.
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{TempDir, tempdir, tempdir_in};

const BIN: &str = env!("CARGO_BIN_EXE_pulsarfs");
const PATIENCE: Duration = Duration::from_secs(40);

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Cluster {
    root: TempDir,
    a: Option<Server>,
    b: Option<Server>,
    witness: Option<Server>,
}

/// A promotion synchronizes a few small files. On a busy disk each one can take
/// many seconds, which hides the delay of the protocol. Processes that stop do
/// not lose data in memory. Set `TMPDIR` to use a disk.
fn directory() -> TempDir {
    let memory = Path::new("/dev/shm");
    if std::env::var_os("TMPDIR").is_none() && memory.is_dir() {
        return tempdir_in(memory).unwrap();
    }
    tempdir().unwrap()
}

fn other(name: &'static str) -> &'static str {
    if name == "a" { "b" } else { "a" }
}

impl Cluster {
    /// Start everything and wait until changes are possible.
    fn new() -> Self {
        let mut cluster = Self {
            root: directory(),
            a: None,
            b: None,
            witness: None,
        };
        cluster.start("c");
        cluster.start("a");
        cluster.start("b");
        cluster.writable();
        cluster
    }

    /// The same, but with the given copy as primary.
    fn led_by(name: &'static str) -> Self {
        let mut cluster = Self::new();
        let first = cluster.writable();
        if first != name {
            cluster.stop(first);
            cluster.wait(name, "role=primary");
            cluster.start(first);
            assert_eq!(cluster.writable(), name);
        }
        cluster
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn slot(&mut self, name: &str) -> &mut Option<Server> {
        match name {
            "a" => &mut self.a,
            "b" => &mut self.b,
            _ => &mut self.witness,
        }
    }

    fn start(&mut self, name: &str) {
        let args = match name {
            "c" => ["witness", "c", "lab"].map(String::from).to_vec(),
            _ => {
                let peer = if name == "a" { "b" } else { "a" };
                self.connect(name, peer);
                let links = [format!("{name}-{peer}"), format!("{name}-c")];
                ["node", name, "lab", name, &links[0], &links[1]]
                    .map(String::from)
                    .to_vec()
            }
        };
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.path(&format!("{name}.err")))
            .unwrap();
        let child = Command::new(BIN)
            .current_dir(self.root.path())
            .args(args)
            .env("PULSARFS_FAILPOINT", self.path(&format!("{name}.fail")))
            .stderr(log)
            .spawn()
            .unwrap();
        *self.slot(name) = Some(Server(child));
    }

    /// Each copy reaches the others through links, like through tunnels.
    fn connect(&self, name: &str, peer: &str) {
        for (link, target) in [
            (format!("{name}-{peer}"), format!("{peer}/peer.sock")),
            (format!("{name}-c"), "c/witness.sock".into()),
        ] {
            if !self.path(&link).is_symlink() {
                symlink(target, self.path(&link)).unwrap();
            }
        }
    }

    /// Cut all connections of a copy, which keeps running.
    fn isolate(&self, name: &'static str) {
        for link in [
            format!("{name}-c"),
            format!("{name}-{}", other(name)),
            format!("{}-{name}", other(name)),
        ] {
            fs::remove_file(self.path(&link)).unwrap();
        }
    }

    /// Like a power failure of the process: SIGKILL.
    fn stop(&mut self, name: &str) {
        self.slot(name).take().expect("not running");
    }

    fn signal(&mut self, name: &str, signal: &str) {
        let pid = self.slot(name).as_ref().unwrap().0.id().to_string();
        let status = Command::new("kill").args([signal, &pid]).status();
        assert!(status.unwrap().success());
    }

    fn arm(&self, name: &str, step: &str) {
        fs::write(self.path(&format!("{name}.fail")), step).unwrap();
    }

    /// Wait for the process to reach the armed step, then disarm it.
    fn crashed(&mut self, name: &str) {
        let deadline = Instant::now() + PATIENCE;
        let mut server = self.slot(name).take().unwrap();
        let status = loop {
            if let Some(status) = server.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "{name} did not reach the step");
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(99), "{}", self.logs());
        fs::remove_file(self.path(&format!("{name}.fail"))).unwrap();
    }

    fn run(&self, name: &str, args: &[&str]) -> Output {
        Command::new(BIN)
            .current_dir(self.root.path())
            .arg(args[0])
            .arg(format!("{name}/api.sock"))
            .args(&args[1..])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, name: &str, args: &[&str]) -> String {
        let out = self.run(name, args);
        assert!(
            out.status.success(),
            "{name} {args:?}: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            self.logs()
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn refused(&self, name: &str, args: &[&str]) {
        let out = self.run(name, args);
        assert!(!out.status.success(), "{name} {args:?} succeeded");
    }

    /// Empty if the node is not running.
    fn status(&self, name: &str) -> String {
        String::from_utf8(self.run(name, &["status"]).stdout).unwrap()
    }

    fn wait(&self, name: &str, text: &str) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let status = self.status(name);
            if status.contains(text) {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "no {text:?} on {name}: {status}\n{}",
                self.logs()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn primaries(&self) -> Vec<&'static str> {
        let statuses = ["a", "b"].map(|name| (name, self.status(name)));
        let primary = |status: &str| status.contains("role=primary");
        let found = statuses.iter().filter(|(_, status)| primary(status));
        found.map(|(name, _)| *name).collect()
    }

    /// Wait until exactly one copy accepts changes, and return it.
    fn writable(&self) -> &'static str {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let primaries = self.primaries();
            assert!(primaries.len() < 2, "two primaries\n{}", self.logs());
            if let [name] = primaries[..]
                && self.status(name).contains("access=write")
            {
                return name;
            }
            assert!(Instant::now() < deadline, "not writable\n{}", self.logs());
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn logs(&self) -> String {
        ["a", "b", "c"]
            .map(|name| {
                let log = fs::read_to_string(self.path(&format!("{name}.err")));
                format!("--- {name}: {}\n{}", self.status(name), log.unwrap())
            })
            .concat()
    }

    fn journal(&self, name: &str) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(self.path(name))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .map(|path| {
                let bytes = fs::read(&path).unwrap();
                (path.file_name().unwrap().into(), bytes)
            })
            .collect();
        files.sort();
        files
    }

    fn format(&self, name: &str) -> Vec<u8> {
        fs::read(self.path(name).join("format")).unwrap()
    }

    /// Wait until the external proof covers the last change.
    fn proven(&self, name: &str) {
        self.wait(name, "access=write");
        let seq = self.journal(name).len() as u64;
        let deadline = Instant::now() + PATIENCE;
        // Checksum, then the sequence number as a single byte.
        while fs::read(self.path("c/proof"))
            .ok()
            .map(|b| u64::from(b[32]))
            != Some(seq)
        {
            assert!(Instant::now() < deadline, "no proof\n{}", self.logs());
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn last(dir: &Path) -> PathBuf {
    let logs = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    logs.filter(|p| p.extension().is_some_and(|ext| ext == "log"))
        .max()
        .unwrap()
}

/// Lose the primary while it appends `two`, at a step of this change.
fn lose_primary(primary: &'static str, step: &str) {
    let replica = other(primary);
    let mut c = Cluster::led_by(primary);
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["append", "f", "one"]);
    if step == "acknowledged" {
        c.ok(primary, &["append", "f", "two"]);
        c.stop(primary);
    } else {
        c.arm(primary, step);
        c.refused(primary, &["append", "f", "two"]);
        c.crashed(primary);
    }
    let lost = Instant::now();
    let content = loop {
        let out = c.run(replica, &["cat", "f"]);
        if out.status.success() {
            break String::from_utf8(out.stdout).unwrap();
        }
        assert!(lost.elapsed() < PATIENCE, "no reads\n{}", c.logs());
        thread::sleep(Duration::from_millis(20));
    };
    let delay = lost.elapsed();
    println!("primary {primary} lost ({step}): reads resumed after {delay:?}");
    // The promise lasts 5 s. Allow a slow machine as much again.
    assert!(delay < Duration::from_secs(12), "{delay:?}\n{}", c.logs());

    let status = c.wait(replica, "access=read");
    assert!(status.contains("role=primary"), "{status}");
    assert!(status.contains("both copies"), "{status}");
    // Only the first step leaves the change on a single copy.
    let expected = if step == "published" { "one" } else { "onetwo" };
    assert_eq!(content, expected);
    // One copy must not accept changes, and must not even store them.
    let before = c.journal(replica);
    c.refused(replica, &["append", "f", "three"]);
    c.refused(replica, &["sync"]);
    assert_eq!(c.journal(replica), before);

    c.start(primary);
    assert_eq!(c.writable(), replica);
    // The old primary has recorded the append once: take it over, once.
    assert_eq!(c.ok(replica, &["cat", "f"]), "onetwo");
    c.refused(primary, &["cat", "f"]);
    c.ok(replica, &["append", "f", "three"]);
    assert_eq!(c.ok(replica, &["cat", "f"]), "onetwothree");
    assert_eq!(c.journal("a"), c.journal("b"));
    assert_eq!(c.journal("a").len(), 4);
}

#[cfg(debug_assertions)]
#[test]
fn primary_a_is_lost_before_replication() {
    lose_primary("a", "published");
}

#[cfg(debug_assertions)]
#[test]
fn primary_b_is_lost_before_replication() {
    lose_primary("b", "published");
}

#[cfg(debug_assertions)]
#[test]
fn primary_a_is_lost_after_the_other_copy_stored_the_change() {
    lose_primary("a", "replicated");
}

#[cfg(debug_assertions)]
#[test]
fn primary_b_is_lost_after_the_other_copy_stored_the_change() {
    lose_primary("b", "replicated");
}

#[test]
fn primary_a_is_lost_after_the_answer_to_the_client() {
    lose_primary("a", "acknowledged");
}

#[test]
fn primary_b_is_lost_after_the_answer_to_the_client() {
    lose_primary("b", "acknowledged");
}

/// Stop the promoted copy at a step, with and without the old primary.
#[cfg(debug_assertions)]
fn interrupt_promotion(step: &str) {
    let mut c = Cluster::new();
    let old = c.writable();
    let new = other(old);
    c.ok(old, &["create", "f"]);
    c.ok(old, &["append", "f", "data"]);
    let formats = [c.format("a"), c.format("b")];
    c.arm(new, step);
    c.stop(old);
    c.crashed(new);
    c.start(new);
    c.wait(new, "role=primary");
    assert_eq!(c.ok(new, &["cat", "f"]), "data");

    // Again, but now both copies start at the same time.
    c.stop(new);
    c.arm(new, step);
    c.start(new);
    c.crashed(new);
    c.start(old);
    c.start(new);
    let primary = c.writable();
    assert_eq!(c.ok(primary, &["cat", "f"]), "data");
    c.ok(primary, &["append", "f", "!"]);
    assert_eq!(c.primaries(), [primary]);
    c.wait(other(primary), "role=replica");
    assert_eq!(c.journal("a"), c.journal("b"));
    assert_eq!([c.format("a"), c.format("b")], formats);
}

#[cfg(debug_assertions)]
#[test]
fn promotion_is_interrupted_after_the_own_vote() {
    interrupt_promotion("voted");
}

#[cfg(debug_assertions)]
#[test]
fn promotion_is_interrupted_after_the_election() {
    interrupt_promotion("elected");
}

#[cfg(debug_assertions)]
#[test]
fn promotion_is_interrupted_after_the_new_role_is_stored() {
    interrupt_promotion("marked");
}

#[cfg(debug_assertions)]
#[test]
fn promotion_is_interrupted_before_the_first_answer() {
    interrupt_promotion("proven");
}

#[test]
fn an_old_or_empty_copy_waits_for_the_current_one() {
    for empty in [false, true] {
        let mut c = Cluster::new();
        let current = c.writable();
        let old = other(current);
        c.ok(current, &["create", "f"]);
        c.ok(current, &["append", "f", "data"]);
        c.proven(current);
        c.stop(old);
        c.stop(current);
        if empty {
            fs::remove_dir_all(c.path(old)).unwrap();
        } else {
            fs::remove_file(last(&c.path(old))).unwrap();
        }
        let before = if empty { 0 } else { 1 };
        c.start(old);
        let status = c.wait(old, "too old");
        assert!(status.contains("access=none"), "{status}");
        // It must not succeed later either.
        thread::sleep(Duration::from_secs(7));
        assert!(!c.status(old).contains("role=primary"), "{}", c.logs());
        c.refused(old, &["ls", "/"]);
        assert_eq!(c.journal(old).len(), before);

        c.start(current);
        assert_eq!(c.writable(), current);
        assert_eq!(c.ok(current, &["cat", "f"]), "data");
        c.ok(current, &["sync"]);
        assert_eq!(c.journal("a"), c.journal("b"));
    }
}

#[test]
fn a_damaged_copy_gives_up_its_mandate() {
    let mut c = Cluster::new();
    let current = c.writable();
    let damaged = other(current);
    c.ok(current, &["create", "f"]);
    c.ok(current, &["append", "f", "data"]);
    c.proven(current);
    let path = last(&c.path(damaged));
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, &bytes).unwrap();
    c.stop(current);
    let status = c.wait(damaged, "damaged and cannot become primary");
    assert!(status.contains("role=damaged"), "{status}");
    c.refused(damaged, &["cat", "f"]);
    assert_eq!(fs::read(&path).unwrap(), bytes);

    // The intact copy takes over again, but has nobody to replicate to.
    c.start(current);
    c.wait(current, "access=read");
    assert_eq!(c.ok(current, &["cat", "f"]), "data");
    c.refused(current, &["append", "f", "x"]);
}

#[cfg(debug_assertions)]
#[test]
fn an_uncertain_change_blocks_reads_until_the_other_copy_returns() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let replica = other(primary);
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["append", "f", "one"]);
    c.arm(primary, "published");
    c.refused(primary, &["append", "f", "two"]);
    c.crashed(primary);
    c.stop(replica);
    c.start(primary);
    let status = c.wait(primary, "uncertain history");
    assert!(status.contains("access=none"), "{status}");
    assert!(status.contains("keep both journals"), "{status}");
    c.refused(primary, &["cat", "f"]);
    assert_eq!(c.journal(primary).len(), 3);
    assert_eq!(c.journal(replica).len(), 2);

    c.start(replica);
    assert_eq!(c.writable(), primary);
    assert_eq!(c.ok(primary, &["cat", "f"]), "onetwo");
    assert_eq!(c.journal("a"), c.journal("b"));

    // Once the witness knows about the last change, one copy is sufficient.
    c.proven(primary);
    c.stop(replica);
    c.stop(primary);
    c.start(primary);
    c.wait(primary, "access=read");
    assert_eq!(c.ok(primary, &["cat", "f"]), "onetwo");
}

#[test]
fn a_suspended_primary_cannot_use_its_old_mandate() {
    let mut c = Cluster::new();
    let old = c.writable();
    let new = other(old);
    c.ok(old, &["create", "f"]);
    c.ok(old, &["append", "f", "one"]);
    c.signal(old, "-STOP");
    c.wait(new, "role=primary");
    assert_eq!(c.ok(new, &["cat", "f"]), "one");
    // Queue a change on the old primary before it wakes up.
    thread::scope(|scope| {
        let late = scope.spawn(|| c.run(old, &["append", "f", "late"]));
        thread::sleep(Duration::from_millis(500));
        let pid = c.a.as_ref().filter(|_| old == "a").or(c.b.as_ref());
        let pid = pid.unwrap().0.id().to_string();
        let status = Command::new("kill").args(["-CONT", &pid]).status();
        assert!(status.unwrap().success());
        assert!(!late.join().unwrap().status.success());
    });
    assert_eq!(c.writable(), new);
    c.wait(old, "role=replica");
    c.refused(old, &["cat", "f"]);
    c.ok(new, &["append", "f", "two"]);
    assert_eq!(c.ok(new, &["cat", "f"]), "onetwo");
    assert_eq!(c.journal("a"), c.journal("b"));
}

#[test]
fn changes_need_two_votes_but_not_the_witness() {
    let mut c = Cluster::new();
    let primary = c.writable();
    c.ok(primary, &["create", "f"]);
    c.stop("c");
    thread::sleep(Duration::from_secs(6));
    assert_eq!(c.writable(), primary);
    c.ok(primary, &["append", "f", "one"]);
    c.stop(other(primary));
    // Without any other vote, even reads must stop.
    c.wait(primary, "access=none");
    c.refused(primary, &["cat", "f"]);
    c.refused(primary, &["append", "f", "two"]);
    c.start("c");
    c.wait(primary, "access=read");
    assert_eq!(c.ok(primary, &["cat", "f"]), "one");
}

#[test]
fn compacted_copies_swap_roles() {
    let mut c = Cluster::new();
    let first = c.writable();
    let second = other(first);
    c.ok(first, &["create", "f"]);
    c.ok(first, &["append", "f", "one"]);
    c.ok(first, &["compact", "--keep-digests", "1"]);
    c.ok(first, &["append", "f", "two"]);
    c.proven_after_compaction();
    c.stop(first);
    c.wait(second, "role=primary");
    assert_eq!(c.ok(second, &["cat", "f"]), "onetwo");
    c.start(first);
    assert_eq!(c.writable(), second);
    c.ok(second, &["append", "f", "three"]);
    c.ok(second, &["compact", "--keep-digests", "1"]);
    c.proven_after_compaction();
    c.stop(second);
    c.wait(first, "role=primary");
    assert_eq!(c.ok(first, &["cat", "f"]), "onetwothree");
    // Its own last proof is now older than the history that it kept.
    c.start(second);
    assert_eq!(c.writable(), first);
    c.stop(first);
    c.stop(second);
    c.start(second);
    c.wait(second, "access=read");
    assert_eq!(c.ok(second, &["cat", "f"]), "onetwothree");
}

impl Cluster {
    /// Reports take at most one second plus the time to store them.
    fn proven_after_compaction(&self) {
        thread::sleep(Duration::from_secs(3));
    }
}

#[test]
fn fixed_roles_can_be_converted_but_not_mixed() {
    let mut c = Cluster {
        root: directory(),
        a: None,
        b: None,
        witness: None,
    };
    let fixed = |c: &Cluster, args: &[&str]| {
        let server = Command::new(BIN)
            .current_dir(c.root.path())
            .args(args)
            .stderr(Stdio::null())
            .spawn();
        Server(server.unwrap())
    };
    let b = fixed(&c, &["replica", "b", "lab"]);
    let a = fixed(&c, &["primary", "a", "lab", "b/replica.sock"]);
    for name in ["a.err", "b.err", "c.err"] {
        fs::write(c.path(name), "").unwrap();
    }
    let deadline = Instant::now() + PATIENCE;
    while !c.run("a", &["create", "f"]).status.success() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
    }
    c.wait(
        "a",
        "role=primary term=0 primary=- seq=1 confirmed=1 access=write",
    );
    drop((a, b));
    let formats = [c.format("a"), c.format("b")];

    // B alone has no evidence that it is current, even with the new witness.
    c.start("c");
    c.start("b");
    c.wait("b", "start the other copy");
    c.start("a");
    let primary = c.writable();
    c.ok(primary, &["append", "f", "x"]);
    assert_eq!([c.format("a"), c.format("b")], formats);
    c.stop("a");
    c.stop("b");
    for args in [
        &["replica", "b", "lab"][..],
        &["primary", "a", "lab", "b/replica.sock"],
        &["reclaim", "a", "lab", "b/replica.sock"],
        &["node", "a", "lab", "b", "b/peer.sock", "c/witness.sock"],
        &["node", "a", "other", "a", "b/peer.sock", "c/witness.sock"],
    ] {
        let out = Command::new(BIN)
            .current_dir(c.root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
    }
}

fn field<'a>(status: &'a str, name: &str) -> &'a str {
    let start = status.find(&format!(" {name}=")).unwrap() + name.len() + 2;
    status[start..].split(' ').next().unwrap()
}

/// Lose one copy with the degraded mode, and restart the other one alone.
fn continue_without(lost: &'static str, leads: bool) {
    let survivor = other(lost);
    let mut c = Cluster::led_by(if leads { lost } else { survivor });
    let primary = if leads { lost } else { survivor };
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["degraded", "allow", "1h"]);
    c.ok(primary, &["append", "f", "one"]);
    c.wait(primary, "copies=2 unreplicated=0 degraded=allowed");
    c.stop(lost);
    if leads {
        c.wait(survivor, "access=write");
    }
    // A primary continues at once, without an error for the client.
    c.ok(survivor, &["append", "f", "two"]);
    c.ok(survivor, &["sync"]);
    c.ok(survivor, &["mkdir", "d"]);
    assert_eq!(c.ok(survivor, &["cat", "f"]), "onetwo");
    c.refused(survivor, &["compact"]);
    let status = c.wait(survivor, "degraded=active");
    assert!(status.contains("access=write copies=1"), "{status}");
    assert!(field(&status, "unreplicated").parse::<u64>().unwrap() >= 2);
    assert!(status.contains("lost if its disk fails"), "{status}");

    // The last change survives, even directly before the crash.
    c.ok(survivor, &["append", "f", "three"]);
    c.stop(survivor);
    c.start(survivor);
    c.wait(survivor, "access=write");
    assert_eq!(c.ok(survivor, &["cat", "f"]), "onetwothree");
    assert_eq!(c.ok(survivor, &["ls", "/"]), "d\nf\n");
    c.ok(survivor, &["append", "f", "four"]);

    c.start(lost);
    c.wait(survivor, "copies=2 unreplicated=0 degraded=allowed");
    assert_eq!(c.writable(), survivor);
    c.ok(survivor, &["append", "f", "five"]);
    assert_eq!(c.ok(survivor, &["cat", "f"]), "onetwothreefourfive");
    assert_eq!(c.journal("a"), c.journal("b"));
}

#[test]
fn degraded_mode_continues_without_primary_a() {
    continue_without("a", true);
}

#[test]
fn degraded_mode_continues_without_primary_b() {
    continue_without("b", true);
}

#[test]
fn degraded_mode_continues_without_replica_a() {
    continue_without("a", false);
}

#[test]
fn degraded_mode_continues_without_replica_b() {
    continue_without("b", false);
}

/// Write on one copy only, then offer the other one to the witness.
fn return_outdated(stale: &'static str) {
    let current = other(stale);
    let mut c = Cluster::led_by(current);
    c.ok(current, &["create", "f"]);
    c.ok(current, &["append", "f", "one"]);
    c.ok(current, &["degraded", "allow", "1h"]);
    c.stop(stale);
    c.ok(current, &["append", "f", "two"]);
    // No time for a periodic report: the change itself must store the proof.
    c.stop(current);
    c.stop("c");
    let before = c.journal(stale);
    c.start("c");
    c.start(stale);
    let status = c.wait(stale, "too old");
    assert!(status.contains("access=none"), "{status}");
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end {
        assert!(!c.status(stale).contains("role=primary"), "{}", c.logs());
        c.refused(stale, &["cat", "f"]);
        c.refused(stale, &["append", "f", "x"]);
        thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(c.journal(stale), before);
    c.start(current);
    c.wait(current, "copies=2");
    assert_eq!(c.ok(current, &["cat", "f"]), "onetwo");
    c.ok(current, &["sync"]);
    assert_eq!(c.journal("a"), c.journal("b"));
}

#[test]
fn outdated_copy_a_cannot_replace_copy_b() {
    return_outdated("a");
}

#[test]
fn outdated_copy_b_cannot_replace_copy_a() {
    return_outdated("b");
}

#[test]
fn a_single_copy_stops_without_the_witness_or_the_permission() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let lost = other(primary);
    c.ok(primary, &["create", "f"]);
    c.refused(lost, &["degraded", "allow", "1h"]);
    c.ok(primary, &["degraded", "allow", "1h"]);
    c.stop(lost);
    c.ok(primary, &["append", "f", "one"]);
    c.stop("c");
    let cut = Instant::now();
    // Not even within the remaining time of the mandate.
    c.refused(primary, &["append", "f", "two"]);
    c.refused(primary, &["sync"]);
    let status = c.wait(primary, "access=none");
    assert!(cut.elapsed() < Duration::from_secs(8));
    c.refused(primary, &["append", "f", "three"]);
    c.refused(primary, &["cat", "f"]);
    c.wait(primary, "witness: no answer");
    assert_ne!(field(&status, "unreplicated"), "0", "{status}");

    c.start("c");
    c.wait(primary, "access=write");
    // The uncertain change was stored once. The later one was refused.
    assert_eq!(c.ok(primary, &["cat", "f"]), "onetwo");

    c.ok(primary, &["degraded", "deny"]);
    let before = c.journal(primary);
    c.refused(primary, &["append", "f", "x"]);
    c.refused(primary, &["sync"]);
    assert_eq!(c.journal(primary), before);
    let status = c.wait(primary, "degraded=off");
    assert!(status.contains("access=read"), "{status}");
    assert!(status.contains("changes need both copies"), "{status}");
    // The setting survives a restart, and so do the changes made before.
    c.stop("c");
    c.stop(primary);
    c.start("c");
    c.start(primary);
    c.wait(primary, "access=read");
    assert_eq!(c.ok(primary, &["cat", "f"]), "onetwo");
    c.refused(primary, &["append", "f", "x"]);
    c.start(lost);
    c.wait(primary, "copies=2 unreplicated=0 degraded=off");
    c.ok(primary, &["append", "f", "three"]);
    assert_eq!(c.journal("a"), c.journal("b"));
}

#[test]
fn degraded_mode_stops_at_its_limits() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let lost = other(primary);
    c.ok(primary, &["create", "f"]);
    for limit in [&["0"][..], &["1h", "0"], &["x"], &["1h", "2", "3"]] {
        let args = [&["degraded", "allow"], limit].concat();
        c.refused(primary, &args);
    }
    c.ok(primary, &["degraded", "allow", "1h", "2"]);
    for _ in 0..2 {
        c.stop(lost);
        c.ok(primary, &["append", "f", "1"]);
        c.ok(primary, &["append", "f", "2"]);
        let before = c.journal(primary);
        c.refused(primary, &["append", "f", "3"]);
        assert_eq!(c.journal(primary), before);
        let status = c.wait(primary, "degraded=expired");
        assert!(status.contains("limit of 2 changes"), "{status}");
        assert!(status.contains("access=read copies=1 unreplicated=2"));
        c.ok(primary, &["cat", "f"]);
        // Equal copies start a new count.
        c.start(lost);
        c.wait(primary, "copies=2 unreplicated=0 degraded=allowed");
        thread::sleep(Duration::from_secs(3));
    }
    c.ok(primary, &["degraded", "allow", "4s"]);
    c.stop(lost);
    c.ok(primary, &["append", "f", "3"]);
    let status = c.wait(primary, "degraded=expired");
    assert!(status.contains("limit of 4 seconds"), "{status}");
    c.refused(primary, &["append", "f", "4"]);
    // The operator can extend it.
    c.ok(primary, &["degraded", "allow", "1h"]);
    c.ok(primary, &["append", "f", "4"]);
    assert_eq!(c.ok(primary, &["cat", "f"]), "121234");
}

/// Stop a single copy before or after the witness has the proof.
#[cfg(debug_assertions)]
#[test]
fn interrupted_changes_on_a_single_copy_are_stored_once() {
    thread::scope(|scope| {
        for step in ["published", "witnessed"] {
            scope.spawn(move || {
                let mut c = Cluster::new();
                let primary = c.writable();
                c.ok(primary, &["create", "f"]);
                c.ok(primary, &["degraded", "allow", "1h"]);
                c.stop(other(primary));
                c.ok(primary, &["append", "f", "one"]);
                c.arm(primary, step);
                c.refused(primary, &["append", "f", "two"]);
                c.crashed(primary);
                c.start(primary);
                c.wait(primary, "access=write");
                let mut expected = c.ok(primary, &["cat", "f"]);
                assert!(["one", "onetwo"].contains(&expected.as_str()));
                // The second step can also stop before the append itself.
                assert!(step == "witnessed" || expected == "onetwo");
                c.ok(primary, &["append", "f", "three"]);
                expected += "three";
                c.start(other(primary));
                c.wait(primary, "copies=2");
                assert_eq!(c.ok(primary, &["cat", "f"]), expected);
                assert_eq!(c.journal("a"), c.journal("b"));
            });
        }
    });
}

#[cfg(debug_assertions)]
#[test]
fn a_different_history_is_kept_and_never_elected() {
    let mut c = Cluster::new();
    let old = c.writable();
    let new = other(old);
    c.ok(old, &["create", "f"]);
    c.ok(old, &["degraded", "allow", "1h"]);
    c.ok(old, &["append", "f", "one"]);
    c.arm(old, "published");
    c.refused(old, &["append", "f", "lost"]);
    c.crashed(old);
    c.wait(new, "access=write");
    c.ok(new, &["append", "f", "two"]);
    // The old copy ends with a change that nobody confirmed.
    let branch = c.journal(old);
    c.start(old);
    let status = c.wait(new, "divergent");
    assert!(status.contains("access=write copies=1"), "{status}");
    c.ok(new, &["append", "f", "three"]);
    assert_eq!(c.ok(new, &["cat", "f"]), "onetwothree");
    c.stop(new);
    c.wait(old, "too old");
    c.refused(old, &["cat", "f"]);
    assert_eq!(c.journal(old), branch);

    // The operator keeps the old directory and starts with an empty one.
    c.stop(old);
    fs::rename(c.path(old), c.path("kept")).unwrap();
    c.start(new);
    c.start(old);
    c.wait(new, "copies=2 unreplicated=0");
    assert_eq!(c.ok(new, &["cat", "f"]), "onetwothree");
    assert_eq!(c.journal("a"), c.journal("b"));
    assert_eq!(c.journal("kept"), branch);
}

/// The only current copy keeps running, but cannot reach anybody.
fn isolate_current(current: &'static str) {
    let stale = other(current);
    let mut c = Cluster::led_by(current);
    c.ok(current, &["create", "f"]);
    c.ok(current, &["degraded", "allow", "1h"]);
    c.stop(stale);
    c.ok(current, &["append", "f", "one"]);
    c.isolate(current);
    c.refused(current, &["append", "f", "two"]);
    let before = c.journal(stale);
    // The outdated copy only reaches the witness.
    symlink("c/witness.sock", c.path("link")).unwrap();
    fs::rename(c.path("link"), c.path(&format!("{stale}-c"))).unwrap();
    symlink("nowhere", c.path(&format!("{stale}-{current}"))).unwrap();
    c.start(stale);
    c.wait(stale, "too old");
    c.wait(current, "access=none");
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end {
        assert!(c.primaries().is_empty(), "{}", c.logs());
        for name in [stale, current] {
            c.refused(name, &["cat", "f"]);
            c.refused(name, &["append", "f", "x"]);
        }
        thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(c.journal(stale), before);

    fs::remove_file(c.path(&format!("{stale}-{current}"))).unwrap();
    c.connect(stale, current);
    c.connect(current, stale);
    c.wait(current, "copies=2 unreplicated=0");
    // The change during the interruption was uncertain, and exists once.
    assert_eq!(c.ok(current, &["cat", "f"]), "onetwo");
    assert_eq!(c.journal("a"), c.journal("b"));
}

#[test]
fn an_isolated_copy_a_stops_and_copy_b_stays_outdated() {
    isolate_current("a");
}

#[test]
fn an_isolated_copy_b_stops_and_copy_a_stays_outdated() {
    isolate_current("b");
}

impl Cluster {
    fn cut(&self, from: &str, to: &str) {
        fs::remove_file(self.path(&format!("{from}-{to}"))).unwrap();
    }

    fn term(&self, name: &str) -> u64 {
        field(&self.status(name), "term").parse().unwrap()
    }

    fn submit(&self, name: &str, data: &str) {
        let out = Command::new(BIN)
            .current_dir(self.root.path())
            .args(["append", &format!("{name}/submit.sock"), "f", data])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}\n{}", self.logs());
    }
}

#[test]
fn both_ingresses_share_one_order_while_c_is_isolated() {
    let c = Cluster::new();
    let primary = c.writable();
    let term = c.term(primary);
    c.ok(primary, &["create", "f"]);
    c.cut("a", "c");
    c.cut("b", "c");
    thread::sleep(Duration::from_secs(6));
    let c = &c;
    thread::scope(|scope| {
        for name in ["a", "b"] {
            scope.spawn(move || {
                for _ in 0..10 {
                    c.submit(name, name);
                }
            });
        }
    });
    let content = c.ok(primary, &["cat", "f"]);
    assert_eq!(content.matches('a').count(), 10);
    assert_eq!(content.matches('b').count(), 10);
    assert_eq!(c.journal("a"), c.journal("b"));
    assert_eq!(c.term(primary), term);
    assert_eq!(c.primaries(), [primary]);
}

// Check the direct validation endpoints throughout the handoff. Both
// processes stay alive. The old one may stage a change but can never ACK it.
fn partition_primary(old: &'static str) {
    let c = Cluster::led_by(old);
    let new = other(old);
    c.ok(old, &["create", "f"]);
    c.ok(old, &["degraded", "allow", "1h"]);
    c.proven(old);
    let term = c.term(old);
    c.isolate(old);
    let start = Instant::now();
    loop {
        // Sample the prospective winner first, so a transition between
        // samples cannot be mistaken for overlapping mandates.
        let winner = c.status(new);
        let previous = c.status(old);
        assert!(
            !(winner.contains("role=primary") && previous.contains("role=primary")),
            "{}",
            c.logs()
        );
        c.refused(old, &["append", "f", "old"]);
        if c.run(new, &["append", "f", "new"]).status.success() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(12), "{}", c.logs());
        thread::sleep(Duration::from_millis(100));
    }
    assert!(c.term(new) > term);
    assert_eq!(c.primaries(), [new]);
    c.refused(old, &["append", "f", "late"]);
    assert_eq!(c.ok(new, &["cat", "f"]), "new");
}

#[test]
fn isolated_a_cannot_commit_while_b_takes_over() {
    partition_primary("a");
}

#[test]
fn isolated_b_cannot_commit_while_a_takes_over() {
    partition_primary("b");
}

#[test]
fn asymmetric_partition_then_no_majority() {
    let c = Cluster::new();
    let primary = c.writable();
    let peer = other(primary);
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["degraded", "allow", "1h"]);
    c.proven(primary);
    // The peer can campaign with both voters, but cannot receive
    // heartbeats from the primary. Keep both journals equal through
    // expiry so that only the promise at C prevents a second leader.
    c.cut(primary, peer);
    let term = c.term(primary);
    for _ in 0..12 {
        assert_eq!(c.primaries(), [primary]);
        c.refused(peer, &["append", "f", "y"]);
        thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(c.term(primary), term);
    c.ok(primary, &["append", "f", "single"]);
    assert_ne!(c.journal("a"), c.journal("b"));
    // Reverse the cut. Only the primary can now initiate replication.
    c.cut(peer, primary);
    c.connect(primary, peer);
    c.wait(primary, "copies=2");
    for _ in 0..12 {
        assert_eq!(c.primaries(), [primary]);
        c.ok(primary, &["append", "f", "x"]);
        c.refused(peer, &["append", "f", "y"]);
        thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(c.journal("a"), c.journal("b"));
    // All processes are still running, now with no links.
    c.cut(primary, peer);
    c.cut("a", "c");
    c.cut("b", "c");
    for name in ["a", "b"] {
        c.refused(name, &["append", "f", "z"]);
    }
    c.wait(primary, "access=none");
    for _ in 0..10 {
        assert!(c.primaries().is_empty(), "{}", c.logs());
        for name in ["a", "b"] {
            c.refused(name, &["append", "f", "z"]);
            c.refused(name, &["sync"]);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(debug_assertions)]
#[test]
fn suspended_after_replication_cannot_ack_under_a_later_mandate() {
    let mut c = Cluster::new();
    let old = c.writable();
    let new = other(old);
    c.ok(old, &["create", "f"]);
    let term = c.term(old);
    c.arm(old, "pause replicated");
    let mut writer = Server(
        Command::new(BIN)
            .current_dir(c.root.path())
            .args(["append", &format!("{old}/api.sock"), "f", "once"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let marker = c.path(&format!("{old}.fail"));
    let deadline = Instant::now() + PATIENCE;
    while !fs::read_to_string(&marker).is_ok_and(|s| s == "paused") {
        assert!(Instant::now() < deadline, "{}", c.logs());
        thread::sleep(Duration::from_millis(10));
    }
    c.signal(old, "-STOP");
    c.wait(new, "access=read");
    assert!(c.term(new) > term);
    assert_eq!(c.ok(new, &["cat", "f"]), "once");
    fs::remove_file(marker).unwrap();
    c.signal(old, "-CONT");
    assert!(!writer.0.wait().unwrap().success());
    c.wait(old, "role=replica");
    let next = c.term(old);
    assert!(next > term);
    c.stop(old);
    c.start(old);
    c.wait(old, "role=replica");
    assert!(c.term(old) >= next);
    assert_eq!(c.writable(), new);
    c.refused(old, &["append", "f", "late"]);
    assert_eq!(c.ok(new, &["cat", "f"]), "once");
}

#[test]
fn moved_voters_require_the_same_durable_configuration() {
    let mut c = Cluster::new();
    let primary = c.writable();
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["append", "f", "before"]);
    c.proven(primary);
    let change = |c: &Cluster, name: &str| {
        Command::new(BIN)
            .current_dir(c.root.path())
            .args(["reconfigure", name, "lab", "1", "east", "west", "north"])
            .output()
            .unwrap()
            .status
            .success()
    };
    for name in ["a", "b", "c"] {
        assert!(!change(&c, name));
        c.stop(name);
    }
    assert!(change(&c, "a"));
    c.start("a");
    c.start("c");
    c.wait("a", "access=none");
    c.refused("a", &["append", "f", "wrong"]);
    c.stop("c");
    assert!(change(&c, "c"));
    assert!(change(&c, "b"));
    c.start("b");
    c.start("c");
    let primary = c.writable();
    let term = c.term(primary);
    assert!(term > (1 << 32));
    c.submit(other(primary), "after");
    assert_eq!(c.ok(primary, &["cat", "f"]), "beforeafter");
    for name in ["a", "b", "c"] {
        c.stop(name);
    }
    for name in ["c", "a", "b"] {
        c.start(name);
    }
    let primary = c.writable();
    assert!(c.term(primary) > term);
    assert_eq!(c.ok(primary, &["cat", "f"]), "beforeafter");
}
