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
//!
//! Every directory of a copy has a random *disk* identifier, and each voter
//! stores which disk holds each copy. A new disk has forgotten the promises and
//! changes of its predecessor, so it has no vote and confirms nothing until
//! the operator authorizes it, and the primary has rebuilt and verified it.
//! The witness records a replacement first, which excludes the old disk even if
//! it still runs. Only a pair whose three voters are all new starts by itself.
//!
//! In a pool of hosts, the seats of the three voters can move to other hosts.
//! `pool` and `mandate::seats` explain how. The rules above stay the same, but
//! the composition decides who is trusted and whose vote counts.
mod seats;

pub use seats::{Offer, Pooled};
pub(crate) use seats::{first, found};

use crate::journal::{Head, MANDATE, Volume, is_blank};
use crate::pool::{ARBITER, Config};
use crate::rpc::{configure, decode, encode, invalid, receive, send};
use crate::service::bind;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

/// How long a voter keeps its promise after the last sign of the primary.
pub const LEASE: Duration = Duration::from_secs(5);
/// The primary counts from before its request, and stops this much earlier in
/// case the clocks of the hosts run at different speeds.
const MARGIN: Duration = Duration::from_millis(500);
pub const RENEW: Duration = Duration::from_secs(1);
/// Time between two attempts to send a checkpoint or many records.
const TRANSFER_RETRY: Duration = Duration::from_secs(3);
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

impl Id {
    pub fn slot(self) -> usize {
        self as usize
    }

    pub fn other(self) -> Self {
        match self {
            Id::A => Id::B,
            Id::B => Id::A,
        }
    }
}

/// The disk that holds each copy, as far as a voter knows.
type Disks = [Option<u128>; 2];

/// How far a copy has got since its directory was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    New,
    /// Rebuilt and verified, but not yet a voter.
    Verified,
    Ready,
    /// Only returned to an explicit inspection, never a heartbeat.
    Standby(u128),
}

/// What a copy tells about its own directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Copy {
    pub disk: u128,
    pub stage: Stage,
    /// Why the last replication session failed here, for example a full disk.
    pub problem: String,
}

/// The other voters, from the point of view of one copy.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Voter {
    Peer,
    Witness,
}

impl Voter {
    /// The seat of this voter, seen from the given copy.
    fn slot(self, own: Id) -> usize {
        match self {
            Voter::Peer => own.other().slot(),
            Voter::Witness => ARBITER,
        }
    }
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

pub(crate) fn unix_time() -> u64 {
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
    /// Bytes sent or received of the current transfer, and their total.
    pub transfer: Option<(u64, u64)>,
    pub disk: Option<u128>,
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
        let transfer = self
            .transfer
            .map_or("-".into(), |(done, total)| format!("{done}/{total}"));
        let disk = self.disk.map_or("-".into(), |id| format!("{id:032x}"));
        write!(
            f,
            "role={} term={} primary={primary} seq={} confirmed={confirmed} access={access} copies={} unreplicated={} degraded={degraded} transfer={transfer} disk={disk} reason={:?}",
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
    /// The other copy moves to this new disk. Only for the witness.
    Replace(u128),
    /// Release the promise early.
    Resign,
    /// Start a replication session.
    Replicate(Head),
    /// A client RPC follows in a separate frame on this connection.
    Forward,
    /// State of the pair for a new arbiter, which has no vote yet.
    Seed(Head),
    /// Put aside a copy without a seat, whose history cannot be used.
    Archive,
    /// Inspect a replacement outside the primary's request queue.
    Inspect(u128),
    /// Consume a reservation on this witness, then fence the old disk.
    UseStandby(u128, u128, bool),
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
    /// The disks that the sender knows, including its own.
    pub disks: Disks,
    /// The sender has no vote yet.
    pub new: bool,
    /// Only in a pool.
    pub config: Option<Config>,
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
    /// From a copy or in a pool, also if it does not trust the sender.
    pub copy: Option<Copy>,
    /// Only in a pool.
    pub offer: Option<Offer>,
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

type Stored = (Ballot, Option<Membership>, Roster, Option<Pooled>);

fn ballot(dir: &Path) -> io::Result<Option<Stored>> {
    // Older directories contain only the first one, two or three values.
    // Strict decoding rejects trailing bytes, so a damaged extension cannot
    // look like an old vote.
    if let Ok(value) = load::<(Ballot, Option<Membership>, Roster, Pooled)>(dir, MANDATE) {
        return Ok(
            value.map(|(vote, members, roster, pooled)| (vote, members, roster, Some(pooled)))
        );
    }
    if let Ok(value) = load::<(Ballot, Option<Membership>, Roster)>(dir, MANDATE) {
        return Ok(value.map(|(vote, members, roster)| (vote, members, roster, None)));
    }
    let (vote, members) = match load::<(Ballot, Option<Membership>)>(dir, MANDATE) {
        Ok(Some(value)) => value,
        _ => match load::<Ballot>(dir, MANDATE)? {
            Some(vote) => (vote, None),
            None => return Ok(None),
        },
    };
    // These directories already hold a vote, so they are not new.
    let roster = Roster::create(vote.member, false)?;
    Ok(Some((vote, members, roster, None)))
}

/// Only a pool stores the last value.
fn store_ballot(
    dir: &Path,
    ballot: &Ballot,
    membership: &Option<Membership>,
    roster: &Roster,
    pooled: Option<&Pooled>,
) -> io::Result<()> {
    match pooled {
        Some(pooled) => store(dir, MANDATE, &(ballot, membership, roster, pooled)),
        None => store(dir, MANDATE, &(ballot, membership, roster)),
    }
}

/// A preloaded directory must never bootstrap as an existing voter, even
/// after a crash between installing its checkpoint and starting the service.
pub(crate) fn reserve(dir: &Path, pair: &str, name: Id, disk: u128) -> io::Result<()> {
    if let Some((vote, _, roster, pooled)) = ballot(dir)? {
        if pooled.is_some()
            || vote.pair != pair
            || vote.member != Some(name)
            || roster.disks[name.slot()] != Some(disk)
            || !roster.new
        {
            return Err(invalid("unexpected existing ballot on reserve"));
        }
        return Ok(());
    }
    let vote = Ballot {
        pair: pair.into(),
        member: Some(name),
        term: 0,
        primary: None,
        authored: false,
    };
    let mut roster = Roster {
        disks: [None; 2],
        new: true,
    };
    roster.disks[name.slot()] = Some(disk);
    store(dir, MANDATE, &(vote, None::<Membership>, roster))
}

/// Create a random identifier.
pub fn random() -> io::Result<u128> {
    let mut id = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut id)?;
    Ok(u128::from_ne_bytes(id))
}

fn check_hosts(hosts: &[String; 3]) -> io::Result<()> {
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
    Ok(())
}

/// Create the empty directory of a voter that belongs to this placement from
/// the start. After an interruption, the same call completes the directory.
pub fn install(
    dir: &Path,
    pair: &str,
    member: Option<Id>,
    generation: u32,
    hosts: [String; 3],
) -> io::Result<()> {
    check_hosts(&hosts)?;
    let _lock = if member.is_some() {
        // This also creates the directory and its journal header.
        drop(Volume::open_member(dir, pair)?);
        if !dir.join(MANDATE).try_exists()? && !is_blank(dir)? {
            return Err(invalid("this directory already contains files"));
        }
        lock_directory(dir)?
    } else {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            result => result?,
        }
        lock_directory(dir)?
    };
    let members = Some(Membership { generation, hosts });
    match ballot(dir)? {
        Some((vote, old, _, pooled)) => {
            if pooled.is_some() || vote.pair != pair || vote.member != member || old != members {
                return Err(invalid("this directory belongs to another placement"));
            }
        }
        None => {
            let vote = Ballot {
                pair: pair.into(),
                member,
                term: u64::from(generation) << 32,
                primary: None,
                authored: false,
            };
            let roster = Roster::create(member, member.is_some())?;
            store(dir, MANDATE, &(vote, members, roster))?;
        }
    }
    let path = dir.canonicalize()?;
    File::open(path.parent().ok_or_else(|| invalid("no parent"))?)?.sync_all()
}

/// Offline change of placement. The operator fences all previous hosts and
/// moves the original directories. No empty directory can join this way.
/// Each generation owns a disjoint range of terms, including for HA clients.
pub fn reconfigure(dir: &Path, pair: &str, generation: u32, hosts: [String; 3]) -> io::Result<()> {
    let lock = lock_directory(dir)?;
    let (mut vote, old, roster, pooled) =
        ballot(dir)?.ok_or_else(|| invalid("no existing mandate"))?;
    if pooled.is_some() {
        return Err(invalid(
            "this voter belongs to a pool, use `pulsarfs evacuate`",
        ));
    }
    if vote.pair != pair || vote.member.is_some() != dir.join("format").try_exists()? {
        return Err(invalid("wrong storage pair or voter directory"));
    }
    check_hosts(&hosts)?;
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
    store_ballot(dir, &vote, &Some(members), &roster, None)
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

/// Which disks may vote. Stored together with the vote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Roster {
    disks: Disks,
    // This copy is not a voter yet.
    new: bool,
}

impl Roster {
    fn create(member: Option<Id>, new: bool) -> io::Result<Self> {
        let mut disks = [None; 2];
        if let Some(id) = member {
            disks[id.slot()] = Some(random()?);
        }
        Ok(Self { disks, new })
    }
}

/// Bring the other copy up to date in the background.
#[derive(Default)]
struct Transfer {
    progress: Option<(u64, u64)>,
    // Transfers since the copies were last equal.
    rounds: u32,
    // The last failure, and when to try again.
    failure: Option<(String, Duration)>,
}

struct Lead {
    // Start of the last request that each voter granted.
    peer: Option<Duration>,
    witness: Option<Duration>,
    // A copy that is being rebuilt answers, but its vote does not count.
    peer_votes: bool,
    // The same for a new arbiter in a pool.
    witness_votes: bool,
    // The only voter of a pool that is being formed.
    solo: bool,
    // Set after the last step of the promotion.
    serving: bool,
}

struct State {
    // Until the witness and the survivor agree on the new disk, neither
    // old nor new peer can form a majority with this copy.
    pending: Option<u128>,
    ballot: Ballot,
    membership: Option<Membership>,
    roster: Roster,
    // Only in a pool: the composition, and which other seats have stored it.
    pooled: Option<Pooled>,
    installed: [bool; 3],
    // A new instance uses the directory now.
    closed: bool,
    // This copy leaves the next election to the other one.
    hold: Duration,
    // This new copy has the same contents as the primary, and verified them.
    verified: bool,
    reserved: bool,
    // The primary has authorized the disk of this new copy.
    authorized: bool,
    // Why the last replication session failed on this copy.
    problem: String,
    // Why the primary does not use the other copy, although it answers.
    peer_problem: String,
    transfer: Transfer,
    // The same for a reserve that is being prepared for a seat.
    preparation: Transfer,
    // End of the promise to `ballot.primary`.
    expires: Duration,
    // The primary has contacted this process. After a restart, the promise is
    // only an assumption, and the seat can belong to another host.
    heard: bool,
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
        self.check_composition()?;
        let report = self.report.ok_or("changes need both copies")?;
        report.check(seq)?;
        if !self.lead.as_ref().is_some_and(|lead| recent(lead.witness)) {
            return Err("the degraded mode needs the witness, which is offline".into());
        }
        Ok(())
    }

    fn lane(&mut self, reserve: bool) -> &mut Transfer {
        if reserve {
            &mut self.preparation
        } else {
            &mut self.transfer
        }
    }

    fn disk(&self) -> Option<u128> {
        if let Some(pooled) = &self.pooled {
            return Some(pooled.id);
        }
        self.roster.disks[self.ballot.member?.slot()]
    }

    fn stage(&self) -> Stage {
        match (self.roster.new, self.verified) {
            (false, _) => Stage::Ready,
            (true, true) => Stage::Verified,
            (true, false) => Stage::New,
        }
    }

    /// Refuse a sender whose disk was replaced or never authorized.
    fn trusts(&self, message: &Message) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("a replacement is pending at the witness".into());
        }
        let node = message.node;
        let Some(disk) = message.disks[node.slot()] else {
            return Err("the sender has no disk identifier".into());
        };
        if self.roster.new {
            // The primary decides about this disk, not the other way round.
            return match message.action {
                Action::Replicate(_) if message.disks[node.other().slot()] != self.disk() => {
                    Err("the primary has not authorized this disk".into())
                }
                _ => Ok(()),
            };
        }
        match self.roster.disks[node.slot()] {
            Some(known) if known != disk => Err(format!(
                "disk {disk:032x} is not the authorized disk of copy {node}"
            )),
            None if message.new && !matches!(message.action, Action::Campaign(..)) => {
                Err(format!("copy {node} is new and not authorized"))
            }
            _ => Ok(()),
        }
    }

    /// A new disk only takes part in the first election of an empty pair.
    fn may_start(&self, message: &Message, head: &Head, proven: bool) -> Result<(), String> {
        let node = message.node;
        let empty = head.seq == 0 && self.head.as_ref().is_some_and(|own| own.seq == 0);
        if self.roster.new {
            let named = message.disks[node.other().slot()] == self.disk();
            if self.reserved || !empty || !(message.new || named) {
                return Err("this copy is new and has no vote yet".into());
            }
        } else if message.new {
            let first = match self.ballot.member {
                None => !proven,
                // This copy voted in the first election, which did not finish.
                Some(_) => empty && self.roster.disks[node.slot()] == message.disks[node.slot()],
            };
            if !first {
                return Err(format!(
                    "copy {node} is new, but this pair already has contents"
                ));
            }
        }
        Ok(())
    }

    /// Whether an answer comes from the authorized disk of the other copy.
    fn check_peer(&self, answer: &Answer) -> Result<(), String> {
        if let Some(disk) = self.pending {
            return Err(format!(
                "the other copy has a new disk {disk:032x}, repeat the replacement to finish authorization"
            ));
        }
        let (Some(member), Some(copy)) = (self.ballot.member, &answer.copy) else {
            return Err("the other copy did not identify itself".into());
        };
        let peer = member.other();
        if self.pooled.is_some() {
            return self.check_holder(Voter::Peer, answer);
        }
        match self.roster.disks[peer.slot()] {
            Some(known) if known == copy.disk => Ok(()),
            // Both are new, or an earlier version did not store this.
            None if copy.stage == Stage::Ready || answer.granted && self.roster.new => Ok(()),
            _ if copy.stage != Stage::Ready => Err(format!(
                "copy {peer} has a new disk. To rebuild it from this copy, \
                 run `pulsarfs replace API_SOCKET {peer} {:032x}`",
                copy.disk
            )),
            _ => Err(format!(
                "disk {:032x} is not the authorized disk of copy {peer}. \
                 Keep it, and prepare an empty directory",
                copy.disk
            )),
        }
    }
}

pub struct Authority {
    pub(crate) dir: PathBuf,
    pub(crate) instance: u128,
    state: Mutex<State>,
    // Lock `state` first if both are necessary.
    evidence: Mutex<Evidence>,
    // How to reach the other voters of a pair, or the hosts of a pool.
    routes: Mutex<Option<[PathBuf; 2]>>,
    // Lock this last.
    watch: Option<Mutex<seats::Watch>>,
    stopped: AtomicBool,
    // Belongs to the copy of a host in a pool. Lock its state after this one.
    arbiter: OnceLock<Arc<Authority>>,
    registry: Mutex<crate::standby::Registry>,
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

pub(crate) fn load<T: DeserializeOwned>(dir: &Path, name: &str) -> io::Result<Option<T>> {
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

pub(crate) fn store(dir: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    let body = encode(value)?;
    let temp = dir.join(format!("{name}.new"));
    let mut file = File::create(&temp)?;
    file.write_all(blake3::hash(&body).as_bytes())?;
    file.write_all(&body)?;
    file.sync_all()?;
    fs::rename(temp, dir.join(name))?;
    File::open(dir)?.sync_all()
}

/// The other copy cannot confirm changes until a transfer has ended.
pub fn busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "the other copy is being brought up to date",
    )
}

fn recent(sent: Option<Duration>) -> bool {
    sent.is_some_and(|sent| sent + LEASE - MARGIN > now())
}

impl Lead {
    fn renewed(&self) -> bool {
        self.solo
            || self.witness_votes && recent(self.witness)
            || self.peer_votes && recent(self.peer)
    }
}

impl Authority {
    /// The caller holds the lock of the directory. `authored` applies only if
    /// the directory does not contain a mandate yet.
    pub fn open(dir: &Path, pair: &str, member: Option<Id>, authored: bool) -> io::Result<Self> {
        let (ballot, membership, roster) = match ballot(dir)? {
            Some((.., Some(_))) => {
                return Err(invalid(
                    "this directory belongs to a pool, use `pulsarfs host`",
                ));
            }
            Some((ballot, ..)) if ballot.pair != pair || ballot.member != member => {
                return Err(invalid(
                    "this directory belongs to another pair or another copy",
                ));
            }
            Some((ballot, membership, roster, None)) => {
                // An earlier version did not store the identifier.
                store_ballot(dir, &ballot, &membership, &roster, None)?;
                (ballot, membership, roster)
            }
            None if dir.join("reserved").try_exists()? => {
                return Err(invalid("standby scratch space is not a voter"));
            }
            None => {
                let ballot = Ballot {
                    pair: pair.into(),
                    member,
                    term: 0,
                    primary: None,
                    authored,
                };
                let new = member.is_some() && is_blank(dir)?;
                let roster = Roster::create(member, new)?;
                store_ballot(dir, &ballot, &None, &roster, None)?;
                (ballot, None, roster)
            }
        };
        Self::start(dir, (ballot, membership, roster, None), None)
    }

    fn start(dir: &Path, stored: Stored, watch: Option<seats::Watch>) -> io::Result<Self> {
        let (ballot, membership, roster, pooled) = stored;
        let member = ballot.member;
        let pending = match member {
            Some(id) if pooled.is_none() => load::<u128>(&dir.join(".ha"), "fence")?
                .filter(|&disk| Some(disk) != roster.disks[id.other().slot()]),
            _ => None,
        };
        // The time of the last promise is unknown, so assume it was just made.
        let foreign = ballot.primary.is_some() && ballot.primary != member;
        Ok(Self {
            dir: dir.into(),
            instance: random()?,
            state: Mutex::new(State {
                pending,
                membership,
                roster,
                pooled,
                installed: [false; 3],
                closed: false,
                hold: Duration::ZERO,
                verified: false,
                reserved: dir.join("reserved").try_exists()?,
                authorized: false,
                problem: String::new(),
                peer_problem: String::new(),
                transfer: Transfer::default(),
                preparation: Transfer::default(),
                heard: false,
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
            routes: Mutex::new(None),
            watch: watch.map(Mutex::new),
            stopped: AtomicBool::new(false),
            arbiter: OnceLock::new(),
            registry: Mutex::default(),
        })
    }

    fn save_ballot(&self, state: &mut State, ballot: Ballot) -> io::Result<()> {
        store_ballot(
            &self.dir,
            &ballot,
            &state.membership,
            &state.roster,
            state.pooled.as_ref(),
        )?;
        state.ballot = ballot;
        Ok(())
    }

    fn save_roster(&self, state: &mut State, roster: Roster) -> io::Result<()> {
        if roster != state.roster {
            store_ballot(
                &self.dir,
                &state.ballot,
                &state.membership,
                &roster,
                state.pooled.as_ref(),
            )?;
            state.roster = roster;
        }
        Ok(())
    }

    /// Remember the disks of a sender that this voter accepts. Only an
    /// explicit replacement changes a disk that is already known.
    fn learn(&self, state: &mut State, message: &Message) -> io::Result<()> {
        let mut roster = state.roster.clone();
        for (known, disk) in roster.disks.iter_mut().zip(message.disks) {
            *known = known.or(disk);
        }
        self.save_roster(state, roster)
    }

    /// A new copy takes over the placement of the pair that authorized it.
    fn join(&self, state: &mut State, message: &Message) -> io::Result<()> {
        if !state.roster.new || !matches!(message.action, Action::Renew(_) | Action::Replicate(_)) {
            return Ok(());
        }
        state.authorized = message.disks[message.node.other().slot()] == state.disk();
        let Some(members) = &message.membership else {
            return Ok(());
        };
        let floor = u64::from(members.generation) << 32;
        if state.authorized && floor > state.ballot.term {
            let mut ballot = state.ballot.clone();
            ballot.term = floor;
            ballot.primary = None;
            store_ballot(&self.dir, &ballot, &message.membership, &state.roster, None)?;
            state.ballot = ballot;
            state.membership.clone_from(&message.membership);
        }
        Ok(())
    }

    fn adopt(&self, state: &mut State, term: u64, primary: Id) -> io::Result<()> {
        let mut ballot = state.ballot.clone();
        ballot.term = term;
        ballot.primary = Some(primary);
        self.save_ballot(state, ballot)?;
        state.lead = None;
        state.synced = false;
        state.report = None;
        state.alone = false;
        state.reason.clear();
        if state.pooled.is_some() {
            // A problem with an earlier primary says nothing about this one.
            state.problem.clear();
        }
        Ok(())
    }

    fn judge(&self, state: &mut State, message: &Message) -> Result<(), String> {
        let (term, node) = (message.term, message.node);
        let failed = |e: io::Error| format!("cannot store the mandate: {e}");
        if message.pair != state.ballot.pair {
            return Err("this voter belongs to another pair".into());
        }
        if state.closed {
            return Err("this service is restarting".into());
        }
        if state.pooled.is_some() != message.config.is_some() {
            return Err("only one of the two voters belongs to a pool".into());
        }
        if let Some(config) = &message.config {
            state.check_sender(message, config)?;
        } else {
            if state.ballot.member == Some(node) {
                return Err(format!("both copies use the name {node}"));
            }
            self.join(state, message).map_err(failed)?;
            if message.membership != state.membership {
                return Err("this voter belongs to another pair or placement".into());
            }
            state.trusts(message)?;
        }
        if let (Some(config), Action::Renew(_)) = (&message.config, &message.action)
            && term < state.ballot.term
            && state.yields_to(config)
        {
            // This service has no vote any more, so a term in which it stood
            // for itself does not matter. Give up the identifier first.
            self.install(state, config, Some(node)).map_err(failed)?;
            self.adopt(state, term, node).map_err(failed)?;
        }
        let current = state.ballot.term;
        // The terms of a pool never belong to an offline generation.
        if term == 0 || message.config.is_none() && term >> 32 != current >> 32 {
            return Err("invalid mandate".into());
        }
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
                if message.config.is_none() {
                    state.may_start(message, head, self.proof().is_some())?;
                }
                if let Some(own) = &state.head
                    && own.seq > head.seq
                {
                    return Err(format!("the copy of this voter is newer ({})", own.seq));
                }
                if *binding && let Some(config) = &message.config {
                    self.adopt(state, term, node).map_err(failed)?;
                    self.install(state, config, Some(node)).map_err(failed)?;
                    state.expires = now() + LEASE;
                } else if *binding {
                    if state.roster.new {
                        let mut roster = state.roster.clone();
                        roster.new = false;
                        self.save_roster(state, roster).map_err(failed)?;
                    }
                    self.learn(state, message).map_err(failed)?;
                    self.adopt(state, term, node).map_err(failed)?;
                    state.expires = now() + LEASE;
                }
            }
            Action::Renew(_)
            | Action::Prove(..)
            | Action::Allow(_)
            | Action::UseStandby(..)
            | Action::Replace(_)
            | Action::Seed(_)
            | Action::Archive
            | Action::Replicate(_) => {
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
                if let Some(config) = &message.config {
                    self.install(state, config, Some(node)).map_err(failed)?;
                } else if matches!(message.action, Action::Renew(_)) && !state.roster.new {
                    self.learn(state, message).map_err(failed)?;
                }
                state.expires = now() + LEASE;
                state.heard = true;
                if let (Action::Replicate(_), Some(fault)) = (&message.action, &state.fault) {
                    return Err(fault.clone());
                }
            }
            Action::Inspect(_) => return Err("inspection is not a vote".into()),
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
                self.save_ballot(state, ballot).map_err(failed)?;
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
                // A new copy has no use for a proof of changes that it lacks.
                Action::Prove(..) if state.roster.new => Ok(()),
                Action::Prove(head, origin) => {
                    if state.ballot.member.is_some() && matches!(origin, Origin::Alone(_)) {
                        return Err("only the witness can confirm a single copy".into());
                    }
                    self.keep_proof(head, message.node, *origin)
                }
                Action::Allow(_) | Action::Replace(_) if state.pooled.is_some() => {
                    Err("the composition decides about this in a pool".into())
                }
                Action::Allow(allowance) => {
                    if state.ballot.member.is_some() {
                        return Err("only the witness decides about the degraded mode".into());
                    }
                    self.set_allowance(*allowance)
                }
                Action::Replace(disk) | Action::UseStandby(disk, ..) => {
                    if state.ballot.member.is_some() {
                        return Err("only the witness records a replacement".into());
                    }
                    let slot = message.node.other().slot();
                    if state.roster.disks[slot]
                        .is_some_and(|known| known != *disk && Some(known) != message.disks[slot])
                    {
                        return Err("the disk has already changed".into());
                    }
                    if let Action::UseStandby(_, ticket, full) = message.action {
                        self.registry
                            .lock()
                            .unwrap()
                            .claim(&self.dir, *disk, ticket, message.node.other(), full)
                            .map_err(|e| e.to_string())?;
                    }
                    self.set_disk(&mut state, message.node.other(), *disk)
                        .map_err(|e| format!("cannot store the replacement: {e}"))
                }
                Action::Seed(head) => self.seed(&state, head),
                Action::Archive => state.may_archive(),
                _ => Ok(()),
            });
        let evidence = self.evidence.lock().unwrap();
        // Only the other copy of this pair may learn about its state.
        let paired = message.pair == state.ballot.pair
            && (state.pooled.is_some() || state.ballot.member != Some(message.node));
        let known = paired
            && match &message.config {
                Some(config) => state.check_sender(message, config).is_ok(),
                None => message.membership == state.membership && state.trusts(message).is_ok(),
            };
        let witness = state.ballot.member.is_none();
        Answer {
            // The head of a new copy proves nothing about the pair, except in
            // the first election.
            head: state
                .head
                .clone()
                .filter(|_| known && (result.is_ok() || !state.roster.new)),
            granted: result.is_ok(),
            term: if known { state.ballot.term } else { 0 },
            reason: result.err().unwrap_or_default(),
            proof: evidence.proof.clone().filter(|_| known),
            report: (paired && witness).then(|| Report::new(evidence.allowance, evidence.alone)),
            copy: state.disk().filter(|_| paired).map(|disk| Copy {
                disk,
                stage: state.stage(),
                problem: state.problem.clone(),
            }),
            offer: state
                .pooled
                .as_ref()
                .filter(|_| paired)
                .map(|pooled| Offer {
                    host: pooled.host.clone(),
                    free: seats::free_space(&self.dir),
                    config: pooled.config.clone(),
                }),
        }
    }

    fn set_disk(&self, state: &mut State, copy: Id, disk: u128) -> io::Result<()> {
        let mut roster = state.roster.clone();
        roster.disks[copy.slot()] = Some(disk);
        self.save_roster(state, roster)
    }

    /// This copy is empty or not complete yet, and has no vote.
    pub fn is_new(&self) -> bool {
        self.state.lock().unwrap().roster.new
    }

    pub fn disk(&self) -> Option<u128> {
        self.state.lock().unwrap().disk()
    }

    /// Ignore the vote and the contents of a disk that is not authorized.
    pub fn screen(&self, voter: Voter, mut answer: Answer) -> Answer {
        let state = self.state.lock().unwrap();
        let checked = match voter {
            Voter::Peer => state.check_peer(&answer),
            Voter::Witness if state.pooled.is_some() => state.check_holder(voter, &answer),
            Voter::Witness => Ok(()),
        };
        if let Err(reason) = checked {
            answer.granted = false;
            answer.term = 0;
            answer.reason = reason;
            answer.proof = None;
            answer.head = None;
        }
        answer
    }

    /// Both other voters elected this new copy, so the whole pair is new.
    pub fn start_pair(&self, answers: &[(Voter, Answer)]) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if !state.roster.new {
            return Ok(());
        }
        if let Some((_, refusal)) = answers.iter().find(|(_, answer)| !answer.granted) {
            return Err(refusal.reason.clone());
        }
        let peer = answers.iter().find_map(|(_, answer)| answer.copy.as_ref());
        let (Some(peer), 2) = (peer, answers.len()) else {
            return Err("the first election needs all three voters".into());
        };
        let own = state.ballot.member.expect("only copies stand");
        let mut roster = state.roster.clone();
        roster.disks[own.other().slot()] = Some(peer.disk);
        roster.new = false;
        self.save_roster(&mut state, roster)
            .map_err(|e| format!("cannot store the mandate: {e}"))
    }

    /// Check that the other copy presents the new disk that the operator named.
    pub fn may_replace(&self, answer: &Answer, disk: u128) -> Result<(), String> {
        let state = self.state.lock().unwrap();
        let copy = answer
            .copy
            .as_ref()
            .ok_or("no answer from a copy of this pair")?;
        if copy.disk != disk {
            return Err(format!("the other copy has disk {:032x}", copy.disk));
        }
        let own = state.ballot.member.expect("data node");
        if copy.stage == Stage::Ready && state.roster.disks[own.other().slot()] != Some(disk) {
            return Err("this directory has contents, only a new one can join".into());
        }
        Ok(())
    }

    pub fn peer_disk(&self) -> Option<u128> {
        let state = self.state.lock().unwrap();
        state.roster.disks[state.ballot.member?.other().slot()]
    }

    /// A crash just after the witness answers must never leave the old
    /// disk able to win with this voter. Persist the intent before sending.
    pub fn fence(&self, term: u64, disk: u128) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.ballot.term != term
            || !state
                .lead
                .as_ref()
                .is_some_and(|l| l.serving && recent(l.witness))
        {
            return Err(io::Error::from_raw_os_error(libc::EHOSTUNREACH));
        }
        if state.pending.is_some_and(|id| id != disk) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let peer = state.ballot.member.expect("data node").other();
        if state.roster.disks[peer.slot()] != Some(disk) {
            store(&self.dir.join(".ha"), "fence", &disk)?;
            state.pending = Some(disk);
            state.synced = false;
            if let Some(lead) = &mut state.lead {
                lead.peer = None;
                lead.peer_votes = false;
            }
        }
        Ok(())
    }

    /// From now on, only this disk holds the other copy. The witness must
    /// already have recorded it.
    pub fn replace(&self, disk: u128) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let peer = state.ballot.member.expect("data node").other();
        if state.roster.disks[peer.slot()] != Some(disk) {
            self.set_disk(&mut state, peer, disk)?;
            state.synced = false;
            if let Some(lead) = &mut state.lead {
                lead.peer = None;
                lead.peer_votes = false;
            }
        }
        state.pending = None;
        state.transfer.failure = None;
        eprintln!("node: disk {disk:032x} is authorized as copy {peer}");
        Ok(())
    }

    /// This new copy has all changes of the primary and has read them back.
    pub fn set_verified(&self) {
        self.state.lock().unwrap().verified = true;
    }

    /// Become a full copy, with a vote. The caller has compared the journals.
    pub fn admit(&self, message: &Message) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if !state.roster.new {
            return Ok(());
        }
        if !state.verified {
            return Err(invalid("this copy is not verified"));
        }
        let mut roster = state.roster.clone();
        roster.disks[message.node.slot()] = message.disks[message.node.slot()];
        roster.new = false;
        self.save_roster(&mut state, roster)?;
        eprintln!("node: this copy is complete");
        Ok(())
    }

    pub fn set_problem(&self, problem: String) {
        self.state.lock().unwrap().problem = problem;
    }

    /// Whether the primary may start to send data now.
    pub fn may_transfer(&self, reserve: bool) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let lane = state.lane(reserve);
        if lane.progress.is_some() {
            return Err(busy());
        }
        match &lane.failure {
            Some((reason, until)) if *until > now() => {
                let mut reason = format!("the last transfer failed: {reason}");
                if !reserve && !state.peer_problem.is_empty() {
                    reason += &format!(", the other copy reports: {}", state.peer_problem);
                }
                Err(io::Error::other(reason))
            }
            _ => Ok(()),
        }
    }

    pub fn transfers(&self, reserve: bool) -> u32 {
        self.state.lock().unwrap().lane(reserve).rounds
    }

    /// Show the progress on either side.
    pub fn set_progress(&self, reserve: bool, progress: Option<(u64, u64)>) {
        self.state.lock().unwrap().lane(reserve).progress = progress;
    }

    pub fn end_transfer(&self, reserve: bool, result: io::Result<()>) {
        let mut state = self.state.lock().unwrap();
        let lane = state.lane(reserve);
        lane.progress = None;
        lane.failure = None;
        match result {
            Ok(()) => lane.rounds += 1,
            Err(e) => {
                eprintln!("replication: transfer interrupted: {e}");
                lane.failure = Some((e.to_string(), now() + TRANSFER_RETRY));
            }
        }
    }

    /// Another reserve is being prepared now.
    pub fn restart_preparation(&self) {
        let mut state = self.state.lock().unwrap();
        // A transfer that still runs ends by itself, and clears its progress.
        state.preparation.rounds = 0;
        state.preparation.failure = None;
    }

    /// Why the other copy cannot be used at the moment.
    pub fn peer_problem(&self) -> String {
        let state = self.state.lock().unwrap();
        if state.peer_problem.is_empty() {
            "the other copy is offline".into()
        } else {
            state.peer_problem.clone()
        }
    }

    /// The other end of a replication session must be the authorized disk.
    pub fn check_session(&self, answer: &Answer) -> io::Result<Stage> {
        self.state
            .lock()
            .unwrap()
            .check_peer(answer)
            .map_err(invalid)?;
        Ok(answer.copy.as_ref().expect("checked").stage)
    }

    pub fn proof(&self) -> Option<Head> {
        self.evidence.lock().unwrap().proof.clone()
    }

    pub(crate) fn message(&self, term: u64, action: Action) -> Message {
        let state = self.state.lock().unwrap();
        Message {
            membership: state.membership.clone(),
            disks: state.roster.disks,
            config: state.pooled.as_ref().and_then(|p| p.config.clone()),
            new: state.roster.new,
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

    pub fn renew(&self, term: u64) -> Message {
        self.message(term, Action::Renew(self.head()))
    }

    pub fn replacement(&self, term: u64, disk: u128) -> Message {
        self.message(term, Action::Replace(disk))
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
        let idle = !(state.reserved && state.roster.new)
            && !state.lead.as_ref().is_some_and(Lead::renewed)
            && state.expires <= now()
            && state.fault.is_none()
            && state.hold <= now()
            && !(state.pooled.is_some() && state.roster.new);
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
            || state.closed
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
            peer_votes: true,
            witness_votes: true,
            solo: false,
            serving: false,
        };
        state.lead = Some(lead);
        // The composition of a new term replaces all earlier ones.
        let claimed = self.claim(&mut state, term);
        if claimed.is_err() || !state.lead.as_ref().is_some_and(Lead::renewed) {
            state.lead = None;
            claimed?;
            return Err(io::Error::other("no current majority"));
        }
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
    pub fn commit_alone(&self, volume: &mut Volume) -> io::Result<()> {
        let witness = self
            .route(Voter::Witness)
            .ok_or_else(|| io::Error::other("no arbiter"))?;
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
        let answer = ask(&witness, &message, STORE)
            .map_err(|e| io::Error::other(format!("the witness does not answer: {e}")))?;
        let answer = self.screen(Voter::Witness, answer);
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
            self.save_ballot(&mut state, ballot)?;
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
            state.transfer.rounds = 0;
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
            && (state.heard || state.pooled.is_none())
            && state.ballot.primary.is_some()
            && state.ballot.primary != state.ballot.member
            && state.expires > now();
        let confirmed = state.confirmed.as_ref().map(|head| head.seq);
        let end = state.head.as_ref().map_or(0, |head| head.seq);
        let settled = state.check_composition().is_ok();
        let synced = serving && state.synced && peer_alive && settled;
        let alone = state.check_alone(end + 1);
        let marked = state.report.and_then(|report| report.alone);
        let unreplicated = match marked {
            Some(alone) if !synced && !known => end.saturating_sub(alone.base),
            _ => 0,
        };
        let peer = if !peer_alive && !state.peer_problem.is_empty() {
            // No attempt to synchronize is made with this disk.
            &state.peer_problem
        } else if state.reason.is_empty() {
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
            let mut reason = format!(
                "uncertain history: change {end} may be missing on the other copy. \
                 Start the other copy to resolve it, and keep both journals"
            );
            if !state.peer_problem.is_empty() {
                reason += &format!("; {}", state.peer_problem);
            }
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
        let mut reason = reason;
        if serving && let Some(watch) = &self.watch {
            for note in &watch.lock().unwrap().notes {
                let separator = if reason.is_empty() { "" } else { "; " };
                reason += &format!("{separator}{note}");
            }
        }
        if state.pooled.is_some() && state.roster.new && state.fault.is_none() {
            reason = if state.problem.is_empty() {
                "this host does not hold a copy with a vote".into()
            } else {
                state.problem.clone()
            };
        } else if state.roster.new && state.fault.is_none() {
            let id = state.ballot.member.expect("data node");
            reason = if !state.authorized {
                let cause = if reason.is_empty() {
                    reason
                } else {
                    format!("{reason}; ")
                };
                format!(
                    "{cause}this disk is new and not authorized. Start the other voters, or check this disk \
                     and run `pulsarfs replace PRIMARY_API_SOCKET {id} {:032x}`",
                    state.disk().unwrap_or_default()
                )
            } else if state.problem.is_empty() {
                "the primary is rebuilding this copy".into()
            } else {
                format!("the primary is rebuilding this copy: {}", state.problem)
            };
        }
        let role = if state.fault.is_some() {
            "damaged"
        } else if serving {
            "primary"
        } else if state.roster.new && state.pooled.is_some() && !state.authorized {
            "reserve"
        } else if state.roster.new {
            if state.authorized {
                "rebuilding"
            } else {
                "new"
            }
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
            transfer: state.transfer.progress.or(state.preparation.progress),
            disk: state.disk(),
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
    pub fn keep(self: &Arc<Self>, voter: Voter) {
        let authority = Arc::clone(self);
        thread::spawn(move || {
            while !authority.stopped.load(Ordering::Relaxed) {
                if let Some(term) = authority.term()
                    && let Some(path) = authority.route(voter)
                {
                    let sent = now();
                    let message = authority.renew(term);
                    match ask(&path, &message, RENEW) {
                        Ok(answer) if answer.matches_voter(voter) => {
                            authority.note(&answer);
                            authority.renewed(voter, term, sent, &answer);
                        }
                        // What it reported before may not be true any more.
                        _ if voter == Voter::Peer => {
                            authority.state.lock().unwrap().peer_problem.clear();
                        }
                        _ => (),
                    }
                }
                thread::sleep(RENEW);
            }
        });
        let authority = Arc::clone(self);
        thread::spawn(move || {
            let mut reported = None;
            while !authority.stopped.load(Ordering::Relaxed) {
                thread::sleep(RENEW);
                let both = authority.state.lock().unwrap().both.clone();
                if let (Some(term), Some(head)) = (authority.term(), both)
                    && authority.is_serving()
                    && let Some(path) = authority.route(voter)
                    && reported.as_ref() != Some(&(head.clone(), path.clone()))
                {
                    let message = authority.prove(term, head.clone(), Origin::Both);
                    if ask(&path, &message, STORE).is_ok_and(|a| a.granted) {
                        reported = Some((head, path));
                    }
                }
            }
        });
    }

    /// Answer one message as the witness.
    pub fn respond(&self, stream: &UnixStream) {
        let exchange = || -> io::Result<()> {
            configure(stream, 5)?;
            let bytes = receive(stream)?;
            if bytes == crate::replace::PROBE {
                return send(stream, &encode(&self.instance)?);
            }
            let owned = bytes == crate::standby::OWNED;
            if owned || bytes == crate::standby::MAGIC {
                if self.is_pooled() {
                    return Err(invalid("a pool prepares its own reserves"));
                }
                let (pair, disks) = {
                    let state = self.state.lock().unwrap();
                    (state.ballot.pair.clone(), state.roster.disks)
                };
                return crate::standby::registry(
                    stream,
                    &self.registry,
                    &self.dir,
                    &pair,
                    disks,
                    owned,
                );
            }
            let message = decode(&bytes)?;
            send(stream, &encode(&self.answer(&message))?)
        };
        if let Err(e) = exchange() {
            eprintln!("witness: {e}");
        }
    }

    pub fn set_routes(&self, peer: &Path, witness: &Path) {
        *self.routes.lock().unwrap() = Some([peer.into(), witness.into()]);
    }

    fn head(&self) -> Option<Head> {
        self.state.lock().unwrap().head.clone()
    }

    pub(crate) fn renewed(&self, voter: Voter, term: u64, sent: Duration, answer: &Answer) {
        let mut state = self.state.lock().unwrap();
        if state.ballot.term != term {
            return;
        }
        if state.pooled.is_some() && state.check_holder(voter, answer).is_err() {
            // This service does not hold the seat, or not any more.
            return;
        }
        let mut votes = true;
        if voter == Voter::Peer {
            if let Err(reason) = state.check_peer(answer) {
                // Neither this answer nor its term concerns this pair.
                state.peer_problem = reason;
                return;
            }
            let copy = answer.copy.as_ref().expect("checked");
            state.peer_problem.clone_from(&copy.problem);
            votes = if state.pooled.is_some() {
                state.has_vote(voter)
            } else {
                copy.stage == Stage::Ready
            };
            let peer = state.ballot.member.expect("data node").other();
            if votes
                && state.pooled.is_none()
                && state.roster.disks[peer.slot()].is_none()
                && let Err(e) = self.set_disk(&mut state, peer, copy.disk)
            {
                eprintln!("node: cannot store the mandate: {e}");
                return;
            }
        }
        state.seen = state.seen.max(answer.term);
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
                Voter::Peer => {
                    lead.peer = Some(sent);
                    lead.peer_votes = votes;
                }
                Voter::Witness => lead.witness = Some(sent),
            }
            state.note_installed(voter, answer);
        }
    }
}

/// Send one message to several voters at the same time. Each answer comes
/// with the time before the request, from which the promise counts.
pub fn ask_all(
    voters: &[(Voter, PathBuf)],
    message: &Message,
    timeout: Duration,
) -> Vec<(Voter, Duration, Answer)> {
    thread::scope(|scope| {
        let requests: Vec<_> = voters
            .iter()
            .map(|(voter, socket)| {
                let voter = *voter;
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

pub(crate) fn lock_directory(dir: &Path) -> io::Result<File> {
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
        thread::spawn(move || authority.respond(&stream));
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
