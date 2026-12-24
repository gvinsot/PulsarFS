//! Resolve command-line paths inside a single snapshot of the volume. FUSE
//! leaves path traversal to Linux and requests each link target separately.
use super::{Node, NodeKind, ROOT, Result, Tree, check_name};

const PATH_MAX: usize = libc::PATH_MAX as usize;
const MAX_SYMLINKS: usize = 40;

pub(super) fn check_target(path: &[u8]) -> Result<()> {
    if path.is_empty() {
        return Err(libc::ENOENT);
    }
    if path.len() >= PATH_MAX {
        return Err(libc::ENAMETOOLONG);
    }
    if path.contains(&0) {
        return Err(libc::EINVAL);
    }
    Ok(())
}

impl Tree {
    pub(super) fn resolve(&self, path: &[u8], follow: bool) -> Result<&Node> {
        check_target(path)?;
        let root = self.directory(ROOT)?;
        let mut current = root;
        let mut followed = 0;
        // Keep empty components so that a trailing slash requires a directory.
        // Each component accounts for one separator or the final NUL byte.
        let mut pending: Vec<_> = path.rsplit(|&b| b == b'/').collect();
        let mut bytes = path.len() + 1;
        while let Some(name) = pending.pop() {
            bytes -= name.len() + 1;
            if !current.is_dir() {
                return Err(libc::ENOTDIR);
            }
            match name {
                b"" | b"." => continue,
                b".." => {
                    current = self.directory(current.parent)?;
                    continue;
                }
                _ => check_name(name)?,
            }
            let ino = current.children.get(name).ok_or(libc::ENOENT)?;
            let child = self.node(*ino)?;
            if let NodeKind::Symlink(target) = &child.kind
                && (follow || !pending.is_empty())
            {
                followed += 1;
                if followed > MAX_SYMLINKS {
                    return Err(libc::ELOOP);
                }
                bytes += target.len() + 1;
                if bytes > PATH_MAX {
                    return Err(libc::ENAMETOOLONG);
                }
                // A relative target starts at the directory containing this
                // name, even if a different hard link was attached last.
                if target.starts_with(b"/") {
                    current = root;
                }
                pending.extend(target.rsplit(|&b| b == b'/'));
            } else {
                current = child;
            }
        }
        Ok(current)
    }
}
