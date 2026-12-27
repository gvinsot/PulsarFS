//! Quota domains. A volume is a directory with its own byte and inode limits.
//! Every inode belongs to the volume of the directory it was created in, and
//! neither renames nor hard links can cross that boundary (EXDEV). The root
//! directory is a volume too, so older trees keep a single shared domain.
use super::{BLOCK_SIZE, CAPACITY, EXTRA_LINKS, INODES, Node, Result};
use serde::{Deserialize, Serialize};

// These bound the memory an administrator can commit with a single command:
// one bitmap bit per block, and the inode table with its names.
pub const MAX_CAPACITY: u64 = 1 << 40;
pub const MAX_INODES: u64 = 1 << 20;
pub const MAX_VOLUMES: usize = 4096;
const _: () = assert!(MAX_CAPACITY.is_multiple_of(BLOCK_SIZE));

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub bytes: u64,
    pub inodes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: CAPACITY,
            inodes: INODES,
        }
    }
}

impl Limits {
    pub fn check(&self) -> Result<()> {
        if (1..=MAX_CAPACITY).contains(&self.bytes) && (1..=MAX_INODES).contains(&self.inodes) {
            Ok(())
        } else {
            Err(libc::EINVAL)
        }
    }

    /// Hard links in addition to one name per inode. This bounds the memory
    /// used by names, which the inode limit alone does not.
    pub fn extra_links(&self) -> u64 {
        EXTRA_LINKS.max(self.inodes / 2)
    }
}

/// Limits and current use of one volume, including its own directory and
/// all deleted inodes that have not been reclaimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Domain {
    pub limits: Limits,
    pub bytes: u64,
    pub inodes: u64,
    pub links: u64,
}

impl Domain {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            bytes: 0,
            inodes: 0,
            links: 0,
        }
    }

    /// Whether the current use would also be acceptable under `limits`.
    pub fn fits(&self, limits: &Limits) -> bool {
        self.bytes <= limits.bytes
            && self.inodes <= limits.inodes
            && self.links <= limits.extra_links()
    }

    pub fn charge(&mut self, node: &Node) -> Result<()> {
        if self.inodes >= self.limits.inodes
            || node.size > self.limits.bytes - self.bytes
            || node.extra_links() > self.limits.extra_links() - self.links
        {
            return Err(libc::ENOSPC);
        }
        self.inodes += 1;
        self.bytes += node.size;
        self.links += node.extra_links();
        Ok(())
    }

    pub fn release(&mut self, node: &Node) {
        self.inodes -= 1;
        self.bytes -= node.size;
        self.links -= node.extra_links();
    }
}
