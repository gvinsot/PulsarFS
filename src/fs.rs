//! Deterministic inode state machine shared by both volumes and journal replay.
mod blocks;
mod path;
mod shared;
mod store;
mod undo;
mod volume;

use crate::lease::{Action, Token};
use crate::locks::{Info, Lock, Mounts, Table};
use crate::mandate::{Allowance, Id, Status};
use crate::rpc::{encode, invalid, read_value};
pub use blocks::BLOCK_SIZE;
use blocks::{Blocks, Saved};
use serde::{Deserialize, Serialize};
pub use shared::Positioned;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::ops::Bound;
use std::os::unix::fs::MetadataExt;
use store::Operation;
pub use store::Store;
use undo::Undo;
use volume::Domain;
pub use volume::{Limits, MAX_VOLUMES};

pub const ROOT: u64 = 1;
pub const MAX_IO: usize = 1024 * 1024;
// Defaults for new volumes. The root volume of an existing journal must also
// start with these values, because its records were accepted under them.
pub const CAPACITY: u64 = 64 * 1024 * 1024;
pub const INODES: u64 = 4096;
// Minimum allowance in addition to one name per inode.
pub const EXTRA_LINKS: u64 = 2048;
// Approximate encoded size of one directory page. It must leave room for one
// more entry in an RPC frame and keep the primary responsive between pages.
const PAGE: usize = 256 * 1024;
/// Directory in the root that holds the Docker volumes.
pub const NAMESPACE: &str = ".pulsarfs-docker";
const SETGID: u16 = libc::S_ISGID as u16;
/// Permission bits, including set-user-ID, set-group-ID and sticky.
pub const MODE: u16 = 0o7777;
pub type Result<T> = std::result::Result<T, i32>;

/// Numeric owner of an inode, identical on every node.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ids {
    pub uid: u32,
    pub gid: u32,
}

impl Ids {
    /// Linux reserves the highest value for "no change".
    pub fn valid(self) -> bool {
        self.uid != u32::MAX && self.gid != u32::MAX
    }

    /// The owner of the current process. A mount shows it for inodes without
    /// a recorded owner.
    pub fn current() -> io::Result<Self> {
        let process = std::fs::metadata("/proc/self")?;
        Ok(Self {
            uid: process.uid(),
            gid: process.gid(),
        })
    }
}

/// The kind of an inode to create with an owner.
#[derive(Debug, Serialize, Deserialize)]
pub enum New {
    File,
    Directory,
    Symlink(Vec<u8>),
    Volume(Limits),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub parent: u64,
    pub name: Vec<u8>,
}

fn check_name(name: &[u8]) -> Result<()> {
    if name.len() > 255 {
        return Err(libc::ENAMETOOLONG);
    }
    if matches!(name, b"" | b"." | b"..") || name.contains(&b'/') || name.contains(&0) {
        return Err(libc::EINVAL);
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Change {
    Create {
        entry: Entry,
        dir: bool,
        mode: u16,
    },
    Write {
        ino: u64,
        offset: Option<u64>,
        data: Vec<u8>,
    },
    Set {
        ino: u64,
        size: Option<u64>,
        mode: Option<u16>,
        mtime: Option<u64>,
    },
    Remove {
        entry: Entry,
        dir: bool,
    },
    Rename {
        from: Entry,
        to: Entry,
        no_replace: bool,
    },
    // Keep new variants at the end: postcard writes their index to the journal.
    Punch {
        ino: u64,
        offset: u64,
        length: u64,
    },
    Link {
        ino: u64,
        entry: Entry,
    },
    Symlink {
        entry: Entry,
        target: Vec<u8>,
    },
    // Only the offline maintenance command can originate this record.
    Reclaim,
    // Only the primary originates this record, for unlinked inodes that no
    // client holds open. The list keeps replay independent of open files.
    Purge {
        inodes: BTreeSet<u64>,
    },
    OpenLocks(u128),
    CloseLocks(u128),
    SetLock {
        id: u128,
        serial: u64,
        lock: Lock,
        unlock: bool,
    },
    Volume {
        entry: Entry,
        mode: u16,
        limits: Limits,
    },
    Limit {
        ino: u64,
        limits: Limits,
    },
    /// Replaces Create, Symlink and Volume, which record no owner. Older
    /// journals still contain them.
    Make {
        entry: Entry,
        new: New,
        mode: u16,
        owner: Ids,
    },
    /// Like Set, but with an owner and all permission bits.
    SetAttr {
        ino: u64,
        size: Option<u64>,
        mode: Option<u16>,
        mtime: Option<u64>,
        uid: Option<u32>,
        gid: Option<u32>,
        /// The owner that the client sees if the inode has none. A change of
        /// the owner or permissions records it.
        unowned: Option<Ids>,
    },
    /// Exclude a session, or a Docker node with its session and references.
    Fence(u128),
    /// Bind a Docker node to an open session in place of the previous one.
    Enroll {
        node: u128,
        previous: Option<u128>,
        session: u128,
        name: String,
    },
    /// Only the primary originates this record, from a `Report`.
    Mounts {
        node: u128,
        mounts: Mounts,
    },
    /// A Docker driver without containers stops.
    Leave {
        node: u128,
        session: u128,
    },
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub enum Seek {
    Data,
    Hole,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Change(Change),
    Lookup(Entry),
    Stat(u64),
    /// One page of a directory, starting after the given name. The first page
    /// also contains `.` and `..`. Names stay valid positions after a change.
    List {
        ino: u64,
        after: Option<Vec<u8>>,
    },
    Read {
        ino: u64,
        offset: u64,
        size: u32,
    },
    Sync,
    Seek {
        ino: u64,
        offset: u64,
        whence: Seek,
    },
    Compact(Option<NonZeroU64>),
    Readlink(u64),
    Resolve {
        path: Vec<u8>,
        follow: bool,
    },
    Quota,
    History,
    Lease(Token, Action),
    OpenLocks,
    GetLock {
        id: u128,
        lock: Lock,
    },
    /// Limits and use of the volume that contains this inode.
    Volume(u64),
    /// Answered by every node, even without a primary.
    Status,
    /// Allow changes on a single copy within limits, or require both copies.
    Degraded(Option<Allowance>),
    /// Accept a new disk in place of the one that held this copy.
    Replace(Id, u128),
    /// Start a two-frame exchange with an elected copy.
    Discover,
    /// A request of a mount that has a session. Refused with ESTALE after
    /// the session was excluded.
    As(u128, #[serde(deserialize_with = "single")] Box<Request>),
    /// The complete list of volumes that the containers of a node use. The
    /// serial only orders the reports of one session.
    Report {
        serial: u64,
        mounts: Mounts,
    },
    /// Sessions and Docker nodes, optionally only those that use one volume.
    Sessions(Option<u64>),
    /// Start a pool from the copy of this host.
    Form,
    /// Move all roles away from a host, or allow it to hold them again.
    Evacuate(String, bool),
    /// Answered by every host of a pool, even without a primary.
    Roles,
    /// Inspect an elected source and condition a replacement on that inspection.
    ReplacementPlan,
    Install(crate::replace::Install),
}

/// A client could otherwise nest a request in itself until the stack of the
/// service overflows.
fn single<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Box<Request>, D::Error> {
    thread_local!(static INSIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if INSIDE.replace(true) {
        return Err(serde::de::Error::custom("nested request"));
    }
    let request = Request::deserialize(input);
    INSIDE.set(false);
    request.map(Box::new)
}

impl Request {
    /// The operation itself, with or without a session.
    pub fn inner(&self) -> &Self {
        match self {
            Self::As(_, request) => request,
            request => request,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Directory,
    Symlink,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Attr {
    pub ino: u64,
    pub kind: Kind,
    pub size: u64,
    pub blocks: u64,
    pub mode: u16,
    pub mtime: u64,
    pub links: u32,
    /// Absent if an earlier version created the inode.
    pub owner: Option<Ids>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Attr(Attr),
    /// The flag tells whether another page follows.
    Entries(Vec<(Vec<u8>, u64, Kind)>, bool),
    Data(Vec<u8>),
    Usage {
        bytes: u64,
        inodes: u64,
    },
    Done,
    Offset(u64),
    Quota {
        bytes: u64,
        inodes: u64,
        unlinked_bytes: u64,
        unlinked_inodes: u64,
    },
    History {
        seq: u64,
        checkpoint: u64,
        first_digest: u64,
    },
    Session(u128),
    Conflict(Option<Lock>),
    Volume {
        root: u64,
        limits: Limits,
        bytes: u64,
        inodes: u64,
    },
    Status(Status),
    Identity {
        pair: String,
        member: crate::mandate::Id,
        status: Status,
    },
    /// The election changed before the operation reached the volume.
    Reroute,
    /// Whether a report is recorded. If not, the primary cannot accept
    /// changes now, and refuses to remove volumes until the next report.
    Reported(bool),
    Sessions(Vec<Info>),
    Roles(Box<crate::pool::Roles>),
    ReplacementPlan(crate::replace::Plan),
    StandbyReplacement {
        full: bool,
    },
}

// Postcard encodes the first two tags as 0 and 1, exactly like the old
// directory flag. Keep the target inline and out of directory listings.
#[derive(Serialize, Deserialize)]
enum NodeKind {
    File,
    Directory,
    Symlink(Vec<u8>),
}

struct Node {
    ino: u64,
    // Directory that holds the quota for this inode. Never changes.
    volume: u64,
    kind: NodeKind,
    size: u64,
    mode: u16,
    owner: Option<Ids>,
    mtime: u64,
    links: u32,
    // Only directories have a unique parent. For other inodes this field
    // records the last attachment (or ROOT after reclamation) and is never
    // used for path traversal.
    parent: u64,
    children: BTreeMap<Vec<u8>, u64>,
    data: Blocks,
}

impl Node {
    fn new(ino: u64, volume: u64, parent: u64, kind: NodeKind, mode: u16, mtime: u64) -> Self {
        let size = match &kind {
            NodeKind::Symlink(target) => target.len() as u64,
            _ => 0,
        };
        Self {
            ino,
            volume,
            mode,
            owner: None,
            size,
            mtime,
            links: if matches!(kind, NodeKind::Directory) {
                2
            } else {
                1
            },
            kind,
            parent,
            children: BTreeMap::new(),
            data: Blocks::default(),
        }
    }

    fn kind(&self) -> Kind {
        match self.kind {
            NodeKind::File => Kind::File,
            NodeKind::Directory => Kind::Directory,
            NodeKind::Symlink(_) => Kind::Symlink,
        }
    }

    fn extra_links(&self) -> u64 {
        if self.is_dir() {
            0
        } else {
            u64::from(self.links.saturating_sub(1))
        }
    }

    fn is_dir(&self) -> bool {
        matches!(self.kind, NodeKind::Directory)
    }

    fn check_file(&self) -> Result<()> {
        match self.kind {
            NodeKind::File => Ok(()),
            NodeKind::Directory => Err(libc::EISDIR),
            NodeKind::Symlink(_) => Err(libc::ELOOP),
        }
    }

    fn valid_data(&self) -> bool {
        match &self.kind {
            NodeKind::File => self.data.valid(self.size),
            NodeKind::Directory => self.size == 0 && self.data.valid(0),
            NodeKind::Symlink(target) => {
                path::check_target(target).is_ok()
                    && self.mode == 0o777
                    && self.size == target.len() as u64
                    && self.data.valid(0)
            }
        }
    }

    fn attr(&self) -> Attr {
        Attr {
            ino: self.ino,
            kind: self.kind(),
            size: self.size,
            blocks: self.data.sectors(),
            mode: self.mode,
            owner: self.owner,
            mtime: self.mtime,
            links: self.links,
        }
    }
}

pub struct Tree {
    nodes: BTreeMap<u64, Node>,
    volumes: BTreeMap<u64, Domain>,
    // Preserve the allocator high-water mark even if the newest file is
    // reclaimed. Checkpoints store this separately to keep the v2/v3 layout.
    pub(crate) retired: u64,
    pub(crate) locks: Table,
    // Inodes without a name, to find reclaimable ones without a full scan.
    unlinked: BTreeSet<u64>,
    store: Store,
    undo: Undo,
}

impl Tree {
    pub fn with_store(store: Store) -> Self {
        let root = Node::new(ROOT, ROOT, ROOT, NodeKind::Directory, 0o700, 0);
        let mut domain = Domain::new(Limits::default());
        domain.inodes = 1;
        Self {
            nodes: BTreeMap::from([(ROOT, root)]),
            volumes: BTreeMap::from([(ROOT, domain)]),
            retired: 0,
            locks: Table::default(),
            unlinked: BTreeSet::new(),
            store,
            undo: Undo::default(),
        }
    }

    pub fn bytes(&self) -> u64 {
        self.volumes.values().map(|v| v.bytes).sum()
    }

    /// Include the root and every quota domain, even after a rename.
    pub fn volume_names(&self) -> Vec<Vec<u8>> {
        self.volumes
            .keys()
            .map(|&ino| {
                if ino == ROOT {
                    return b"/".to_vec();
                }
                let node = &self.nodes[&ino];
                self.nodes[&node.parent]
                    .children
                    .iter()
                    .find_map(|(name, &child)| (child == ino).then(|| name.clone()))
                    .unwrap_or_else(|| format!("#inode-{ino}").into_bytes())
            })
            .collect()
    }

    /// Older checkpoint formats only know a root volume with default limits.
    pub fn has_volumes(&self) -> bool {
        self.volumes.len() > 1 || self.volumes[&ROOT].limits != Limits::default()
    }

    /// Whether an inode needs a format with owners and all permission bits.
    pub fn has_owners(&self) -> bool {
        self.nodes
            .values()
            .any(|n| n.owner.is_some() || n.mode > 0o777)
    }

    pub fn has_symlinks(&self) -> bool {
        self.nodes
            .values()
            .any(|n| matches!(n.kind, NodeKind::Symlink(_)))
    }

    /// Highest inode number ever assigned.
    pub fn issued(&self) -> Option<u64> {
        self.retired.checked_add(self.nodes.len() as u64)
    }

    /// A replay can only advance the allocator, by at most one new inode
    /// per record. This check also applies when loading from the empty tree.
    pub fn valid_successor(&self, previous: &Self, records: u64) -> bool {
        let (Some(issued), Some(before)) = (self.issued(), previous.issued()) else {
            return false;
        };
        self.retired >= previous.retired
            && issued >= before
            && issued - before <= records
            && self.valid()
    }

    fn quota(&self) -> Reply {
        let mut unlinked_bytes = 0;
        let mut unlinked_inodes = 0;
        for node in self.unlinked.iter().map(|ino| &self.nodes[ino]) {
            unlinked_bytes += node.size;
            unlinked_inodes += 1;
        }
        Reply::Quota {
            bytes: self.bytes(),
            inodes: self.nodes.len() as u64,
            unlinked_bytes,
            unlinked_inodes,
        }
    }

    fn reclaim(&mut self) {
        // Free the files of a removed volume before its directory.
        for ino in std::mem::take(&mut self.unlinked).into_iter().rev() {
            self.drop_node(ino);
        }
        // A surviving hard link's last attachment may have been in a
        // directory that is itself being reclaimed.
        let moved: Vec<_> = self
            .nodes
            .iter()
            .filter(|(_, n)| !n.is_dir() && n.parent != n.volume)
            .map(|(&ino, n)| (ino, n.volume))
            .collect();
        for (ino, volume) in moved {
            self.edit(ino).unwrap().parent = volume;
        }
    }

    /// Inodes that can be purged when no client holds them open. A removed
    /// volume must outlast its files, because they still count against it.
    pub fn unlinked(&self) -> impl Iterator<Item = u64> {
        self.unlinked
            .iter()
            .copied()
            .filter(|ino| self.volumes.get(ino).is_none_or(|v| v.inodes == 1))
    }

    fn purge(&mut self, inodes: &BTreeSet<u64>) -> Result<()> {
        let mut directory = false;
        for &ino in inodes {
            let node = self.node(ino)?;
            if node.links != 0 || self.volumes.get(&ino).is_some_and(|v| v.inodes != 1) {
                return Err(libc::EBUSY);
            }
            directory |= node.is_dir();
        }
        for &ino in inodes {
            self.drop_node(ino);
        }
        if directory {
            // A hard link or an unlinked inode that is still open may have
            // been last attached to a directory that is now gone.
            let moved: Vec<_> = self
                .nodes
                .iter()
                .filter(|(_, n)| inodes.contains(&n.parent))
                .map(|(&ino, n)| (ino, n.volume))
                .collect();
            for (ino, volume) in moved {
                self.edit(ino).unwrap().parent = volume;
            }
        }
        Ok(())
    }

    /// Check the invariants normally enforced by apply() before accepting a
    /// checkpoint. Walk from the root iteratively, even for very deep trees.
    pub fn valid(&self) -> bool {
        let Some(issued) = self.issued() else {
            return false;
        };
        if !self.locks.valid(|ino| self.file(ino).is_ok())
            || !self.locks.valid_nodes(|ino| self.directory(ino).is_ok())
            || self.volumes.len() > MAX_VOLUMES
            || !self.volumes.contains_key(&ROOT)
        {
            return false;
        }
        // Recompute the use of each volume from the inode table.
        let mut volumes = BTreeMap::new();
        for (&ino, domain) in &self.volumes {
            if domain.limits.check().is_err()
                || !self
                    .nodes
                    .get(&ino)
                    .is_some_and(|n| n.is_dir() && n.volume == ino)
            {
                return false;
            }
            volumes.insert(ino, Domain::new(domain.limits));
        }
        // Count names independently of the stored link counts. Files and
        // symbolic links can appear more than once across directories.
        let mut names = BTreeMap::from([(ROOT, 1u32)]);
        let mut pending = vec![ROOT];
        while let Some(ino) = pending.pop() {
            let Ok(dir) = self.directory(ino) else {
                return false;
            };
            let mut links = 2;
            for (name, &id) in &dir.children {
                let Some(child) = self.nodes.get(&id) else {
                    return false;
                };
                if check_name(name).is_err() || (child.volume != id && child.volume != dir.volume) {
                    return false;
                }
                let count = names.entry(id).or_default();
                *count += 1;
                if child.is_dir() {
                    if child.parent != ino || *count != 1 {
                        return false;
                    }
                    links += 1;
                    pending.push(id);
                } else if *count > child.links {
                    return false;
                }
            }
            if dir.links != links {
                return false;
            }
        }
        for (&ino, node) in &self.nodes {
            // Without retired inodes this still requires consecutive IDs.
            if !(ROOT..=issued).contains(&ino)
                || node.ino != ino
                || node.mode > MODE
                || !node.owner.is_none_or(Ids::valid)
                || (ino == ROOT && node.parent != ROOT)
                || !self.nodes.get(&node.parent).is_some_and(Node::is_dir)
                || (node.is_dir() && (node.links != 0) != names.contains_key(&ino))
                || (!node.is_dir() && node.links != names.get(&ino).copied().unwrap_or(0))
                || ((!node.is_dir() || node.links == 0) && !node.children.is_empty())
                || !node.valid_data()
                || !volumes
                    .get_mut(&node.volume)
                    .is_some_and(|v| v.charge(node).is_ok())
            {
                return false;
            }
        }
        self.volumes == volumes
    }

    /// Stream the tree and index the new checkpoint as we go. Apart
    /// from the volumes (version 7) and owners (version 8), this is the
    /// postcard encoding used since version 2.
    pub fn save(
        &self,
        out: &mut Positioned<impl Write>,
        version: u8,
        target: &mut Store,
    ) -> io::Result<()> {
        let (volumes, owners) = (version >= 7, version >= 8);
        if volumes {
            out.write_all(&encode(&self.volumes.len())?)?;
            for (ino, domain) in &self.volumes {
                out.write_all(&encode(&(ino, domain.limits))?)?;
            }
        }
        out.write_all(&encode(&self.nodes.len())?)?;
        for (ino, n) in &self.nodes {
            out.write_all(&encode(ino)?)?;
            if volumes {
                out.write_all(&encode(&n.volume)?)?;
            }
            if owners {
                out.write_all(&encode(&n.owner)?)?;
            }
            let fields = (n.ino, &n.kind, n.size, n.mode, n.mtime, n.links, n.parent);
            out.write_all(&encode(&fields)?)?;
            out.write_all(&encode(&n.children.len())?)?;
            for child in &n.children {
                out.write_all(&encode(&child)?)?;
            }
            n.data.save(&self.store, *ino, out, target)?;
        }
        out.write_all(&encode(&self.bytes())?)
    }

    /// Switch only after publication. Dropping the old store frees the
    /// previous image and all the working files incorporated into this one.
    pub fn replace_store(&mut self, store: Store) {
        self.store = store;
    }

    /// Rebuild the inode table and index the blocks in the image. Check
    /// limits on the way: the caller only learns at the end of the stream
    /// whether its checksum was correct. valid() must still check the tree.
    pub fn load(input: &mut Positioned<impl Read>, store: Store, version: u8) -> io::Result<Self> {
        let (volumes, owners) = (version >= 7, version >= 8);
        let bad = || invalid("invalid checkpoint tree");
        let mut tree = Self::with_store(store);
        tree.nodes.clear();
        tree.volumes.clear();
        if volumes {
            let count: usize = read_value(input)?;
            if count > MAX_VOLUMES {
                return Err(bad());
            }
            for _ in 0..count {
                let (ino, limits): (u64, Limits) = read_value(input)?;
                if limits.check().is_err()
                    || tree.volumes.insert(ino, Domain::new(limits)).is_some()
                {
                    return Err(bad());
                }
            }
        } else {
            tree.volumes.insert(ROOT, Domain::new(Limits::default()));
        }
        let count: u64 = read_value(input)?;
        for _ in 0..count {
            let key: u64 = read_value(input)?;
            let volume = if volumes { read_value(input)? } else { ROOT };
            let owner = if owners { read_value(input)? } else { None };
            let (ino, kind, size, mode, mtime, links, parent) = read_value(input)?;
            let mut node = Node {
                ino,
                volume,
                kind,
                size,
                mode,
                owner,
                mtime,
                links,
                parent,
                children: BTreeMap::new(),
                data: Blocks::default(),
            };
            let domain = tree.volumes.get_mut(&volume).ok_or_else(bad)?;
            if ino != key || domain.charge(&node).is_err() {
                return Err(bad());
            }
            let names: u64 = read_value(input)?;
            for _ in 0..names {
                let (name, child): (Vec<u8>, u64) = read_value(input)?;
                if node.children.insert(name, child).is_some() {
                    return Err(bad());
                }
            }
            if links == 0 {
                tree.unlinked.insert(ino);
            }
            node.data = Blocks::load(&mut tree.store, ino, size, input)?;
            if tree.nodes.insert(ino, node).is_some() {
                return Err(bad());
            }
        }
        let total: u64 = read_value(input)?;
        if total != tree.bytes() || !tree.volumes.contains_key(&ROOT) {
            return Err(bad());
        }
        Ok(tree)
    }

    fn node(&self, ino: u64) -> Result<&Node> {
        self.nodes.get(&ino).ok_or(libc::ENOENT)
    }

    fn file(&self, ino: u64) -> Result<&Node> {
        let n = self.node(ino)?;
        n.check_file()?;
        Ok(n)
    }

    fn directory(&self, ino: u64) -> Result<&Node> {
        let n = self.node(ino)?;
        if !n.is_dir() {
            return Err(libc::ENOTDIR);
        }
        if n.links == 0 {
            return Err(libc::ENOENT);
        }
        Ok(n)
    }

    fn lookup(&self, entry: &Entry) -> Result<Option<u64>> {
        check_name(&entry.name)?;
        Ok(self
            .directory(entry.parent)?
            .children
            .get(&entry.name)
            .copied())
    }

    /// Containers of removed volumes no longer count.
    pub fn existing(&self, mut mounts: Mounts) -> Mounts {
        mounts.retain(|(ino, _)| self.directory(*ino).is_ok());
        mounts
    }

    /// Whether a change takes away the name of a Docker volume.
    pub fn removes_volume(&self, change: &Change) -> bool {
        let namespace = self.nodes[&ROOT].children.get(NAMESPACE.as_bytes());
        let volume = |entry: &Entry| {
            namespace == Some(&entry.parent) && matches!(self.lookup(entry), Ok(Some(_)))
        };
        match change {
            Change::Remove { entry, dir: true } => volume(entry),
            Change::Rename { from, to, .. } => volume(from) || volume(to),
            _ => false,
        }
    }

    pub fn query(&self, request: Request) -> Result<Reply> {
        match request {
            Request::As(id, request) => {
                if !self.locks.contains(id) {
                    return Err(libc::ESTALE);
                }
                match *request {
                    Request::As(..) => Err(libc::EINVAL),
                    request => self.query(request),
                }
            }
            Request::Sessions(volume) => Ok(Reply::Sessions(self.locks.list(volume))),
            Request::Lookup(entry) => {
                let ino = self.lookup(&entry)?.ok_or(libc::ENOENT)?;
                Ok(Reply::Attr(self.nodes[&ino].attr()))
            }
            Request::Stat(ino) => Ok(Reply::Attr(self.node(ino)?.attr())),
            Request::Resolve { path, follow } => {
                Ok(Reply::Attr(self.resolve(&path, follow)?.attr()))
            }
            Request::Readlink(ino) => match &self.node(ino)?.kind {
                NodeKind::Symlink(target) => Ok(Reply::Data(target.clone())),
                _ => Err(libc::EINVAL),
            },
            Request::List { ino, after } => {
                let n = self.directory(ino)?;
                let mut entries = Vec::new();
                let start = match &after {
                    None => {
                        entries.push((b".".to_vec(), ino, Kind::Directory));
                        entries.push((b"..".to_vec(), n.parent, Kind::Directory));
                        Bound::Unbounded
                    }
                    Some(name) => Bound::Excluded(name.as_slice()),
                };
                let mut size = 0;
                for (name, &id) in n.children.range::<[u8], _>((start, Bound::Unbounded)) {
                    if size >= PAGE {
                        return Ok(Reply::Entries(entries, true));
                    }
                    // Length, inode number and kind take at most 13 bytes.
                    size += name.len() + 16;
                    entries.push((name.clone(), id, self.nodes[&id].kind()));
                }
                Ok(Reply::Entries(entries, false))
            }
            Request::Read { ino, offset, size } => {
                let n = self.file(ino)?;
                if offset >= n.size || size == 0 {
                    return Ok(Reply::Data(Vec::new()));
                }
                let end = (offset + u64::from(size).min(MAX_IO as u64)).min(n.size);
                n.data
                    .read(&self.store, ino, offset, end)
                    .map(Reply::Data)
                    .map_err(|e| {
                        eprintln!("block store: {e}");
                        libc::EIO
                    })
            }
            Request::Seek {
                ino,
                offset,
                whence,
            } => {
                let n = self.file(ino)?;
                n.data.seek(offset, n.size, whence).map(Reply::Offset)
            }
            Request::Volume(ino) => {
                let root = self.node(ino)?.volume;
                let v = &self.volumes[&root];
                Ok(Reply::Volume {
                    root,
                    limits: v.limits,
                    bytes: v.bytes,
                    inodes: v.inodes,
                })
            }
            Request::Sync => Ok(Reply::Usage {
                bytes: self.bytes(),
                inodes: self.nodes.len() as u64,
            }),
            Request::Quota => Ok(self.quota()),
            Request::GetLock { id, lock } => {
                self.file(lock.owner.ino)?;
                self.locks.conflict(id, lock).map(Reply::Conflict)
            }
            Request::Lease(..)
            | Request::Report { .. }
            | Request::OpenLocks
            | Request::Change(_)
            | Request::Compact(_)
            | Request::History
            | Request::Discover
            | Request::Status
            | Request::Degraded(_)
            | Request::Form
            | Request::Evacuate(..)
            | Request::Roles
            | Request::ReplacementPlan
            | Request::Install(_)
            | Request::Replace(..) => Err(libc::EINVAL),
        }
    }

    fn resize(&mut self, ino: u64, size: u64, now: u64) -> Result<()> {
        let n = self.file(ino)?;
        let (volume, old) = (n.volume, n.size);
        let domain = &self.volumes[&volume];
        if size > domain.limits.bytes {
            return Err(libc::EFBIG);
        }
        let total = domain.bytes - old + size;
        if total > domain.limits.bytes {
            return Err(libc::ENOSPC);
        }
        self.edit_domain(volume).bytes = total;
        let n = self.edit(ino).unwrap();
        n.size = size;
        n.mtime = now;
        if size < old {
            let (saved, operations) = n.data.truncate(size);
            self.change_blocks(ino, saved, operations);
        }
        Ok(())
    }

    fn change_blocks(
        &mut self,
        ino: u64,
        saved: Saved,
        operations: impl IntoIterator<Item = Operation>,
    ) {
        self.save_blocks(ino, saved);
        let operations = operations.into_iter().map(|op| (ino, op));
        self.undo.operations.extend(operations);
    }

    fn attach(&mut self, entry: Entry, ino: u64, now: u64) {
        let n = self.edit(ino).unwrap();
        n.parent = entry.parent;
        let dir = n.is_dir();
        let parent = self.edit(entry.parent).unwrap();
        parent.links += u32::from(dir);
        parent.mtime = now;
        self.set_name(entry.parent, entry.name, Some(ino));
    }

    fn detach(&mut self, entry: &Entry, dir: bool, now: u64) {
        let parent = self.edit(entry.parent).unwrap();
        parent.links -= u32::from(dir);
        parent.mtime = now;
        self.set_name(entry.parent, entry.name.clone(), None);
    }

    fn remove(&mut self, entry: &Entry, ino: u64, dir: bool, now: u64) -> Result<()> {
        let n = self.node(ino)?;
        if dir != n.is_dir() {
            return Err(if dir { libc::ENOTDIR } else { libc::EISDIR });
        }
        if !n.children.is_empty() {
            return Err(libc::ENOTEMPTY);
        }
        if dir && self.locks.mounted(ino) {
            return Err(libc::EBUSY);
        }
        let n = self.edit(ino).unwrap();
        let extra = n.extra_links();
        n.links = if dir { 0 } else { n.links - 1 };
        let freed = extra - n.extra_links();
        let (volume, links) = (n.volume, n.links);
        if links == 0 {
            self.unlinked.insert(ino);
        }
        self.edit_domain(volume).links -= freed;
        self.detach(entry, dir, now);
        Ok(())
    }

    /// A new volume is charged to itself, not to the enclosing volume.
    fn create(
        &mut self,
        entry: Entry,
        kind: NodeKind,
        (mut mode, mut owner): (u16, Option<Ids>),
        limits: Option<Limits>,
        now: u64,
    ) -> Result<Reply> {
        if self.lookup(&entry)?.is_some() {
            return Err(libc::EEXIST);
        }
        let ino = self
            .issued()
            .and_then(|n| n.checked_add(1))
            .ok_or(libc::ENOSPC)?;
        let volume = match limits {
            Some(limits) => {
                limits.check()?;
                if self.volumes.len() >= MAX_VOLUMES {
                    return Err(libc::ENOSPC);
                }
                self.add_domain(ino, Domain::new(limits));
                ino
            }
            None => self.nodes[&entry.parent].volume,
        };
        let parent = &self.nodes[&entry.parent];
        // As on a local file system, a directory with the set-group-ID bit
        // passes its group on. Linux leaves this to the file system.
        if let (Some(ids), Some(group)) = (&mut owner, parent.owner)
            && parent.mode & SETGID != 0
        {
            match kind {
                NodeKind::Directory => mode |= SETGID,
                // The caller might not be a member of the inherited group.
                NodeKind::File if ids.gid != group.gid => mode &= !SETGID,
                _ => (),
            }
            ids.gid = group.gid;
        }
        let mut node = Node::new(ino, volume, entry.parent, kind, mode, now);
        node.owner = owner;
        // An empty volume always accepts its own directory.
        self.edit_domain(volume).charge(&node)?;
        self.add_node(ino, node);
        self.attach(entry, ino, now);
        Ok(Reply::Attr(self.nodes[&ino].attr()))
    }

    fn set(
        &mut self,
        ino: u64,
        size: Option<u64>,
        mode: Option<u16>,
        mtime: Option<u64>,
        now: u64,
    ) -> Result<Reply> {
        if let Some(size) = size {
            self.resize(ino, size, now)?;
        }
        let n = self.edit(ino).ok_or(libc::ENOENT)?;
        if let Some(mode) = mode {
            if matches!(n.kind, NodeKind::Symlink(_)) {
                return Err(libc::EOPNOTSUPP);
            }
            n.mode = mode;
        }
        if let Some(time) = mtime {
            n.mtime = time;
        }
        Ok(Reply::Attr(n.attr()))
    }

    /// Apply a change that rollback() can still take back. The caller must
    /// settle() it before reading any data or staging another one. A refused
    /// change leaves the tree as it was.
    pub fn stage(&mut self, change: Change, now: u64) -> Result<Reply> {
        self.begin();
        let result = self.perform(change, now);
        if result.is_err() {
            self.rollback();
        }
        result
    }

    fn perform(&mut self, change: Change, now: u64) -> Result<Reply> {
        match change {
            Change::OpenLocks(id) => self.edit_locks().open(id),
            Change::CloseLocks(id) => self.edit_locks().close(id),
            Change::SetLock {
                id,
                serial,
                lock,
                unlock,
            } => {
                self.file(lock.owner.ino)?;
                self.edit_locks().set(id, serial, lock, unlock)
            }
            Change::Fence(id) => self.edit_locks().fence(id),
            Change::Enroll {
                node,
                previous,
                session,
                name,
            } => self.edit_locks().enroll(node, previous, session, name),
            Change::Mounts { node, mounts } => {
                let mounts = self.existing(mounts);
                self.edit_locks().set_mounts(node, mounts)
            }
            Change::Leave { node, session } => self.edit_locks().leave(node, session),
            Change::Reclaim => {
                *self.edit_locks() = Table::default();
                self.reclaim();
                Ok(Reply::Done)
            }
            Change::Purge { inodes } => {
                self.purge(&inodes)?;
                self.edit_locks().purge(&inodes);
                Ok(Reply::Done)
            }
            Change::Volume {
                entry,
                mode,
                limits,
            } => {
                let rights = (mode & 0o777, None);
                self.create(entry, NodeKind::Directory, rights, Some(limits), now)
            }
            Change::Make {
                entry,
                new,
                mode,
                owner,
            } => {
                if !owner.valid() {
                    return Err(libc::EINVAL);
                }
                let mut rights = (mode & MODE, Some(owner));
                let (kind, limits) = match new {
                    New::File => (NodeKind::File, None),
                    New::Directory => (NodeKind::Directory, None),
                    New::Volume(limits) => (NodeKind::Directory, Some(limits)),
                    New::Symlink(target) => {
                        path::check_target(&target)?;
                        rights.0 = 0o777;
                        (NodeKind::Symlink(target), None)
                    }
                };
                self.create(entry, kind, rights, limits, now)
            }
            Change::Limit { ino, limits } => {
                limits.check()?;
                if self.node(ino)?.links == 0 {
                    return Err(libc::ENOENT);
                }
                // Ordinary directories cannot become volumes in place.
                if !self.volumes.get(&ino).ok_or(libc::EINVAL)?.fits(&limits) {
                    return Err(libc::ENOSPC);
                }
                self.edit_domain(ino).limits = limits;
                Ok(Reply::Done)
            }
            Change::Create { entry, dir, mode } => {
                let kind = if dir {
                    NodeKind::Directory
                } else {
                    NodeKind::File
                };
                self.create(entry, kind, (mode & 0o777, None), None, now)
            }
            Change::Symlink { entry, target } => {
                path::check_target(&target)?;
                self.create(entry, NodeKind::Symlink(target), (0o777, None), None, now)
            }
            Change::Link { ino, entry } => {
                let source = self.node(ino)?;
                if source.links == 0 {
                    // Retained open inodes cannot be brought back by a stale lookup.
                    return Err(libc::ENOENT);
                }
                if source.is_dir() {
                    return Err(libc::EPERM);
                }
                let volume = source.volume;
                if self.lookup(&entry)?.is_some() {
                    return Err(libc::EEXIST);
                }
                if self.nodes[&entry.parent].volume != volume {
                    return Err(libc::EXDEV);
                }
                let domain = self.edit_domain(volume);
                if domain.links >= domain.limits.extra_links() {
                    return Err(libc::ENOSPC);
                }
                domain.links += 1;
                self.edit(ino).unwrap().links += 1;
                self.attach(entry, ino, now);
                Ok(Reply::Attr(self.nodes[&ino].attr()))
            }
            Change::Write { ino, offset, data } => {
                let n = self.file(ino)?;
                if data.len() > MAX_IO {
                    return Err(libc::EFBIG);
                }
                if data.is_empty() {
                    return Ok(Reply::Done);
                }
                // O_APPEND resolves the offset here, under the same ordering as writes.
                let start = offset.unwrap_or(n.size);
                let end = start.checked_add(data.len() as u64).ok_or(libc::EFBIG)?;
                self.resize(ino, end.max(n.size), now)?;
                let n = self.nodes.get_mut(&ino).unwrap();
                let (saved, operation) = n.data.write(start, data);
                self.change_blocks(ino, saved, [operation]);
                Ok(Reply::Done)
            }
            Change::Punch {
                ino,
                offset,
                length,
            } => {
                let n = self.file(ino)?;
                if length == 0 {
                    return Err(libc::EINVAL);
                }
                let end = offset.checked_add(length).ok_or(libc::EFBIG)?;
                if offset < n.size {
                    // Bound work by the file, but allow a full final block to
                    // be deallocated when the requested range extends past EOF.
                    let end = end.min(n.size.next_multiple_of(BLOCK_SIZE));
                    let n = self.edit(ino).unwrap();
                    n.mtime = now;
                    let (saved, operations) = n.data.punch(offset, end);
                    self.change_blocks(ino, saved, operations);
                }
                Ok(Reply::Done)
            }
            Change::Set {
                ino,
                size,
                mode,
                mtime,
            } => self.set(ino, size, mode.map(|m| m & 0o777), mtime, now),
            Change::SetAttr {
                ino,
                size,
                mode,
                mtime,
                uid,
                gid,
                unowned,
            } => {
                self.set(ino, size, mode.map(|m| m & MODE), mtime, now)?;
                let n = self.edit(ino).unwrap();
                if uid.is_some() || gid.is_some() || mode.is_some() {
                    n.owner = n.owner.or(unowned);
                }
                if uid.is_some() || gid.is_some() {
                    let old = n.owner;
                    let uid = uid.or(old.map(|o| o.uid)).ok_or(libc::EINVAL)?;
                    let gid = gid.or(old.map(|o| o.gid)).ok_or(libc::EINVAL)?;
                    n.owner = Some(Ids { uid, gid });
                }
                if !n.owner.is_none_or(Ids::valid) {
                    return Err(libc::EINVAL);
                }
                Ok(Reply::Attr(n.attr()))
            }
            Change::Remove { entry, dir } => {
                let ino = self.lookup(&entry)?.ok_or(libc::ENOENT)?;
                self.remove(&entry, ino, dir, now)?;
                Ok(Reply::Done)
            }
            Change::Rename {
                from,
                to,
                no_replace,
            } => {
                let ino = self.lookup(&from)?.ok_or(libc::ENOENT)?;
                let target = self.lookup(&to)?;
                if self.nodes[&from.parent].volume != self.nodes[&to.parent].volume {
                    return Err(libc::EXDEV);
                }
                if no_replace && target.is_some() {
                    return Err(libc::EEXIST);
                }
                if target == Some(ino) {
                    return Ok(Reply::Done);
                }
                // Docker finds the volume of a running container by its name.
                if self.locks.mounted(ino)
                    || (from.parent == ROOT
                        && from.name == NAMESPACE.as_bytes()
                        && !self.locks.nodes.is_empty())
                {
                    return Err(libc::EBUSY);
                }
                let dir = self.nodes[&ino].is_dir();
                let mut ancestor = to.parent;
                while ancestor != ROOT {
                    if ancestor == ino {
                        return Err(libc::EINVAL);
                    }
                    ancestor = self.nodes[&ancestor].parent;
                }
                if let Some(target) = target {
                    self.remove(&to, target, dir, now)?;
                }
                self.detach(&from, dir, now);
                self.attach(to, ino, now);
                Ok(Reply::Done)
            }
        }
    }
}

#[test]
fn checkpoint_rejects_malformed_symlink_inodes() {
    let mut link = Node::new(2, ROOT, ROOT, NodeKind::Symlink(vec![b'f']), 0o777, 1);
    assert!(link.valid_data());
    link.kind = NodeKind::Symlink(vec![0]);
    assert!(!link.valid_data());
    link.kind = NodeKind::Symlink(b"ok".to_vec());
    assert!(!link.valid_data()); // Wrong size.
    link.size = 2;
    link.mode = 0o644;
    assert!(!link.valid_data());
    link.mode = 0o777;
    link.data.insert(0);
    assert!(!link.valid_data());
}

#[test]
fn checkpoint_rejects_wrong_link_counts_and_directory_aliases() {
    let mut tree = Tree::new();
    let entry = |name: u8| Entry {
        parent: ROOT,
        name: vec![name],
    };
    for (ino, kind) in [(2, NodeKind::File), (3, NodeKind::Directory)] {
        tree.nodes
            .insert(ino, Node::new(ino, ROOT, ROOT, kind, 0o700, 1));
        tree.edit_domain(ROOT).inodes += 1;
        tree.attach(entry(ino as u8), ino, 1);
    }
    assert!(tree.valid());
    tree.attach(entry(b'f'), 2, 2);
    assert!(!tree.valid()); // Two names, one recorded link.
    tree.edit_domain(ROOT).links = 1;
    tree.nodes.get_mut(&2).unwrap().links = 3;
    assert!(!tree.valid());
    tree.nodes.get_mut(&2).unwrap().links = 2;
    assert!(tree.valid());
    tree.attach(entry(b'd'), 3, 3);
    assert!(!tree.valid());
}
