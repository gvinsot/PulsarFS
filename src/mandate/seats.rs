//! The part of a voter that follows the composition of a pool.
//!
//! A host learns a composition from the primary, from a candidate or from the
//! refusal of a voter. If it names another holder for the seat of this host,
//! the service gets a new identifier and becomes a reserve: whatever it
//! promised or stored before gives it no rights.
use super::*;
use crate::pool::{Config, Health, Kind, Pool, Report as HealthReport, Seat};
use std::collections::HashMap;

/// Interruptions are remembered for this long.
const MEMORY: Duration = Duration::from_secs(600);
/// Time for the other copy to win the election after a planned handover.
const HANDOVER: Duration = Duration::from_secs(10);

/// What a service of a pool stores in addition to its vote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pooled {
    pub host: String,
    pub id: u128,
    pub config: Option<Config>,
}

/// What a service of a pool adds to each answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Offer {
    pub host: String,
    pub free: u64,
    pub config: Option<Config>,
}

struct Track {
    last: Duration,
    // Start of the current period without an interruption.
    since: Duration,
    interrupted: Vec<Duration>,
    id: u128,
    head: Option<Head>,
    free: u64,
    problem: bool,
}

pub(super) struct Watch {
    pool: Pool,
    file: PathBuf,
    host: String,
    tracks: HashMap<(String, Kind), Track>,
    // This node cannot know about earlier answers.
    begun: Duration,
    term: u64,
    pub(super) notes: Vec<String>,
    // Why the current pool file is not used.
    problem: String,
}

impl Watch {
    /// The operator can add hosts at any time. Never lose the way to a holder.
    fn reload(&mut self, config: Option<&Config>) {
        let result = Pool::load(&self.file).and_then(|pool| {
            if pool.host(&self.host).is_none() {
                return Err(invalid(format!("{} is not in the list", self.host)));
            }
            let seats = config.into_iter().flat_map(|config| &config.seats);
            for (slot, seat) in seats.enumerate() {
                let Some(Seat { host, .. }) = seat else {
                    continue;
                };
                let allowed = pool.host(host).is_some_and(|h| h.may_hold(Kind::of(slot)));
                if !allowed {
                    return Err(invalid(format!("{host} holds a seat, evacuate it first")));
                }
            }
            Ok(pool)
        });
        match result {
            Ok(pool) => {
                self.pool = pool;
                self.problem.clear();
            }
            Err(e) if self.problem != e.to_string() => {
                self.problem = e.to_string();
                eprintln!("node: the changed pool file is ignored: {e}");
            }
            Err(_) => (),
        }
    }

    fn record(&mut self, host: &str, kind: Kind, answer: &Answer) {
        let (Some(copy), Some(offer)) = (&answer.copy, &answer.offer) else {
            return;
        };
        if !answer.granted || offer.host != host {
            return;
        }
        let time = now();
        let track = self
            .tracks
            .entry((host.into(), kind))
            .or_insert_with(|| Track {
                last: time,
                since: time,
                interrupted: Vec::new(),
                id: 0,
                head: None,
                free: 0,
                problem: false,
            });
        if time - track.last > LEASE {
            track.since = time;
            track.interrupted.push(time);
        }
        track.interrupted.retain(|at| time - *at < MEMORY);
        track.last = time;
        track.id = copy.disk;
        track.head.clone_from(&answer.head);
        track.free = offer.free;
        track.problem = !copy.problem.is_empty();
    }
}

pub(super) fn free_space(dir: &Path) -> u64 {
    rustix::fs::statvfs(dir).map_or(0, |fs| fs.f_bavail * fs.f_frsize)
}

/// What the primary knows when it decides about the composition.
pub(crate) struct View {
    pub config: Config,
    pub settled: bool,
    pub pool: Pool,
    pub health: HealthReport,
}

impl State {
    fn config(&self) -> Option<&Config> {
        self.pooled.as_ref()?.config.as_ref()
    }

    pub(super) fn has_vote(&self, voter: Voter) -> bool {
        let slot = self.ballot.member.map(|own| voter.slot(own));
        slot.is_some_and(|slot| self.config().is_some_and(|config| config.votes(slot)))
    }

    /// A sender needs a seat with a vote in the composition that it presents,
    /// and that one must not be outdated.
    pub(super) fn check_sender(&self, message: &Message, theirs: &Config) -> Result<(), String> {
        let slot = message.node.slot();
        if let Some(mine) = self.config() {
            if mine.pool != theirs.pool {
                return Err("this voter belongs to another pool".into());
            }
            // Messages of the same primary can overtake each other.
            let old = match message.action {
                Action::Campaign(..) => theirs.order() < mine.order(),
                _ => theirs.term < mine.term,
            };
            if old {
                return Err("the sender does not know the current composition".into());
            }
        }
        if matches!(message.action, Action::Forward) {
            return Ok(());
        }
        let seat = theirs.seats[slot].as_ref().filter(|_| theirs.votes(slot));
        if message.term < theirs.term
            || seat.is_none_or(|seat| Some(seat.id) != message.disks[slot])
        {
            return Err("the sender has no vote".into());
        }
        Ok(())
    }

    /// Whether this composition is current and has no seat for this service.
    pub(super) fn yields_to(&self, theirs: &Config) -> bool {
        self.pooled.as_ref().is_some_and(|own| {
            let current = own.config.as_ref();
            theirs.find(own.id).is_none()
                && current.is_none_or(|mine| theirs.order() >= mine.order())
        })
    }

    /// Whether an answer comes from the current holder of this seat.
    pub(super) fn check_holder(&self, voter: Voter, answer: &Answer) -> Result<(), String> {
        let own = self.ballot.member.ok_or("only copies ask for votes")?;
        let config = self.config().ok_or("no composition")?;
        let seat = config.seats[voter.slot(own)]
            .as_ref()
            .ok_or("nobody holds this seat")?;
        let named = answer.copy.as_ref().map(|copy| copy.disk);
        if named != Some(seat.id) {
            return Err(format!(
                "{} no longer has the storage that holds this seat",
                seat.host
            ));
        }
        Ok(())
    }

    /// A majority must know the composition before the primary uses it.
    pub(super) fn check_composition(&self) -> Result<(), String> {
        let Some(config) = self.config() else {
            return match self.pooled {
                Some(_) => Err("this host does not belong to a composition yet".into()),
                None => Ok(()),
            };
        };
        let own = self.ballot.member.map(Id::slot);
        let stored = (0..3)
            .filter(|&slot| config.votes(slot) && (Some(slot) == own || self.installed[slot]))
            .count();
        if stored <= config.voters() / 2 {
            return Err("the new composition is not confirmed by a majority yet".into());
        }
        Ok(())
    }

    pub(super) fn note_installed(&mut self, voter: Voter, answer: &Answer) {
        let theirs = answer
            .offer
            .as_ref()
            .and_then(|offer| offer.config.as_ref());
        if let (Some(own), Some(mine), Some(theirs)) = (self.ballot.member, self.config(), theirs)
            && theirs.order() == mine.order()
        {
            self.installed[voter.slot(own)] = true;
        }
    }

    fn seated(&self) -> bool {
        let pooled = self.pooled.as_ref();
        pooled.is_some_and(|p| p.config.as_ref().is_some_and(|c| c.find(p.id).is_some()))
    }

    pub(super) fn may_archive(&self) -> Result<(), String> {
        if self.pooled.is_none() || self.ballot.member.is_none() || self.seated() {
            return Err("only a reserve can put its copy aside".into());
        }
        Ok(())
    }
}

/// The first composition, on which a majority of all storage hosts has agreed
/// before any voter existed. Every holder starts from the same empty state, so
/// they all have a vote at once.
pub(crate) fn first(members: &[(String, u128); 3]) -> Config {
    Config {
        // The identity of the first holder is random, so it is unique.
        pool: members[0].1,
        term: 0,
        version: 1,
        seats: members.clone().map(|(host, id)| {
            Some(Seat {
                host,
                id,
                votes: true,
            })
        }),
        leaving: None,
        allowance: None,
        drained: Default::default(),
    }
}

/// Create the empty directory of a holder of the first composition. After an
/// interruption, the same call completes the directory. The caller remembers
/// that it is complete: a lost directory must never get this identity again.
pub(crate) fn found(dir: &Path, pair: &str, slot: usize, config: Config) -> io::Result<()> {
    let seat = config.seats[slot]
        .clone()
        .ok_or_else(|| invalid("no holder"))?;
    let member = [Some(Id::A), Some(Id::B), None][slot];
    let _lock = if member.is_some() {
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
    let pooled = Pooled {
        host: seat.host,
        id: seat.id,
        config: Some(config),
    };
    match ballot(dir)? {
        Some((vote, _, _, old)) => {
            if vote.pair != pair || vote.member != member || old.as_ref() != Some(&pooled) {
                return Err(invalid("this directory belongs to another placement"));
            }
        }
        None => {
            let vote = Ballot {
                pair: pair.into(),
                member,
                term: 0,
                primary: None,
                authored: false,
            };
            let seats = &pooled.config.as_ref().expect("first").seats;
            let mut roster = Roster::create(member, false)?;
            for (disk, seat) in roster.disks.iter_mut().zip(seats) {
                *disk = seat.as_ref().map(|seat| seat.id);
            }
            store_ballot(dir, &vote, &None, &roster, Some(&pooled))?;
        }
    }
    let path = dir.canonicalize()?;
    File::open(path.parent().ok_or_else(|| invalid("no parent"))?)?.sync_all()
}

impl Authority {
    /// Open the vote of one service of a pool. An existing directory of a pair
    /// becomes a reserve until the operator or the primary gives it a seat.
    pub fn open_pooled(
        dir: &Path,
        pair: &str,
        kind: Kind,
        host: &str,
        file: &Path,
        authored: bool,
    ) -> io::Result<Self> {
        let member = (kind == Kind::Copy).then_some(Id::A);
        let (ballot, mut roster, pooled) = match ballot(dir)? {
            Some((ballot, ..))
                if ballot.pair != pair || ballot.member.is_some() != member.is_some() =>
            {
                return Err(invalid("this directory belongs to another pair or role"));
            }
            Some((.., Some(pooled))) if pooled.host != host => {
                return Err(invalid(format!(
                    "this directory belongs to the host {}",
                    pooled.host
                )));
            }
            Some((ballot, _, roster, pooled)) => (ballot, roster, pooled),
            None => {
                let ballot = Ballot {
                    pair: pair.into(),
                    member,
                    term: 0,
                    primary: None,
                    authored,
                };
                (ballot, Roster::create(member, true)?, None)
            }
        };
        let pooled = match pooled {
            Some(pooled) => pooled,
            None => Pooled {
                host: host.into(),
                id: random()?,
                config: None,
            },
        };
        let config = pooled.config.as_ref();
        let seated = config.and_then(|config| config.find(pooled.id));
        roster.new = !seated.is_some_and(|(_, votes)| votes);
        store_ballot(dir, &ballot, &None, &roster, Some(&pooled))?;
        let watch = Watch {
            pool: Pool::load(file)?,
            file: file.into(),
            host: host.into(),
            tracks: HashMap::new(),
            begun: now(),
            term: 0,
            notes: Vec::new(),
            problem: String::new(),
        };
        let allowance = config.and_then(|config| config.allowance);
        let authority = Self::start(dir, (ballot, None, roster, Some(pooled)), Some(watch))?;
        authority.state.lock().unwrap().authorized = seated.is_some();
        authority.evidence.lock().unwrap().allowance = allowance;
        Ok(authority)
    }

    fn watch(&self) -> std::sync::MutexGuard<'_, Watch> {
        self.watch.as_ref().expect("pool").lock().unwrap()
    }

    /// The seat of this copy. A reserve uses the one that the primary does not
    /// have.
    pub fn name(&self) -> Id {
        self.identity().1
    }

    pub fn is_pooled(&self) -> bool {
        self.watch.is_some()
    }

    /// The socket of another voter, if somebody holds this seat.
    pub fn route(&self, voter: Voter) -> Option<PathBuf> {
        if self.watch.is_none() {
            let routes = self.routes.lock().unwrap();
            return Some(routes.as_ref()?[voter as usize].clone());
        }
        let slot = voter.slot(self.state.lock().unwrap().ballot.member?);
        self.route_to(slot)
    }

    fn route_to(&self, slot: usize) -> Option<PathBuf> {
        let state = self.state.lock().unwrap();
        let host = state.config()?.seats[slot].as_ref()?.host.clone();
        drop(state);
        self.watch().pool.socket(&host, Kind::of(slot))
    }

    /// Where to relay a request that this node cannot answer.
    pub fn route_to_primary(&self) -> Option<PathBuf> {
        if self.watch.is_none() {
            return self.route(Voter::Peer);
        }
        let primary = self.state.lock().unwrap().ballot.primary?;
        self.route_to(primary.slot())
    }

    /// The other voters. Without a pool, both of them always have a vote.
    pub fn voters(&self) -> Vec<(Voter, PathBuf)> {
        [Voter::Peer, Voter::Witness]
            .into_iter()
            .filter(|&voter| self.watch.is_none() || self.state.lock().unwrap().has_vote(voter))
            .filter_map(|voter| Some((voter, self.route(voter)?)))
            .collect()
    }

    /// The only voter of a pool that is being formed.
    pub fn is_solo(&self) -> bool {
        let state = self.state.lock().unwrap();
        !state.roster.new && state.config().is_some_and(|config| config.voters() == 1)
    }

    /// Whether the copy in the other seat may confirm changes.
    pub fn check_peer_seat(&self) -> io::Result<()> {
        let state = self.state.lock().unwrap();
        if state.pooled.is_none() {
            return Ok(());
        }
        state.check_composition().map_err(io::Error::other)?;
        if !state.has_vote(Voter::Peer) {
            return Err(io::Error::other("the second copy is not complete yet"));
        }
        Ok(())
    }

    /// Store a newer composition, and give up a seat that it takes away.
    pub(super) fn install(
        &self,
        state: &mut State,
        config: &Config,
        leader: Option<Id>,
    ) -> io::Result<()> {
        let Some(mut pooled) = state.pooled.clone() else {
            return Ok(());
        };
        let old = pooled.config.take();
        let newer = old.as_ref().is_none_or(|old| config.order() > old.order());
        let had_seat = old
            .as_ref()
            .is_some_and(|old| old.find(pooled.id).is_some());
        let current = if newer {
            config.clone()
        } else {
            old.clone().expect("compared")
        };
        let seat = current.find(pooled.id);
        let retired = had_seat && seat.is_none();
        if newer
            && seat.is_some_and(|(_, votes)| votes)
            && let Some(arbiter) = self.arbiter.get()
        {
            // The two services of a host never have a role at the same time,
            // even if this host stops between these two changes.
            arbiter.give_way(&current)?;
        }
        let mut ballot = state.ballot.clone();
        if retired {
            pooled.id = random()?;
            if leader.is_none() {
                ballot.primary = None;
            }
        }
        let mut roster = state.roster.clone();
        if let Some(member) = &mut ballot.member {
            // Without a seat, act as the other end of the primary.
            *member = match seat {
                Some((0, _)) => Id::A,
                Some(_) => Id::B,
                None => leader.map_or(*member, Id::other),
            };
            for (disk, seat) in roster.disks.iter_mut().zip(&current.seats) {
                *disk = seat.as_ref().map(|seat| seat.id);
            }
            roster.disks[member.slot()] = Some(pooled.id);
        }
        roster.new = !seat.is_some_and(|(_, votes)| votes);
        let changed = |slot: usize| {
            let id = |config: &Config| config.seats[slot].as_ref().map(|seat| seat.id);
            old.as_ref().and_then(id) != id(&current)
        };
        let own = ballot.member;
        let [peer_changed, witness_changed] = [Voter::Peer, Voter::Witness]
            .map(|voter| own.is_some_and(|own| changed(voter.slot(own))));
        let allowance = current.allowance;
        pooled.config = Some(current);
        if newer || ballot.member != state.ballot.member || roster != state.roster {
            store_ballot(&self.dir, &ballot, &None, &roster, Some(&pooled))?;
        }
        state.ballot = ballot;
        state.roster = roster;
        state.pooled = Some(pooled);
        state.authorized = seat.is_some();
        self.evidence.lock().unwrap().allowance = allowance;
        if newer {
            state.installed = [false; 3];
        }
        if peer_changed {
            state.synced = false;
        }
        if witness_changed {
            state.report = None;
        }
        let votes = [Voter::Peer, Voter::Witness].map(|voter| state.has_vote(voter));
        let solo = state.config().is_some_and(|config| config.voters() == 1);
        if let Some(lead) = &mut state.lead {
            // The promise of a former holder does not bind the new one.
            lead.peer = lead.peer.filter(|_| !peer_changed);
            lead.witness = lead.witness.filter(|_| !witness_changed);
            [lead.peer_votes, lead.witness_votes] = votes;
            lead.solo = solo;
        }
        if retired {
            state.lead = None;
            state.verified = false;
            state.reason.clear();
            let mut evidence = self.evidence.lock().unwrap();
            evidence.proof = None;
            evidence.alone = None;
            match fs::remove_file(self.dir.join(PROOF)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                result => result?,
            }
            eprintln!("node: another host has the seat of this one, which is now a reserve");
        }
        Ok(())
    }

    /// The arbiter on the same host as this copy.
    pub fn set_arbiter(&self, arbiter: &Arc<Self>) {
        let _ = self.arbiter.set(Arc::clone(arbiter));
    }

    /// Leave the seat of the arbiter before the copy on this host gets a vote.
    fn give_way(&self, config: &Config) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let newer = state
            .config()
            .is_some_and(|own| own.pool == config.pool && config.order() > own.order());
        if newer && state.seated() && state.yields_to(config) {
            self.install(&mut state, config, None)?;
            failpoint("exchanged");
        }
        Ok(())
    }

    /// Learn from a voter that refused this candidate.
    pub fn learn_composition(&self, answer: &Answer) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let theirs = answer
            .offer
            .as_ref()
            .and_then(|offer| offer.config.as_ref());
        let (Some(theirs), Some(mine)) = (theirs, state.config()) else {
            return Ok(());
        };
        if theirs.pool != mine.pool || theirs.order() <= mine.order() || state.closed {
            return Ok(());
        }
        self.install(&mut state, theirs, None)
    }

    /// A new primary supersedes every change that its predecessor started.
    pub(super) fn claim(&self, state: &mut State, term: u64) -> io::Result<()> {
        let Some(mut config) = state.config().cloned() else {
            return Ok(());
        };
        config.term = term;
        self.install(state, &config, None)
    }

    /// Form a pool from this copy only. The primary then adds other hosts.
    pub fn form(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let Some(pooled) = &state.pooled else {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        };
        if pooled.config.is_some() || state.fault.is_some() || state.closed {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let seat = Seat {
            host: pooled.host.clone(),
            id: pooled.id,
            votes: true,
        };
        let config = Config {
            pool: random()?,
            term: state.ballot.term,
            version: 1,
            seats: [Some(seat), None, None],
            leaving: None,
            allowance: None,
            drained: Default::default(),
        };
        state.expires = now();
        self.install(&mut state, &config, None)
    }

    /// Store the next composition here, and ask the other voters to do so.
    /// Return whether a majority has it. The primary retries otherwise.
    pub fn propose(&self, change: impl FnOnce(&mut Config)) -> io::Result<bool> {
        let term = self.check_lead()?;
        let mut state = self.state.lock().unwrap();
        state.check_composition().map_err(io::Error::other)?;
        self.replace_config(&mut state, term, change)?;
        drop(state);
        failpoint("composed");
        Ok(self.push())
    }

    /// Take back a change that needs the agreement of a voter that has just
    /// disappeared. The caller ensures that this node belongs to every
    /// majority of the abandoned composition. So nobody can have used it.
    pub fn withdraw(&self, seats: [Option<Seat>; 3]) -> io::Result<bool> {
        let term = self.check_lead()?;
        let mut state = self.state.lock().unwrap();
        self.replace_config(&mut state, term, |config| {
            config.seats = seats;
            config.leaving = None;
        })?;
        drop(state);
        Ok(self.push())
    }

    fn check_lead(&self) -> io::Result<u64> {
        self.term()
            .ok_or_else(|| io::Error::other("the mandate has ended"))
    }

    fn replace_config(
        &self,
        state: &mut State,
        term: u64,
        change: impl FnOnce(&mut Config),
    ) -> io::Result<()> {
        if state.ballot.term != term || !state.lead.as_ref().is_some_and(Lead::renewed) {
            return Err(io::Error::other("the mandate has ended"));
        }
        let mut config = state
            .config()
            .cloned()
            .ok_or_else(|| invalid("no composition"))?;
        change(&mut config);
        config.version += 1;
        self.install(state, &config, None)
    }

    /// Send the composition to all seats.
    pub fn push(&self) -> bool {
        let Some(term) = self.term() else {
            return false;
        };
        let seats: Vec<_> = [Voter::Peer, Voter::Witness]
            .into_iter()
            .filter_map(|voter| Some((voter, self.route(voter)?)))
            .collect();
        for (voter, sent, answer) in ask_all(&seats, &self.renew(term), RENEW) {
            if voter == Voter::Witness {
                self.note(&self.screen(voter, answer.clone()));
            }
            self.renewed(voter, term, sent, &answer);
        }
        self.is_settled()
    }

    pub fn is_settled(&self) -> bool {
        self.state.lock().unwrap().check_composition().is_ok()
    }

    pub(super) fn seed(&self, state: &State, head: &Head) -> Result<(), String> {
        if state.pooled.is_none() || state.ballot.member.is_some() {
            return Err("only an arbiter of a pool accepts this state".into());
        }
        if !state.roster.new {
            return Err("this arbiter already has a vote".into());
        }
        let evidence = &mut *self.evidence.lock().unwrap();
        store(&self.dir, PROOF, &(head, None::<Alone>))
            .map_err(|e| format!("cannot store the proof: {e}"))?;
        evidence.proof = Some(head.clone());
        evidence.alone = None;
        Ok(())
    }

    /// Give a new arbiter the last confirmed change.
    pub fn send_seed(&self, head: Head) -> io::Result<()> {
        let term = self.check_lead()?;
        let socket = self
            .route(Voter::Witness)
            .ok_or_else(|| invalid("no arbiter"))?;
        let message = self.message(term, Action::Seed(head));
        let answer = self.screen(Voter::Witness, ask(&socket, &message, STORE)?);
        if answer.granted {
            Ok(())
        } else {
            Err(io::Error::other(answer.reason))
        }
    }

    pub fn archive(&self, host: &str) -> io::Result<()> {
        let term = self.check_lead()?;
        let socket = self.socket(host)?;
        let answer = ask(&socket, &self.message(term, Action::Archive), RENEW)?;
        if answer.granted {
            Ok(())
        } else {
            Err(io::Error::other(answer.reason))
        }
    }

    pub fn may_archive(&self) -> bool {
        self.state.lock().unwrap().may_archive().is_ok()
    }

    pub fn socket(&self, host: &str) -> io::Result<PathBuf> {
        self.watch()
            .pool
            .socket(host, Kind::Copy)
            .ok_or_else(|| invalid(format!("{host} is not in the pool file")))
    }

    /// Make sure that the former holder of a seat does not believe to have it
    /// any more: either it knows, or its last promise has expired.
    pub fn check_released(&self) -> io::Result<()> {
        let state = self.state.lock().unwrap();
        let Some((slot, seat)) = state.config().and_then(|config| config.leaving.clone()) else {
            return Ok(());
        };
        drop(state);
        let kind = Kind::of(slot);
        let term = self.check_lead()?;
        let socket = self.watch().pool.socket(&seat.host, kind);
        if let Some(socket) = socket
            && let Ok(answer) = ask(&socket, &self.renew(term), RENEW)
            && answer.offer.is_some_and(|offer| offer.host == seat.host)
            && answer.copy.is_some_and(|copy| copy.disk != seat.id)
        {
            return Ok(());
        }
        let watch = self.watch();
        let track = watch.tracks.get(&(seat.host.clone(), kind));
        let last = track.map_or(watch.begun, |track| track.last.max(watch.begun));
        if last + LEASE > now() {
            return Err(io::Error::other(format!(
                "waiting for the last promise to {} to expire",
                seat.host
            )));
        }
        Ok(())
    }

    /// Whether the copy on this host answers and accepts the mandate.
    pub fn host_alive(&self, host: &str) -> bool {
        self.term().is_some()
            && self
                .watch()
                .tracks
                .get(&(host.to_string(), Kind::Copy))
                .is_some_and(|track| recent(Some(track.last)))
    }

    /// Contact all hosts of the pool while this copy is the primary.
    pub fn survey(self: &Arc<Self>) {
        let authority = Arc::clone(self);
        thread::spawn(move || {
            while !authority.stopped.load(Ordering::Relaxed) {
                if let Some(term) = authority.term() {
                    authority.survey_once(term);
                }
                thread::sleep(RENEW);
            }
        });
    }

    fn survey_once(&self, term: u64) {
        let state = self.state.lock().unwrap();
        let config = state.config().cloned();
        let settled = state.check_composition().is_ok();
        drop(state);
        let mut watch = self.watch();
        if watch.term != term {
            // Earlier observations have a gap of unknown length.
            watch.term = term;
            watch.begun = now();
            watch.tracks.clear();
        }
        watch.reload(config.as_ref());
        let own = watch.host.clone();
        let hosts: Vec<_> = watch.pool.hosts.clone();
        drop(watch);
        // Nobody else may act on a composition that can still be withdrawn.
        if !settled {
            return;
        }
        let message = self.renew(term);
        thread::scope(|scope| {
            for host in hosts.iter().filter(|host| host.name != own) {
                for kind in [Kind::Copy, Kind::Arbiter] {
                    let message = &message;
                    scope.spawn(move || {
                        let socket = host.path.join(kind.socket());
                        if let Ok(answer) = ask(&socket, message, RENEW)
                            && answer.report.is_some() == (kind == Kind::Arbiter)
                        {
                            self.watch().record(&host.name, kind, &answer);
                        }
                    });
                }
            }
        });
    }

    pub fn view(&self) -> Option<View> {
        self.watch.as_ref()?;
        let state = self.state.lock().unwrap();
        let config = state.config().cloned()?;
        let settled = state.check_composition().is_ok();
        let term = state.ballot.term;
        drop(state);
        let watch = self.watch();
        let time = now();
        // A new primary has not asked anybody in this term yet.
        let begun = if watch.term == term {
            watch.begun
        } else {
            time
        };
        let mut health = HealthReport::new();
        for host in &watch.pool.hosts {
            for kind in [Kind::Copy, Kind::Arbiter] {
                let key = (host.name.clone(), kind);
                let status = match watch.tracks.get(&key) {
                    Some(track) => Health {
                        alive: recent(Some(track.last)),
                        up: time.saturating_sub(track.since),
                        down: time.saturating_sub(track.last),
                        flaps: track.interrupted.len() as u32,
                        id: track.id,
                        head: track.head.clone(),
                        free: track.free,
                        problem: track.problem,
                    },
                    None => Health {
                        down: time.saturating_sub(begun),
                        ..Health::default()
                    },
                };
                health.insert(key, status);
            }
        }
        Some(View {
            config,
            settled,
            pool: watch.pool.clone(),
            health,
        })
    }

    /// Report the seats that nobody can take at the moment.
    pub fn set_notes(&self, notes: Vec<String>) {
        let mut watch = self.watch();
        if watch.notes != notes {
            for note in &notes {
                eprintln!("node: {note}");
            }
            watch.notes = notes;
        }
    }

    /// Give the other copy the chance to lead.
    pub fn hand_over(&self) {
        let mut state = self.state.lock().unwrap();
        state.lead = None;
        state.hold = now() + HANDOVER;
    }

    /// Another instance is about to use the directory.
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.lead = None;
        self.stopped.store(true, Ordering::Relaxed);
    }

    /// What an arbiter does at the moment, according to its own knowledge.
    pub fn arbiter_role(&self) -> &'static str {
        let state = self.state.lock().unwrap();
        if state.roster.new {
            if state.seated() { "joining" } else { "reserve" }
        } else if state.heard && state.ballot.primary.is_some() && state.expires > now() {
            "arbiter"
        } else {
            "waiting"
        }
    }

    /// The composition as this host knows it. The primary adds what it knows
    /// about the reserves.
    pub fn describe(&self) -> Vec<String> {
        let Some(view) = self.view() else {
            return vec!["composition: none".into()];
        };
        let leads = self.is_serving();
        let state = |host: &str, kind| {
            let health = &view.health.get(&(host.to_string(), kind));
            match health {
                _ if host == self.watch().host => "local",
                _ if !leads => "unknown",
                Some(health) if health.alive => "online",
                _ => "offline",
            }
        };
        let config = &view.config;
        let mut lines = vec![format!(
            "composition: term={} version={} confirmed={}",
            config.term,
            config.version,
            if !leads {
                "unknown"
            } else if view.settled {
                "yes"
            } else {
                "no"
            }
        )];
        for (slot, name) in ["a", "b", "arbiter"].iter().enumerate() {
            lines.push(match &config.seats[slot] {
                Some(seat) => format!(
                    "seat {name}: host={} state={} vote={}",
                    seat.host,
                    state(&seat.host, Kind::of(slot)),
                    if config.votes(slot) { "yes" } else { "no" }
                ),
                None => format!("seat {name}: vacant"),
            });
        }
        for host in &view.pool.hosts {
            let held = |seat: &Seat| seat.host == host.name;
            if !config.seats.iter().flatten().any(held) {
                lines.push(format!(
                    "reserve: host={} state={}",
                    host.name,
                    state(&host.name, Kind::Copy)
                ));
            }
        }
        for host in &config.drained {
            lines.push(format!("evacuated: host={host}"));
        }
        if leads {
            for note in &self.watch().notes {
                lines.push(format!("warning: {note}"));
            }
        }
        lines
    }
}
