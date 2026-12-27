//! Advisory locks live in the replicated state machine. A mount's random
//! session ID scopes the opaque kernel owner IDs, even across reboots.
//! Never expire a grant on a timeout or transport disconnect.
use crate::fs::{Reply, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const EOF: u64 = i64::MAX as u64;
const MAX_LOCKS: usize = 16384;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct Owner {
    pub ino: u64,
    pub flock: bool,
    pub kernel: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Lock {
    pub owner: Owner,
    pub start: u64,
    pub end: u64, // inclusive, including EOF
    pub write: bool,
    pub pid: u32,
}

impl Lock {
    pub fn whole(owner: Owner) -> Self {
        Self {
            owner,
            start: 0,
            end: EOF,
            write: false,
            pid: 0,
        }
    }

    fn valid(self) -> bool {
        self.start <= self.end
            && self.end <= EOF
            && (!self.owner.flock || (self.start == 0 && self.end == EOF))
    }

    fn overlaps(self, other: Self) -> bool {
        self.owner.ino == other.owner.ino
            && self.owner.flock == other.owner.flock
            && self.start <= other.end
            && other.start <= self.end
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Table {
    // Last applied mutation per mount. Reject delayed requests from a broken
    // tunnel once a later mutation (especially a close) has taken effect.
    sessions: BTreeMap<u128, u64>,
    held: Arc<Vec<(u128, Lock)>>,
}

impl Table {
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    pub fn open(&mut self, id: u128) -> Result<Reply> {
        if id == 0 || self.sessions.contains_key(&id) {
            return Err(libc::EINVAL);
        }
        if self.sessions.len() >= MAX_LOCKS {
            return Err(libc::ENOLCK);
        }
        self.sessions.insert(id, 0);
        Ok(Reply::Session(id))
    }

    pub fn close(&mut self, id: u128) -> Result<Reply> {
        self.sessions.remove(&id).ok_or(libc::ESTALE)?;
        Arc::make_mut(&mut self.held).retain(|(session, _)| *session != id);
        Ok(Reply::Done)
    }

    // Purged inode numbers are never reused. This also handles a delayed
    // FUSE release arriving after the last open reference was dropped.
    pub fn purge(&mut self, inodes: &BTreeSet<u64>) {
        Arc::make_mut(&mut self.held).retain(|(_, lock)| !inodes.contains(&lock.owner.ino));
    }

    pub fn conflict(&self, id: u128, lock: Lock) -> Result<Option<Lock>> {
        if !lock.valid() {
            return Err(libc::EINVAL);
        }
        if !self.sessions.contains_key(&id) {
            return Err(libc::ESTALE);
        }
        Ok(self
            .held
            .iter()
            .filter_map(|&(session, other)| {
                (other.overlaps(lock)
                    && (other.write || lock.write)
                    && (session != id || other.owner != lock.owner))
                    .then_some(other)
            })
            .min_by_key(|l| l.start))
    }

    pub fn set(&mut self, id: u128, serial: u64, mut lock: Lock, unlock: bool) -> Result<Reply> {
        let conflict = self.conflict(id, lock)?;
        if serial <= self.sessions[&id] {
            return Err(libc::ESTALE);
        }
        if !unlock && conflict.is_some() {
            return Err(libc::EAGAIN);
        }

        // POSIX replacement only touches this owner's specified bytes. Keep
        // both ends of a split and coalesce touching runs of the same type.
        let mut next = Vec::with_capacity(self.held.len() + 2);
        for &(session, old) in self.held.iter() {
            if session != id || old.owner != lock.owner {
                next.push((session, old));
            } else if !unlock
                && old.write == lock.write
                && old.start <= lock.end + 1
                && lock.start <= old.end + 1
            {
                lock.start = lock.start.min(old.start);
                lock.end = lock.end.max(old.end);
            } else if !lock.overlaps(old) {
                next.push((id, old));
            } else {
                if old.start < lock.start {
                    next.push((
                        id,
                        Lock {
                            end: lock.start - 1,
                            ..old
                        },
                    ));
                }
                if old.end > lock.end {
                    next.push((
                        id,
                        Lock {
                            start: lock.end + 1,
                            ..old
                        },
                    ));
                }
            }
        }
        if !unlock {
            next.push((id, lock));
        }
        if next.len() > MAX_LOCKS {
            return Err(libc::ENOLCK);
        }
        self.held = next.into();
        self.sessions.insert(id, serial);
        Ok(Reply::Done)
    }

    pub fn valid(&self, file: impl Fn(u64) -> bool) -> bool {
        if self.sessions.len() > MAX_LOCKS
            || self.sessions.contains_key(&0)
            || self.held.len() > MAX_LOCKS
        {
            return false;
        }
        // Sweep by start, tracking the farthest occupied and exclusive
        // endpoints per file and the last endpoint for each owner.
        let mut sorted = self.held.as_ref().clone();
        sorted.sort_unstable_by_key(|(_, l)| l.start);
        let mut ends = BTreeMap::new();
        let mut owners = BTreeMap::new();
        for (id, l) in sorted {
            if !l.valid()
                || !file(l.owner.ino)
                || !self.sessions.contains_key(&id)
                || owners
                    .insert((id, l.owner), l.end)
                    .is_some_and(|end| end >= l.start)
            {
                return false;
            }
            let (any, exclusive) = ends.entry((l.owner.ino, l.owner.flock)).or_insert((0, 0));
            if l.start < *exclusive || (l.write && l.start < *any) {
                return false;
            }
            *any = (*any).max(l.end + 1);
            if l.write {
                *exclusive = l.end + 1;
            }
        }
        true
    }
}
