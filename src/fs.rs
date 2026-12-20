//! Deterministic inode state machine shared by both volumes and journal replay.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const ROOT: u64 = 1;
pub const MAX_IO: usize = 1024 * 1024;
pub const CAPACITY: u64 = 64 * 1024 * 1024;
pub const INODES: u64 = 4096;
pub type Result<T> = std::result::Result<T, i32>;

#[derive(Debug, Serialize, Deserialize)]
pub struct Entry {
    pub parent: u64,
    pub name: Vec<u8>,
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
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Change(Change),
    Lookup(Entry),
    Stat(u64),
    List(u64),
    Read { ino: u64, offset: u64, size: u32 },
    Sync,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attr {
    pub ino: u64,
    pub dir: bool,
    pub size: u64,
    pub mode: u16,
    pub mtime: u64,
    pub links: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Attr(Attr),
    Entries(Vec<(Vec<u8>, u64, bool)>),
    Data(Vec<u8>),
    Usage { bytes: u64, inodes: u64 },
    Done,
}

struct Node {
    attr: Attr,
    parent: u64,
    children: BTreeMap<Vec<u8>, u64>,
    data: Vec<u8>,
}

impl Node {
    fn new(ino: u64, parent: u64, dir: bool, mode: u16, mtime: u64) -> Self {
        Self {
            attr: Attr {
                ino,
                dir,
                mode: mode & 0o777,
                size: 0,
                mtime,
                links: if dir { 2 } else { 1 },
            },
            parent,
            children: BTreeMap::new(),
            data: Vec::new(),
        }
    }
}

pub struct Tree {
    // Inodes are never reused. Keeping unlinked inodes alive preserves open
    // descriptors across mounts, at the cost of counting them against quota.
    nodes: BTreeMap<u64, Node>,
    bytes: u64,
}

impl Tree {
    pub fn new() -> Self {
        Self {
            nodes: BTreeMap::from([(ROOT, Node::new(ROOT, ROOT, true, 0o700, 0))]),
            bytes: 0,
        }
    }

    fn node(&self, ino: u64) -> Result<&Node> {
        self.nodes.get(&ino).ok_or(libc::ENOENT)
    }

    fn directory(&self, ino: u64) -> Result<&Node> {
        let n = self.node(ino)?;
        if !n.attr.dir {
            return Err(libc::ENOTDIR);
        }
        if n.attr.links == 0 {
            return Err(libc::ENOENT);
        }
        Ok(n)
    }

    fn lookup(&self, entry: &Entry) -> Result<Option<u64>> {
        let name = entry.name.as_slice();
        if name.len() > 255 {
            return Err(libc::ENAMETOOLONG);
        }
        if matches!(name, b"" | b"." | b"..") || name.contains(&b'/') || name.contains(&0) {
            return Err(libc::EINVAL);
        }
        Ok(self.directory(entry.parent)?.children.get(name).copied())
    }

    pub fn query(&self, request: Request) -> Result<Reply> {
        match request {
            Request::Lookup(entry) => {
                let ino = self.lookup(&entry)?.ok_or(libc::ENOENT)?;
                Ok(Reply::Attr(self.nodes[&ino].attr.clone()))
            }
            Request::Stat(ino) => Ok(Reply::Attr(self.node(ino)?.attr.clone())),
            Request::List(ino) => {
                let n = self.directory(ino)?;
                let mut entries =
                    vec![(b".".to_vec(), ino, true), (b"..".to_vec(), n.parent, true)];
                entries.extend(
                    n.children
                        .iter()
                        .map(|(name, &id)| (name.clone(), id, self.nodes[&id].attr.dir)),
                );
                Ok(Reply::Entries(entries))
            }
            Request::Read { ino, offset, size } => {
                let n = self.node(ino)?;
                if n.attr.dir {
                    return Err(libc::EISDIR);
                }
                let start = offset.min(n.attr.size) as usize;
                let end = (start + (size as usize).min(MAX_IO)).min(n.data.len());
                Ok(Reply::Data(n.data[start..end].to_vec()))
            }
            Request::Sync => Ok(Reply::Usage {
                bytes: self.bytes,
                inodes: self.nodes.len() as u64,
            }),
            Request::Change(_) => Err(libc::EINVAL),
        }
    }

    fn resize(&mut self, ino: u64, size: u64, now: u64) -> Result<()> {
        let n = self.nodes.get_mut(&ino).ok_or(libc::ENOENT)?;
        if n.attr.dir {
            return Err(libc::EISDIR);
        }
        if size > CAPACITY {
            return Err(libc::EFBIG);
        }
        let total = self.bytes - n.attr.size + size;
        if total > CAPACITY {
            return Err(libc::ENOSPC);
        }
        n.data.resize(size as usize, 0);
        if n.data.capacity() > n.data.len() * 2 {
            n.data.shrink_to_fit();
        }
        n.attr.size = size;
        n.attr.mtime = now;
        self.bytes = total;
        Ok(())
    }

    fn attach(&mut self, entry: Entry, ino: u64, now: u64) {
        let n = self.nodes.get_mut(&ino).unwrap();
        n.parent = entry.parent;
        let dir = n.attr.dir;
        let parent = self.nodes.get_mut(&entry.parent).unwrap();
        parent.children.insert(entry.name, ino);
        parent.attr.links += u32::from(dir);
        parent.attr.mtime = now;
    }

    fn detach(&mut self, entry: &Entry, dir: bool, now: u64) {
        let parent = self.nodes.get_mut(&entry.parent).unwrap();
        parent.children.remove(&entry.name);
        parent.attr.links -= u32::from(dir);
        parent.attr.mtime = now;
    }

    fn remove(&mut self, entry: &Entry, ino: u64, dir: bool, now: u64) -> Result<()> {
        let n = self.nodes.get_mut(&ino).unwrap();
        if dir != n.attr.dir {
            return Err(if dir { libc::ENOTDIR } else { libc::EISDIR });
        }
        if !n.children.is_empty() {
            return Err(libc::ENOTEMPTY);
        }
        n.attr.links = 0;
        self.detach(entry, dir, now);
        Ok(())
    }

    /// Check all fallible preconditions before changing the tree.
    pub fn apply(&mut self, change: Change, now: u64) -> Result<Reply> {
        match change {
            Change::Create { entry, dir, mode } => {
                if self.lookup(&entry)?.is_some() {
                    return Err(libc::EEXIST);
                }
                let ino = self.nodes.len() as u64 + 1;
                if ino > INODES {
                    return Err(libc::ENOSPC);
                }
                self.nodes
                    .insert(ino, Node::new(ino, entry.parent, dir, mode, now));
                self.attach(entry, ino, now);
                Ok(Reply::Attr(self.nodes[&ino].attr.clone()))
            }
            Change::Write { ino, offset, data } => {
                let n = self.node(ino)?;
                if n.attr.dir {
                    return Err(libc::EISDIR);
                }
                if data.len() > MAX_IO {
                    return Err(libc::EFBIG);
                }
                if data.is_empty() {
                    return Ok(Reply::Done);
                }
                // O_APPEND resolves the offset here, under the same ordering as writes.
                let start = offset.unwrap_or(n.attr.size);
                let end = start.checked_add(data.len() as u64).ok_or(libc::EFBIG)?;
                self.resize(ino, end.max(n.attr.size), now)?;
                self.nodes.get_mut(&ino).unwrap().data[start as usize..end as usize]
                    .copy_from_slice(&data);
                Ok(Reply::Done)
            }
            Change::Set {
                ino,
                size,
                mode,
                mtime,
            } => {
                if let Some(size) = size {
                    self.resize(ino, size, now)?;
                }
                let n = self.nodes.get_mut(&ino).ok_or(libc::ENOENT)?;
                if let Some(mode) = mode {
                    n.attr.mode = mode & 0o777;
                }
                if let Some(time) = mtime {
                    n.attr.mtime = time;
                }
                Ok(Reply::Attr(n.attr.clone()))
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
                if no_replace && target.is_some() {
                    return Err(libc::EEXIST);
                }
                if target == Some(ino) {
                    return Ok(Reply::Done);
                }
                let dir = self.nodes[&ino].attr.dir;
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
