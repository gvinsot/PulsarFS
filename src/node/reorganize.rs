//! The primary of a pool keeps two copies and an arbiter on suitable hosts.
//! Every step can be interrupted. The next primary finds the stored
//! composition, and continues or starts again from there.
use super::Node;
use crate::fs::{Reply, Request};
use crate::mandate::{RENEW, ask_all, failpoint};
use crate::pool::{ARBITER, Config, Seat, Situation, Step};
use crate::rebuild::Target;
use crate::service::{Prepared, prepare};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Time between two searches for a reserve that lacks changes.
const SEARCH: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct Progress {
    learner: Option<String>,
    // Only log a new problem.
    problem: String,
    retry_at: Option<Instant>,
    preload_at: Option<Instant>,
}

impl Node {
    pub(super) fn reorganize(&mut self) {
        let progress = &self.reorganization;
        if !self.authority.is_pooled() || progress.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let result = self.reorganize_once();
        let progress = &mut self.reorganization;
        progress.retry_at = None;
        let problem = result.err().map_or_else(String::new, |e| {
            progress.retry_at = Some(Instant::now() + RENEW);
            e.to_string()
        });
        if progress.problem != problem {
            if !problem.is_empty() {
                eprintln!("node: the composition does not change yet: {problem}");
            }
            progress.problem = problem;
        }
    }

    fn reorganize_once(&mut self) -> io::Result<()> {
        let Some(view) = self.authority.view() else {
            return Ok(());
        };
        if !view.settled {
            return if self.authority.push() {
                Ok(())
            } else {
                Err(io::Error::other("no majority has confirmed the last one"))
            };
        }
        let volume = &self.primary.volume;
        let end = volume.head()?.seq;
        let situation = Situation {
            config: &view.config,
            pool: &view.pool,
            health: &view.health,
            own: self.authority.name(),
            synced: self.is_synced(),
            bytes: volume.bytes(),
            learner: self.reorganization.learner.as_deref(),
        };
        let lag = |head: &_| volume.check_prefix(head).ok().map(|()| end - head.seq);
        let (step, missing) = situation.plan(lag);
        self.authority.set_notes(missing);
        match step {
            None => {
                let due = self
                    .reorganization
                    .preload_at
                    .is_none_or(|at| at <= Instant::now());
                if let Some(interval) = view.pool.preload.filter(|_| due && situation.synced) {
                    let Some((host, id)) = situation.spare(lag) else {
                        self.reorganization.learner = None;
                        self.reorganization.preload_at = Some(Instant::now() + SEARCH);
                        return Ok(());
                    };
                    if self.prepare(&host, id)? {
                        eprintln!("node: the reserve {host} has all current changes");
                        self.reorganization.learner = None;
                        self.reorganization.preload_at = Some(Instant::now() + interval);
                    }
                    return Ok(());
                }
                // The former holder may have returned during the preparation.
                self.reorganization.learner = None;
                Ok(())
            }
            Some(Step::Finish(slot)) => self.finish(&view.config, slot),
            Some(Step::Seat(slot, host)) => {
                let kind = crate::pool::Kind::of(slot);
                let id = view.health[&(host.clone(), kind)].id;
                self.seat(
                    &view.config,
                    slot,
                    Seat {
                        host,
                        id,
                        votes: false,
                    },
                )
            }
            Some(Step::Resign) => {
                let Some(term) = self.authority.term() else {
                    return Ok(());
                };
                eprintln!("node: this host is being evacuated, the other copy takes over");
                self.authority.hand_over();
                let voters = self.authority.voters();
                ask_all(&voters, &self.authority.resign(term), RENEW);
                Ok(())
            }
        }
    }

    fn is_synced(&self) -> bool {
        self.authority.is_synced()
            && self.authority.peer_alive()
            && self.primary.volume.has_confirmed_head()
    }

    /// Complete the copy on this host as far as possible without a delay for
    /// the clients. Return whether nothing is missing.
    fn prepare(&mut self, host: &str, id: u128) -> io::Result<bool> {
        if self.reorganization.learner.as_deref() != Some(host) {
            eprintln!("node: {host} is being prepared as a copy");
            self.reorganization.learner = Some(host.into());
            self.authority.restart_preparation();
        }
        let target = Target {
            authority: Arc::clone(&self.authority),
            host: Some(host.into()),
        };
        let result = prepare(&self.primary.volume, &target, id);
        match result {
            Ok(Prepared::Complete) => Ok(true),
            Ok(Prepared::Busy) => Ok(false),
            Ok(Prepared::Foreign(reason)) => {
                eprintln!("node: {host} puts its old copy aside: {reason}");
                self.authority.archive(host)?;
                Ok(false)
            }
            Err(e) => Err(io::Error::other(format!("cannot prepare {host}: {e}"))),
        }
    }

    /// Replace the holder of a seat. The new one has no vote yet, so the two
    /// others must agree, and both of them know that the former one is out.
    fn seat(&mut self, config: &Config, slot: usize, seat: Seat) -> io::Result<()> {
        if slot != ARBITER && !self.prepare(&seat.host, seat.id)? {
            return Ok(());
        }
        eprintln!("node: {} gets seat {slot}", seat.host);
        let settled = self.authority.propose(|config| {
            // A former holder that never had a vote cannot believe anything.
            if let Some(old) = config.seats[slot].take().filter(|old| old.votes) {
                config.leaving = Some((slot, old));
            }
            config.seats[slot] = Some(seat);
        })?;
        if !settled {
            // The other voter has just disappeared. Without its agreement,
            // only this node knows the change, so it can still take it back.
            self.authority.withdraw(config.seats.clone())?;
            return Err(io::Error::other("the other voter did not agree"));
        }
        failpoint("agreed");
        match self.authority.view() {
            Some(view) => self.finish(&view.config, slot),
            None => Ok(()),
        }
    }

    /// Give the new holder its vote, once it has all confirmed changes and
    /// the former one has given up the role.
    fn finish(&mut self, config: &Config, slot: usize) -> io::Result<()> {
        let Some(seat) = config.seats[slot].clone() else {
            return Ok(());
        };
        self.authority.check_released()?;
        if slot != ARBITER {
            if !self.prepare(&seat.host, seat.id)? {
                return Ok(());
            }
        } else {
            let head = self.primary.volume.confirmed();
            let complete = self.authority.is_solo() || self.is_synced();
            let Some(head) = head.filter(|_| complete) else {
                return Err(io::Error::other("both copies must be equal first"));
            };
            self.authority.send_seed(head)?;
        }
        failpoint("seating");
        self.authority.propose(|config| {
            if let Some(seat) = &mut config.seats[slot] {
                seat.votes = true;
            }
            config.leaving = None;
        })?;
        failpoint("seated");
        eprintln!("node: {} has a vote in seat {slot}", seat.host);
        self.reorganization.learner = None;
        if slot != ARBITER {
            let _ = self.primary.request(Request::Sync);
        }
        Ok(())
    }

    /// Change the settings of the pool.
    pub(super) fn agree(&mut self, change: impl FnOnce(&mut Config)) -> io::Result<Reply> {
        match self.authority.propose(change) {
            Ok(true) => Ok(Reply::Done),
            // The change can still take effect later. It is safe to repeat.
            _ => Err(io::Error::from_raw_os_error(libc::EIO)),
        }
    }

    pub(super) fn evacuate(&mut self, host: String, on: bool) -> io::Result<Reply> {
        let view = self
            .authority
            .view()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EOPNOTSUPP))?;
        if on && view.pool.host(&host).is_none() {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        self.agree(|config| {
            if on {
                config.drained.insert(host);
            } else {
                config.drained.remove(&host);
            }
        })
    }
}
