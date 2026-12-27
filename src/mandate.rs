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
//! A change is complete in one of two ways, and a primary that lost its
//! mandate can use neither, however long it was stopped.
//!
//! - Both copies store it. The replica checks the term of every message that
//!   changes its journal.
//! - In degraded mode, one copy stores the change and the witness stores its
//!   proof, in this order and before the client gets an answer. The witness
//!   serializes proofs with votes and policy changes. So any later primary
//!   that needs the vote of the witness has the change. A primary elected
//!   without the witness needs the vote of the copy that made the change.
use crate::journal::{Head, MANDATE, Volume};
use crate::rpc::{configure, decode, encode, invalid, receive, send};
use crate::service::bind;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

/// How long a voter keeps its promise after the last sign of the primary.
pub const LEASE: Duration = Duration::from_secs(5);
/// The primary counts from before its request, and stops this much earlier in
/// case the clocks of the hosts run at different speeds.
const MARGIN: Duration = Duration::from_millis(500);
pub const RENEW: Duration = Duration::from_secs(1);
const PROOF: &str = "proof";
const ALLOWANCE: &str = "degraded";
// Voters that have just answered are only delayed by a slow disk. A lost vote
// would require another election and even more writes.
pub const STORE: Duration = Duration::from_secs(10);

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

/// The operator accepts changes on a single copy within these limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowance {
    pub seconds: u64,
    pub changes: Option<u64>,
}

/// Changes since `base` are stored on one copy only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Alone {
    node: Id,
    base: u64,
    // Seconds since 1970 on the clock of the witness, which must survive
    // a restart of its host.
    since: u64,
}

/// The degraded mode as the witness sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    allowance: Option<Allowance>,
    alone: Option<Alone>,
    elapsed: u64,
}

impl Report {
    #[cfg(test)]
    pub(crate) fn strict() -> Self {
        Self::new(None, None)
    }

    fn new(allowance: Option<Allowance>, alone: Option<Alone>) -> Self {
        let elapsed = alone.map_or(0, |alone| unix_time().saturating_sub(alone.since));
        Self {
            allowance,
            alone,
            elapsed,
        }
    }

    /// Whether a single copy may store changes up to this one.
    fn check(&self, seq: u64) -> Result<(), String> {
        let Some(limit) = self.allowance else {
            return Err("changes need both copies".into());
        };
        if self.elapsed >= limit.seconds {
            return Err(format!(
                "the degraded mode has reached its limit of {} seconds",
                limit.seconds
            ));
        }
        if let (Some(alone), Some(changes)) = (self.alone, limit.changes)
            && seq.saturating_sub(alone.base) > changes
        {
            return Err(format!(
                "the degraded mode has reached its limit of {changes} changes"
            ));
        }
        Ok(())
    }
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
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
    /// Copies that are online and store each new change.
    pub copies: u8,
    /// Changes that would be lost with the disk of the primary.
    pub unreplicated: u64,
    pub degraded: Degraded,
    pub reason: String,
}

/// State of the degraded mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Degraded {
    Off,
    Allowed,
    Active,
    Expired,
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
        let degraded = match self.degraded {
            Degraded::Off => "off",
            Degraded::Allowed => "allowed",
            Degraded::Active => "active",
            Degraded::Expired => "expired",
        };
        write!(
            f,
            "role={} term={} primary={primary} seq={} confirmed={confirmed} access={access} copies={} unreplicated={} degraded={degraded} reason={:?}",
            self.role, self.term, self.seq, self.copies, self.unreplicated, self.reason
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Action {
    /// Ask for a vote. Without the flag, only ask what the answer would be:
    /// an isolated node must not raise the term again and again.
    Campaign(Head, bool),
    /// Extend the mandate of a primary whose journal ends here.
    Renew(Option<Head>),
    Prove(Head, Origin),
    /// Allow or forbid the degraded mode. Only for the witness.
    Allow(Option<Allowance>),
    /// Release the promise early.
    Resign,
    /// Start a replication session.
    Replicate(Head),
    /// A client RPC follows in a separate frame on this connection.
    Forward,
}

/// Where the change of a proof is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// A new primary shows this state. It adds no information about copies.
    Known,
    Both,
    /// Only on the primary. The number is the last change that the primary
    /// knows to be on both copies.
    Alone(u64),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub pair: String,
    pub node: Id,
    pub term: u64,
    pub action: Action,
    pub membership: Option<Membership>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Answer {
    pub granted: bool,
    pub term: u64,
    pub reason: String,
    pub proof: Option<Head>,
    /// Only from the witness.
    pub report: Option<Report>,
    /// End of the voter's own journal. Absent on a witness or a damaged copy.
    pub head: Option<Head>,
}

impl Answer {
    // Only the witness ever supplies a report. A swapped tunnel must
    // never turn a copy into the independent witness, or vice versa.
    fn matches_voter(&self, voter: Voter) -> bool {
        self.report.is_some() == (voter == Voter::Witness)
    }
}

pub fn ask(socket: &Path, message: &Message, timeout: Duration) -> io::Result<Answer> {
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    send(&stream, &encode(message)?)?;
    decode(&receive(&stream)?)
}

/// Physical hosts assigned to the three logical slots. Generation zero
/// denotes the original installation, which has no host labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    generation: u32,
    hosts: [String; 3],
}

fn ballot(dir: &Path) -> io::Result<Option<(Ballot, Option<Membership>)>> {
    // Older directories contain only a Ballot. Strict decoding rejects
    // trailing bytes, so a damaged extension cannot look like an old vote.
    match load(dir, MANDATE) {
        Ok(value) => Ok(value),
        Err(_) => Ok(load::<Ballot>(dir, MANDATE)?.map(|vote| (vote, None))),
    }
}

/// Offline change of placement. The operator fences all previous hosts and
/// moves the original directories. No empty directory can join this way.
/// Each generation owns a disjoint range of terms, including for HA clients.
pub fn reconfigure(dir: &Path, pair: &str, generation: u32, hosts: [String; 3]) -> io::Result<()> {
    let lock = lock_directory(dir)?;
    let (mut vote, old) = ballot(dir)?.ok_or_else(|| invalid("no existing mandate"))?;
    if vote.pair != pair || vote.member.is_some() != dir.join("format").try_exists()? {
        return Err(invalid("wrong storage pair or voter directory"));
    }
    for (i, host) in hosts.iter().enumerate() {
        if host.is_empty()
            || host.len() > 255
            || hosts[..i].contains(host)
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(invalid("expected three distinct host identifiers"));
        }
    }
    let members = Membership { generation, hosts };
    if old.as_ref() == Some(&members) {
        return lock.sync_all();
    }
    let floor = u64::from(generation) << 32;
    if floor <= vote.term {
        return Err(invalid("membership generation must increase"));
    }
    vote.term = floor;
    vote.primary = None;
    store(dir, MANDATE, &(vote, Some(members)))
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
    // Last change that this primary stored on both copies.
    both: Option<Head>,
    synced: bool,
    // Last answer of the witness.
    report: Option<Report>,
    // Set from the first change on a single copy until the copies are equal.
    alone: bool,
    reason: String,
    // Why this copy can no longer become primary, until a restart.
    fault: Option<String>,
}

impl State {
    fn check_alone(&self, seq: u64) -> Result<(), String> {
        let report = self.report.ok_or("changes need both copies")?;
        report.check(seq)?;
        if !self.lead.as_ref().is_some_and(|lead| recent(lead.witness)) {
            return Err("the degraded mode needs the witness, which is offline".into());
        }
        Ok(())
    }
}

pub struct Authority {
    membership: Option<Membership>,
    dir: PathBuf,
    state: Mutex<State>,
    // Lock `state` first if both are necessary.
    evidence: Mutex<Evidence>,
}

struct Evidence {
    proof: Option<Head>,
    // These stay empty on a copy.
    alone: Option<Alone>,
    allowance: Option<Allowance>,
}

impl Evidence {
    fn load(dir: &Path) -> io::Result<Self> {
        // Earlier versions only stored the first field.
        let current = load::<(Head, Option<Alone>)>(dir, PROOF);
        let proof = match current {
            Ok(proof) => proof,
            Err(_) => load::<Head>(dir, PROOF)?.map(|head| (head, None)),
        };
        let (proof, alone) = proof.unzip();
        Ok(Self {
            proof,
            alone: alone.flatten(),
            allowance: load::<Option<Allowance>>(dir, ALLOWANCE)?.flatten(),
        })
    }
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

fn recent(sent: Option<Duration>) -> bool {
    sent.is_some_and(|sent| sent + LEASE - MARGIN > now())
}

impl Lead {
    fn renewed(&self) -> bool {
        recent(self.peer.max(self.witness))
    }
}

impl Authority {
    /// The caller holds the lock of the directory. `authored` applies only if
    /// the directory does not contain a mandate yet.
    pub fn open(dir: &Path, pair: &str, member: Option<Id>, authored: bool) -> io::Result<Self> {
        let (ballot, membership) = match ballot(dir)? {
            Some((ballot, _)) if ballot.pair != pair || ballot.member != member => {
                return Err(invalid(
                    "this directory belongs to another pair or another copy",
                ));
            }
            Some(stored) => stored,
            None => {
                let ballot = Ballot {
                    pair: pair.into(),
                    member,
                    term: 0,
                    primary: None,
                    authored,
                };
                let stored = (ballot, None);
                store(dir, MANDATE, &stored)?;
                stored
            }
        };
        // The time of the last promise is unknown, so assume it was just made.
        let foreign = ballot.primary.is_some() && ballot.primary != member;
        Ok(Self {
            dir: dir.into(),
            membership,
            state: Mutex::new(State {
                expires: now() + if foreign { LEASE } else { Duration::ZERO },
                seen: ballot.term,
                ballot,
                lead: None,
                head: None,
                confirmed: None,
                both: None,
                synced: false,
                report: None,
                alone: false,
                reason: "waiting for a primary".into(),
                fault: None,
            }),
            evidence: Mutex::new(Evidence::load(dir)?),
        })
    }

    fn adopt(&self, state: &mut State, term: u64, primary: Id) -> io::Result<()> {
        let mut ballot = state.ballot.clone();
        ballot.term = term;
        ballot.primary = Some(primary);
        store(&self.dir, MANDATE, &(&ballot, &self.membership))?;
        state.ballot = ballot;
        state.lead = None;
        state.synced = false;
        state.report = None;
        state.alone = false;
        state.reason.clear();
        Ok(())
    }

    fn judge(&self, state: &mut State, message: &Message) -> Result<(), String> {
        let (term, node) = (message.term, message.node);
        if message.pair != state.ballot.pair || message.membership != self.membership {
            return Err("this voter belongs to another pair".into());
        }
        if state.ballot.member == Some(node) {
            return Err(format!("both copies use the name {node}"));
        }
        let current = state.ballot.term;
        if term == 0 || term >> 32 != current >> 32 {
            return Err("invalid mandate".into());
        }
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
                self.covers(node, head)?;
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
            Action::Renew(_) | Action::Prove(..) | Action::Allow(_) | Action::Replicate(_) => {
                if term < current || (term == current && state.ballot.primary != Some(node)) {
                    return Err(format!("the mandate of term {term} has ended"));
                }
                // Only a heartbeat can rejoin a live majority after a
                // promise lapses. A promotion may also introduce a newer
                // term with a proof of already confirmed data. Delayed
                // writes, reports and policy changes can do neither.
                let joining = matches!(message.action, Action::Renew(_))
                    || (term > current
                        && matches!(message.action, Action::Prove(_, Origin::Known)));
                if !joining && (term != current || now() >= state.expires) {
                    return Err("no live promise for this mandate".into());
                }
                // Two other votes decided: this voter missed the election.
                if term > current {
                    if state.ballot.member.is_none() {
                        // The old primary may just have proved a change that
                        // neither the new one nor its voter knew about.
                        match &message.action {
                            Action::Renew(Some(head)) | Action::Prove(head, _) => {
                                self.covers(node, head)?;
                            }
                            _ => return Err("the primary must show its journal first".into()),
                        }
                    }
                    self.adopt(state, term, node).map_err(failed)?;
                }
                state.expires = now() + LEASE;
                if let (Action::Replicate(_), Some(fault)) = (&message.action, &state.fault) {
                    return Err(fault.clone());
                }
            }
            Action::Forward => {
                // Relaying a request is never a vote or renewal.
                if term != current
                    || !state
                        .lead
                        .as_ref()
                        .is_some_and(|l| l.serving && l.renewed())
                {
                    return Err("not the elected primary".into());
                }
            }
            Action::Resign => {
                if term != current || state.ballot.primary != Some(node) {
                    return Err(format!("the mandate of term {term} has ended"));
                }
                // A delayed renewal must not resurrect a released vote,
                // even if the voter restarts before the next election.
                let mut ballot = state.ballot.clone();
                ballot.primary = None;
                store(&self.dir, MANDATE, &(&ballot, &self.membership)).map_err(failed)?;
                state.ballot = ballot;
                state.expires = now();
            }
        }
        state.seen = state.seen.max(term);
        Ok(())
    }

    /// Refuse a journal that lacks the last proven change.
    fn covers(&self, node: Id, head: &Head) -> Result<(), String> {
        let evidence = self.evidence.lock().unwrap();
        let Some(proof) = evidence.proof.as_ref() else {
            return Ok(());
        };
        if proof.seq == head.seq && proof != head {
            return Err("the journal diverges from the confirmed history".into());
        }
        if proof.seq <= head.seq {
            return Ok(());
        }
        let holder = match evidence.alone {
            Some(alone) => format!("only copy {} has the confirmed changes up to", alone.node),
            None => "both copies confirmed".into(),
        };
        Err(format!(
            "copy {node} is too old: it ends at {}, {holder} {}",
            head.seq, proof.seq
        ))
    }

    /// Store the last change known to be complete. It never goes back.
    pub fn keep_proof(&self, head: &Head, node: Id, origin: Origin) -> Result<(), String> {
        let evidence = &mut *self.evidence.lock().unwrap();
        let known = evidence.proof.as_ref();
        let newer = known != Some(head);
        if newer && known.is_some_and(|known| known.seq >= head.seq) {
            let known = known.map_or(0, |known| known.seq);
            return Err(format!("change {known} is already confirmed"));
        }
        let mut alone = evidence.alone;
        match origin {
            Origin::Known => (),
            Origin::Both => alone = None,
            Origin::Alone(_) if !newer => (),
            Origin::Alone(base) => {
                let next = Alone {
                    node,
                    base: alone.map_or(base.max(known.map_or(0, |k| k.seq)), |a| a.base),
                    since: alone.map_or_else(unix_time, |a| a.since),
                };
                Report::new(evidence.allowance, Some(next)).check(head.seq)?;
                alone = Some(next);
            }
        }
        if newer || alone != evidence.alone {
            store(&self.dir, PROOF, &(head, alone))
                .map_err(|e| format!("cannot store the proof: {e}"))?;
            evidence.proof = Some(head.clone());
            evidence.alone = alone;
        }
        Ok(())
    }

    fn set_allowance(&self, allowance: Option<Allowance>) -> Result<(), String> {
        let mut evidence = self.evidence.lock().unwrap();
        store(&self.dir, ALLOWANCE, &allowance)
            .map_err(|e| format!("cannot store the degraded mode: {e}"))?;
        evidence.allowance = allowance;
        Ok(())
    }

    /// Decide as a voter. A granted answer is durable.
    pub fn answer(&self, message: &Message) -> Answer {
        // Keep the ballot locked through the durable side effect. A second
        // check after writing would still let a late proof or permission
        // overwrite the winner's state.
        let mut state = self.state.lock().unwrap();
        let result = self
            .judge(&mut state, message)
            .and_then(|()| match &message.action {
                Action::Prove(head, origin) => {
                    if state.ballot.member.is_some() && matches!(origin, Origin::Alone(_)) {
                        return Err("only the witness can confirm a single copy".into());
                    }
                    self.keep_proof(head, message.node, *origin)
                }
                Action::Allow(allowance) => {
                    if state.ballot.member.is_some() {
                        return Err("only the witness decides about the degraded mode".into());
                    }
                    self.set_allowance(*allowance)
                }
                _ => Ok(()),
            });
        let evidence = self.evidence.lock().unwrap();
        // Only the other copy of this pair may learn about its state.
        let known = message.pair == state.ballot.pair
            && message.membership == self.membership
            && state.ballot.member != Some(message.node);
        let witness = state.ballot.member.is_none();
        Answer {
            granted: result.is_ok(),
            term: if known { state.ballot.term } else { 0 },
            reason: result.err().unwrap_or_default(),
            proof: evidence.proof.clone().filter(|_| known),
            report: (known && witness).then(|| Report::new(evidence.allowance, evidence.alone)),
            head: state.head.clone().filter(|_| known),
        }
    }

    pub fn proof(&self) -> Option<Head> {
        self.evidence.lock().unwrap().proof.clone()
    }

    fn message(&self, term: u64, action: Action) -> Message {
        let state = self.state.lock().unwrap();
        Message {
            membership: self.membership.clone(),
            pair: state.ballot.pair.clone(),
            node: state.ballot.member.expect("only copies send messages"),
            term,
            action,
        }
    }

    pub fn campaign(&self, term: u64, head: Head, binding: bool) -> Message {
        self.message(term, Action::Campaign(head, binding))
    }

    pub fn prove(&self, term: u64, head: Head, origin: Origin) -> Message {
        self.message(term, Action::Prove(head, origin))
    }

    pub fn allow(&self, term: u64, allowance: Option<Allowance>) -> Message {
        self.message(term, Action::Allow(allowance))
    }

    pub fn forward(&self, term: u64) -> Message {
        self.message(term, Action::Forward)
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
        let next = state.seen.max(state.ballot.term).checked_add(1)?;
        (idle && next >> 32 == state.ballot.term >> 32).then_some(next)
    }

    pub fn saw(&self, term: u64) {
        let mut state = self.state.lock().unwrap();
        state.seen = state.seen.max(term);
    }

    /// Vote for this copy, under the same rules as for the other one.
    pub fn stand(&self, term: u64) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if term >> 32 != state.ballot.term >> 32
            || term <= state.ballot.term
            || state.expires > now()
            || state.lead.as_ref().is_some_and(Lead::renewed)
        {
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
        let lead = Lead {
            peer: sent(Voter::Peer),
            witness: sent(Voter::Witness),
            serving: false,
        };
        if !lead.renewed() {
            return Err(io::Error::other("no current majority"));
        }
        state.lead = Some(lead);
        Ok(())
    }

    /// Give up the mandate. The caller also releases the voters.
    pub fn abandon(&self) {
        self.state.lock().unwrap().lead = None;
    }

    /// The last step of the promotion.
    pub fn finish_promotion(&self, term: u64) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.ballot.term != term || !state.lead.as_ref().is_some_and(Lead::renewed) {
            return Err("mandate lost during promotion".into());
        }
        state.lead.as_mut().unwrap().serving = true;
        Ok(())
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
        state.lead.as_ref().is_some_and(|lead| recent(lead.peer))
    }

    /// Remember what the witness said about the degraded mode.
    pub fn note(&self, answer: &Answer) {
        if answer.report.is_some() {
            self.state.lock().unwrap().report = answer.report;
        }
    }

    /// Whether the operator and the witness accept changes up to this one on
    /// a single copy. The witness checks again before it stores the proof.
    pub fn may_continue_alone(&self, seq: u64) -> Result<(), String> {
        let state = self.state.lock().unwrap();
        state.check_alone(seq)
    }

    /// Complete the last local change without the other copy.
    pub fn commit_alone(&self, volume: &mut Volume, witness: &Path) -> io::Result<()> {
        let term = self
            .term()
            .ok_or_else(|| io::Error::other("the mandate has ended"))?;
        // From here on, this voter refuses a candidate without the change.
        self.publish(volume);
        let head = volume.head()?;
        let base = self
            .state
            .lock()
            .unwrap()
            .both
            .as_ref()
            .map_or(0, |h| h.seq);
        let message = self.prove(term, head, Origin::Alone(base));
        let answer = ask(witness, &message, STORE)
            .map_err(|e| io::Error::other(format!("the witness does not answer: {e}")))?;
        self.note(&answer);
        if !answer.granted || answer.term != term || !answer.matches_voter(Voter::Witness) {
            return Err(io::Error::other(answer.reason));
        }
        let mut state = self.state.lock().unwrap();
        if !state.lead.as_ref().is_some_and(Lead::renewed) || state.ballot.term != term {
            // This copy voted for the other one before it had the change.
            return Err(io::Error::other("the mandate has ended"));
        }
        if !state.alone {
            state.alone = true;
            eprintln!(
                "node: WARNING: changes are stored on this copy only. \
                 They are lost if its disk fails before the other copy returns"
            );
        }
        drop(state);
        volume.confirm()
    }

    /// Whether the other copy is primary, is alive, and has this term.
    pub fn is_replica(&self, term: u64) -> bool {
        let state = self.state.lock().unwrap();
        state.lead.is_none()
            && state.ballot.primary.is_some()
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
            store(&self.dir, MANDATE, &(&ballot, &self.membership))?;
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

    /// Report whether both copies end at the given change.
    pub fn set_synced(&self, result: Result<Head, &io::Error>) {
        let mut state = self.state.lock().unwrap();
        state.synced = result.is_ok();
        let result = result.map(|head| {
            state.both = Some(head);
            state.alone = false;
        });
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

    /// These two fields never change during the lifetime of a node.
    pub fn identity(&self) -> (String, Id) {
        let state = self.state.lock().unwrap();
        (
            state.ballot.pair.clone(),
            state.ballot.member.expect("data node"),
        )
    }

    pub fn status(&self) -> Status {
        // The client uses this snapshot to select a term. Never combine a
        // previous lead's access with a ballot accepted during this call.
        let state = self.state.lock().unwrap();
        let peer_alive = state.lead.as_ref().is_some_and(|lead| recent(lead.peer));
        let serving = state
            .lead
            .as_ref()
            .is_some_and(|lead| lead.serving && lead.renewed());
        let known = state.lead.is_none()
            && state.ballot.primary.is_some()
            && state.ballot.primary != state.ballot.member
            && state.expires > now();
        let confirmed = state.confirmed.as_ref().map(|head| head.seq);
        let end = state.head.as_ref().map_or(0, |head| head.seq);
        let synced = serving && state.synced && peer_alive;
        let alone = state.check_alone(end + 1);
        let marked = state.report.and_then(|report| report.alone);
        let unreplicated = match marked {
            Some(alone) if !synced && !known => end.saturating_sub(alone.base),
            _ => 0,
        };
        let peer = if state.reason.is_empty() {
            "the other copy is offline"
        } else {
            &state.reason
        };
        let (access, reason) = if !serving {
            (Access::None, state.reason.clone())
        } else if synced {
            (Access::Write, String::new())
        } else if confirmed == Some(end) && alone.is_ok() {
            let reason = format!(
                "{peer}, new changes are stored on this copy only: \
                 they are lost if its disk fails before the other copy returns"
            );
            (Access::Write, reason)
        } else if let Some(seq) = confirmed {
            let mut reason = peer.to_string();
            if let Err(limit) = &alone
                && !reason.contains(limit)
            {
                reason += &format!(", {limit}");
            }
            if end > seq {
                reason += &format!(", change {end} is hidden: it may be missing there");
            }
            (Access::Read, reason)
        } else {
            let reason = format!(
                "uncertain history: change {end} may be missing on the other copy. \
                 Start the other copy to resolve it, and keep both journals"
            );
            (Access::None, reason)
        };
        let allowed = state
            .report
            .is_some_and(|report| report.allowance.is_some());
        let expired = state.report.is_some_and(|r| r.check(end + 1).is_err());
        let degraded = if known || !allowed {
            Degraded::Off
        } else if synced || marked.is_none() {
            Degraded::Allowed
        } else if expired {
            Degraded::Expired
        } else {
            Degraded::Active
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
            seq: end,
            confirmed,
            access,
            copies: match access {
                _ if !serving => 0,
                _ if synced => 2,
                _ => 1,
            },
            unreplicated,
            degraded,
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
    /// process runs. An expired lead must stand for a fresh election.
    pub fn keep(self: &Arc<Self>, voter: Voter, socket: &Path) {
        let (authority, path) = (Arc::clone(self), socket.to_path_buf());
        thread::spawn(move || {
            loop {
                if let Some(term) = authority.term() {
                    let sent = now();
                    let message = authority.message(term, Action::Renew(authority.head()));
                    if let Ok(answer) = ask(&path, &message, RENEW)
                        && answer.matches_voter(voter)
                    {
                        authority.note(&answer);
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
                let both = authority.state.lock().unwrap().both.clone();
                if let (Some(term), Some(head)) = (authority.term(), both)
                    && authority.is_serving()
                    && reported.as_ref() != Some(&head)
                {
                    let message = authority.prove(term, head.clone(), Origin::Both);
                    if ask(&path, &message, STORE).is_ok_and(|a| a.granted) {
                        reported = Some(head);
                    }
                }
            }
        });
    }

    fn head(&self) -> Option<Head> {
        self.state.lock().unwrap().head.clone()
    }

    fn renewed(&self, voter: Voter, term: u64, sent: Duration, answer: &Answer) {
        self.saw(answer.term);
        let mut state = self.state.lock().unwrap();
        if state.ballot.term != term {
            return;
        }
        // Count only a reply for this exact ballot, received before
        // losing the last promise. A paused process cannot bridge a gap.
        if !state.lead.as_ref().is_some_and(Lead::renewed)
            || answer.term > term
            || (!answer.granted && answer.term == term)
        {
            // This voter chose another candidate, who may have lost. It can
            // only accept a primary of a newer term, so hold a new election.
            state.lead = None;
        } else if answer.granted
            && answer.term == term
            && recent(Some(sent))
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
                    answer.matches_voter(voter).then_some((voter, sent, answer))
                })
            })
            .collect();
        requests
            .into_iter()
            .filter_map(|request| request.join().unwrap())
            .collect()
    })
}

fn lock_directory(dir: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    lock.try_lock()
        .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "directory already in use"))?;
    if lock.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(invalid("voter directory must be private (0700)"));
    }
    Ok(lock)
}

/// The third voter. It stores its vote and the last proof, but no files.
pub fn witness(dir: &Path, pair: &str) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        result => result?,
    }
    let _lock = lock_directory(dir)?;
    File::open(
        dir.canonicalize()?
            .parent()
            .ok_or_else(|| invalid("no parent"))?,
    )?
    .sync_all()?;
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
        && let Ok(name) = fs::read_to_string(&path)
    {
        if name.trim() == step {
            std::process::exit(99);
        }
        // Let the test suspend the whole process at an exact I/O boundary.
        if name.trim().strip_prefix("pause ") == Some(step) {
            fs::write(&path, "paused").unwrap();
            while fs::read_to_string(&path).is_ok_and(|s| s == "paused") {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}
