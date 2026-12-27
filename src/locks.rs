//! Advisory locks live in the replicated state machine. A mount's random
//! session ID scopes the opaque kernel owner IDs, even across reboots.
//! Never expire a grant on a timeout or transport disconnect.
//!
//! Every request of a mount with a session names it, and the primary refuses
//! unknown sessions. Removing a session here therefore excludes its mount
//! from the volume, on every later primary too, in the same change that frees
//! its locks.
use crate::fs::{Reply, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const EOF: u64 = i64::MAX as u64;
const MAX_LOCKS: usize = 16384;
const MAX_NODES: usize = 1024;
// A full list must fit in one journal record.
pub const MAX_MOUNTS: usize = 4096;
pub const MAX_ID: usize = 255;

/// Containers of one Docker node: volume directory and Docker's mount ID.
pub type Mounts = BTreeSet<(u64, String)>;

/// A Docker node. It outlasts its session: containers may still use their
/// volumes while the driver restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub session: u128,
    pub name: String,
    pub mounts: Mounts,
}

/// One line of `pulsarfs sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub session: u128,
    /// False for a node whose driver has stopped.
    pub open: bool,
    pub node: Option<(u128, String)>,
    pub locks: u64,
    pub mounts: u64,
    /// Seconds since the last request to the current primary.
    pub silent: Option<u64>,
    /// The current primary knows all volumes that the node uses.
    pub verified: bool,
}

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

impl std::fmt::Display for Info {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = |id: Option<u128>| id.map_or("none".into(), |id| format!("{id:032x}"));
        write!(
            f,
            "session={} node={} host={:?} locks={} mounts={} last_seen={} verified={}",
            id(self.open.then_some(self.session)),
            id(self.node.as_ref().map(|n| n.0)),
            self.node.as_ref().map_or("", |n| &n.1),
            self.locks,
            self.mounts,
            self.silent.map_or("unknown".into(), |s| format!("{s}s")),
            match (&self.node, self.verified) {
                (None, _) => "-",
                (_, true) => "yes",
                (_, false) => "no",
            }
        )
    }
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
    // Checkpoints store this separately, only if it is not empty.
    #[serde(skip)]
    pub nodes: Arc<BTreeMap<u128, Node>>,
}

impl Table {
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty() && self.nodes.is_empty()
    }

    pub fn contains(&self, id: u128) -> bool {
        self.sessions.contains_key(&id)
    }

    /// Exclude a mount, or a Docker node with all its volume references.
    pub fn fence(&mut self, id: u128) -> Result<Reply> {
        let node = self
            .nodes
            .iter()
            .find(|(node, n)| **node == id || n.session == id)
            .map(|(&node, n)| (node, n.session));
        let session = node.map_or(id, |(_, session)| session);
        if node.is_none() && !self.contains(id) {
            return Err(libc::ENOENT);
        }
        if let Some((node, _)) = node {
            Arc::make_mut(&mut self.nodes).remove(&node);
        }
        if self.contains(session) {
            self.close(session)?;
        }
        Ok(Reply::Done)
    }

    /// Bind a Docker node to its new session, and exclude the previous one.
    /// `previous` keeps a delayed duplicate from undoing a later restart.
    pub fn enroll(
        &mut self,
        node: u128,
        previous: Option<u128>,
        session: u128,
        name: String,
    ) -> Result<Reply> {
        let current = self.nodes.get(&node).map(|n| n.session);
        if !self.contains(session) {
            return Err(libc::ESTALE);
        }
        if current == Some(session) {
            return Ok(Reply::Done);
        }
        if current != previous {
            return Err(libc::ESTALE);
        }
        if node == 0
            || node == session
            || name.len() > MAX_ID
            || self.nodes.values().any(|n| n.session == session)
        {
            return Err(libc::EINVAL);
        }
        if current.is_none() && self.nodes.len() >= MAX_NODES {
            return Err(libc::ENOSPC);
        }
        if let Some(old) = current.filter(|&old| self.contains(old)) {
            self.close(old)?;
        }
        let nodes = Arc::make_mut(&mut self.nodes);
        let mounts = nodes.remove(&node).map(|n| n.mounts).unwrap_or_default();
        let entry = Node {
            session,
            name,
            mounts,
        };
        nodes.insert(node, entry);
        Ok(Reply::Done)
    }

    /// Replace the complete list of a node.
    pub fn set_mounts(&mut self, node: u128, mounts: Mounts) -> Result<Reply> {
        if mounts.len() > MAX_MOUNTS || mounts.iter().any(|(_, id)| id.len() > MAX_ID) {
            return Err(libc::ENOSPC);
        }
        let nodes = Arc::make_mut(&mut self.nodes);
        nodes.get_mut(&node).ok_or(libc::ESTALE)?.mounts = mounts;
        Ok(Reply::Done)
    }

    /// Forget a node that stops without any container.
    pub fn leave(&mut self, node: u128, session: u128) -> Result<Reply> {
        match self.nodes.get(&node) {
            Some(n) if n.session != session => Err(libc::ESTALE),
            Some(n) if !n.mounts.is_empty() => Err(libc::EBUSY),
            None => Err(libc::ESTALE),
            Some(_) => {
                Arc::make_mut(&mut self.nodes).remove(&node);
                Ok(Reply::Done)
            }
        }
    }

    pub fn node_of(&self, session: u128) -> Option<(u128, &Node)> {
        self.nodes
            .iter()
            .find(|(_, n)| n.session == session)
            .map(|(&id, n)| (id, n))
    }

    /// Whether a container on any node uses this volume directory.
    pub fn mounted(&self, ino: u64) -> bool {
        self.nodes
            .values()
            .any(|n| n.mounts.iter().any(|(used, _)| *used == ino))
    }

    /// All sessions, or only the nodes that use one volume.
    pub fn list(&self, volume: Option<u64>) -> Vec<Info> {
        let mut locks = BTreeMap::<u128, u64>::new();
        for (id, _) in self.held.iter() {
            *locks.entry(*id).or_default() += 1;
        }
        let nodes: BTreeMap<_, _> = self
            .nodes
            .iter()
            .map(|(id, n)| (n.session, (id, n)))
            .collect();
        let stopped = nodes.keys().filter(|id| !self.contains(**id));
        self.sessions
            .keys()
            .chain(stopped)
            .map(|id| {
                let node = nodes.get(id);
                let used = |ino: &u64| volume.is_none_or(|v| v == *ino);
                Info {
                    session: *id,
                    open: self.contains(*id),
                    node: node.map(|(node, n)| (**node, n.name.clone())),
                    locks: locks.get(id).copied().unwrap_or_default(),
                    mounts: node.map_or(0, |(_, n)| {
                        n.mounts.iter().filter(|(ino, _)| used(ino)).count() as u64
                    }),
                    silent: None,
                    verified: false,
                }
            })
            .filter(|info| volume.is_none() || info.mounts != 0)
            .collect()
    }

    pub fn valid_nodes(&self, directory: impl Fn(u64) -> bool) -> bool {
        let sessions: BTreeSet<_> = self.nodes.values().map(|n| n.session).collect();
        self.nodes.len() <= MAX_NODES
            && sessions.len() == self.nodes.len()
            && !self.nodes.contains_key(&0)
            && self.nodes.values().all(|n| {
                n.name.len() <= MAX_ID
                    && n.mounts.len() <= MAX_MOUNTS
                    && n.mounts
                        .iter()
                        .all(|(ino, id)| id.len() <= MAX_ID && directory(*ino))
            })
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
