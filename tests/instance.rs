//! One instance per simulated machine, connected through links like tunnels.
mod lab;

use lab::{BIN, PATIENCE, Server, directory};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct Swarm {
    root: TempDir,
    running: BTreeMap<&'static str, Server>,
}

/// Short times, and little free space as in a temporary directory in memory.
const AUTOMATIC: &str = "recovery=automatic lost=6s stable=1s reserve=1M\n";
const THREE: &str = "h1 roles=data,witness\nh2 roles=data,witness\nh3 roles=data,witness\n";

impl Swarm {
    fn new(list: &str) -> Self {
        let swarm = Self {
            root: directory(),
            running: BTreeMap::new(),
        };
        swarm.list(list);
        swarm
    }

    fn ready(list: &str, hosts: &[&'static str]) -> Self {
        let mut swarm = Self::new(list);
        for host in hosts {
            swarm.start(host);
        }
        for host in hosts {
            swarm.wait(host, " state=ready ");
        }
        swarm
    }

    fn list(&self, text: &str) {
        fs::write(self.path("list.new"), text).unwrap();
        fs::rename(self.path("list.new"), self.path("list")).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn start(&mut self, host: &'static str) {
        self.start_on(host, host);
    }

    fn start_on(&mut self, host: &'static str, machine: &str) {
        fs::create_dir_all(self.path("routes")).unwrap();
        let route = self.path(&format!("routes/{host}.sock"));
        if !route.is_symlink() {
            symlink(self.path(host).join("cluster.sock"), route).unwrap();
        }
        self.launch(host, machine, "routes");
    }

    fn launch(&mut self, host: &'static str, machine: &str, routes: &str) {
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.path(&format!("{host}.err")))
            .unwrap();
        let child = Command::new(BIN)
            .current_dir(self.root.path())
            .args(["instance", host, "lab", host, "list", routes])
            .env("PULSARFS_MACHINE", machine)
            .stderr(log)
            .spawn()
            .unwrap();
        self.running.insert(host, Server(child));
    }

    /// SIGKILL to the instance only. The kernel must end its service.
    fn stop(&mut self, host: &str) {
        self.running.remove(host).expect("not running");
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .current_dir(self.root.path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {error}\n{}", self.logs());
        String::from_utf8(out.stdout).unwrap()
    }

    /// Empty if the instance does not run.
    fn view(&self, host: &str) -> String {
        let out = self.run(&["cluster", &format!("{host}/cluster.sock")]);
        String::from_utf8(out.stdout).unwrap()
    }

    fn line(&self, from: &str, host: &str) -> String {
        let view = self.view(from);
        let start = format!("host={host} ");
        let line = view.lines().find(|line| line.starts_with(&start));
        line.unwrap_or_default().to_string()
    }

    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done() {
            assert!(Instant::now() < deadline, "no {what}\n{}", self.logs());
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait(&self, host: &str, text: &str) {
        self.until(text, || self.view(host).contains(text));
    }

    fn logs(&self) -> String {
        let mut logs = String::new();
        for host in ["h1", "h2", "h3", "h4", "h5"] {
            let log = fs::read_to_string(self.path(&format!("{host}.err")));
            logs += &format!("--- {host}\n{}{}", self.view(host), log.unwrap_or_default());
        }
        logs
    }

    /// The members as every running instance shows them.
    fn members(&self) -> String {
        let of = |host: &str| {
            let view = self.view(host);
            let start = view.find(" a=").expect("no view");
            let end = view.find(" reason=").unwrap();
            view[start..end].to_string()
        };
        let mut all: Vec<_> = self.running.keys().map(|host| of(host)).collect();
        all.dedup();
        assert_eq!(all.len(), 1, "{}", self.logs());
        all.remove(0)
    }

    /// Hosts where a directory of a role was ever created.
    fn holders(&self) -> Vec<&'static str> {
        ["h1", "h2", "h3", "h4", "h5"]
            .into_iter()
            .filter(|host| {
                let used = ["data", "witness"].map(|role| self.path(host).join(role).exists());
                assert_ne!(used, [true, true], "two roles on {host}");
                used.contains(&true)
            })
            .collect()
    }

    fn journal(&self, host: &str) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(self.path(host).join("data"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .map(|path| {
                let name = path.file_name().unwrap().to_str().unwrap().to_string();
                (name, fs::read(path).unwrap())
            })
            .collect();
        files.sort();
        files
    }
}

#[test]
fn five_machines_get_three_roles_once() {
    let list = "h1 roles=data,witness domain=r1\nh2 roles=data,witness domain=r1\n\
                h3 roles=data,witness domain=r2\nh4 roles=data domain=r3\nh5\n";
    let mut s = Swarm::ready(list, &["h1", "h2", "h3", "h4", "h5"]);
    // The two first machines share a rack, so only one of them gets a role.
    // The fourth one may not be the witness.
    let members = s.members();
    assert!(
        !(members.contains("h1") && members.contains("h2")),
        "{members}"
    );
    assert_eq!(s.holders().len(), 3);
    assert!(
        s.line("h5", "h5")
            .contains(" role=client service=- copy=none ")
    );
    let reserve = if members.contains("h1") { "h2" } else { "h1" };
    let line = s.line("h5", reserve);
    assert!(
        line.contains(" role=reserve ") && line.contains(" data=yes "),
        "{line}"
    );

    // Restart all of them at the same time, as after a power failure.
    let holders = s.holders();
    let hosts: Vec<_> = s.running.keys().copied().collect();
    s.running.clear();
    for host in &hosts {
        s.start(host);
    }
    for host in &hosts {
        s.wait(host, " state=ready ");
    }
    assert_eq!(s.members(), members);
    assert_eq!(s.holders(), holders);
}

#[test]
fn a_new_worker_only_becomes_a_reserve() {
    let mut s = Swarm::ready(THREE, &["h1", "h2", "h3"]);
    let members = s.members();
    assert_eq!(members, " a=h1 b=h2 witness=h3");

    // It is not authorized before the operator adds it to the list.
    s.start("h4");
    s.wait("h4", "host h4 is not in the list of h1");
    let refused = s.run(&["create", "h4/submit.sock", "x"]);
    assert!(!refused.status.success());
    s.list(&format!("{THREE}h4 roles=data,witness\n"));
    s.wait("h4", " state=ready ");
    assert_eq!(s.members(), members);
    assert_eq!(s.holders(), ["h1", "h2", "h3"]);
    s.ok(&["create", "h4/submit.sock", "x"]);

    // Removing a holder from the list does not take away its vote.
    s.list("h1 roles=data\nh2 roles=data\nh4 roles=data,witness\n");
    s.wait("h1", "the host list lacks h3");
    thread::sleep(Duration::from_secs(6));
    assert!(
        s.view("h1").contains("host=h3 online=true role=witness "),
        "{}",
        s.logs()
    );
    assert_eq!(s.members(), members);

    // An invalid list changes nothing.
    s.list("h1 roles=king\n");
    s.wait("h2", "unknown role");
    s.ok(&["create", "h4/submit.sock", "y"]);
}

#[test]
fn both_copies_and_a_client_write_at_the_same_time() {
    let mut s = Swarm::ready(&format!("{THREE}h4\n"), &["h1", "h2", "h3", "h4"]);
    s.ok(&["create", "h4/submit.sock", "log"]);
    let entries = [
        "h1/data/submit.sock",
        "h2/data/submit.sock",
        "h4/submit.sock",
    ];
    let wins = thread::scope(|scope| {
        let writers: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(n, socket)| {
                let s = &s;
                scope.spawn(move || {
                    let mut wins = 0;
                    for i in 0..15 {
                        // An exclusive creation has exactly one winner.
                        wins += u32::from(
                            s.run(&["create", socket, &format!("file{i}")])
                                .status
                                .success(),
                        );
                        s.ok(&["append", socket, "log", &format!("<{n}-{i}>")]);
                    }
                    wins
                })
            })
            .collect();
        writers.into_iter().map(|w| w.join().unwrap()).sum::<u32>()
    });
    assert_eq!(wins, 15);
    let log = s.ok(&["cat", "h4/submit.sock", "log"]);
    assert_eq!(log.matches('<').count(), 3 * 15, "{log}");
    for n in 0..3 {
        // Each entry appears once, in the order of its writer.
        let positions: Vec<_> = (0..15)
            .map(|i| log.find(&format!("<{n}-{i}>")).expect("lost entry"))
            .collect();
        assert!(positions.is_sorted(), "{log}");
    }
    let files = s.ok(&["ls", "h4/submit.sock", "/"]);
    assert_eq!(files.lines().filter(|f| f.starts_with("file")).count(), 15);

    // Every change is in both journals: 16 creations and 45 appends.
    let journal = s.journal("h1");
    assert_eq!(journal.len(), 61);
    assert_eq!(journal, s.journal("h2"));
    assert!(!s.path("h3/data").exists());

    // The client machine follows a promotion on the same socket.
    let view = s.view("h4");
    let (first, second) = if view.contains(" primary=h1 ") {
        ("h1", "h2")
    } else {
        ("h2", "h1")
    };
    s.stop(first);
    let started = Instant::now();
    s.wait("h4", " state=read-only generation=1 ");
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(s.ok(&["cat", "h4/submit.sock", "log"]), log);
    assert!(
        !s.run(&["create", "h4/submit.sock", "strict"])
            .status
            .success()
    );
    assert!(s.view("h4").contains(&format!(" primary={second} ")));
    s.start(first);
    s.wait("h4", " state=ready ");
    s.ok(&["append", "h4/submit.sock", "log", "end"]);
    assert_eq!(s.journal("h1"), s.journal("h2"));
}

#[test]
fn no_role_starts_without_three_machines() {
    // Two instances on one machine must not hold two roles.
    let mut s = Swarm::new(THREE);
    s.start_on("h1", "one");
    s.start_on("h2", "two");
    s.start_on("h3", "one");
    s.wait("h2", "h3: available (domain h3, machine one)");
    thread::sleep(Duration::from_secs(5));
    let view = s.view("h2");
    assert!(view.contains(" state=waiting generation=0 "), "{view}");
    assert!(view.contains("different machines and in different failure domains"));
    assert!(s.holders().is_empty());

    s.stop("h3");
    s.wait("h2", "h3: offline");
    assert!(s.holders().is_empty());
    s.start_on("h3", "three");
    s.wait("h2", " state=ready ");

    // The same rule applies if somebody moves a directory later.
    s.stop("h2");
    s.start_on("h2", "one");
    s.wait("h2", "host h1 with role a runs on the same machine");
    thread::sleep(Duration::from_secs(1));
    assert!(s.run(&["status", "h2/data/api.sock"]).stdout.is_empty());
    s.wait("h3", " copies=1 ");
    s.stop("h2");
    s.start_on("h2", "two");
    s.wait("h3", " state=ready ");
}

#[test]
fn a_service_never_outlives_its_instance() {
    let mut s = Swarm::ready(THREE, &["h1", "h2", "h3"]);
    s.ok(&["status", "h1/data/api.sock"]);
    s.stop("h1");
    s.until("end of the service", || {
        !s.run(&["status", "h1/data/api.sock"]).status.success()
    });
    // The same directory cannot serve two instances.
    s.start("h1");
    s.wait("h1", " state=ready ");
    let out = s.run(&["instance", "h1", "lab", "h1", "list", "routes"]);
    assert!(!out.status.success());
    // Nor can it change its name or cluster.
    s.stop("h1");
    for args in [["lab", "h9"], ["other", "h1"]] {
        s.until("free directory", || {
            let out = s.run(&["enroll", "h1", args[0], args[1]]);
            assert!(!out.status.success());
            String::from_utf8_lossy(&out.stderr).contains("belongs to host h1 of cluster lab")
        });
    }
}

#[test]
fn a_lost_machine_needs_an_explicit_replacement() {
    let mut s = Swarm::ready(THREE, &["h1", "h2", "h3"]);
    s.ok(&["create", "h3/submit.sock", "kept"]);
    let id = s.ok(&["enroll", "h9", "lab", "h9"]);
    assert_eq!(id, s.ok(&["enroll", "h9", "lab", "h9"]));

    s.stop("h1");
    thread::sleep(Duration::from_millis(300));
    fs::remove_dir_all(s.path("h1")).unwrap();
    s.start("h1");
    s.wait("h1", "this directory is new: role a belongs to another");
    s.wait("h3", " primary=h2 ");
    assert!(!s.path("h1/data").exists());
    // The witness may still report the offline host until its next poll,
    // especially if h2 was already primary before the restart.
    s.until("replacement identity at the witness", || {
        s.line("h3", "h1").contains("is not the recorded one")
    });
    let line = s.line("h3", "h1");
    assert!(line.contains(" data=blocked "), "{line}");

    // Its routes lead to nothing that concerns the votes.
    let refused = s.run(&["check-voter", "h1/witness.sock"]);
    assert!(!refused.status.success());

    // Authorize the new identity everywhere, then the new disk.
    let view = s.view("h1");
    let id = &view.split("authorize id=").nth(1).unwrap()[..32];
    s.list(&THREE.replace("h1 ", &format!("h1 id={id} ")));
    s.wait("h1", "h1/data is lost. Run `pulsarfs prepare");
    let disk = s.ok(&["prepare", "h1/data", "lab", "a"]);
    s.wait("h3", "copy=new");
    s.until("replacement", || {
        s.run(&["replace", "h2/data/api.sock", "a", disk.trim()])
            .status
            .success()
    });
    s.wait("h3", " state=ready ");
    assert_eq!(s.ok(&["ls", "h1/submit.sock", "/"]), "kept\n");
}

#[test]
fn a_lost_witness_does_not_vote_again() {
    let mut s = Swarm::ready(THREE, &["h1", "h2", "h3"]);
    s.stop("h3");
    thread::sleep(Duration::from_millis(300));
    fs::remove_dir_all(s.path("h3/witness")).unwrap();
    s.start("h3");
    s.wait("h1", "h3/witness are lost");
    s.wait("h1", " state=degraded ");
    assert!(!s.path("h3/witness").exists());
    // Both copies are still enough for strict changes.
    s.ok(&["create", "h1/submit.sock", "x"]);
}

/// The exchange of an HA mount or Docker driver on a machine without a copy.
#[test]
fn ha_clients_use_the_local_routes() {
    let s = Swarm::ready(&format!("{THREE}h4\n"), &["h1", "h2", "h3", "h4"]);
    let exchange = |stream: &mut UnixStream, body: &[u8]| {
        let mut frame = b"PF14".to_vec();
        frame.extend((body.len() as u32).to_be_bytes());
        frame.extend(body);
        stream.write_all(&frame).unwrap();
        let mut head = [0; 8];
        stream.read_exact(&mut head).unwrap();
        let size = u32::from_be_bytes(head[4..].try_into().unwrap());
        let mut reply = vec![0; size as usize];
        stream.read_exact(&mut reply).unwrap();
        reply
    };
    let primary = s.view("h4").contains(" primary=h2 ") as usize;
    for (n, name) in ["a.sock", "b.sock"].into_iter().enumerate() {
        let mut stream = UnixStream::connect(s.path("h4").join(name)).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        // Request::Discover answers with the pair and the copy.
        let reply = exchange(&mut stream, &[19]);
        assert_eq!(reply[2..7], [3, b'l', b'a', b'b', n as u8], "{reply:?}");
        if n == primary {
            // Request::Sync on the same connection needs both copies.
            assert_eq!(exchange(&mut stream, &[5])[0], 0);
        }
    }
}

#[test]
fn an_independent_reserve_follows_the_current_roles_and_replaces_a_disk() {
    let list = format!("{THREE}h4 roles=data\nh5\n");
    let mut s = Swarm::ready(&list, &["h1", "h2", "h3", "h4", "h5"]);
    assert!(!s.run(&["standby", "prepare", "h1"]).status.success());
    assert!(!s.run(&["standby", "prepare", "h5"]).status.success());
    s.ok(&["create", "h3/submit.sock", "file"]);
    s.ok(&["append", "h3/submit.sock", "file", "hello"]);
    let disk = s.ok(&["standby", "prepare", "h4", "8M"]);
    s.wait("h3", "preparation=ready");
    assert!(s.line("h3", "h4").contains("standby=online"));
    s.ok(&["standby", "stop", "h4/standby"]);
    s.wait("h3", "standby=offline");
    s.ok(&["append", "h3/submit.sock", "file", "!"]);
    s.stop("h4");
    s.stop("h1");
    s.wait("h3", " primary=h2 ");
    s.wait("h3", "host=h1 online=false");
    let old = lab::field(&s.line("h3", "h1"), "id").to_string();
    fs::rename(s.path("h1"), s.path("fenced")).unwrap();
    let id = s.ok(&["enroll", "h1", "lab", "h1"]);
    // The offline reserve had a vote, so the former identity must count.
    let line = format!("h1 id={} former={old} ", id.trim());
    s.list(&list.replace("h1 ", &line));
    fs::rename(s.path("h4/standby"), s.path("h1/data")).unwrap();
    s.start("h1");
    s.until("standby inspection", || {
        s.path("h1/data/peer.sock").exists()
            && s.run(&["replace", "h2/b.sock", "a", disk.trim()])
                .status
                .success()
    });
    s.wait("h3", " state=ready ");
    assert_eq!(s.ok(&["cat", "h1/submit.sock", "file"]), "hello!");
    assert_eq!(lab::field(&s.line("h3", "h1"), "disk"), disk.trim());
}

#[test]
fn submit_through_the_witness_skips_a_replica_on_the_first_route() {
    let mut s = Swarm::ready(&format!("{THREE}h4\n"), &["h1", "h2", "h3"]);
    if s.view("h3").contains(" primary=h1 ") {
        s.stop("h1");
        s.wait("h3", " primary=h2 ");
        s.start("h1");
        s.wait("h3", " state=ready ");
    }

    // Model both published replacement forwards. Only the witness has
    // routes to the API sockets. The client cannot use either submit port.
    fs::create_dir(s.path("h3/witness/.ha")).unwrap();
    for (slot, host) in [("a", "h1"), ("b", "h2")] {
        symlink(
            s.path(host).join("data/api.sock"),
            s.path("h3/witness/.ha").join(format!("{slot}.api")),
        )
        .unwrap();
    }
    fs::create_dir(s.path("via-c")).unwrap();
    symlink(s.path("h3/cluster.sock"), s.path("via-c/h3.sock")).unwrap();
    s.launch("h4", "h4", "via-c");
    // One host alone cannot introduce the others: this could be a forgery.
    s.wait("h4", "is not known");
    assert!(s.view("h4").contains(" state=waiting "));
    // Without routes in both directions, the operator names the identities.
    let mut list = String::new();
    for host in ["h1", "h2", "h3", "h4"] {
        let line = s.line(if host == "h4" { "h4" } else { "h3" }, host);
        let roles = if host == "h4" {
            ""
        } else {
            "roles=data,witness"
        };
        list += &format!("{host} id={} {roles}\n", lab::field(&line, "id"));
    }
    s.list(&list);
    s.wait("h4", " a=h1 b=h2 witness=h3 ");
    assert!(
        s.ok(&["status", "h4/a.sock.via-c"])
            .contains("role=replica")
    );
    assert!(
        s.ok(&["status", "h4/b.sock.via-c"])
            .contains("access=write copies=2")
    );
    s.ok(&["create", "h4/b.sock.via-c", "control"]);
    s.ok(&["create", "h4/submit.sock", "log"]);
    s.ok(&["append", "h4/submit.sock", "log", "once"]);
    assert_eq!(s.ok(&["cat", "h4/submit.sock", "log"]), "once");
    assert_eq!(s.journal("h1"), s.journal("h2"));

    // Keep the same client and forwards across promotion and recovery.
    s.stop("h2");
    s.wait("h3", " state=read-only ");
    assert_eq!(s.ok(&["cat", "h4/submit.sock", "log"]), "once");
    assert!(
        !s.run(&["append", "h4/submit.sock", "log", "blocked"])
            .status
            .success()
    );
    s.start("h2");
    s.wait("h3", " state=ready ");
    assert!(s.view("h3").contains(" primary=h1 "));
    s.ok(&["append", "h4/submit.sock", "log", "!"]);
    assert_eq!(s.ok(&["cat", "h4/submit.sock", "log"]), "once!");
    assert_eq!(s.journal("h1"), s.journal("h2"));
}

impl Swarm {
    /// A host by its role in the composition, as the client machine sees it.
    fn holder(&self, role: &str) -> &'static str {
        let view = self.view("h5");
        let start = format!(" {role}=");
        let name = view.split(&start).nth(1).and_then(|s| s.split(' ').next());
        let hosts = ["h1", "h2", "h3", "h4"];
        hosts
            .into_iter()
            .find(|host| Some(*host) == name)
            .unwrap_or_else(|| panic!("no {role} in {view}"))
    }

    /// Wait for all roles on other hosts than this one.
    fn without(&self, host: &str) {
        self.until(&format!("cluster without {host}"), || {
            let view = self.view("h5");
            let first = view.lines().next().unwrap_or_default();
            first.contains(" state=ready ") && !first.contains(&format!("={host} "))
        });
    }

    /// Repeat a change only after a refusal that precedes its execution.
    fn append(&self, text: &str) {
        self.until("write", || {
            let out = self.run(&["append", "h5/submit.sock", "log", text]);
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success() || error.contains("code: 30"),
                "{error}\n{}",
                self.logs()
            );
            out.status.success()
        });
    }

    fn automatic(settings: &str) -> Self {
        let list = format!("{AUTOMATIC}{THREE}h4 roles=data,witness\nh5\n");
        let list = list.replace("reserve=1M", &format!("reserve=1M{settings}"));
        let s = Self::ready(&list, &["h1", "h2", "h3", "h4", "h5"]);
        assert_eq!(s.members(), " a=h1 b=h2 witness=h3");
        s.ok(&["create", "h5/submit.sock", "log"]);
        s
    }
}

#[test]
fn a_reserve_replaces_each_lost_machine() {
    let mut s = Swarm::automatic("");
    let mut expected = String::new();
    for (n, role) in ["witness", "primary", "b", "a"].into_iter().enumerate() {
        let lost = s.holder(role);
        s.stop(lost);
        s.without(lost);
        expected += &format!("<{n}>");
        s.append(&format!("<{n}>"));
        assert_eq!(s.ok(&["cat", "h5/submit.sock", "log"]), expected);
        // It returns with its directory, but without its role.
        s.start(lost);
        s.until("reserve", || {
            s.line("h5", lost)
                .contains(" online=true role=reserve service=reserve ")
        });
        s.without(lost);
    }
    // The initial choice never comes back, also after a restart of all hosts.
    let members = s.members();
    s.running.clear();
    for host in ["h1", "h2", "h3", "h4", "h5"] {
        s.start(host);
    }
    s.wait("h5", " state=ready ");
    assert_eq!(s.members(), members);
    assert_eq!(s.ok(&["cat", "h5/submit.sock", "log"]), expected);
}

#[test]
fn a_machine_is_evacuated_and_loses_its_directory() {
    let mut s = Swarm::automatic("");
    s.append("first");
    let host = s.holder("primary");
    // A machine without data may use all files, but not change the roles.
    let refused = s.run(&["evacuate", "h5/submit.sock", host]);
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("code: 1,"), "{error}");
    let admin = format!("{}/submit.sock", s.holder("witness"));
    s.ok(&["evacuate", &admin, host]);
    s.without(host);
    s.until("evacuated host", || {
        s.line("h5", host).contains(" role=evacuated ")
    });
    s.append("second");

    // An empty directory gets a new identity. It is only a reserve, although
    // the first choice names this host.
    s.stop(host);
    fs::remove_dir_all(s.path(host)).unwrap();
    s.start(host);
    s.ok(&["readmit", &admin, host]);
    s.until("empty reserve", || {
        s.line("h5", host)
            .contains(" role=reserve service=reserve ")
    });
    let next = s.holder("b");
    s.ok(&["evacuate", &admin, next]);
    s.without(next);
    assert!(s.members().contains(host), "{}", s.logs());
    s.append("third");
    let log = s.ok(&["cat", "h5/submit.sock", "log"]);
    assert_eq!(log, "firstsecondthird");
}

#[test]
fn a_holder_that_returns_without_its_files_is_replaced() {
    let mut s = Swarm::automatic("");
    s.append("text");
    for role in ["b", "witness"] {
        let host = s.holder(role);
        let version = |s: &Swarm| {
            let roles = s.run(&["roles", "h5/submit.sock"]);
            let roles = String::from_utf8(roles.stdout).unwrap();
            let settled =
                roles.contains(" confirmed=yes\n") && roles.matches("vote=yes").count() == 3;
            settled.then(|| roles.lines().next().unwrap().to_string())
        };
        let before = version(&s).unwrap();
        s.stop(host);
        fs::remove_dir_all(s.path(host)).unwrap();
        // It answers again before it counts as lost.
        s.start(host);
        s.until("holders with their directories", || {
            version(&s).is_some_and(|now| now != before)
                && s.run(&["status", "h5/submit.sock"])
                    .stdout
                    .windows(8)
                    .any(|w| w == b"copies=2")
        });
        s.append(role);
    }

    // Two of the three first identities no longer exist. A new machine still
    // finds the cluster, because most storage hosts confirm its charter.
    let list = fs::read_to_string(s.path("list")).unwrap();
    s.list(&format!("{list}h6\n"));
    s.start("h6");
    s.wait("h6", " state=ready ");
    assert_eq!(s.ok(&["cat", "h6/submit.sock", "log"]), "textbwitness");
}

#[test]
fn a_reserve_can_have_the_files_before_a_loss() {
    let s = Swarm::automatic(" preload=1s");
    s.append("text");
    s.until("complete reserve", || {
        s.line("h5", "h4").contains(" role=reserve ") && s.line("h5", "h4").contains(" seq=2 ")
    });
    assert_eq!(s.members(), " a=h1 b=h2 witness=h3");
    // It follows later changes as well, but never confirms one.
    s.append("more");
    s.until("current reserve", || s.line("h5", "h4").contains(" seq=3 "));
    // A manual standby would compete with the primary for the same machine.
    let refused = s.run(&["standby", "prepare", "h4"]);
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("prepares the reserves"), "{error}");
}

#[test]
fn automatic_recovery_needs_the_same_list_and_separate_machines() {
    let automatic = format!("{AUTOMATIC}{THREE}h4 roles=data,witness\n");
    let mut s = Swarm::new(&automatic);
    s.start("h1");
    s.start("h2");
    s.start("h3");
    s.wait("h1", " state=ready ");
    // The fourth instance is on a machine that already runs a service.
    s.start_on("h4", "h1");
    s.wait("h4", "host h1 runs on the same machine");
    thread::sleep(Duration::from_secs(2));
    assert!(!s.path("h4/member").exists());
    assert!(s.line("h1", "h4").contains(" service=- copy=none "));
    // The setting applies from the start, or not at all.
    s.list(THREE);
    s.wait("h1", "`recovery` only applies to a new cluster");
    assert_eq!(s.ok(&["ls", "h1/submit.sock", "/"]), "");
}
