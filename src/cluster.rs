//! One instance runs on each machine. Three of them get the roles of an
//! elected pair, the others serve their clients and stay in reserve.
//!
//! - The [list](hosts) names the machines that the operator authorizes.
//! - The [charter](charter) is the durable choice of three of them. A majority
//!   of the storage hosts makes it once, before any voter exists.
//! - After that, the existing voters decide alone: an instance only starts
//!   the service of its own role, whose ballot contains the charter.
//! - The [routes](routes) lead to the holders of the roles from any machine.
//!
//! The instances exchange reports for diagnosis and for the first choice. No
//! report ever grants a vote or a mandate, and neither does Docker.
mod charter;
mod hosts;
mod routes;
#[cfg(test)]
mod tests;
mod view;

use crate::fs::{Reply, Request};
use crate::mandate::{Id, Status, install, lock_directory};
use crate::rpc::{configure, decode, encode, invalid, receive, send};
use crate::service::bind;
use charter::{Member, Proposal, Record, Vote, propose};
use hosts::{Host, Report, Seen, assign, check_name, electorate};
use routes::{Port, ROUTES, dial, splice};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use view::View;

const TICK: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_secs(1);
/// How long a report is valid without a new answer.
const FRESH: Duration = Duration::from_secs(8);
/// Give the preferred hosts of the list some time to start.
const SETTLE: Duration = Duration::from_secs(3);
const RESTART: Duration = Duration::from_secs(2);
const SOCKET: &str = "cluster.sock";

/// A role. At most one runs on each machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Slot {
    A,
    B,
    C,
}

const SLOTS: [Slot; 3] = [Slot::A, Slot::B, Slot::C];

impl Slot {
    fn copy(self) -> Option<Id> {
        match self {
            Slot::A => Some(Id::A),
            Slot::B => Some(Id::B),
            Slot::C => None,
        }
    }

    fn directory(self) -> &'static str {
        if self == Slot::C { "witness" } else { "data" }
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Slot::A => "a",
            Slot::B => "b",
            Slot::C => "witness",
        })
    }
}

/// First frame of a connection to an instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum Call {
    Survey {
        from: String,
        cluster: String,
    },
    Vote {
        cluster: String,
        proposal: Box<Proposal>,
    },
    /// The bytes of a role service follow.
    Connect {
        from: String,
        cluster: String,
        generation: u32,
        slot: Slot,
        port: Port,
    },
    View,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Answer {
    Report(Box<Report>),
    /// With the identity of the voter.
    Vote(u128, Vote),
    Connected,
    View(View),
    Refused(String),
}

fn ask(socket: &Path, call: &Call) -> io::Result<(Answer, UnixStream)> {
    let stream = dial(socket)?;
    send(&stream, &encode(call)?)?;
    let bytes = receive(&stream).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock => io::Error::new(io::ErrorKind::TimedOut, "no answer in time"),
        io::ErrorKind::UnexpectedEof => io::Error::new(e.kind(), "connection closed"),
        _ => e,
    })?;
    Ok((decode(&bytes)?, stream))
}

struct State {
    record: Record,
    hosts: Vec<Host>,
    list_problem: String,
    /// The last answer of each host, including this one.
    seen: BTreeMap<String, Seen>,
    running: Option<Slot>,
    /// Why the local role does not run, or why no roles exist yet.
    problem: String,
    conflict: String,
}

impl State {
    fn host(&self, name: &str) -> Option<&Host> {
        self.hosts.iter().find(|host| host.name == name)
    }

    fn online(&self, name: &str) -> Option<&Report> {
        self.seen.get(name)?.as_ref().ok()
    }

    /// The role that the charter gives to exactly this instance.
    fn role(&self) -> Option<Slot> {
        let charter = self.record.charter.as_ref()?;
        let slot = charter.slot(&self.record.name)?;
        (charter.member(slot).id == self.record.id).then_some(slot)
    }

    /// The host that serves clients, if any, and its status.
    fn primary(&self) -> Option<(Slot, &Status)> {
        let charter = self.record.charter.as_ref()?;
        [Slot::A, Slot::B]
            .into_iter()
            .filter_map(|slot| {
                let report = self.online(&charter.member(slot).name)?;
                let status = report.status.as_ref()?;
                (report.id == charter.member(slot).id && status.role == "primary")
                    .then_some((slot, status))
            })
            .max_by_key(|(_, status)| status.term)
    }

    /// Which copies to try for file operations, the best one first.
    fn entry(&self) -> (Slot, Slot) {
        let first = self.primary().map(|(slot, _)| slot).or(self.running);
        if first == Some(Slot::B) {
            (Slot::B, Slot::A)
        } else {
            (Slot::A, Slot::B)
        }
    }

    /// Two roles must not depend on one machine. The first one in the
    /// charter wins, so that both hosts come to the same result.
    fn blocked(&self, slot: Slot, machine: &str) -> Option<String> {
        let charter = self.record.charter.as_ref()?;
        for other in SLOTS.into_iter().filter(|&other| other != slot) {
            let name = &charter.member(other).name;
            match self.seen.get(name) {
                None => return Some(format!("waiting for a first answer of host {name}")),
                Some(Ok(report)) if other < slot && report.machine == machine => {
                    return Some(format!(
                        "host {name} with role {other} runs on the same machine"
                    ));
                }
                _ => (),
            }
        }
        None
    }
}

struct Instance {
    dir: PathBuf,
    cluster: String,
    name: String,
    id: u128,
    machine: String,
    routes: PathBuf,
    state: Mutex<State>,
}

/// All services on one running kernel share this value, also in containers.
/// Tests simulate several machines with the variable.
fn machine() -> io::Result<String> {
    if let Ok(name) = std::env::var("PULSARFS_MACHINE") {
        check_name(&name)?;
        return Ok(name);
    }
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .into())
}

fn check_cluster(name: &str) -> io::Result<()> {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b"-_".contains(&b);
    if name.is_empty() || name.len() > 64 || !name.bytes().all(valid) {
        return Err(invalid("invalid cluster name"));
    }
    Ok(())
}

fn query(socket: &Path) -> io::Result<Status> {
    let stream = UnixStream::connect(socket)?;
    configure(&stream, 1)?;
    send(&stream, &encode(&Request::Status)?)?;
    match decode::<crate::fs::Result<Reply>>(&receive(&stream)?)? {
        Ok(Reply::Status(status)) => Ok(status),
        _ => Err(invalid("expected status")),
    }
}

impl Instance {
    fn socket(&self, host: &str) -> PathBuf {
        self.routes.join(format!("{host}.sock"))
    }

    fn own(&self) -> Member {
        Member {
            name: self.name.clone(),
            id: self.id,
        }
    }

    /// Describe this machine for the others.
    fn observe(&self) {
        let running = self.state.lock().unwrap().running;
        let status = running
            .and_then(Slot::copy)
            .and_then(|_| query(&self.dir.join("data/api.sock")).ok());
        let space = rustix::fs::statvfs(&self.dir);
        let standby = if running.is_none() {
            crate::standby::summary(&self.dir.join("standby"))
        } else {
            None
        };
        let mut state = self.state.lock().unwrap();
        let mut problems = vec![state.list_problem.clone(), state.conflict.clone()];
        if state.record.charter.is_some() {
            problems.push(state.problem.clone());
        }
        problems.retain(|problem| !problem.is_empty());
        let report = Report {
            name: self.name.clone(),
            id: self.id,
            machine: self.machine.clone(),
            dir: self.dir.clone(),
            free: space.as_ref().map_or(0, |s| s.f_bavail * s.f_frsize),
            electorate: electorate(&state.hosts),
            charter: state.record.charter.clone(),
            running,
            status,
            copy: self.dir.join("data").exists(),
            standby,
            problem: problems.join("; "),
        };
        state.seen.insert(self.name.clone(), Ok(report));
    }

    /// Follow the list, so that a new machine needs no restart elsewhere.
    fn reload(self: &Arc<Self>, list: &Path) {
        let result = fs::read_to_string(list).and_then(|text| hosts::parse(&text));
        let mut state = self.state.lock().unwrap();
        match result {
            Ok(mut hosts) => {
                state.list_problem.clear();
                // The list never takes a role away: its votes would be lost.
                let members = state.record.charter.iter().flat_map(|c| &c.members);
                let missing: Vec<_> = members
                    .filter(|member| hosts.iter().all(|host| host.name != member.name))
                    .map(|member| member.name.clone())
                    .collect();
                if !missing.is_empty() {
                    state.list_problem = format!(
                        "the host list lacks {}, which still has a role",
                        missing.join(", ")
                    );
                }
                hosts.extend(missing.into_iter().map(Host::new));
                if hosts == state.hosts {
                    return;
                }
                for host in &hosts {
                    if host.name != self.name && state.host(&host.name).is_none() {
                        self.watch(host.name.clone());
                    }
                }
                state
                    .seen
                    .retain(|name, _| hosts.iter().any(|h| h.name == *name));
                state.hosts = hosts;
            }
            // An unreadable list does not change what is already running.
            Err(e) => state.list_problem = format!("cannot read the host list: {e}"),
        }
    }

    fn watch(self: &Arc<Self>, host: String) {
        let instance = Arc::clone(self);
        thread::spawn(move || {
            let mut last = None;
            loop {
                let result = instance.survey(&host);
                let mut state = instance.state.lock().unwrap();
                if state.host(&host).is_none() {
                    return;
                }
                match result {
                    Ok(report) => {
                        last = Some(Instant::now());
                        let who = Member {
                            name: host.clone(),
                            id: report.id,
                        };
                        instance.note(&mut state, &report, &who);
                        state.seen.insert(host.clone(), Ok(report));
                    }
                    Err(e) if last.is_none_or(|time| time.elapsed() > FRESH) => {
                        state.seen.insert(host.clone(), Err(e.to_string()));
                    }
                    Err(_) => (),
                }
                drop(state);
                thread::sleep(POLL);
            }
        });
    }

    fn survey(&self, host: &str) -> io::Result<Report> {
        let call = Call::Survey {
            from: self.name.clone(),
            cluster: self.cluster.clone(),
        };
        match ask(&self.socket(host), &call)?.0 {
            Answer::Report(report) if report.name == host => Ok(*report),
            Answer::Report(report) => {
                Err(invalid(format!("this route leads to host {}", report.name)))
            }
            Answer::Refused(reason) => Err(invalid(reason)),
            _ => Err(invalid("unexpected answer")),
        }
    }

    /// Remember the identity and the roles that another host reports.
    fn note(&self, state: &mut State, report: &Report, who: &Member) {
        let State { record, hosts, .. } = state;
        let mut result = record.meet(&self.dir, hosts, who);
        if let (Ok(()), Some(charter)) = (&result, &report.charter) {
            result = record.learn(&self.dir, charter);
        }
        if let Err(e) = result {
            let conflict = format!("host {}: {e}", who.name);
            if state.conflict != conflict {
                eprintln!("instance: {conflict}");
                state.conflict = conflict;
            }
        }
    }

    fn vote(&self, proposal: &Proposal) -> Vote {
        let mut state = self.state.lock().unwrap();
        let State { record, hosts, .. } = &mut *state;
        record.vote(&self.dir, hosts, proposal)
    }

    /// Only hosts of the list may use this instance.
    fn check_sender(&self, from: &str, cluster: &str) -> Result<(), String> {
        if cluster != self.cluster {
            return Err("this host belongs to another cluster".into());
        }
        if self.state.lock().unwrap().host(from).is_none() {
            return Err(format!("host {from} is not in the list of {}", self.name));
        }
        Ok(())
    }

    fn answer(&self, stream: &UnixStream) -> io::Result<()> {
        configure(stream, 5)?;
        let mut service = None;
        let answer = match decode(&receive(stream)?)? {
            Call::View => Ok(Answer::View(View::new(&self.state.lock().unwrap()))),
            Call::Survey { from, cluster } => self.check_sender(&from, &cluster).map(|()| {
                let state = self.state.lock().unwrap();
                let report = state.online(&self.name).expect("own report");
                Answer::Report(Box::new(report.clone()))
            }),
            Call::Vote { cluster, proposal } => self
                .check_sender(&proposal.from.name, &cluster)
                .map(|()| Answer::Vote(self.id, self.vote(&proposal))),
            Call::Connect {
                from,
                cluster,
                generation,
                slot,
                port,
            } => self.check_sender(&from, &cluster).and_then(|()| {
                let local = self.local(slot, port, generation);
                service = Some(local.map_err(|e| e.to_string())?);
                Ok(Answer::Connected)
            }),
        };
        send(stream, &encode(&answer.unwrap_or_else(Answer::Refused))?)?;
        match service {
            Some(service) => splice(stream, &service),
            None => Ok(()),
        }
    }

    fn listen(self: &Arc<Self>) -> io::Result<()> {
        let listener = bind(&self.dir.join(SOCKET))?;
        let instance = Arc::clone(self);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    // For example too many open files.
                    thread::sleep(TICK);
                    continue;
                };
                let instance = Arc::clone(&instance);
                thread::spawn(move || {
                    // The other end sees a closed connection.
                    let _ = instance.answer(&stream);
                });
            }
        });
        Ok(())
    }

    fn set_problem(&self, problem: String) {
        let mut state = self.state.lock().unwrap();
        if state.problem != problem {
            if !problem.is_empty() {
                eprintln!("instance: {problem}");
            }
            state.problem = problem;
        }
    }
}

/// Choose the first roles as soon as three hosts can hold them.
#[derive(Default)]
struct Founding {
    possible: Option<Instant>,
    retry: Option<Instant>,
    seen: charter::Ballot,
}

impl Founding {
    fn step(&mut self, instance: &Instance) {
        let state = instance.state.lock().unwrap();
        if state.record.charter.is_some() {
            return;
        }
        let names = electorate(&state.hosts);
        let wanted = assign(&state.hosts, &state.seen, &state.record.known);
        let online: Vec<_> = names.iter().filter(|n| state.online(n).is_some()).collect();
        // One host after the other, so that they do not outbid each other.
        let position = online.iter().position(|name| **name == instance.name);
        let complete = online.len() == names.len();
        let wanted = match wanted {
            Ok(wanted) => wanted,
            Err(reason) => {
                drop(state);
                self.possible = None;
                return instance.set_problem(reason);
            }
        };
        let Some(position) = position else {
            return;
        };
        let now = Instant::now();
        let turn = SETTLE * position as u32 + if complete { Duration::ZERO } else { SETTLE };
        if now < *self.possible.get_or_insert(now) + turn || self.retry.is_some_and(|t| now < t) {
            return;
        }
        let proposal = Proposal {
            from: instance.own(),
            electorate: names,
            ballot: state.record.next_ballot(self.seen),
            value: None,
        };
        let known = state.record.known.clone();
        drop(state);
        let result = propose(&proposal, wanted, |host, proposal| {
            if host == instance.name {
                return Ok(instance.vote(proposal));
            }
            let call = Call::Vote {
                cluster: instance.cluster.clone(),
                proposal: Box::new(proposal.clone()),
            };
            match ask(&instance.socket(host), &call) {
                // A host that lost its directory has forgotten its promises.
                Ok((Answer::Vote(id, _), _)) if known.get(host).is_some_and(|k| *k != id) => {
                    Err("this host has a new identity".into())
                }
                Ok((Answer::Vote(_, vote), _)) => Ok(vote),
                Ok((Answer::Refused(reason), _)) => Err(reason),
                Ok(_) => Err("unexpected answer".into()),
                Err(e) => Err(format!("offline: {e}")),
            }
        });
        let result = result.and_then(|charter| {
            let mut state = instance.state.lock().unwrap();
            let learned = state.record.learn(&instance.dir, &charter);
            learned.map_err(|e| (e.to_string(), (0, 0)))
        });
        match result {
            Ok(()) => instance.set_problem(String::new()),
            Err((reason, seen)) => {
                self.seen = seen;
                self.retry = Some(Instant::now() + POLL * (position as u32 + 1));
                instance.set_problem(format!("not initialized: {reason}"));
            }
        }
    }
}

/// Runs the service of the local role as a child process. It ends with this
/// thread, so call it only from the main one.
#[derive(Default)]
struct Supervisor {
    child: Option<Child>,
    retry: Option<Instant>,
}

impl Supervisor {
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // The journal and the votes survive a power failure as well.
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn step(&mut self, instance: &Instance) {
        if let Some(child) = &mut self.child
            && let Ok(Some(status)) = child.try_wait()
        {
            self.child = None;
            self.retry = Some(Instant::now() + RESTART);
            instance.state.lock().unwrap().running = None;
            instance.set_problem(format!(
                "the service of the local role stopped ({status}), see its log"
            ));
        }
        let state = instance.state.lock().unwrap();
        let Some(charter) = state.record.charter.clone() else {
            return;
        };
        let Some(slot) = state.role() else {
            let reason = charter.slot(&instance.name).map(|slot| {
                format!(
                    "this directory is new: role {slot} belongs to host {} with identity {:032x}",
                    instance.name,
                    charter.member(slot).id
                )
            });
            drop(state);
            return instance.set_problem(reason.unwrap_or_default());
        };
        let blocked = state.blocked(slot, &instance.machine);
        drop(state);
        if let Some(reason) = blocked {
            self.stop();
            instance.state.lock().unwrap().running = None;
            return instance.set_problem(reason);
        }
        if self.child.is_some() || self.retry.is_some_and(|t| Instant::now() < t) {
            return;
        }
        match self.start(instance, slot, &charter) {
            Ok(child) => {
                eprintln!("instance: starting role {slot}");
                self.child = Some(child);
                instance.state.lock().unwrap().running = Some(slot);
                instance.set_problem(String::new());
            }
            Err(e) => {
                self.retry = Some(Instant::now() + RESTART);
                instance.set_problem(format!("cannot start role {slot}: {e}"));
            }
        }
    }

    fn start(
        &self,
        instance: &Instance,
        slot: Slot,
        charter: &charter::Charter,
    ) -> io::Result<Child> {
        let dir = instance.dir.join(slot.directory());
        let installed = instance.state.lock().unwrap().record.installed;
        if !installed {
            let labels = charter.labels();
            install(
                &dir,
                &instance.cluster,
                slot.copy(),
                charter.generation,
                labels,
            )?;
            let mut state = instance.state.lock().unwrap();
            state.record.update(&instance.dir, |r| r.installed = true)?;
        } else if let Some(id) = slot.copy()
            && dir.join("standby").try_exists()?
        {
            // A fenced, re-enrolled slot can use the disk of a reserve.
            // Keep it under the same supervisor through final admission.
            return Command::new(std::env::current_exe()?)
                .arg("role")
                .arg(std::process::id().to_string())
                .arg("standby")
                .arg("member")
                .arg(dir)
                .arg(&instance.cluster)
                .arg(id.to_string())
                .stdin(Stdio::null())
                .spawn();
        } else if !dir.join(crate::journal::MANDATE).try_exists()? {
            // An empty directory has forgotten its votes. Only an explicit
            // replacement may continue without them.
            return Err(invalid(match slot.copy() {
                Some(id) => format!(
                    "the directory {} is lost. Run `pulsarfs prepare {0} {} {id}`, \
                     then `pulsarfs replace` on the primary",
                    dir.display(),
                    instance.cluster
                ),
                None => format!("the votes in {} are lost", dir.display()),
            }));
        }
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("role")
            .arg(std::process::id().to_string())
            .arg(if slot == Slot::C { "witness" } else { "node" })
            .arg(&dir)
            .arg(&instance.cluster)
            .stdin(Stdio::null());
        if let Some(id) = slot.copy() {
            command
                .arg(id.to_string())
                .arg(instance.dir.join("peer.sock"))
                .arg(instance.dir.join("witness.sock"));
        }
        command.spawn()
    }
}

/// Create the private directory of an instance and return its identity. With
/// an explicit identity, it takes the place of a lost directory.
pub fn enroll(dir: &Path, cluster: &str, name: &str, id: Option<u128>) -> io::Result<u128> {
    let _lock = create(dir)?;
    Ok(identify(dir, cluster, name, id)?.id)
}

fn create(dir: &Path) -> io::Result<fs::File> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        result => result?,
    }
    let lock = lock_directory(dir)?;
    let path = dir.canonicalize()?;
    fs::File::open(path.parent().ok_or_else(|| invalid("no parent"))?)?.sync_all()?;
    Ok(lock)
}

fn identify(dir: &Path, cluster: &str, name: &str, id: Option<u128>) -> io::Result<Record> {
    check_cluster(cluster)?;
    check_name(name)?;
    if let Some(record) = Record::load(dir)? {
        if record.cluster != cluster || record.name != name || id.is_some_and(|id| id != record.id)
        {
            return Err(invalid(format!(
                "this directory belongs to host {} of cluster {} with identity {:032x}",
                record.name, record.cluster, record.id
            )));
        }
        return Ok(record);
    }
    for used in ["data", "witness", "format", crate::journal::MANDATE] {
        if dir.join(used).try_exists()? {
            return Err(invalid(format!(
                "this directory has no identity, but already contains {used:?}"
            )));
        }
    }
    Record::create(dir, cluster, name, id)
}

pub fn serve(dir: &Path, cluster: &str, name: &str, list: &Path, routes: &Path) -> io::Result<()> {
    let _lock = create(dir)?;
    let dir = dir.canonicalize()?;
    let record = identify(&dir, cluster, name, None)?;
    let instance = Arc::new(Instance {
        cluster: cluster.into(),
        name: name.into(),
        id: record.id,
        machine: machine()?,
        routes: std::path::absolute(routes)?,
        state: Mutex::new(State {
            record,
            hosts: Vec::new(),
            list_problem: String::new(),
            seen: BTreeMap::new(),
            running: None,
            problem: String::new(),
            conflict: String::new(),
        }),
        dir,
    });
    eprintln!(
        "instance {name} {} (identity {:032x})",
        instance.dir.join(SOCKET).display(),
        instance.id
    );
    let mut founding = Founding::default();
    let mut supervisor = Supervisor::default();
    instance.observe();
    {
        let mut state = instance.state.lock().unwrap();
        let own = instance.own();
        state.record.known.insert(own.name, own.id);
    }
    for (name, target) in ROUTES {
        instance.route(name, target)?;
    }
    instance.reload(list);
    instance.observe();
    instance.listen()?;
    loop {
        instance.reload(list);
        instance.observe();
        founding.step(&instance);
        supervisor.step(&instance);
        thread::sleep(TICK);
    }
}

/// Only the local, authorized reserve can prepare its private directory.
pub(crate) fn reserve(dir: &Path) -> io::Result<String> {
    let record = Record::load(dir)?.ok_or_else(|| invalid("missing instance identity"))?;
    let Answer::View(view) = ask(&dir.join(SOCKET), &Call::View)?.0 else {
        return Err(invalid("no instance view"));
    };
    view.reserve(&record.name, record.id)?;
    Ok(record.cluster)
}

/// Ask any instance what it knows about the cluster.
pub fn view(socket: &Path) -> io::Result<String> {
    match ask(socket, &Call::View)?.0 {
        Answer::View(view) => Ok(view.to_string()),
        Answer::Refused(reason) => Err(invalid(reason)),
        _ => Err(invalid("unexpected answer")),
    }
}
