//! A staged change can still be taken back. The primary stages each change,
//! writes it to the journal and only settles it once the replica confirmed it.
//! Until then, reads during an outage must show the previous state.
//!
//! The record only holds what the change touched, so its cost does not depend
//! on the size of the volume. Block contents need no copy: staging updates the
//! bitmaps, but queues the operations on the store until the change settles.
use super::blocks::Saved;
use super::store::Operation;
use super::volume::Domain;
use super::{Ids, Node, Tree};
use crate::locks::Table;

/// The fields of an inode that ordinary changes can modify.
#[derive(Copy, Clone)]
struct Meta {
    size: u64,
    mode: u16,
    owner: Option<Ids>,
    mtime: u64,
    links: u32,
    parent: u64,
}

#[derive(Default)]
pub(super) struct Undo {
    active: bool,
    retired: u64,
    metas: Vec<(u64, Meta)>,
    // Directory, name and previous target.
    names: Vec<(u64, Vec<u8>, Option<u64>)>,
    blocks: Vec<(u64, Saved)>,
    domains: Vec<(u64, Option<Domain>)>,
    created: Vec<u64>,
    removed: Vec<Node>,
    locks: Option<Table>,
    pub operations: Vec<(u64, Operation)>,
}

impl Tree {
    pub(super) fn begin(&mut self) {
        debug_assert!(!self.undo.active, "previous change is not settled");
        self.undo = Undo {
            active: true,
            retired: self.retired,
            ..Undo::default()
        };
    }

    /// Access an inode to change its fields. Save them first.
    pub(super) fn edit(&mut self, ino: u64) -> Option<&mut Node> {
        let n = self.nodes.get_mut(&ino)?;
        let meta = Meta {
            size: n.size,
            mode: n.mode,
            owner: n.owner,
            mtime: n.mtime,
            links: n.links,
            parent: n.parent,
        };
        self.undo.metas.push((ino, meta));
        Some(n)
    }

    pub(super) fn edit_domain(&mut self, volume: u64) -> &mut Domain {
        let domain = self.volumes.get_mut(&volume).unwrap();
        self.undo.domains.push((volume, Some(domain.clone())));
        domain
    }

    pub(super) fn add_domain(&mut self, volume: u64, domain: Domain) {
        self.undo.domains.push((volume, None));
        self.volumes.insert(volume, domain);
    }

    pub(super) fn edit_locks(&mut self) -> &mut Table {
        self.undo.locks.get_or_insert_with(|| self.locks.clone());
        &mut self.locks
    }

    pub(super) fn set_name(&mut self, dir: u64, name: Vec<u8>, ino: Option<u64>) {
        let children = &mut self.nodes.get_mut(&dir).unwrap().children;
        let previous = match ino {
            Some(ino) => children.insert(name.clone(), ino),
            None => children.remove(&name),
        };
        self.undo.names.push((dir, name, previous));
    }

    pub(super) fn save_blocks(&mut self, ino: u64, saved: Saved) {
        self.undo.blocks.push((ino, saved));
    }

    pub(super) fn add_node(&mut self, ino: u64, node: Node) {
        self.undo.created.push(ino);
        self.nodes.insert(ino, node);
    }

    /// Free an unlinked inode and its quota.
    pub(super) fn drop_node(&mut self, ino: u64) {
        let node = self.nodes.remove(&ino).unwrap();
        self.edit_domain(node.volume).release(&node);
        if node.volume == ino {
            self.volumes.remove(&ino);
        }
        // A file truncated or punched down to zero allocated blocks can
        // still own a working file or checkpoint index.
        if matches!(node.kind, super::NodeKind::File) {
            self.undo.operations.push((ino, Operation::Remove));
        }
        self.unlinked.remove(&ino);
        self.retired += 1;
        self.undo.removed.push(node);
    }

    /// Whether the last change can still be rolled back.
    pub fn staged(&self) -> bool {
        self.undo.active
    }

    /// Return to the state before the staged change.
    pub fn rollback(&mut self) {
        let undo = std::mem::take(&mut self.undo);
        if !undo.active {
            return;
        }
        self.retired = undo.retired;
        for node in undo.removed {
            self.unlinked.insert(node.ino);
            self.nodes.insert(node.ino, node);
        }
        for (dir, name, previous) in undo.names.into_iter().rev() {
            let children = &mut self.nodes.get_mut(&dir).unwrap().children;
            match previous {
                Some(ino) => children.insert(name, ino),
                None => children.remove(&name),
            };
        }
        for (ino, saved) in undo.blocks.into_iter().rev() {
            self.nodes.get_mut(&ino).unwrap().data.restore(saved);
        }
        for (ino, meta) in undo.metas.into_iter().rev() {
            let n = self.nodes.get_mut(&ino).unwrap();
            n.size = meta.size;
            n.mode = meta.mode;
            n.owner = meta.owner;
            n.mtime = meta.mtime;
            n.links = meta.links;
            n.parent = meta.parent;
            if meta.links == 0 {
                self.unlinked.insert(ino);
            } else {
                self.unlinked.remove(&ino);
            }
        }
        for ino in undo.created {
            self.nodes.remove(&ino);
        }
        for (ino, domain) in undo.domains.into_iter().rev() {
            match domain {
                Some(domain) => self.volumes.insert(ino, domain),
                None => self.volumes.remove(&ino),
            };
        }
        if let Some(locks) = undo.locks {
            self.locks = locks;
        }
    }

    /// Make the staged change final and update the block store. An error
    /// leaves the store unusable: the caller must rebuild it by a replay.
    pub fn settle(&mut self) -> std::io::Result<()> {
        for (ino, operation) in std::mem::take(&mut self.undo).operations {
            self.store.run(ino, operation)?;
        }
        Ok(())
    }
}
