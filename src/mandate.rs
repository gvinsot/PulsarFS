//! Decides which copy is the primary. The two copies and a witness each have
//! one vote, and a primary needs two of them.
//!
//! - A *mandate* is a term number with its primary. Each voter stores it
//!   before it answers, and never accepts an older one again.
//! - A voter that grants or renews a mandate promises not to elect another
//!   node for `LEASE`. The primary stops earlier, so two primaries can never
//!   answer clients at the same time. The clock includes time in suspend.
//! - A *proof* is the last change that a primary reported to be durable on
//!   both copies. A copy that lacks it must never become primary.
//!
//! The replica checks the term of every message that changes its journal.
//! Because each change needs both copies, a primary that lost its mandate
//! cannot complete one, however long it was stopped.
use crate::journal::{Head, MANDATE, Volume};
use crate::rpc::{configure, decode, encode, invalid, receive, send};
use crate::service::bind;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How long a voter keeps its promise after the last sign of the primary.
pub const LEASE: Duration = Duration::from_secs(5);
/// The primary counts from before its request, and stops this much earlier in
/// case the clocks of the hosts run at different speeds.
const MARGIN: Duration = Duration::from_millis(500);
pub const RENEW: Duration = Duration::from_secs(1);
const PROOF: &str = "proof";

/// Name of a copy.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Id {
    A,
    B,
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Id::A => "a",
            Id::B => "b",
        })
    }
}

impl FromStr for Id {
    type Err = io::Error;

    fn from_str(name: &str) -> io::Result<Self> {
        match name {
            "a" => Ok(Id::A),
            "b" => Ok(Id::B),
            _ => Err(invalid("the name of a copy is `a` or `b`")),
        }
    }
}

/// The other voters, from the point of view of one copy.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Voter {
    Peer,
    Witness,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Access {
    None,
    Read,
    Write,
}

/// What a node tells its clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub role: String,
    pub term: u64,
    /// The primary of this term, if votes decide the roles.
    pub primary: Option<Id>,
    pub seq: u64,
    pub confirmed: Option<u64>,
    pub access: Access,
    pub reason: String,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let primary = self.primary.map_or("-".into(), |id| id.to_string());
        let confirmed = self.confirmed.map_or("unknown".into(), |s| s.to_string());
        let access = match self.access {
            Access::None => "none",
            Access::Read => "read",
            Access::Write => "write",
        };
        write!(
            f,
            "role={} term={} primary={primary} seq={} confirmed={confirmed} access={access} reason={:?}",
            self.role, self.term, self.seq, self.reason
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Action {
    /// Ask for a vote. Without the flag, only ask what the answer would be:
    /// an isolated node must not raise the term again and again.
    Campaign(Head, bool),
    Renew,
    Prove(Head),
    /// Release the promise early.
    Resign,
    /// Start a replication session.
    Replicate(Head),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub pair: String,
    pub node: Id,
    pub term: u64,
    pub action: Action,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Answer {
    pub granted: bool,
    pub term: u64,
    pub reason: String,
    pub proof: Option<Head>,
    /// End of the voter's own journal. Absent on a witness or a damaged copy.
    pub head: Option<Head>,
}

pub fn ask(socket: &Path, message: &Message, timeout: Duration) -> io::Result<Answer> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    send(&stream, &encode(message)?)?;
    decode(&receive(&stream)?)
}

/// The durable vote.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ballot {
    pair: String,
    // Absent for the witness.
    member: Option<Id>,
    term: u64,
    primary: Option<Id>,
    // The last local record may be missing on the other copy, because this
    // node was primary since the copies were last known to be equal.
    authored: bool,
}

struct Lead {
    // Start of the last request that each voter granted.
    peer: Option<Duration>,
    witness: Option<Duration>,
    // Set after the last step of the promotion.
    serving: bool,
}

struct State {
    ballot: Ballot,
    // End of the promise to `ballot.primary`.
    expires: Duration,
    lead: Option<Lead>,
    // Highest term known to exist.
    seen: u64,
    head: Option<Head>,
    confirmed: Option<Head>,
    synced: bool,
    reason: String,
    // Why this copy can no longer become primary, until a restart.
    fault: Option<String>,
}

pub struct Authority {
    dir: PathBuf,
    state: Mutex<State>,
    // Separate, because reports are frequent and must not delay a renewal.
    proof: Mutex<Option<Head>>,
}

fn now() -> Duration {
    let time = clock_gettime(ClockId::Boottime);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

fn load<T: DeserializeOwned>(dir: &Path, name: &str) -> io::Result<Option<T>> {
    let bytes = match fs::read(dir.join(name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let (digest, body) = bytes
        .split_at_checked(32)
        .ok_or_else(|| invalid(format!("damaged {name} file")))?;
    if digest != blake3::hash(body).as_bytes() {
        return Err(invalid(format!("damaged {name} file")));
    }
    decode(body).map(Some)
}

fn store(dir: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    let body = encode(value)?;
    let temp = dir.join(format!("{name}.new"));
    let mut file = File::create(&temp)?;
    file.write_all(blake3::hash(&body).as_bytes())?;
    file.write_all(&body)?;
    file.sync_all()?;
    fs::rename(temp, dir.join(name))?;
    File::open(dir)?.sync_all()
}

impl Lead {
    fn renewed(&self) -> bool {
        let last = self.peer.max(self.witness);
        last.is_some_and(|sent| sent + LEASE - MARGIN > now())
    }
}

impl Authority {
    /// The caller holds the lock of the directory. `authored` applies only if
    /// the directory does not contain a mandate yet.
    pub fn open(dir: &Path, pair: &str, member: Option<Id>, authored: bool) -> io::Result<Self> {
        let ballot = match load::<Ballot>(dir, MANDATE)? {
            Some(ballot) if ballot.pair != pair || ballot.member != member => {
                return Err(invalid(
                    "this directory belongs to another pair or another copy",
                ));
            }
            Some(ballot) => ballot,
            None => {
                let ballot = Ballot {
                    pair: pair.into(),
                    member,
                    term: 0,
                    primary: None,
                    authored,
                };
                store(dir, MANDATE, &ballot)?;
                ballot
            }
        };
        // The time of the last promise is unknown, so assume it was just made.
        let foreign = ballot.primary.is_some() && ballot.primary != member;
        Ok(Self {
            dir: dir.into(),
            state: Mutex::new(State {
                expires: now() + if foreign { LEASE } else { Duration::ZERO },
                seen: ballot.term,
                ballot,
                lead: None,
                head: None,
                confirmed: None,
                synced: false,
                reason: "waiting for a primary".into(),
                fault: None,
            }),
            proof: Mutex::new(load(dir, PROOF)?),
        })
    }

    fn adopt(&self, state: &mut State, term: u64, primary: Id) -> io::Result<()> {
        let mut ballot = state.ballot.clone();
        ballot.term = term;
        ballot.primary = Some(primary);
        store(&self.dir, MANDATE, &ballot)?;
        state.ballot = ballot;
        state.lead = None;
        state.synced = false;
        state.reason.clear();
        Ok(())
    }

    fn judge(&self, message: &Message) -> Result<(), String> {
        let state = &mut *self.state.lock().unwrap();
        let (term, node) = (message.term, message.node);
        if message.pair != state.ballot.pair {
            return Err("this voter belongs to another pair".into());
        }
        if state.ballot.member == Some(node) {
            return Err(format!("both copies use the name {node}"));
        }
        let current = state.ballot.term;
        let failed = |e: io::Error| format!("cannot store the mandate: {e}");
        match &message.action {
            Action::Campaign(head, binding) => {
                if term <= current {
                    return Err(format!("term {term} is not newer than {current}"));
                }
                if state.lead.as_ref().is_some_and(Lead::renewed) {
                    return Err("this copy is the primary".into());
                }
                if let Some(primary) = state.ballot.primary
                    && primary != node
                    && state.expires > now()
                {
                    return Err(format!("the mandate of {primary} can still be valid"));
                }
                if let Some(proof) = &*self.proof.lock().unwrap()
                    && proof.seq > head.seq
                {
                    return Err(format!(
                        "copy {node} is too old: it ends at {}, both copies confirmed {}",
                        head.seq, proof.seq
                    ));
                }
                if let Some(own) = &state.head
                    && own.seq > head.seq
                {
                    return Err(format!("the copy of this voter is newer ({})", own.seq));
                }
                if *binding {
                    self.adopt(state, term, node).map_err(failed)?;
                    state.expires = now() + LEASE;
                }
            }
            Action::Renew | Action::Prove(_) | Action::Replicate(_) => {
                if term < current || (term == current && state.ballot.primary != Some(node)) {
                    return Err(format!("the mandate of term {term} has ended"));
                }
                // Two other votes decided: this voter missed the election.
                if term > current {
                    self.adopt(state, term, node).map_err(failed)?;
                }
                state.expires = now() + LEASE;
                if let (Action::Replicate(_), Some(fault)) = (&message.action, &state.fault) {
                    return Err(fault.clone());
                }
            }
            Action::Resign => {
                if term != current || state.ballot.primary != Some(node) {
                    return Err(format!("the mandate of term {term} has ended"));
                }
                state.expires = now();
            }
        }
        state.seen = state.seen.max(term);
        Ok(())
    }

    /// Store the last change known to be on both copies. It never goes back.
    pub fn keep_proof(&self, head: &Head) -> Result<(), String> {
        let mut proof = self.proof.lock().unwrap();
        match &*proof {
            Some(known) if known == head => return Ok(()),
            Some(known) if known.seq >= head.seq => {
                return Err(format!("change {} is already confirmed", known.seq));
            }
            _ => (),
        }
        store(&self.dir, PROOF, head).map_err(|e| format!("cannot store the proof: {e}"))?;
        *proof = Some(head.clone());
        Ok(())
    }

    /// Decide as a voter. A granted answer is durable.
    pub fn answer(&self, message: &Message) -> Answer {
        let mut result = self.judge(message);
        if let (Ok(()), Action::Prove(head)) = (&result, &message.action) {
            result = self.keep_proof(head);
        }
        let proof = self.proof.lock().unwrap().clone();
        let state = self.state.lock().unwrap();
        // Only the other copy of this pair may learn about its state.
        let known = message.pair == state.ballot.pair && state.ballot.member != Some(message.node);
        Answer {
            granted: result.is_ok(),
            term: if known { state.ballot.term } else { 0 },
            reason: result.err().unwrap_or_default(),
            proof: proof.filter(|_| known),
            head: state.head.clone().filter(|_| known),
        }
    }

    pub fn proof(&self) -> Option<Head> {
        self.proof.lock().unwrap().clone()
    }

    fn message(&self, term: u64, action: Action) -> Message {
        let state = self.state.lock().unwrap();
        Message {
            pair: state.ballot.pair.clone(),
            node: state.ballot.member.expect("only copies send messages"),
            term,
            action,
        }
    }

    pub fn campaign(&self, term: u64, head: Head, binding: bool) -> Message {
        self.message(term, Action::Campaign(head, binding))
    }

    pub fn prove(&self, term: u64, head: Head) -> Message {
        self.message(term, Action::Prove(head))
    }

    pub fn resign(&self, term: u64) -> Message {
        self.message(term, Action::Resign)
    }

    /// The first message of a replication session.
    pub fn replicate(&self, head: Head) -> io::Result<Vec<u8>> {
        let term = self
            .term()
            .ok_or_else(|| io::Error::other("the mandate has ended"))?;
        encode(&self.message(term, Action::Replicate(head)))
    }

    /// The term for the next election, if this copy may start one now.
    pub fn next_term(&self) -> Option<u64> {
        let state = self.state.lock().unwrap();
        let idle = !state.lead.as_ref().is_some_and(Lead::renewed)
            && state.expires <= now()
            && state.fault.is_none();
        idle.then(|| state.seen.max(state.ballot.term) + 1)
    }

    pub fn saw(&self, term: u64) {
        let mut state = self.state.lock().unwrap();
        state.seen = state.seen.max(term);
    }

    /// Vote for this copy, under the same rules as for the other one.
    pub fn stand(&self, term: u64) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if term <= state.ballot.term || state.expires > now() {
            return Err(io::Error::other("another election has started"));
        }
        let own = state.ballot.member.expect("only copies stand");
        self.adopt(&mut state, term, own)
    }

    /// Use the mandate, unless this copy voted for another one since.
    pub fn win(&self, term: u64, votes: &[(Voter, Duration)]) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.ballot.term != term || state.ballot.primary != state.ballot.member {
            return Err(io::Error::other("another election has started"));
        }
        let sent = |voter| votes.iter().find(|v| v.0 == voter).map(|v| v.1);
        state.lead = Some(Lead {
            peer: sent(Voter::Peer),
            witness: sent(Voter::Witness),
            serving: false,
        });
        Ok(())
    }

    /// Give up the mandate. The caller also releases the voters.
    pub fn abandon(&self) {
        self.state.lock().unwrap().lead = None;
    }

    /// The last step of the promotion.
    pub fn serve(&self) {
        if let Some(lead) = &mut self.state.lock().unwrap().lead {
            lead.serving = true;
        }
    }

    /// The current term, if this copy holds a valid mandate.
    pub fn term(&self) -> Option<u64> {
        let state = self.state.lock().unwrap();
        let lead = state.lead.as_ref()?;
        lead.renewed().then_some(state.ballot.term)
    }

    pub fn is_serving(&self) -> bool {
        let state = self.state.lock().unwrap();
        state
            .lead
            .as_ref()
            .is_some_and(|l| l.serving && l.renewed())
    }

    /// Whether the other copy recently confirmed the mandate.
    pub fn peer_alive(&self) -> bool {
        let state = self.state.lock().unwrap();
        state
            .lead
            .as_ref()
            .is_some_and(|lead| lead.peer.is_some_and(|sent| sent + LEASE - MARGIN > now()))
    }

    /// Whether the other copy is primary, is alive, and has this term.
    pub fn is_replica(&self, term: u64) -> bool {
        let state = self.state.lock().unwrap();
        state.lead.is_none()
            && state.ballot.term == term
            && state.ballot.primary != state.ballot.member
            && state.expires > now()
    }

    /// Another copy can hold a mandate that this one knows about.
    pub fn knows_primary(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.lead.is_none()
            && state.ballot.primary.is_some()
            && state.ballot.primary != state.ballot.member
            && state.expires > now()
    }

    pub fn authored(&self) -> bool {
        self.state.lock().unwrap().ballot.authored
    }

    pub fn set_authored(&self, authored: bool) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.ballot.authored != authored {
            let mut ballot = state.ballot.clone();
            ballot.authored = authored;
            store(&self.dir, MANDATE, &ballot)?;
            state.ballot = ballot;
        }
        Ok(())
    }

    /// Update what the voting threads and the clients can see of the volume.
    pub fn publish(&self, volume: &Volume) {
        let mut state = self.state.lock().unwrap();
        state.head = volume.head().ok().filter(|_| state.fault.is_none());
        state.confirmed = volume.confirmed();
    }

    pub fn set_fault(&self, reason: String) {
        let mut state = self.state.lock().unwrap();
        eprintln!("node: {reason}");
        state.head = None;
        state.reason = reason.clone();
        state.fault = Some(reason);
    }

    /// Explain why the files are not available. Only log a new reason.
    pub fn set_reason(&self, reason: &str) {
        let mut state = self.state.lock().unwrap();
        if state.reason != reason {
            if !reason.is_empty() {
                eprintln!("node: {reason}");
            }
            state.reason = reason.into();
        }
    }

    pub fn set_synced(&self, result: Result<(), &io::Error>) {
        let mut state = self.state.lock().unwrap();
        state.synced = result.is_ok();
        let reason = result.map_or_else(|e| e.to_string(), |()| String::new());
        if state.reason != reason {
            // Clients can retry often: only log what changed.
            let end = if reason.is_empty() {
                "synchronized"
            } else {
                &reason
            };
            eprintln!("replication: {end}");
            state.reason = reason;
        }
    }

    pub fn is_synced(&self) -> bool {
        self.state.lock().unwrap().synced
    }

    pub fn status(&self) -> Status {
        let peer_alive = self.peer_alive();
        let serving = self.is_serving();
        let known = self.knows_primary();
        let state = self.state.lock().unwrap();
        let confirmed = state.confirmed.as_ref().map(|head| head.seq);
        let (access, reason) = if !serving {
            (Access::None, state.reason.clone())
        } else if state.synced && peer_alive {
            (Access::Write, String::new())
        } else if let Some(seq) = confirmed {
            let end = state.head.as_ref().map_or(seq, |head| head.seq);
            let mut reason = if state.reason.is_empty() {
                "the other copy is offline".into()
            } else {
                state.reason.clone()
            };
            reason += ", changes need both copies";
            if end > seq {
                reason += &format!(", change {end} is hidden: it may be missing there");
            }
            (Access::Read, reason)
        } else {
            let end = state.head.as_ref().map_or(0, |head| head.seq);
            let reason = format!(
                "uncertain history: change {end} may be missing on the other copy. \
                 Start the other copy to resolve it, and keep both journals"
            );
            (Access::None, reason)
        };
        let role = if state.fault.is_some() {
            "damaged"
        } else if serving {
            "primary"
        } else if known {
            "replica"
        } else {
            "candidate"
        };
        Status {
            role: role.into(),
            term: state.ballot.term,
            primary: if serving {
                state.ballot.member
            } else {
                state.ballot.primary.filter(|_| known)
            },
            seq: state.head.as_ref().map_or(0, |head| head.seq),
            confirmed,
            access,
            reason,
        }
    }

    /// Wait for the next message while the condition holds. A lost host does
    /// not close its connections.
    pub fn wait(&self, stream: &UnixStream, valid: impl Fn() -> bool) -> io::Result<()> {
        let step = Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        while valid() {
            match poll(&mut [PollFd::new(stream, PollFlags::IN)], Some(&step)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => (),
                Ok(_) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the other copy no longer answers",
        ))
    }

    /// Renew the mandate and report confirmed changes for as long as the
    /// process runs. Slow disks only delay the second thread.
    pub fn keep(self: &Arc<Self>, voter: Voter, socket: &Path) {
        let (authority, path) = (Arc::clone(self), socket.to_path_buf());
        thread::spawn(move || {
            loop {
                if let Some(term) = authority.lead_term() {
                    let sent = now();
                    let message = authority.message(term, Action::Renew);
                    if let Ok(answer) = ask(&path, &message, RENEW) {
                        authority.renewed(voter, term, sent, &answer);
                    }
                }
                thread::sleep(RENEW);
            }
        });
        let (authority, path) = (Arc::clone(self), socket.to_path_buf());
        thread::spawn(move || {
            let mut reported = None;
            loop {
                thread::sleep(RENEW);
                let confirmed = authority.state.lock().unwrap().confirmed.clone();
                if let (Some(term), Some(head)) = (authority.term(), confirmed)
                    && authority.is_serving()
                    && reported.as_ref() != Some(&head)
                {
                    let message = authority.prove(term, head.clone());
                    if ask(&path, &message, 10 * RENEW).is_ok_and(|a| a.granted) {
                        reported = Some(head);
                    }
                }
            }
        });
    }

    /// Unlike `term`, also after the promises ended. A voter still accepts a
    /// renewal then if it has not elected another node.
    fn lead_term(&self) -> Option<u64> {
        let state = self.state.lock().unwrap();
        state.lead.as_ref().map(|_| state.ballot.term)
    }

    fn renewed(&self, voter: Voter, term: u64, sent: Duration, answer: &Answer) {
        self.saw(answer.term);
        let mut state = self.state.lock().unwrap();
        if state.ballot.term != term {
            return;
        }
        if !answer.granted && answer.term >= term {
            // This voter chose another candidate, who may have lost. It can
            // only accept a primary of a newer term, so hold a new election.
            state.lead = None;
        } else if answer.granted
            && let Some(lead) = &mut state.lead
        {
            match voter {
                Voter::Peer => lead.peer = Some(sent),
                Voter::Witness => lead.witness = Some(sent),
            }
        }
    }
}

/// Send one message to several voters at the same time. Each answer comes
/// with the time before the request, from which the promise counts.
pub fn ask_all(
    voters: &[(Voter, &Path)],
    message: &Message,
    timeout: Duration,
) -> Vec<(Voter, Duration, Answer)> {
    thread::scope(|scope| {
        let requests: Vec<_> = voters
            .iter()
            .map(|&(voter, socket)| {
                scope.spawn(move || {
                    let sent = now();
                    let answer = ask(socket, message, timeout).ok()?;
                    Some((voter, sent, answer))
                })
            })
            .collect();
        requests
            .into_iter()
            .filter_map(|request| request.join().unwrap())
            .collect()
    })
}

/// The third voter. It stores its vote and the last proof, but no files.
pub fn witness(dir: &Path, pair: &str) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        result => result?,
    }
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    lock.try_lock()
        .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "directory already in use"))?;
    if dir.join("format").try_exists()? {
        return Err(invalid("this directory contains a copy of the files"));
    }
    let authority = Arc::new(Authority::open(dir, pair, None, false)?);
    let path = dir.join("witness.sock");
    let listener = bind(&path)?;
    eprintln!("witness {}", path.display());
    for stream in listener.incoming() {
        let stream = stream?;
        let authority = Arc::clone(&authority);
        thread::spawn(move || {
            let respond = || -> io::Result<()> {
                configure(&stream, 5)?;
                let message = decode(&receive(&stream)?)?;
                send(&stream, &encode(&authority.answer(&message))?)
            };
            if let Err(e) = respond() {
                eprintln!("witness: {e}");
            }
        });
    }
    Ok(())
}

/// Tests stop a process at an exact step: `PULSARFS_FAILPOINT` names a file
/// that contains the name of the step. Release builds ignore it.
pub fn failpoint(step: &str) {
    if cfg!(debug_assertions)
        && let Some(path) = std::env::var_os("PULSARFS_FAILPOINT")
        && fs::read_to_string(path).is_ok_and(|name| name.trim() == step)
    {
        std::process::exit(99);
    }
}
