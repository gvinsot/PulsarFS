//! Which hosts of a pool hold the two copies and the arbiter.
//!
//! The *composition* names the holder of each seat. Only an elected primary
//! changes it, and every voter stores it with its vote. The rules follow
//! logless reconfiguration, as published for MongoDB (Schultz, Dardik and
//! Tripakis, 2021):
//!
//! - Compositions are ordered by term, then version. A voter refuses a
//!   candidate with an older one than its own, and adopts a newer one.
//! - The primary only proposes the next one after a majority of the voters of
//!   the current one has stored it.
//! - Any majority of the old voters shares a member with any majority of the
//!   new ones. To exchange a holder, the new one first gets the seat without a
//!   vote. Then both remaining voters must agree. Its vote comes last, once
//!   it has everything that was confirmed.
//!
//! So hosts outside the composition can never form a majority, however many
//! there are. A holder is named by a random identifier, not only by its host.
//! An emptied directory or a former holder therefore has no rights.
use crate::journal::Head;
use crate::mandate::{Allowance, Id};
use crate::rpc::invalid;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Seat of the arbiter. The copies have the seats 0 and 1.
pub const ARBITER: usize = 2;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seat {
    pub host: String,
    pub id: u128,
    /// A new holder has no vote and confirms nothing.
    pub votes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Chosen once, by the command that forms the pool.
    pub pool: u128,
    pub term: u64,
    pub version: u64,
    pub seats: [Option<Seat>; 3],
    /// The former holder, until it knows or can no longer believe that it
    /// still has the seat.
    pub leaving: Option<(usize, Seat)>,
    pub allowance: Option<Allowance>,
    /// Hosts that the operator evacuates.
    pub drained: BTreeSet<String>,
}

impl Config {
    pub fn order(&self) -> (u64, u64) {
        (self.term, self.version)
    }

    /// The seat of a holder, and whether it votes.
    pub fn find(&self, id: u128) -> Option<(usize, bool)> {
        let holds = |seat: &Option<Seat>| seat.as_ref().is_some_and(|seat| seat.id == id);
        let slot = self.seats.iter().position(holds)?;
        Some((slot, self.votes(slot)))
    }

    /// Whether the holder of a seat votes. The votes stand for hosts that fail
    /// independently, so an arbiter never counts next to a copy on its host.
    pub fn votes(&self, slot: usize) -> bool {
        let voter = |slot: usize| self.seats[slot].as_ref().filter(|seat| seat.votes);
        voter(slot).is_some_and(|seat| {
            slot != ARBITER
                || (0..ARBITER).all(|copy| voter(copy).is_none_or(|other| other.host != seat.host))
        })
    }

    /// Give the vote to the new holder of a seat. If the arbiter becomes a
    /// copy, its host gives up the other seat in the same change. The primary
    /// is in every majority before and after, because there are two voters.
    pub fn admit(&mut self, slot: usize) {
        self.leaving = None;
        let Some(seat) = &mut self.seats[slot] else {
            return;
        };
        seat.votes = true;
        let host = seat.host.clone();
        if slot != ARBITER {
            self.leaving = self.seats[ARBITER]
                .take_if(|arbiter| arbiter.host == host)
                .map(|arbiter| (ARBITER, arbiter));
        }
    }

    pub fn voters(&self) -> usize {
        (0..3).filter(|&slot| self.votes(slot)).count()
    }
}

/// The two services that every host runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Copy,
    Arbiter,
}

impl Kind {
    pub fn of(slot: usize) -> Self {
        if slot == ARBITER {
            Kind::Arbiter
        } else {
            Kind::Copy
        }
    }

    pub fn socket(self) -> &'static str {
        match self {
            Kind::Copy => "peer.sock",
            Kind::Arbiter => "witness.sock",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub name: String,
    pub domain: String,
    data: bool,
    arbiter: bool,
    /// Directory with the sockets of this host, as seen from the local one.
    pub path: PathBuf,
    /// Free space that this host needs before it gets a copy.
    free: u64,
}

impl Host {
    /// Whether the operator allows this host to run such a service with a seat.
    pub fn may_hold(&self, kind: Kind) -> bool {
        match kind {
            Kind::Copy => self.data,
            Kind::Arbiter => self.arbiter,
        }
    }
}

/// The hosts that the operator authorizes to hold a seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    pub hosts: Vec<Host>,
    /// Silence after which a holder is replaced.
    pub lost: Duration,
    /// Time without an interruption before a host can get a seat.
    pub stable: Duration,
    /// Free space that a new copy needs in addition to the files.
    pub reserve: u64,
    /// How often the best reserve receives the latest changes in advance.
    pub preload: Option<Duration>,
}

/// What one host answers about the composition and its own part in it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Roles {
    pub config: Option<Config>,
    /// For the operator.
    pub lines: Vec<String>,
    pub copy: String,
    pub arbiter: String,
}

impl Pool {
    pub fn load(file: &Path) -> io::Result<Self> {
        let base = std::path::absolute(file)?;
        let base = base.parent().ok_or_else(|| invalid("no parent"))?;
        Self::parse(&fs::read_to_string(file)?, base)
    }

    pub fn parse(text: &str, base: &Path) -> io::Result<Self> {
        let mut pool = Self {
            hosts: Vec::new(),
            lost: Duration::from_secs(30),
            stable: Duration::from_secs(10),
            reserve: 64 << 20,
            preload: None,
        };
        for (index, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or_default();
            let fields: Vec<_> = line.split_whitespace().collect();
            let wrong = |reason: &str| invalid(format!("pool file, line {}: {reason}", index + 1));
            match fields[..] {
                [] => (),
                ["set", "reserve", value] => pool.reserve = crate::service::size(value)?,
                ["set", name, value] => {
                    let time = Duration::from_secs(crate::service::duration(value)?);
                    match name {
                        // A holder can keep its last promise for 5 seconds.
                        "lost" if time < Duration::from_secs(5) => {
                            return Err(wrong("`lost` must be at least 5 seconds"));
                        }
                        "lost" => pool.lost = time,
                        "stable" => pool.stable = time,
                        "preload" => pool.preload = Some(time),
                        _ => {
                            return Err(wrong("expected `lost`, `stable`, `reserve` or `preload`"));
                        }
                    }
                }
                [name, domain, roles, path] | [name, domain, roles, path, _] => {
                    let valid = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
                    if name.len() > 255 || !name.bytes().all(valid) || !domain.bytes().all(valid) {
                        return Err(wrong("invalid host or domain"));
                    }
                    let path = base.join(path);
                    if pool.hosts.iter().any(|h| h.name == name || h.path == path) {
                        return Err(wrong("this host or path is already in the list"));
                    }
                    let (data, arbiter) = match roles {
                        "data" => (true, false),
                        "arbiter" => (false, true),
                        "data,arbiter" | "arbiter,data" => (true, true),
                        _ => return Err(wrong("expected `data`, `arbiter` or `data,arbiter`")),
                    };
                    pool.hosts.push(Host {
                        name: name.into(),
                        domain: domain.into(),
                        data,
                        arbiter,
                        path,
                        free: fields
                            .get(4)
                            .map_or(Ok(0), |free| crate::service::size(free))?,
                    });
                }
                _ => return Err(wrong("expected HOST DOMAIN ROLES PATH [FREE]")),
            }
        }
        Ok(pool)
    }

    pub fn host(&self, name: &str) -> Option<&Host> {
        self.hosts.iter().find(|host| host.name == name)
    }

    pub fn socket(&self, name: &str, kind: Kind) -> Option<PathBuf> {
        Some(self.host(name)?.path.join(kind.socket()))
    }
}

/// What the primary knows about one service of a host.
#[derive(Debug, Clone, Default)]
pub struct Health {
    pub alive: bool,
    /// Time since the last interruption, or since the last answer.
    pub up: Duration,
    pub down: Duration,
    /// Recent interruptions.
    pub flaps: u32,
    pub id: u128,
    pub head: Option<Head>,
    pub free: u64,
    /// The last transfer to this copy failed there, for example on a full disk.
    pub problem: bool,
}

impl Health {
    /// Each recent interruption doubles the time that a host has to prove
    /// itself, so that an unreliable one does not come and go.
    fn is_stable(&self, pool: &Pool) -> bool {
        self.alive && self.up >= pool.stable * (1 << self.flaps.min(6))
    }
}

pub type Report = HashMap<(String, Kind), Health>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Give the vote to the new holder of this seat.
    Finish(usize),
    /// Prepare this host, then give it the seat.
    Seat(usize, String),
    /// Let the other copy lead, so that it can replace this one.
    Resign,
}

pub struct Situation<'a> {
    pub config: &'a Config,
    pub pool: &'a Pool,
    pub health: &'a Report,
    /// Seat of the primary, which takes the decision.
    pub own: Id,
    /// Both copies are equal and online.
    pub synced: bool,
    /// Size of the files.
    pub bytes: u64,
    /// The copy that is being prepared. Changing it would waste the transfer.
    pub learner: Option<&'a str>,
}

impl Situation<'_> {
    fn health(&self, host: &str, slot: usize) -> Option<&Health> {
        self.health.get(&(host.to_string(), Kind::of(slot)))
    }

    /// Whether the host of a seat answers, and still with the storage that
    /// holds it.
    fn answers(&self, slot: usize) -> bool {
        self.config.seats[slot].as_ref().is_some_and(|seat| {
            let health = self.health(&seat.host, slot);
            health.is_some_and(|h| h.alive && h.id == seat.id)
        })
    }

    /// Whether the holder of a seat votes and answers.
    fn works(&self, slot: usize) -> bool {
        self.config.votes(slot) && self.answers(slot)
    }

    fn holds(&self, slot: usize, host: &str) -> bool {
        let seat = self.config.seats[slot].as_ref();
        seat.is_some_and(|seat| seat.host == host)
    }

    /// Why this seat needs another holder.
    fn problem(&self, slot: usize) -> Option<String> {
        let Some(seat) = &self.config.seats[slot] else {
            return Some("nobody holds it".into());
        };
        let host = &seat.host;
        if self.config.drained.contains(host) {
            return Some(format!("{host} is being evacuated"));
        }
        if slot == ARBITER && (0..ARBITER).any(|copy| self.holds(copy, host)) {
            return Some(format!("{host} also holds a copy"));
        }
        if slot == self.own as usize {
            return None;
        }
        let health = self.health(host, slot);
        if health.is_none_or(|h| h.down >= self.pool.lost) {
            return Some(format!("{host} does not answer"));
        }
        // Waiting for this host would be useless, whatever it has now.
        if health.is_some_and(|h| h.alive && h.id != seat.id) {
            return Some(format!("{host} no longer has its storage"));
        }
        None
    }

    /// Holders of the other seats in the same failure domain.
    fn conflicts(&self, slot: usize, host: &Host) -> usize {
        let others = (0..3).filter(|&other| other != slot);
        let holders = others.filter_map(|other| self.config.seats[other].as_ref());
        holders
            .filter(|seat| seat.host != host.name)
            .filter_map(|seat| self.pool.host(&seat.host))
            .filter(|other| other.domain == host.domain)
            .count()
    }

    /// Hosts that answer and could hold this seat instead of the current
    /// holder, including those that have not been stable for long enough.
    fn suitable(&self, slot: usize) -> impl Iterator<Item = (&Host, &Health)> {
        let hosts = self.pool.hosts.iter().filter(move |host| {
            let copy = (0..ARBITER).any(|copy| copy != slot && self.holds(copy, &host.name));
            host.may_hold(Kind::of(slot)) && !copy && !self.config.drained.contains(&host.name)
        });
        hosts
            .filter_map(move |host| Some((host, self.health(&host.name, slot)?)))
            .filter(|(_, health)| health.alive && self.config.find(health.id).is_none())
    }

    fn eligible(&self, slot: usize) -> Vec<(&Host, &Health)> {
        self.suitable(slot)
            .filter(|(_, health)| health.is_stable(self.pool))
            .collect()
    }

    fn unstable(&self, slot: usize) -> String {
        self.suitable(slot)
            .filter(|(_, health)| !health.is_stable(self.pool))
            .map(|(host, _)| format!(", {} must be stable for longer", host.name))
            .collect()
    }

    fn arbiter(&self, besides: Option<&str>) -> Option<String> {
        let mut hosts = self.eligible(ARBITER);
        hosts.retain(|(host, _)| {
            Some(host.name.as_str()) != besides
                && !(0..ARBITER).any(|copy| self.holds(copy, &host.name))
        });
        // Keep the hosts that can hold a copy for that purpose.
        let best = hosts
            .into_iter()
            .min_by_key(|(host, health)| (self.conflicts(ARBITER, host), health.flaps, host.data))?
            .0;
        Some(best.name.clone())
    }

    /// Return a host for this copy, or why each reserve is not suitable.
    fn copy(&self, slot: usize, lag: impl Fn(&Head) -> Option<u64>) -> Result<String, String> {
        let mut hosts = Vec::new();
        let mut refused = self.unstable(slot);
        for (host, health) in self.eligible(slot) {
            let Some(head) = &health.head else {
                continue;
            };
            let lag = lag(head);
            // An existing copy already has the space for most of the files.
            let present = head.seq != 0 && lag.is_some();
            let needed = if present { 0 } else { 2 * self.bytes } + self.pool.reserve;
            let needed = needed.max(host.free);
            let arbiter = self.holds(ARBITER, &host.name);
            // The arbiter can only become a copy if another host replaces it.
            if health.free < needed {
                refused += &format!(", {} needs {needed} bytes of free space", host.name);
                continue;
            }
            if arbiter && self.arbiter(Some(&host.name)).is_none() {
                refused += &format!(", {} is the only possible arbiter", host.name);
                continue;
            }
            let key = (
                health.problem,
                self.conflicts(slot, host),
                arbiter,
                health.flaps,
                lag.unwrap_or(u64::MAX),
                u64::MAX - health.free,
            );
            hosts.push((key, &host.name));
        }
        let current = hosts
            .iter()
            .find(|(key, host)| !key.0 && self.learner == Some(host));
        let best = current.or_else(|| hosts.iter().min());
        best.map(|(_, host)| host.to_string())
            .ok_or_else(|| format!("no candidate{refused}"))
    }

    /// The reserve that would replace a lost copy, if it lacks something.
    pub fn spare(&self, lag: impl Fn(&Head) -> Option<u64>) -> Option<(String, u128)> {
        let slot = 1 - self.own as usize;
        let host = self.copy(slot, &lag).ok()?;
        let health = self.health(&host, slot)?;
        let current = health.head.as_ref().and_then(&lag) == Some(0);
        (!current && !self.holds(ARBITER, &host)).then_some((host, health.id))
    }

    /// Choose the next step, and describe the seats that have no suitable
    /// candidate. `lag` counts the changes that a copy lacks, if it belongs to
    /// the same history.
    pub fn plan(&self, lag: impl Fn(&Head) -> Option<u64>) -> (Option<Step>, Vec<String>) {
        let own = self.own as usize;
        let peer = 1 - own;
        for slot in [ARBITER, peer] {
            if let Some(seat) = &self.config.seats[slot]
                && !seat.votes
                && !self.config.drained.contains(&seat.host)
                && self.answers(slot)
            {
                return (Some(Step::Finish(slot)), Vec::new());
            }
        }
        let mut missing = Vec::new();
        let mut step = None;
        // Both other voters must agree to a change. A new arbiter needs no
        // files, so it comes first.
        if let Some(problem) = self.problem(ARBITER) {
            let ready = self.config.voters() == 1 || self.works(peer) && self.synced;
            match self.arbiter(None) {
                Some(host) if ready => step = Some(Step::Seat(ARBITER, host)),
                Some(_) => (),
                None => {
                    let refused = self.unstable(ARBITER);
                    missing.push(format!("arbiter missing: {problem}, no candidate{refused}"));
                }
            }
        }
        if let Some(problem) = self.problem(peer) {
            match self.copy(peer, &lag) {
                Ok(host) if self.works(ARBITER) => {
                    step = step.or(Some(Step::Seat(peer, host)));
                }
                Ok(_) => (),
                Err(reason) => missing.push(format!("copy missing: {problem}, {reason}")),
            }
        } else if let Some(problem) = self.problem(own) {
            match self.copy(own, &lag) {
                Ok(_) if self.synced && self.works(peer) && self.works(ARBITER) => {
                    step = step.or(Some(Step::Resign));
                }
                Ok(_) => (),
                Err(reason) => missing.push(format!("copy missing: {problem}, {reason}")),
            }
        }
        (step, missing)
    }
}
