//! Two copies and a witness as separate processes. The tests stop them at
//! exact steps, and check what the elected copy shows and accepts.
use std::fs::{self, File};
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
                let peer = format!("{peer}/peer.sock");
                ["node", name, "lab", name, &peer, "c/witness.sock"]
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
