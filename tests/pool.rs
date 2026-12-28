//! Pools of hosts: loss, evacuation and return of each role, while a client
//! writes and another one checks that no role is ever held twice.
#![cfg_attr(not(debug_assertions), allow(dead_code, unused_imports))]
mod lab;

use lab::{BIN, Cluster, Server, directory, last};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PATIENCE: Duration = Duration::from_secs(40);

struct Lab {
    root: TempDir,
    hosts: Vec<(String, Option<Server>)>,
    list: String,
}

/// Who holds which role, according to the primary.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Roles {
    primary: String,
    replica: String,
    arbiter: String,
}

impl Lab {
    /// `list` has one line `HOST DOMAIN ROLES` per host.
    fn new(list: &str) -> Self {
        let mut lab = Self {
            root: directory(),
            hosts: Vec::new(),
            list: String::new(),
        };
        lab.add(list);
        lab
    }

    fn formed(list: &str) -> Self {
        let lab = Self::new(list);
        lab.wait("h1", "status", "role=reserve");
        lab.ok("h1", &["form"]);
        lab.nominal(&[]);
        lab
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// Extend the pool file on each host, and start the new hosts.
    fn add(&mut self, list: &str) {
        self.list += list;
        let new: Vec<_> = list
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .map(String::from)
            .collect();
        for name in &new {
            fs::create_dir(self.path(&format!("r{name}"))).unwrap();
            self.hosts.push((name.clone(), None));
        }
        let names: Vec<_> = self.hosts.iter().map(|(name, _)| name.clone()).collect();
        for viewer in &names {
            for target in &names {
                self.connect(viewer, target);
            }
            let mut text = "set lost 6s\nset stable 1s\nset reserve 1M\n".to_string();
            for line in self.list.lines().filter(|line| !line.trim().is_empty()) {
                let name = line.split_whitespace().next().unwrap();
                text += &format!("{line} r{viewer}/{name}\n");
            }
            // Never show a part of the file.
            let temp = self.path(&format!("{viewer}.pool.new"));
            fs::write(&temp, text).unwrap();
            fs::rename(temp, self.path(&format!("{viewer}.pool"))).unwrap();
        }
        for name in &new {
            self.start(name);
        }
    }

    fn connect(&self, viewer: &str, target: &str) {
        let link = self.path(&format!("r{viewer}/{target}"));
        if !link.is_symlink() {
            symlink(self.path(target), link).unwrap();
        }
    }

    fn cut(&self, left: &[&str], right: &[&str]) {
        for (a, b) in left.iter().flat_map(|a| right.iter().map(move |b| (a, b))) {
            for (viewer, target) in [(a, b), (b, a)] {
                fs::remove_file(self.path(&format!("r{viewer}/{target}"))).unwrap();
            }
        }
    }

    fn heal(&self) {
        for (viewer, _) in &self.hosts {
            for (target, _) in &self.hosts {
                self.connect(viewer, target);
            }
        }
    }

    fn server(&mut self, name: &str) -> &mut Option<Server> {
        &mut self.hosts.iter_mut().find(|(n, _)| n == name).unwrap().1
    }

    fn start(&mut self, name: &str) {
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.path(&format!("{name}.err")))
            .unwrap();
        let child = Command::new(BIN)
            .current_dir(self.root.path())
            .args(["host", name, "lab", name, &format!("{name}.pool")])
            .env("PULSARFS_FAILPOINT", self.path(&format!("{name}.fail")))
            .stderr(log)
            .spawn()
            .unwrap();
        *self.server(name) = Some(Server(child));
    }

    /// SIGKILL.
    fn stop(&mut self, name: &str) {
        self.server(name).take().expect("not running");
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

    fn text(&self, name: &str, command: &str) -> String {
        String::from_utf8(self.run(name, &[command]).stdout).unwrap()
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

    fn until<T>(&self, what: &str, mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(value) = check() {
                return value;
            }
            assert!(Instant::now() < deadline, "no {what}\n{}", self.logs());
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait(&self, name: &str, command: &str, text: &str) -> String {
        self.until(&format!("{text:?} on {name}"), || {
            Some(self.text(name, command)).filter(|found| found.contains(text))
        })
    }

    fn primary(&self) -> Option<String> {
        let leads = |name: &&String| self.text(name, "status").contains("role=primary");
        self.hosts.iter().map(|(name, _)| name).find(leads).cloned()
    }

    /// Wait for two copies and a separate arbiter, none of them on the given
    /// hosts.
    fn nominal(&self, except: &[&str]) -> Roles {
        self.until("nominal composition", || {
            let primary = self.primary()?;
            let status = self.text(&primary, "status");
            if !status.contains("access=write copies=2") {
                return None;
            }
            let roles = self.text(&primary, "roles");
            if roles.matches("vote=yes").count() != 3 || !roles.contains("confirmed=yes") {
                return None;
            }
            let seat = |name: &str| {
                let start = roles.find(&format!("seat {name}: host="))?;
                let host = roles[start..].split("host=").nth(1)?;
                Some(host.split(' ').next()?.to_string())
            };
            let (a, b) = (seat("a")?, seat("b")?);
            let replica = if a == primary { b } else { a };
            let arbiter = seat("arbiter")?;
            let holders = BTreeSet::from([&primary, &replica, &arbiter]);
            if holders.len() < 3 || except.iter().any(|h| holders.contains(&h.to_string())) {
                return None;
            }
            Some(Roles {
                primary,
                replica,
                arbiter,
            })
        })
    }

    fn arm(&self, name: &str, step: &str) {
        fs::write(self.path(&format!("{name}.fail")), step).unwrap();
    }

    fn crashed(&mut self, name: &str) {
        let mut server = self.server(name).take().unwrap();
        let status = self.until("crash", || server.0.try_wait().unwrap());
        assert_eq!(status.code(), Some(99), "{}", self.logs());
        fs::remove_file(self.path(&format!("{name}.fail"))).unwrap();
    }

    fn journal(&self, name: &str) -> Vec<(PathBuf, Vec<u8>)> {
        let Ok(files) = fs::read_dir(self.path(name).join("copy")) else {
            return Vec::new();
        };
        let mut files: Vec<_> = files
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .map(|path| (path.file_name().unwrap().into(), fs::read(&path).unwrap()))
            .collect();
        files.sort();
        files
    }

    fn equal(&self, roles: &Roles) {
        self.ok(&roles.primary, &["sync"]);
        assert_eq!(self.journal(&roles.primary), self.journal(&roles.replica));
    }

    fn logs(&self) -> String {
        self.hosts
            .iter()
            .map(|(name, _)| {
                let log = fs::read_to_string(self.path(&format!("{name}.err")));
                format!(
                    "--- {name}: {}{}\n{}",
                    self.text(name, "status"),
                    self.text(name, "roles"),
                    log.unwrap_or_default()
                )
            })
            .collect()
    }

    fn api(&self) -> Vec<PathBuf> {
        let names = self.hosts.iter().map(|(name, _)| name);
        names.map(|n| self.path(n).join("api.sock")).collect()
    }
}

fn status(api: &PathBuf, command: &str) -> String {
    let out = Command::new(BIN).arg(command).arg(api).output().unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// Checks all the time that no role is held twice.
struct Guard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<usize>>,
}

impl Guard {
    fn new(lab: &Lab) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (ended, api) = (Arc::clone(&stop), lab.api());
        let sample = move || -> BTreeSet<(usize, &'static str)> {
            let mut held = BTreeSet::new();
            for (index, path) in api.iter().enumerate() {
                let roles = status(path, "roles");
                let voters: Vec<_> = roles
                    .lines()
                    .filter(|line| line.starts_with("seat") && line.ends_with("vote=yes"))
                    .filter_map(|line| line.split("host=").nth(1)?.split(' ').next())
                    .collect();
                let machines: BTreeSet<_> = voters.iter().collect();
                assert_eq!(
                    machines.len(),
                    voters.len(),
                    "a host has two votes: {roles}"
                );
                let local = roles.lines().last().unwrap_or_default();
                for role in ["copy=primary", "copy=replica", "arbiter=arbiter"] {
                    if local.contains(role) {
                        held.insert((index, role));
                    }
                }
            }
            held
        };
        let thread = thread::spawn(move || {
            let mut count = 0;
            let mut before = sample();
            while !ended.load(Ordering::Relaxed) {
                let after = sample();
                // Roles that are present in both samples were held at the
                // same moment between them.
                let held: Vec<_> = before.intersection(&after).collect();
                let number = |name| held.iter().filter(|(_, role)| *role == name).count();
                assert!(number("copy=primary") <= 1, "two primaries: {held:?}");
                assert!(number("arbiter=arbiter") <= 1, "two arbiters: {held:?}");
                let copies = number("copy=primary") + number("copy=replica");
                assert!(copies <= 2, "too many copies: {held:?}");
                let hosts: BTreeSet<_> = held.iter().map(|(index, _)| index).collect();
                assert_eq!(hosts.len(), held.len(), "two roles on a host: {held:?}");
                count += 1;
                before = after;
            }
            count
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }

    fn end(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let samples = self.thread.take().unwrap().join().unwrap();
        assert!(samples > 0);
    }
}

/// Appends numbers through any host, and remembers which ones were accepted.
struct Writer {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<(Vec<u32>, Vec<Duration>)>,
}

impl Writer {
    fn new(lab: &Lab) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (ended, api) = (Arc::clone(&stop), lab.api());
        let begun = Instant::now();
        let thread = thread::spawn(move || {
            let (mut accepted, mut times) = (Vec::new(), Vec::new());
            let mut number = 0;
            let mut current = 0;
            while !ended.load(Ordering::Relaxed) {
                number += 1;
                let out = Command::new(BIN)
                    .arg("append")
                    .arg(&api[current])
                    .args(["log", &format!("{number}\n")])
                    .output()
                    .unwrap();
                if out.status.success() {
                    accepted.push(number);
                    times.push(begun.elapsed());
                    // Many tests share a small file system in memory.
                    thread::sleep(Duration::from_millis(10));
                } else {
                    // The result is unknown. Never repeat the same number.
                    current = (current + 1) % api.len();
                    thread::sleep(Duration::from_millis(10));
                }
            }
            (accepted, times)
        });
        Self { stop, thread }
    }

    /// Check that every accepted change is present once and in order, and
    /// return the longest interruption.
    fn end(self, lab: &Lab, primary: &str) -> Duration {
        thread::sleep(Duration::from_secs(1));
        self.stop.store(true, Ordering::Relaxed);
        let (accepted, times) = self.thread.join().unwrap();
        let content = lab.ok(primary, &["cat", "log"]);
        let stored: Vec<u32> = content.lines().map(|line| line.parse().unwrap()).collect();
        assert!(stored.is_sorted_by(|a, b| a < b), "{stored:?}");
        let stored: BTreeSet<_> = stored.into_iter().collect();
        let lost: Vec<_> = accepted.iter().filter(|n| !stored.contains(n)).collect();
        assert!(lost.is_empty(), "lost {lost:?}\n{}", lab.logs());
        assert!(accepted.len() > 10, "{}", lab.logs());
        times.windows(2).map(|w| w[1] - w[0]).max().unwrap()
    }
}

const FOUR: &str = "h1 r1 data,arbiter
h2 r2 data,arbiter
h3 r3 data,arbiter
h4 r4 data,arbiter
";

fn holder(roles: &Roles, role: &str) -> String {
    match role {
        "primary" => roles.primary.clone(),
        "replica" => roles.replica.clone(),
        _ => roles.arbiter.clone(),
    }
}

/// Lose the host with this role, and let it return later.
fn lose(role: &str) {
    let mut lab = Lab::formed(FOUR);
    let before = lab.nominal(&[]);
    lab.ok(&before.primary, &["create", "log"]);
    let guard = Guard::new(&lab);
    let writer = Writer::new(&lab);
    thread::sleep(Duration::from_secs(1));
    let lost = holder(&before, role);
    let begun = Instant::now();
    lab.stop(&lost);
    let after = lab.nominal(&[&lost]);
    let restored = begun.elapsed();
    let interrupted = writer.end(&lab, &after.primary);
    println!(
        "{role} lost: writes interrupted for {interrupted:.1?}, redundancy restored after {restored:.1?}"
    );
    if role == "arbiter" {
        // Both copies are a majority, and none of them moves.
        assert_eq!(
            (&after.primary, &after.replica),
            (&before.primary, &before.replica)
        );
        assert!(
            interrupted < Duration::from_secs(3),
            "{interrupted:?}\n{}",
            lab.logs()
        );
        assert!(lab.journal(&after.arbiter).is_empty(), "needless copy");
    }
    lab.equal(&after);

    // The old holder returns as a reserve, and nothing else changes.
    lab.start(&lost);
    let line = format!("reserve: host={lost} state=online");
    lab.wait(&after.primary, "roles", &line);
    lab.wait(&lost, "roles", "copy=reserve arbiter=reserve");
    thread::sleep(Duration::from_secs(3));
    assert_eq!(lab.nominal(&[]), after);
    guard.end();
}

#[test]
fn a_lost_primary_is_replaced() {
    lose("primary");
}

#[test]
fn a_lost_replica_is_replaced() {
    lose("replica");
}

#[test]
fn a_lost_arbiter_is_replaced_without_a_copy() {
    lose("arbiter");
}

/// Move the role away from a healthy host.
fn evacuate(role: &str) {
    let lab = Lab::formed(FOUR);
    let before = lab.nominal(&[]);
    lab.ok(&before.primary, &["create", "log"]);
    let guard = Guard::new(&lab);
    let writer = Writer::new(&lab);
    thread::sleep(Duration::from_secs(1));
    let host = holder(&before, role);
    let begun = Instant::now();
    lab.ok(&before.primary, &["evacuate", &host]);
    let after = lab.nominal(&[&host]);
    let restored = begun.elapsed();
    let interrupted = writer.end(&lab, &after.primary);
    println!(
        "{role} evacuated: writes interrupted for {interrupted:.1?}, complete after {restored:.1?}"
    );
    // The new copy is prepared before the old one leaves.
    assert!(
        interrupted < Duration::from_secs(5),
        "{interrupted:?}\n{}",
        lab.logs()
    );
    lab.wait(&host, "roles", "copy=reserve arbiter=reserve");
    lab.equal(&after);

    // It is not used again before the operator allows it.
    let out = lab.run(&after.primary, &["evacuate", "unknown"]);
    assert!(!out.status.success());
    assert!(
        lab.text(&after.primary, "roles")
            .contains(&format!("evacuated: host={host}"))
    );
    lab.ok(&after.primary, &["readmit", &host]);
    assert!(!lab.text(&after.primary, "roles").contains("evacuated"));
    assert_eq!(lab.nominal(&[]), after);
    guard.end();
}

#[test]
fn the_primary_is_evacuated() {
    evacuate("primary");
}

#[test]
fn the_replica_is_evacuated() {
    evacuate("replica");
}

#[test]
fn the_arbiter_is_evacuated() {
    evacuate("arbiter");
}

const THREE: &str = "h1 r1 data,arbiter
h2 r2 data,arbiter
h3 r3 data,arbiter
";

#[test]
fn two_hosts_wait_for_a_third_one() {
    let mut lab = Lab::formed(THREE);
    let before = lab.nominal(&[]);
    let primary = &before.primary;
    lab.ok(primary, &["create", "f"]);
    lab.ok(primary, &["append", "f", "both"]);
    lab.stop(&before.replica);
    // Strict by default.
    let status = lab.wait(primary, "status", "copy missing");
    assert!(status.contains("access=read"), "{status}");
    assert!(lab.text(primary, "roles").contains("warning: copy missing"));
    assert!(!lab.run(primary, &["append", "f", "no"]).status.success());
    assert_eq!(lab.ok(primary, &["cat", "f"]), "both");
    lab.ok(primary, &["degraded", "allow", "1h"]);
    lab.wait(primary, "status", "access=write copies=1");
    lab.ok(primary, &["append", "f", "+alone"]);

    // The policy and the change survive a restart of both.
    lab.stop(primary);
    lab.stop(&before.arbiter);
    lab.start(&before.arbiter);
    lab.start(primary);
    let status = lab.wait(primary, "status", "access=write copies=1");
    assert!(status.contains("degraded=active"), "{status}");
    lab.ok(primary, &["append", "f", "+again"]);

    lab.add("h4 r4 data,arbiter\n");
    let after = lab.nominal(&[&before.replica]);
    assert_eq!((&after.primary, &after.arbiter), (primary, &before.arbiter));
    assert_eq!(after.replica, "h4");
    lab.wait(primary, "status", "degraded=allowed");
    lab.equal(&after);

    // The new copy is complete: it can lead alone.
    lab.stop(primary);
    lab.wait("h4", "status", "access=write");
    assert_eq!(lab.ok("h4", &["cat", "f"]), "both+alone+again");
}

#[test]
fn an_arbiter_becomes_a_copy_and_another_host_replaces_it() {
    let mut lab = Lab::formed(
        "h1 r1 data
h2 r2 data
h3 r3 data,arbiter
",
    );
    let before = lab.nominal(&[]);
    assert_eq!(before.arbiter, "h3");
    lab.ok(&before.primary, &["create", "log"]);
    lab.add("h4 r4 arbiter\n");
    let line = "reserve: host=h4 state=online";
    lab.wait(&before.primary, "roles", line);
    let guard = Guard::new(&lab);
    let writer = Writer::new(&lab);
    // Planned exchange, then the same after a loss.
    lab.ok(&before.primary, &["evacuate", &before.replica]);
    let after = lab.nominal(&[&before.replica]);
    let interrupted = writer.end(&lab, &after.primary);
    println!("arbiter becomes a copy: writes interrupted for {interrupted:.1?}");
    assert!(interrupted < Duration::from_secs(5), "{interrupted:?}");
    assert_eq!(
        (after.replica.as_str(), after.arbiter.as_str()),
        ("h3", "h4")
    );
    assert!(lab.journal("h4").is_empty());
    lab.equal(&after);

    // No host can replace a copy now. An arbiter alone does not become one.
    lab.stop("h3");
    lab.wait(&after.primary, "status", "copy missing");
    lab.ok(&after.primary, &["readmit", &before.replica]);
    let last = lab.nominal(&["h3"]);
    assert_eq!(last.replica, before.replica);
    assert_eq!(last.arbiter, "h4");
    guard.end();
}

/// Stop the primary while the only arbiter becomes a copy. This host then
/// stays alone, and must never be a majority with its two services.
#[cfg(debug_assertions)]
fn exchange_interrupted(step: &str) {
    let mut lab = Lab::formed("h1 r1 data\nh2 r2 data\nh3 r3 data,arbiter\n");
    let before = lab.nominal(&[]);
    assert_eq!(before.arbiter, "h3");
    let primary = before.primary.as_str();
    lab.ok(primary, &["create", "log"]);
    lab.add("h4 r4 arbiter\n");
    lab.wait(primary, "roles", "reserve: host=h4 state=online");
    let guard = Guard::new(&lab);
    let writer = Writer::new(&lab);
    lab.arm(primary, step);
    lab.stop(&before.replica);
    lab.crashed(primary);
    lab.stop("h4");
    // Longer than a promise and several attempts to be elected.
    let alone = Instant::now();
    while alone.elapsed() < Duration::from_secs(9) {
        let status = lab.text("h3", "status");
        assert!(!status.contains("role=primary"), "{status}{}", lab.logs());
        thread::sleep(Duration::from_millis(100));
    }
    lab.start("h4");
    lab.start(primary);
    let after = lab.nominal(&[&before.replica]);
    assert_eq!(after.arbiter, "h4");
    writer.end(&lab, &after.primary);
    lab.equal(&after);
    guard.end();
}

#[cfg(debug_assertions)]
#[test]
fn an_exchange_of_roles_is_interrupted_before_the_agreement() {
    exchange_interrupted("composed");
}

#[cfg(debug_assertions)]
#[test]
fn an_exchange_of_roles_is_interrupted_before_the_vote() {
    exchange_interrupted("seating");
}

#[cfg(debug_assertions)]
#[test]
fn an_exchange_of_roles_is_interrupted_after_the_vote() {
    exchange_interrupted("seated");
}

/// The host of the arbiter stops between the two changes on its disk.
#[cfg(debug_assertions)]
#[test]
fn an_exchange_of_roles_survives_a_restart_of_the_new_copy() {
    let mut lab = Lab::formed("h1 r1 data\nh2 r2 data\nh3 r3 data,arbiter\n");
    let before = lab.nominal(&[]);
    lab.ok(&before.primary, &["create", "log"]);
    lab.add("h4 r4 arbiter\n");
    lab.wait(&before.primary, "roles", "reserve: host=h4 state=online");
    let guard = Guard::new(&lab);
    let writer = Writer::new(&lab);
    lab.arm("h3", "exchanged");
    lab.stop(&before.replica);
    lab.crashed("h3");
    lab.start("h3");
    let after = lab.nominal(&[&before.replica]);
    assert_eq!(after.arbiter, "h4");
    writer.end(&lab, &after.primary);
    lab.equal(&after);
    guard.end();
}

#[test]
fn reserves_never_form_a_majority() {
    let lab = Lab::formed(
        "h1 r1 data
h2 r2 data
h3 r3 arbiter
h4 r4 data,arbiter
h5 r5 data,arbiter
h6 r6 data,arbiter
",
    );
    let before = lab.nominal(&[]);
    let (primary, replica) = (before.primary.as_str(), before.replica.as_str());
    lab.ok(primary, &["create", "log"]);
    let guard = Guard::new(&lab);
    let writer = Writer::new(&lab);
    thread::sleep(Duration::from_secs(1));
    // The old primary keeps most of the hosts, but not the voters.
    lab.cut(&[primary, "h4", "h5", "h6"], &[replica, "h3"]);
    lab.wait(replica, "status", "role=primary");
    lab.until("end of the old mandate", || {
        (!lab.text(primary, "status").contains("role=primary")).then_some(())
    });
    let status = lab.wait(replica, "status", "copy missing");
    assert!(status.contains("access=read"), "{status}");
    for name in [primary, "h4", "h5", "h6"] {
        assert!(!lab.run(name, &["append", "log", "x"]).status.success());
        assert!(!lab.text(name, "status").contains("access=write"));
    }
    // One voter with all reserves is not enough either.
    lab.cut(&[replica], &["h3"]);
    thread::sleep(Duration::from_secs(8));
    assert_eq!(lab.primary(), None, "{}", lab.logs());

    lab.heal();
    let after = lab.nominal(&[]);
    writer.end(&lab, &after.primary);
    lab.equal(&after);
    guard.end();
}

/// Stop the primary at a step of the replacement of this role.
#[cfg(debug_assertions)]
fn interrupt(role: &str, step: &str) {
    let mut lab = Lab::formed(FOUR);
    let before = lab.nominal(&[]);
    lab.ok(&before.primary, &["create", "log"]);
    let guard = Guard::new(&lab);
    let writer = Writer::new(&lab);
    let lost = holder(&before, role);
    lab.arm(&before.primary, step);
    lab.stop(&lost);
    lab.crashed(&before.primary);
    thread::sleep(Duration::from_secs(2));
    lab.start(&before.primary);
    let after = lab.nominal(&[&lost]);
    // The old holder does not get its seat back.
    lab.start(&lost);
    lab.wait(&lost, "roles", "copy=reserve arbiter=reserve");
    assert_eq!(lab.nominal(&[]), after);
    writer.end(&lab, &after.primary);
    lab.equal(&after);
    guard.end();
}

#[cfg(debug_assertions)]
#[test]
fn replacement_of_a_copy_is_interrupted_before_the_agreement() {
    interrupt("replica", "composed");
}

#[cfg(debug_assertions)]
#[test]
fn replacement_of_a_copy_is_interrupted_after_the_agreement() {
    interrupt("replica", "agreed");
}

#[cfg(debug_assertions)]
#[test]
fn replacement_of_a_copy_is_interrupted_after_the_vote() {
    interrupt("replica", "seated");
}

#[cfg(debug_assertions)]
#[test]
fn replacement_of_an_arbiter_is_interrupted_before_the_agreement() {
    interrupt("arbiter", "composed");
}

#[cfg(debug_assertions)]
#[test]
fn replacement_of_an_arbiter_is_interrupted_before_the_vote() {
    interrupt("arbiter", "seating");
}

#[cfg(debug_assertions)]
#[test]
fn a_new_copy_restarts_during_the_transfer() {
    let mut lab = Lab::formed(FOUR);
    let before = lab.nominal(&[]);
    lab.ok(&before.primary, &["create", "log"]);
    lab.ok(&before.primary, &["append", "log", "1\n"]);
    // Records only: stop at the end, after everything was read back.
    let new = (1..=4)
        .map(|n| format!("h{n}"))
        .find(|h| ![&before.primary, &before.replica, &before.arbiter].contains(&h))
        .unwrap();
    lab.arm(&new, "verified");
    lab.stop(&before.replica);
    lab.crashed(&new);
    let roles = lab.text(&before.primary, "roles");
    assert!(roles.contains(&before.replica), "too early: {roles}");
    lab.start(&new);
    let after = lab.nominal(&[&before.replica]);
    assert_eq!(after.replica, new);
    lab.equal(&after);
}

/// The old primary returns with a change that nobody confirmed. Its copy is
/// kept, and the host can still replace another one.
#[cfg(debug_assertions)]
#[test]
fn a_divergent_copy_is_kept_when_its_host_is_needed() {
    let mut lab = Lab::formed(FOUR);
    let before = lab.nominal(&[]);
    lab.ok(&before.primary, &["create", "f"]);
    lab.arm(&before.primary, "published");
    let out = lab.run(&before.primary, &["append", "f", "uncertain"]);
    assert!(!out.status.success());
    lab.crashed(&before.primary);
    let middle = lab.nominal(&[&before.primary]);
    lab.ok(&middle.primary, &["append", "f", "confirmed"]);
    let branch = fs::read(last(&lab.path(&before.primary).join("copy"))).unwrap();

    lab.start(&before.primary);
    let line = format!("reserve: host={} state=online", before.primary);
    lab.wait(&middle.primary, "roles", &line);
    lab.stop(&middle.replica);
    let after = lab.nominal(&[&middle.replica]);
    assert_eq!(after.replica, before.primary);
    lab.equal(&after);
    assert_eq!(lab.ok(&after.primary, &["cat", "f"]), "confirmed");
    let kept = fs::read_dir(lab.path(&before.primary))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_str().unwrap().contains("copy.kept-"))
        .unwrap();
    assert_eq!(fs::read(last(&kept)).unwrap(), branch);
}

#[test]
fn an_unreliable_host_does_not_move_the_roles() {
    let mut lab = Lab::formed(FOUR);
    let before = lab.nominal(&[]);
    for _ in 0..3 {
        lab.stop(&before.replica);
        thread::sleep(Duration::from_secs(3));
        lab.start(&before.replica);
        // Long enough for the primary to hear from it.
        thread::sleep(Duration::from_secs(3));
        lab.wait(&before.primary, "status", "copies=2");
    }
    assert_eq!(lab.nominal(&[]), before);
}

#[test]
fn only_one_command_forms_a_pool() {
    let lab = Lab::new(THREE);
    for name in ["h1", "h2", "h3"] {
        lab.wait(name, "roles", "composition: none");
    }
    // Empty hosts never start by themselves.
    thread::sleep(Duration::from_secs(7));
    assert_eq!(lab.primary(), None);
    lab.ok("h2", &["form"]);
    let roles = lab.nominal(&[]);
    assert_eq!(roles.primary, "h2");
    for name in ["h1", "h2", "h3"] {
        assert!(!lab.run(name, &["form"]).status.success());
    }

    // A client with the pool file finds the primary on any host.
    let mut child = Command::new(BIN)
        .current_dir(lab.root.path())
        .args(["watch-locks", "--pool", "lab", "h1.pool", "1"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().flush().unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_pair_moves_to_a_pool() {
    let mut pair = Cluster::new();
    let old = pair.writable();
    pair.ok(old, &["create", "f"]);
    pair.ok(old, &["append", "f", "kept"]);
    pair.wait(old, "copies=2");
    for name in ["a", "b", "c"] {
        pair.stop(name);
    }
    let mut lab = Lab::new(THREE);
    lab.wait("h1", "status", "role=reserve");
    lab.stop("h1");
    fs::remove_dir_all(lab.path("h1").join("copy")).unwrap();
    let moved = Command::new("cp")
        .arg("-r")
        .args([pair.path(old), lab.path("h1").join("copy")])
        .status();
    assert!(moved.unwrap().success());
    lab.start("h1");
    lab.wait("h1", "status", "role=reserve");
    lab.ok("h1", &["form"]);
    let roles = lab.nominal(&[]);
    assert_eq!(roles.primary, "h1");
    assert_eq!(lab.ok("h1", &["cat", "f"]), "kept");
    lab.equal(&roles);
    // The directory cannot go back to the pair.
    lab.stop("h1");
    let out = Command::new(BIN)
        .current_dir(lab.root.path())
        .args(["node", "h1/copy", "lab", "a", "x", "y"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("belongs to a pool"));
}
