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
//! Each instance signs its calls and answers with the key of its directory. The
//! name in a message counts only together with the identity that this host found
//! on its own route, or that the operator put into the list.
//!
//! The instances exchange reports for diagnosis and for the first choice. No
//! report ever grants a vote or a mandate, and neither does Docker.
mod charter;
mod hosts;
mod identity;
mod routes;
#[cfg(test)]
mod tests;
mod view;

use crate::fs::{Reply, Request};
use crate::mandate::{Id, Status, install, lock_directory};
use crate::rpc::{configure, decode, encode, invalid, receive, send};
use crate::service::bind;
use charter::{Member, Proposal, Record, Vote, authorized, propose};
use hosts::{Host, Report, Seen, assign, check_name, electorate};
use identity::{Nonce, Seal, nonce};
use routes::{Access, Port, ROUTES, dial, relay};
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

/// What one instance asks another.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum Call {
    Survey,
    Vote(Box<Proposal>),
    /// The bytes of a role service follow.
    Connect {
        generation: u32,
        slot: Slot,
        port: Port,
    },
}

/// A call that only one host accepts, once.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Letter {
    cluster: String,
    from: String,
    to: String,
    /// Sent by the called instance when it accepted the connection.
    challenge: Nonce,
    /// The answer must be signed together with this value.
    nonce: Nonce,
    call: Call,
}

/// The first frame after the challenge.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum Opening {
    /// Diagnosis needs no identity.
    View,
    Signed(Box<Letter>, Seal),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Answer {
    Report(Box<Report>),
    Vote(Box<Vote>),
    Connected,
    View(View),
    Refused(String),
}

const CALL: &str = "PulsarFS instance call 1";
const ANSWER: &str = "PulsarFS instance answer 1";

fn exchange(
    socket: &Path,
    open: impl FnOnce(Nonce) -> io::Result<Opening>,
) -> io::Result<(Answer, Seal, UnixStream)> {
    let stream = dial(socket)?;
    let read = || {
        receive(&stream).map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock => {
                io::Error::new(io::ErrorKind::TimedOut, "no answer in time")
            }
            io::ErrorKind::UnexpectedEof => io::Error::new(e.kind(), "connection closed"),
            _ => e,
        })
    };
    let opening = open(decode(&read()?)?)?;
    send(&stream, &encode(&opening)?)?;
    let (answer, seal) = decode(&read()?)?;
    Ok((answer, seal, stream))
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
    /// Reports that contradict what this host knows, by sender.
    conflicts: BTreeMap<String, String>,
}

impl State {
    fn host(&self, name: &str) -> Option<&Host> {
        self.hosts.iter().find(|host| host.name == name)
    }

    /// The report of a host, if it still comes from the authorized identity.
    /// The list can change after the answer.
    fn online(&self, name: &str) -> Option<&Report> {
        let report = self.seen.get(name)?.as_ref().ok()?;
        (self.authorized(name) == Some(report.id)).then_some(report)
    }

    /// The report of the machine that rightfully has this role.
    fn holder(&self, slot: Slot) -> Option<&Report> {
        let report = self.online(&self.record.charter()?.member(slot).name)?;
        let who = Member {
            name: report.name.clone(),
            id: report.id,
        };
        (self.role(&who) == Some(slot)).then_some(report)
    }

    fn conflict(&self) -> String {
        let all: Vec<_> = self.conflicts.values().map(String::as_str).collect();
        all.join("; ")
    }

    /// Who may use the name of this host.
    fn authorized(&self, name: &str) -> Option<u128> {
        authorized(&self.hosts, &self.record.known, name)
    }

    /// The role of a machine that has proven its identity. Only the operator
    /// can give the role of a lost directory to another one.
    fn role(&self, who: &Member) -> Option<Slot> {
        let charter = self.record.charter()?;
        let slot = charter.slot(&who.name)?;
        let chosen = self.host(&who.name).and_then(|host| host.id);
        (chosen.unwrap_or(charter.member(slot).id) == who.id).then_some(slot)
    }

    /// The host that serves clients, if any, and its status.
    fn primary(&self) -> Option<(Slot, &Status)> {
        [Slot::A, Slot::B]
            .into_iter()
            .filter_map(|slot| {
                let status = self.holder(slot)?.status.as_ref()?;
                (status.role == "primary").then_some((slot, status))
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
        let charter = self.record.charter()?;
        for other in SLOTS.into_iter().filter(|&other| other != slot) {
            let name = &charter.member(other).name;
            if !self.seen.contains_key(name) {
                return Some(format!("waiting for a first answer of host {name}"));
            }
            // Anybody else on this route must not stop a role.
            if other < slot && self.holder(other).is_some_and(|r| r.machine == machine) {
                return Some(format!(
                    "host {name} with role {other} runs on the same machine"
                ));
            }
        }
        None
    }
}

/// A connection to a local role, and which requests may pass.
type Service = (UnixStream, Access);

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
    fn new(record: Record, dir: PathBuf, machine: String, routes: PathBuf) -> Self {
        Self {
            cluster: record.cluster.clone(),
            name: record.name.clone(),
            id: record.id(),
            machine,
            routes,
            dir,
            state: Mutex::new(State {
                record,
                hosts: Vec::new(),
                list_problem: String::new(),
                seen: BTreeMap::new(),
                running: None,
                problem: String::new(),
                conflicts: BTreeMap::new(),
            }),
        }
    }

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
        let mut problems = vec![state.list_problem.clone(), state.conflict()];
        if state.record.certificate.is_some() {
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
            certificate: state.record.certificate.clone(),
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
                let members = state.record.charter().into_iter().flat_map(|c| &c.members);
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
                        instance.receive(&mut state, report, &who);
                    }
                    Err(e) if last.is_none_or(|time| time.elapsed() > FRESH) => {
                        state
                            .seen
                            .insert(host.clone(), Err(format!("offline: {e}")));
                    }
                    Err(_) => (),
                }
                drop(state);
                thread::sleep(POLL);
            }
        });
    }

    /// Send a signed call on the route to a host. Return the identity that
    /// signed the answer. The caller must compare it.
    fn send(&self, host: &str, call: Call) -> io::Result<(Answer, u128, UnixStream)> {
        let nonce = nonce()?;
        let (answer, seal, stream) = exchange(&self.socket(host), |challenge| {
            let letter = Letter {
                cluster: self.cluster.clone(),
                from: self.name.clone(),
                to: host.into(),
                challenge,
                nonce,
                call,
            };
            let seal = self.state.lock().unwrap().record.sign(CALL, &letter)?;
            Ok(Opening::Signed(Box::new(letter), seal))
        })?;
        let id = seal.signer(ANSWER, &(nonce, host, &answer))?;
        Ok((answer, id, stream))
    }

    /// The same for a host whose identity is known.
    fn ask(&self, host: &str, call: Call) -> io::Result<(Answer, UnixStream)> {
        let (answer, id, stream) = self.send(host, call)?;
        if self.state.lock().unwrap().authorized(host) != Some(id) {
            return Err(invalid(format!("host {host} has a new identity")));
        }
        Ok((answer, stream))
    }

    fn survey(&self, host: &str) -> io::Result<Report> {
        match self.send(host, Call::Survey)? {
            (Answer::Report(report), id, _) if report.name == host && report.id == id => {
                Ok(*report)
            }
            (Answer::Report(report), ..) => {
                Err(invalid(format!("this route leads to host {}", report.name)))
            }
            (Answer::Refused(reason), ..) => Err(invalid(reason)),
            _ => Err(invalid("unexpected answer")),
        }
    }

    /// Use an answer from the route to a host only if it comes from the
    /// authorized identity. A former one can still answer there.
    fn receive(&self, state: &mut State, report: Report, who: &Member) {
        self.note(state, &report, who);
        let seen = match state.authorized(&who.name) {
            Some(id) if id == who.id => Ok(report),
            Some(id) => Err(format!(
                "identity {:032x} is not the recorded one ({id:032x})",
                who.id
            )),
            None => Err("its identity could not be stored".into()),
        };
        state.seen.insert(who.name.clone(), seen);
    }

    /// Remember the identity and the roles that another host reports.
    fn note(&self, state: &mut State, report: &Report, who: &Member) {
        let State { record, hosts, .. } = state;
        let mut result = record.meet(&self.dir, hosts, who);
        if authorized(hosts, &record.known, &who.name) != Some(who.id) {
            // Its report counts for nothing. The view shows the identity.
            state.conflicts.remove(&who.name);
            return;
        }
        if let (Ok(()), Some(certificate)) = (&result, &report.certificate) {
            result = record.learn(&self.dir, hosts, certificate);
        }
        if let Err(e) = result {
            let conflict = format!("host {}: {e}", who.name);
            if state.conflicts.get(&who.name) != Some(&conflict) {
                eprintln!("instance: {conflict}");
                state.conflicts.insert(who.name.clone(), conflict);
            }
        } else {
            state.conflicts.remove(&who.name);
        }
    }

    fn vote(&self, proposal: &Proposal) -> Vote {
        let mut state = self.state.lock().unwrap();
        let State { record, hosts, .. } = &mut *state;
        record.vote(&self.dir, hosts, proposal)
    }

    /// Only authorized machines may use this instance. Return the caller.
    fn check_sender(
        &self,
        letter: &Letter,
        seal: &Seal,
        challenge: Nonce,
    ) -> Result<Member, String> {
        if letter.cluster != self.cluster {
            return Err("this host belongs to another cluster".into());
        }
        if letter.to != self.name || letter.challenge != challenge {
            return Err(format!("this route leads to host {}", self.name));
        }
        let id = seal.signer(CALL, letter).map_err(|e| e.to_string())?;
        let from = &letter.from;
        let state = self.state.lock().unwrap();
        if state.host(from).is_none() {
            return Err(format!("host {from} is not in the list of {}", self.name));
        }
        match state.authorized(from) {
            // A report only repeats what every listed machine may know, and
            // two new hosts need it to learn about each other.
            _ if matches!(letter.call, Call::Survey) => (),
            Some(known) if known == id => (),
            Some(_) => {
                return Err(format!(
                    "identity {id:032x} is not the authorized one of host {from}"
                ));
            }
            None => return Err(format!("the identity of host {from} is not known yet")),
        }
        Ok(Member {
            name: from.clone(),
            id,
        })
    }

    /// Also return the local service that the caller may use.
    fn handle(&self, caller: &Member, call: Call) -> Result<(Answer, Option<Service>), String> {
        match call {
            Call::Survey => {
                let state = self.state.lock().unwrap();
                // Also without an authorization: others show this identity.
                match state.seen.get(&self.name) {
                    Some(Ok(report)) => Ok((Answer::Report(Box::new(report.clone())), None)),
                    _ => Err("no report yet".into()),
                }
            }
            Call::Vote(proposal) if proposal.from != *caller => {
                Err("this proposal belongs to another host".into())
            }
            Call::Vote(proposal) => Ok((Answer::Vote(Box::new(self.vote(&proposal))), None)),
            Call::Connect {
                generation,
                slot,
                port,
            } => {
                let state = self.state.lock().unwrap();
                let host = state.host(&caller.name);
                let reserve = host.filter(|host| host.data).map(|host| host.name.clone());
                let role = state.role(caller);
                // A lost holder with a new identity is no reserve either.
                let named = state.record.charter().and_then(|c| c.slot(&caller.name));
                drop(state);
                let access = port.admit(role, reserve.filter(|_| named.is_none()), slot)?;
                let stream = self.local(slot, port, generation);
                let stream = stream.map_err(|e| e.to_string())?;
                Ok((Answer::Connected, Some((stream, access))))
            }
        }
    }

    fn answer(&self, stream: &UnixStream) -> io::Result<()> {
        configure(stream, 5)?;
        let challenge = nonce()?;
        send(stream, &encode(&challenge)?)?;
        let (result, nonce) = match decode(&receive(stream)?)? {
            Opening::View => {
                let view = View::new(&self.state.lock().unwrap());
                (Ok((Answer::View(view), None)), challenge)
            }
            Opening::Signed(letter, seal) => {
                let nonce = letter.nonce;
                let result = self
                    .check_sender(&letter, &seal, challenge)
                    .and_then(|caller| self.handle(&caller, letter.call));
                (result, nonce)
            }
        };
        let (answer, service) = result.unwrap_or_else(|e| (Answer::Refused(e), None));
        let signed = (nonce, &self.name, &answer);
        let seal = self.state.lock().unwrap().record.sign(ANSWER, &signed)?;
        send(stream, &encode(&(&answer, seal))?)?;
        match service {
            Some((service, access)) => relay(stream, &service, access),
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
        if state.record.certificate.is_some() {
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
        let (voter, hosts) = (state.record.clone(), state.hosts.clone());
        drop(state);
        let ballot = match voter.next_ballot(self.seen) {
            Ok(ballot) => ballot,
            Err(e) => return instance.set_problem(format!("not initialized: {e}")),
        };
        let result = propose(&voter, &hosts, ballot, wanted, |host, proposal| {
            if host == instance.name {
                return Ok(instance.vote(proposal));
            }
            // A host that lost its directory has forgotten its promises. Its
            // new identity is refused here.
            match instance.ask(host, Call::Vote(Box::new(proposal.clone()))) {
                Ok((Answer::Vote(vote), _)) => Ok(*vote),
                Ok((Answer::Refused(reason), _)) => Err(reason),
                Ok(_) => Err("unexpected answer".into()),
                Err(e) => Err(format!("offline: {e}")),
            }
        });
        let result = result.and_then(|certificate| {
            let mut state = instance.state.lock().unwrap();
            let State { record, hosts, .. } = &mut *state;
            let learned = record.learn(&instance.dir, hosts, &certificate);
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
        let Some(charter) = state.record.charter().cloned() else {
            return;
        };
        let Some(slot) = state.role(&instance.own()) else {
            let reason = charter.slot(&instance.name).map(|slot| {
                format!(
                    "this directory is new: role {slot} belongs to another identity of host {}. \
                     If that machine is lost, authorize id={:032x} in the host list",
                    instance.name, instance.id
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
        if !installed && charter.member(slot).id == instance.id {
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

/// Create the private directory of an instance and return its identity.
pub fn enroll(dir: &Path, cluster: &str, name: &str) -> io::Result<u128> {
    let _lock = create(dir)?;
    Ok(identify(dir, cluster, name)?.id())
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

fn identify(dir: &Path, cluster: &str, name: &str) -> io::Result<Record> {
    check_cluster(cluster)?;
    check_name(name)?;
    if let Some(record) = Record::load(dir)? {
        if record.cluster != cluster || record.name != name {
            return Err(invalid(format!(
                "this directory belongs to host {} of cluster {} with identity {:032x}",
                record.name,
                record.cluster,
                record.id()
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
    Record::create(dir, cluster, name)
}

pub fn serve(dir: &Path, cluster: &str, name: &str, list: &Path, routes: &Path) -> io::Result<()> {
    let _lock = create(dir)?;
    let dir = dir.canonicalize()?;
    let record = identify(&dir, cluster, name)?;
    let routes = std::path::absolute(routes)?;
    let instance = Arc::new(Instance::new(record, dir, machine()?, routes));
    eprintln!(
        "instance {name} {} (identity {:032x})",
        instance.dir.join(SOCKET).display(),
        instance.id
    );
    let mut founding = Founding::default();
    let mut supervisor = Supervisor::default();
    instance.observe();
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
    let Answer::View(view) = exchange(&dir.join(SOCKET), |_| Ok(Opening::View))?.0 else {
        return Err(invalid("no instance view"));
    };
    view.reserve(&record.name, record.id())?;
    Ok(record.cluster)
}

/// Ask any instance what it knows about the cluster.
pub fn view(socket: &Path) -> io::Result<String> {
    match exchange(socket, |_| Ok(Opening::View))?.0 {
        Answer::View(view) => Ok(view.to_string()),
        Answer::Refused(reason) => Err(invalid(reason)),
        _ => Err(invalid("unexpected answer")),
    }
}
