//! What a driver that was killed leaves behind: a dead mount and a socket that
//! nobody serves. Only remove them if they certainly belong to this driver.
use crate::rpc::invalid;
use rustix::fs::{Dev, makedev};
use rustix::mount::{UnmountFlags, unmount};
use rustix::process::geteuid;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Mount {
    pub device: Dev,
    /// The mount belongs to PulsarFS and this user.
    own: bool,
}

/// Spaces and some other bytes appear as `\040` in this file.
fn unescape(text: &str) -> PathBuf {
    let mut bytes = text.as_bytes();
    let mut out = Vec::new();
    while let [first, rest @ ..] = bytes {
        let code = rest.get(..3).filter(|_| *first == b'\\');
        let code = code.and_then(|code| std::str::from_utf8(code).ok());
        if let Some(byte) = code.and_then(|code| u8::from_str_radix(code, 8).ok()) {
            out.push(byte);
            bytes = &rest[3..];
        } else {
            out.push(*first);
            bytes = rest;
        }
    }
    std::ffi::OsString::from_vec(out).into()
}

/// The visible mount at this directory in the text of `mountinfo`. Later ones
/// cover earlier ones.
fn find(text: &str, dir: &Path, uid: u32) -> Option<Mount> {
    text.lines().rev().find_map(|line| {
        let (place, source) = line.split_once(" - ")?;
        let place: Vec<_> = place.split(' ').collect();
        if unescape(place.get(4)?) != dir {
            return None;
        }
        let (major, minor) = place[2].split_once(':')?;
        let source: Vec<_> = source.split(' ').collect();
        let user = format!("user_id={uid}");
        Some(Mount {
            device: makedev(major.parse().ok()?, minor.parse().ok()?),
            own: matches!(source[..], ["fuse", "pulsarfs", options]
                if options.split(',').any(|option| option == user)),
        })
    })
}

/// Read the mount table. This never waits for a file system.
pub(super) fn mounted(dir: &Path) -> io::Result<Option<Mount>> {
    let text = fs::read_to_string("/proc/self/mountinfo")?;
    Ok(find(&text, dir, geteuid().as_raw()))
}

/// The canonical path of a mount point, also if its file system is dead.
pub(super) fn resolve(dir: &Path) -> io::Result<PathBuf> {
    match dir.canonicalize() {
        Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => {
            let dir = std::path::absolute(dir)?;
            let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
                return Err(e);
            };
            Ok(parent.canonicalize()?.join(name))
        }
        result => result,
    }
}

/// Detach the dead mounts of earlier drivers. The caller holds the lock of
/// this mount point, so no other driver can be about to use it.
pub(super) fn release_mount(dir: &Path) -> io::Result<()> {
    while let Some(mount) = mounted(dir)? {
        let dead = matches!(dir.metadata(), Err(e) if e.raw_os_error() == Some(libc::ENOTCONN));
        if !mount.own || !dead {
            return Err(invalid(format!(
                "{} is already a mount point that is still in use or not from PulsarFS",
                dir.display()
            )));
        }
        eprintln!("docker: removing the dead mount on {}", dir.display());
        unmount(dir, UnmountFlags::DETACH | UnmountFlags::NOFOLLOW)?;
    }
    Ok(())
}

/// Remove a socket that a killed driver has left.
pub(super) fn release_socket(path: &Path) -> io::Result<()> {
    let found = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    if !found.file_type().is_socket() || found.uid() != geteuid().as_raw() {
        return Err(invalid(format!(
            "{} exists and is not a socket of this user",
            path.display()
        )));
    }
    match UnixStream::connect(path) {
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            eprintln!("docker: removing the stale socket {}", path.display());
            fs::remove_file(path)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("another driver serves {}", path.display()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn only_the_visible_mount_of_this_user_counts() {
        let text = "\
22 1 8:1 / / rw - ext4 /dev/sda1 rw
40 22 0:50 / /srv/a\\040b rw shared:7 - fuse pulsarfs rw,user_id=0,group_id=0,allow_other
41 40 0:51 / /srv/a\\040b rw - fuse other rw,user_id=0
42 22 0:52 / /srv/c rw shared:1 master:2 - fuse pulsarfs rw,user_id=7,group_id=0
";
        let find = |dir: &str, uid| find(text, Path::new(dir), uid);
        let mount = |minor, own| {
            Some(Mount {
                device: makedev(0, minor),
                own,
            })
        };
        assert_eq!(find("/srv/a b", 0), mount(51, false));
        assert_eq!(find("/srv/c", 7), mount(52, true));
        assert_eq!(find("/srv/c", 0), mount(52, false));
        assert_eq!(find("/srv", 0), None);
        assert!(mounted(Path::new("/")).unwrap().is_some_and(|m| !m.own));
        assert!(release_mount(Path::new("/")).is_err());
    }

    #[test]
    fn only_an_abandoned_socket_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("plugin.sock");
        release_socket(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let error = release_socket(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        drop(listener);
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(release_socket(&link).is_err());
        assert!(path.exists());
        release_socket(&path).unwrap();
        assert!(!path.exists());
        fs::write(&path, "file").unwrap();
        assert!(release_socket(&path).is_err());
        assert!(path.exists());
    }
}
