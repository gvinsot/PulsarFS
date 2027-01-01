//! Docker's VolumeDriver v1 API. All nodes mount the same PulsarFS tree.
//! Docker bind-mounts one directory per volume into each container.
//!
//! The primary knows which containers of each node use a volume, and refuses
//! to remove it. The driver always sends its complete list, which it also keeps
//! on the local disk. This makes every operation safe to repeat, and repairs
//! any lost message.
mod local;
mod stale;

use crate::fs::{
    Attr, Change, Entry, Ids, Kind, Limits, NAMESPACE, New, ROOT, Reply, Request as Op,
};
use crate::rpc::{Client, invalid};
use crate::{mount, service};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::Uri;
use axum::{Json, Router, routing::post};
use local::Local;
use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, openat, statat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Mutex, oneshot};

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Request {
    name: String,
    #[serde(rename = "ID", default)]
    id: String,
    opts: Option<HashMap<String, String>>,
}

fn valid_name(name: &str) -> bool {
    name.len() <= 255
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// A bare name is allowed only during discovery.
fn binding(arg: &OsStr) -> io::Result<(&str, Option<u64>)> {
    let arg = arg.to_str().ok_or_else(|| invalid("invalid volume name"))?;
    let (name, ino) = match arg.split_once('=') {
        None => (arg, None),
        Some((name, value)) => {
            let ino = value.parse::<u64>().map_err(invalid)?;
            if ino == 0 {
                return Err(invalid("invalid volume inode"));
            }
            (name, Some(ino))
        }
    };
    if !valid_name(name) {
        return Err(invalid("invalid volume name"));
    }
    Ok((name, ino))
}

/// Attaching or modifying a volume requires a saved inode.
fn pinned_binding(arg: &OsStr) -> io::Result<(&str, u64)> {
    let (name, Some(ino)) = binding(arg)? else {
        return Err(invalid("expected NAME=INO from docker-volumes"));
    };
    Ok((name, ino))
}

/// Look up a single component without following symbolic links.
fn directory_attr(api: &Client, parent: u64, name: &str) -> io::Result<Attr> {
    let entry = Entry {
        parent,
        name: name.into(),
    };
    let Reply::Attr(attr) = api.call(Op::Lookup(entry))? else {
        return Err(invalid("expected PulsarFS directory attributes"));
    };
    if attr.kind != Kind::Directory {
        return Err(invalid(format!("{name} is not a PulsarFS directory")));
    }
    Ok(attr)
}

fn volume_attr(api: &Client, parent: u64, name: &str, expected: Option<u64>) -> io::Result<Attr> {
    let attr = directory_attr(api, parent, name)
        .map_err(|e| invalid(format!("Cannot reach volume {name}: {e}")))?;
    if expected.is_some_and(|pin| pin != attr.ino) {
        return Err(invalid(format!(
            "PulsarFS volume {name} changed, verify it with docker-volumes"
        )));
    }
    Ok(attr)
}

fn pinned_volume<'a>(api: &Client, arg: &'a OsStr) -> io::Result<(&'a str, Attr)> {
    let (name, ino) = pinned_binding(arg)?;
    let parent = directory_attr(api, ROOT, NAMESPACE)?.ino;
    Ok((name, volume_attr(api, parent, name, Some(ino))?))
}

/// An older directory can share its counters with the rest of the tree.
#[derive(Serialize)]
struct VolumeStatus {
    ino: u64,
    uid: Option<u32>,
    gid: Option<u32>,
    mode: String,
    quota_root: u64,
    shared_quota: bool,
    bytes: u64,
    inodes: u64,
    max_bytes: u64,
    max_inodes: u64,
}

/// Read by the verified inode, never by resolving the name a second time.
fn volume_status(api: &Client, attr: &Attr) -> io::Result<VolumeStatus> {
    let Reply::Volume {
        root,
        limits,
        bytes,
        inodes,
    } = api.call(Op::Volume(attr.ino))?
    else {
        return Err(invalid("expected volume limits"));
    };
    Ok(VolumeStatus {
        ino: attr.ino,
        uid: attr.owner.map(|owner| owner.uid),
        gid: attr.owner.map(|owner| owner.gid),
        mode: format!("{:04o}", attr.mode),
        quota_root: root,
        shared_quota: root != attr.ino,
        bytes,
        inodes,
        max_bytes: limits.bytes,
        max_inodes: limits.inodes,
    })
}

/// Discover Docker bindings without opening a mount or registering a node.
pub(crate) fn discover(api: &Client, args: &[OsString], mut out: impl io::Write) -> io::Result<()> {
    let (json, names) = match args {
        [flag, names @ ..] if flag == "--json" => (true, names),
        _ => (false, args),
    };
    let parent = match directory_attr(api, ROOT, NAMESPACE) {
        Err(e) if names.is_empty() && e.kind() == io::ErrorKind::NotFound => {
            return if json { writeln!(out, "[]") } else { Ok(()) };
        }
        result => result?.ino,
    };
    // Verify a named selection in full before printing any bindings. Reuse
    // the same attributes for the JSON report and the directory identity.
    let mut seen = HashSet::new();
    let mut pins = Vec::new();
    for arg in names {
        let (name, expected) = binding(arg)?;
        if !seen.insert(name) {
            return Err(invalid(format!("duplicate volume {name}")));
        }
        pins.push((name, volume_attr(api, parent, name, expected)?));
    }
    if !json {
        if names.is_empty() {
            return list_bindings(api, parent, |name, ino| writeln!(out, "{name}={ino}"));
        }
        for (name, attr) in pins {
            writeln!(out, "{name}={}", attr.ino)?;
        }
        return Ok(());
    }

    #[derive(Serialize)]
    struct VolumeInfo {
        name: String,
        #[serde(flatten)]
        status: VolumeStatus,
    }

    // Keep stdout empty if any page, directory or quota read fails.
    let mut report = Vec::new();
    let mut add = |name: &str, attr: Attr| -> io::Result<()> {
        let status = volume_status(api, &attr)
            .map_err(|e| invalid(format!("Cannot read quota for volume {name}: {e}")))?;
        report.push(VolumeInfo {
            name: name.into(),
            status,
        });
        Ok(())
    };
    if names.is_empty() {
        // Pages only carry names and inodes. Check the directory still matches.
        list_bindings(api, parent, |name, ino| {
            add(name, volume_attr(api, parent, name, Some(ino))?)
        })?;
    } else {
        for (name, attr) in pins {
            add(name, attr)?;
        }
    }
    serde_json::to_writer(&mut out, &report)?;
    writeln!(out)
}

/// Stream directory pages without extra requests for plain listings.
fn list_bindings(
    api: &Client,
    parent: u64,
    mut visit: impl FnMut(&str, u64) -> io::Result<()>,
) -> io::Result<()> {
    service::read_dir(
        parent,
        |op| api.call(op),
        |name, ino, kind| {
            if kind == Kind::Directory
                && let Ok(name) = str::from_utf8(name)
                && valid_name(name)
            {
                visit(name, ino)?;
            }
            Ok(())
        },
    )
}

/// Change both limits on the verified inode. A concurrent replacement must
/// never redirect the change to a new directory or to an inherited quota.
pub(crate) fn limit(api: &Client, arg: &OsStr, limits: Limits) -> io::Result<()> {
    let (name, attr) = pinned_volume(api, arg)?;
    let ino = attr.ino;
    let current = volume_status(api, &attr)?;
    if current.shared_quota {
        return Err(invalid(format!("volume {name} has a shared quota")));
    }
    if (current.max_bytes, current.max_inodes) == (limits.bytes, limits.inodes) {
        return Ok(());
    }

    // The primary checks usage at commit time, including outstanding hard links.
    match api.call(Op::Change(Change::Limit { ino, limits })) {
        Ok(Reply::Done) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => Err(invalid(format!(
            "limits for {name} are below current usage, check bytes, inodes and hard links"
        ))),
        Err(e) if e.raw_os_error() != Some(libc::EIO) => Err(explain(e)),
        _ => Err(io::Error::other(format!(
            "could not confirm limits for {name}={ino}, check docker-volumes with --json before retrying"
        ))),
    }
}

/// Apply all three values in one journal entry, only to the verified directory.
pub(crate) fn access(api: &Client, arg: &OsStr, owner: Ids, mode: u16) -> io::Result<()> {
    let (name, attr) = pinned_volume(api, arg)?;
    if attr.owner == Some(owner) && attr.mode == mode {
        return Ok(());
    }

    let ino = attr.ino;
    let change = Change::SetAttr {
        ino,
        size: None,
        mode: Some(mode),
        mtime: None,
        uid: Some(owner.uid),
        gid: Some(owner.gid),
        unowned: None,
    };
    match api.call(Op::Change(change)) {
        Ok(Reply::Attr(updated))
            if updated.ino == ino && updated.owner == Some(owner) && updated.mode == mode =>
        {
            Ok(())
        }
        Err(e) if e.raw_os_error() != Some(libc::EIO) => Err(explain(e)),
        _ => Err(io::Error::other(format!(
            "could not confirm permissions for {name}={ino}, check docker-volumes with --json before retrying"
        ))),
    }
}

/// A client can attach an existing selection without managing its lifecycle.
/// Pin the inodes the launcher saw before Docker could issue any requests.
enum Volumes {
    All,
    Attached(BTreeMap<String, u64>),
}

impl Volumes {
    fn includes(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Attached(pins) => pins.contains_key(name),
        }
    }
}

fn configuration(args: &[OsString]) -> io::Result<(&Path, Volumes)> {
    let (plugin, rest) = match args {
        [path, rest @ ..] if path != "--attach" => (Path::new(path), rest),
        _ => (Path::new("/run/docker/plugins/pulsarfs.sock"), args),
    };
    let bindings = match rest {
        [] => return Ok((plugin, Volumes::All)),
        [flag, bindings @ ..] if flag == "--attach" && !bindings.is_empty() => bindings,
        _ => return Err(invalid("expected --attach NAME=INO ...")),
    };
    let mut pins = BTreeMap::new();
    for arg in bindings {
        let (name, ino) = pinned_binding(arg)?;
        if pins.insert(name.to_string(), ino).is_some() {
            return Err(invalid(format!("duplicate volume {name}")));
        }
    }
    Ok((plugin, Volumes::Attached(pins)))
}

// Repeat the list of containers for a new primary, which otherwise refuses
// to remove volumes. After a failure, do not wait that long.
const REPORT: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_secs(2);
// How often the driver looks at its own mount, and how many times in a row it
// must be missing: the table of mounts can change while it is read.
const GUARD: Duration = Duration::from_secs(3);
const MISSING: u32 = 3;

/// Resolve relative to the mounted descriptor even if a concurrent unmount
/// exposes a local directory. Existing namespaces require no write access.
fn namespace(mount: &File, volumes: &Volumes) -> io::Result<File> {
    let open = || {
        openat(
            mount,
            NAMESPACE,
            OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    };
    let fd = match open() {
        Err(rustix::io::Errno::NOENT) if matches!(volumes, Volumes::All) => {
            match mkdirat(mount, NAMESPACE, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
            open()?
        }
        result => result?,
    };
    let handle = File::from(fd);
    if handle.metadata()?.dev() != mount.metadata()?.dev() {
        return Err(invalid("foreign Docker namespace"));
    }
    Ok(handle)
}

/// Options of `docker volume create`, for example `-o size=10G -o uid=1000`.
#[derive(Default)]
struct Options {
    bytes: Option<u64>,
    inodes: Option<u64>,
    // Initial rights of the volume directory.
    uid: Option<u32>,
    gid: Option<u32>,
    mode: Option<u16>,
}

impl Options {
    fn parse(opts: HashMap<String, String>) -> io::Result<Self> {
        let mut options = Self::default();
        for (key, value) in opts {
            match key.as_str() {
                "size" => options.bytes = Some(service::size(&value)?),
                "inodes" => options.inodes = Some(value.parse().map_err(invalid)?),
                "uid" => options.uid = Some(service::id(&value)?),
                "gid" => options.gid = Some(service::id(&value)?),
                "mode" => options.mode = Some(service::mode(&value)?),
                _ => return Err(invalid(format!("unknown volume option {key:?}"))),
            }
        }
        if options.over(Limits::default()).check().is_err() {
            return Err(invalid("volume limits out of range"));
        }
        Ok(options)
    }

    /// Replace only the requested limits.
    fn over(&self, limits: Limits) -> Limits {
        Limits {
            bytes: self.bytes.unwrap_or(limits.bytes),
            inodes: self.inodes.unwrap_or(limits.inodes),
        }
    }
}

struct Driver {
    // Ordinary system calls on the mount cannot set quotas.
    api: Client,
    root: PathBuf,
    // Pin the mount and detect a detached/replaced namespace before using a path.
    handle: File,
    volumes: Volumes,
    local: Local,
    enrolled: bool,
    serial: u64,
    // The primary may not have the current list.
    dirty: bool,
    reported: Instant,
    // Log an outage only once.
    failing: bool,
}

/// Docker shows this text to the user.
fn explain(e: io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(libc::ESTALE) => io::Error::other(
            "this node was excluded from PulsarFS, stop its containers and restart the driver",
        ),
        Some(libc::EROFS) => io::Error::new(
            io::ErrorKind::ReadOnlyFilesystem,
            "PulsarFS cannot accept changes now",
        ),
        _ => e,
    }
}

impl Driver {
    fn open(
        api: Client,
        mountpoint: &Path,
        mount: &File,
        local: Local,
        volumes: Volumes,
    ) -> io::Result<Self> {
        let driver = Self {
            api,
            handle: namespace(mount, &volumes)?,
            volumes,
            root: mountpoint.join(NAMESPACE),
            local,
            enrolled: false,
            serial: 0,
            dirty: true,
            reported: Instant::now(),
            failing: false,
        };
        driver.check_mount()?;
        // Validate the entire selection before publishing the plugin socket.
        if let Volumes::Attached(pins) = &driver.volumes {
            for name in pins.keys() {
                driver.lookup(name, &driver.root.join(name))?;
            }
        }
        Ok(driver)
    }

    /// Take over the identity of this node from a previous driver process,
    /// which the primary excludes in the same step.
    fn enroll(&mut self) -> io::Result<()> {
        if self.enrolled {
            return Ok(());
        }
        let session = self.api.session()?;
        let Reply::Sessions(list) = self.api.call(Op::Sessions(None))? else {
            return Err(invalid("expected sessions"));
        };
        let node = self.local.node;
        let previous = list
            .into_iter()
            .find(|info| info.node.as_ref().is_some_and(|(id, _)| *id == node))
            .map(|info| info.session);
        self.api.call(Op::Change(Change::Enroll {
            node,
            previous,
            session,
            name: local::hostname(),
        }))?;
        self.enrolled = true;
        Ok(())
    }

    /// Send all containers of this node. The answer tells whether the list is
    /// recorded. If not, the current primary refuses to remove any volume
    /// until a later report succeeds, and so does each new primary.
    fn report(&mut self) -> io::Result<bool> {
        self.dirty = true;
        self.enroll()?;
        self.serial += 1;
        let report = Op::Report {
            serial: self.serial,
            mounts: self.local.mounts(),
        };
        let Reply::Reported(recorded) = self.api.call(report)? else {
            return Err(invalid("expected a report"));
        };
        self.dirty = !recorded;
        self.reported = Instant::now();
        Ok(recorded)
    }

    fn tick(&mut self) {
        if !self.dirty && self.reported.elapsed() < REPORT {
            return;
        }
        let result = self.report();
        let failed = result.is_err();
        if let Err(e) = result
            && !self.failing
        {
            eprintln!("docker: volumes in use not reported: {}", explain(e));
        }
        self.failing = failed;
    }

    /// Without containers, this node must not delay the removal of volumes
    /// while its driver is stopped.
    fn leave(&mut self) {
        if !self.local.is_empty() || !self.enrolled {
            return;
        }
        let result = self.report().and_then(|_| {
            self.api.call(Op::Change(Change::Leave {
                node: self.local.node,
                session: self.api.session()?,
            }))
        });
        if let Err(e) = result {
            eprintln!("docker: this node stays registered: {}", explain(e));
        }
    }

    /// A local directory, even one with the right name, is never sufficient
    /// evidence for a new container binding.
    fn lookup(&self, name: &str, path: &Path) -> io::Result<Attr> {
        let attr = directory_attr(&self.api, self.handle.metadata()?.ino(), name)?;
        if self.directory(name, path)?.ino() != attr.ino {
            return Err(invalid("PulsarFS volume changed"));
        }
        Ok(attr)
    }

    fn mount(&mut self, name: &str, id: &str, path: &Path) -> io::Result<()> {
        let ino = self.lookup(name, path)?.ino;
        let previous = self.local.add(name, id, ino)?;
        let result = self.report().and_then(|_| {
            // The volume can no longer disappear. Make sure that it did not
            // do so just before the report.
            if self.lookup(name, path)?.ino != ino {
                return Err(invalid("PulsarFS volume changed"));
            }
            self.local.commit()
        });
        if result.is_err() {
            // Docker does not unmount after an error. The primary may have
            // recorded the container, so send the list again.
            self.local.undo(name, id, previous);
            self.dirty = true;
            if let Err(e) = self.local.commit() {
                eprintln!("docker: local state not updated: {e}");
            }
        }
        result
    }

    fn unmount(&mut self, name: &str, id: &str) -> io::Result<()> {
        // Docker never repeats this after the container has stopped. With the
        // change on the local disk, the driver can finish it at any time.
        if (self.local.remove(name, id)? || self.dirty)
            && let Err(e) = self.report()
        {
            eprintln!("docker: {name} stays in use for now: {}", explain(e));
        }
        Ok(())
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        let entry = |parent| Entry {
            parent,
            name: name.as_bytes().into(),
        };
        let parent = self.handle.metadata()?.ino();
        // A new primary may still wait for this node.
        if let Err(e) = self.report() {
            eprintln!("docker: volumes in use not reported: {}", explain(e));
        }
        // Never recursively delete a shared tree.
        let remove = Op::Change(Change::Remove {
            entry: entry(parent),
            dir: true,
        });
        match self.api.call(remove) {
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                Err(io::Error::new(e.kind(), self.users(entry(parent))))
            }
            result => result.map(|_| ()),
        }
    }

    /// Why a volume cannot be removed.
    fn users(&self, entry: Entry) -> String {
        let list = |volume| match self.api.call(Op::Sessions(volume)) {
            Ok(Reply::Sessions(list)) => list,
            _ => Vec::new(),
        };
        let names = |list: Vec<crate::locks::Info>, all| {
            let nodes = list.into_iter().filter(|info| all || !info.verified);
            let names = nodes.filter_map(|info| {
                let (id, name) = info.node?;
                Some(format!("{name} ({id:032x})"))
            });
            names.collect::<Vec<_>>().join(", ")
        };
        let users = match self.api.call(Op::Lookup(entry)) {
            Ok(Reply::Attr(volume)) => names(list(Some(volume.ino)), true),
            _ => String::new(),
        };
        if !users.is_empty() {
            return format!("volume in use on {users}");
        }
        format!(
            "cannot verify that no container uses the volume, waiting for: {}",
            names(list(None), false)
        )
    }

    fn check_mount(&self) -> io::Result<()> {
        let expected = self.handle.metadata()?;
        let current = self.root.symlink_metadata()?;
        if (current.dev(), current.ino()) != (expected.dev(), expected.ino()) {
            return Err(invalid("PulsarFS mount changed"));
        }
        Ok(())
    }

    /// Check the exact directory Docker will bind against the pinned tree.
    fn directory(&self, name: &str, path: &Path) -> io::Result<fs::Metadata> {
        let pinned = statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let current = path.symlink_metadata()?;
        if !current.is_dir()
            || current.dev() != self.handle.metadata()?.dev()
            || current.ino() != pinned.st_ino
            || current.dev() != pinned.st_dev
        {
            return Err(invalid("missing or replaced PulsarFS volume directory"));
        }
        if let Volumes::Attached(pins) = &self.volumes
            && pins.get(name) != Some(&current.ino())
        {
            return Err(invalid(format!(
                "PulsarFS volume {name} changed, reconnect"
            )));
        }
        Ok(current)
    }

    fn create(&self, name: &str, path: &Path, options: &Options) -> io::Result<()> {
        if matches!(self.volumes, Volumes::All)
            && matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            let volume = Change::Make {
                entry: Entry {
                    parent: self.handle.metadata()?.ino(),
                    name: name.into(),
                },
                new: New::Volume(options.over(Limits::default())),
                mode: options.mode.unwrap_or(0o700),
                // Only root can use a volume unless the options say otherwise.
                owner: Ids {
                    uid: options.uid.unwrap_or(0),
                    gid: options.gid.unwrap_or(0),
                },
            };
            match self.api.call(Op::Change(volume)) {
                // Several nodes may race to create the same volume.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                result => return result.map(|_| ()),
            }
        }
        let metadata = self.directory(name, path)?;
        // Docker repeats this request. Accept it, but never let a different
        // size look as if it had been applied. The rights are only initial
        // values: a container may have changed them before it moved here.
        let ino = metadata.ino();
        if options.uid.is_some_and(|uid| uid != metadata.uid())
            || options.gid.is_some_and(|gid| gid != metadata.gid())
            || options
                .mode
                .is_some_and(|m| u32::from(m) != metadata.mode() & 0o7777)
        {
            eprintln!("docker: volume {name} keeps its current owner and mode");
        }
        let Reply::Volume { root, limits, .. } = self.api.call(Op::Volume(ino))? else {
            return Err(invalid("expected volume limits"));
        };
        if options.over(limits) != limits {
            return Err(invalid(
                "volume exists with other limits, change them with pulsarfs docker-limit",
            ));
        }
        if root != ino && (options.bytes.is_some() || options.inodes.is_some()) {
            return Err(invalid("volume from an older version has no own limits"));
        }
        Ok(())
    }

    fn list(&self) -> io::Result<Value> {
        let mut volumes = Vec::new();
        for entry in self.root.read_dir()? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(name) = name.to_str().filter(|n| valid_name(n))
                && self.volumes.includes(name)
                && entry.file_type()?.is_dir()
            {
                self.directory(name, &entry.path())?;
                volumes.push(json!({"Name": name, "Mountpoint": entry.path()}));
            }
        }
        Ok(json!({"Volumes": volumes, "Err": ""}))
    }

    fn request(&mut self, method: &str, body: &[u8]) -> io::Result<Value> {
        match method {
            "/Plugin.Activate" => return Ok(json!({"Implements": ["VolumeDriver"]})),
            "/VolumeDriver.Capabilities" => {
                return Ok(json!({"Capabilities": {"Scope": "global"}}));
            }
            _ => {}
        }

        // Do not depend on the backing store on Unmount. Docker must be able to
        // release a reference even while the replica is offline.
        if method != "/VolumeDriver.Unmount" {
            self.check_mount()?;
        }
        if method == "/VolumeDriver.List" {
            return self.list();
        }

        let Request { name, id, opts } = serde_json::from_slice(body).map_err(invalid)?;
        if !valid_name(&name) {
            return Err(invalid("invalid volume name"));
        }
        // A previous driver may have recorded other containers on this node.
        // Allow Docker to release them even after the selection has changed.
        if method != "/VolumeDriver.Unmount" && !self.volumes.includes(&name) {
            return Err(invalid(format!("volume {name} is not attached")));
        }
        let path = self.root.join(&name);
        match method {
            "/VolumeDriver.Create" => {
                self.create(&name, &path, &Options::parse(opts.unwrap_or_default())?)?;
            }
            "/VolumeDriver.Mount" => {
                self.mount(&name, &id, &path)?;
                return Ok(json!({"Mountpoint": path, "Err": ""}));
            }
            "/VolumeDriver.Get" | "/VolumeDriver.Path" => {
                let attr = self.lookup(&name, &path)?;
                if method == "/VolumeDriver.Get" {
                    let status = volume_status(&self.api, &attr)?;
                    return Ok(json!({
                        "Volume": {"Name": name, "Mountpoint": path, "Status": status},
                        "Err": ""
                    }));
                }
                return Ok(json!({"Mountpoint": path, "Err": ""}));
            }
            "/VolumeDriver.Unmount" => self.unmount(&name, &id)?,
            "/VolumeDriver.Remove" if matches!(self.volumes, Volumes::Attached(_)) => {
                return Err(invalid("cannot remove a volume in attach mode"));
            }
            "/VolumeDriver.Remove" => self.remove(&name)?,
            _ => return Err(invalid("unknown Docker plugin method")),
        }
        Ok(json!({"Err": ""}))
    }
}

async fn dispatch(State(driver): State<Arc<Mutex<Driver>>>, uri: Uri, body: Bytes) -> Json<Value> {
    // Filesystem calls can block on remote I/O. Serialize bookkeeping without
    // blocking HTTP connections on the runtime thread.
    let mut driver = driver.lock_owned().await;
    let result = tokio::task::spawn_blocking(move || driver.request(uri.path(), &body))
        .await
        .map_err(io::Error::other)
        .and_then(|r| r);
    Json(result.unwrap_or_else(|e| json!({"Err": explain(e).to_string()})))
}

/// Tell systemd that Docker can use the driver now.
fn notify_ready() -> io::Result<()> {
    let Some(address) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };
    let address = match address.as_bytes() {
        [b'@', name @ ..] => SocketAddr::from_abstract_name(name)?,
        _ => SocketAddr::from_pathname(address)?,
    };
    UnixDatagram::unbound()?
        .send_to_addr(b"READY=1", &address)
        .map(|_| ())
}

/// Whether Docker still finds this file system at the mount point. During an
/// outage of the primary, it does.
fn present(dir: &Path, device: u64) -> bool {
    match stale::mounted(dir) {
        Ok(Some(mount)) if mount.device == device => {
            !matches!(dir.metadata(), Err(e) if e.raw_os_error() == Some(libc::ENOTCONN))
        }
        Ok(_) => false,
        // Unknown, for example too many open files.
        Err(_) => true,
    }
}

/// Wait until the mount is gone. The process cannot repair this: only a new
/// one can mount again.
async fn guard(dir: PathBuf, device: u64) {
    let mut missing = 0;
    while missing < MISSING {
        tokio::time::sleep(GUARD).await;
        let dir = dir.clone();
        let check = tokio::task::spawn_blocking(move || present(&dir, device));
        missing = if check.await.unwrap_or(true) {
            0
        } else {
            missing + 1
        };
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn serve(api: Client, dir: &Path, args: &[OsString]) -> io::Result<()> {
    let (plugin, volumes) = configuration(args)?;
    let dir = stale::resolve(dir)?;
    if dir.to_str().is_none() {
        return Err(invalid("Docker requires a UTF-8 mount path"));
    }
    let local = Local::beside(&dir)?;
    stale::release_mount(&dir)?;
    stale::release_socket(plugin)?;
    let before = dir.metadata()?.dev();
    let session = mount::session(&api, &dir, true)?.spawn()?;
    let mount = File::open(&dir)?;
    if mount.metadata()?.dev() == before
        || rustix::fs::fstatfs(&mount)?.f_type != libc::FUSE_SUPER_MAGIC
    {
        return Err(invalid("PulsarFS mount unavailable"));
    }
    let device = mount.metadata()?.dev();
    let mut driver = Driver::open(api, &dir, &mount, local, volumes)?;
    drop(mount);
    // During an outage, the driver can still show the volumes.
    driver.tick();
    let driver = Arc::new(Mutex::new(driver));
    let app = Router::new()
        .route("/{method}", post(dispatch))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(Arc::clone(&driver));
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let listener = UnixListener::bind(plugin)?;
    fs::set_permissions(plugin, fs::Permissions::from_mode(0o600))?;
    notify_ready()?;
    eprintln!("docker {} on {}", plugin.display(), dir.display());
    let (stop, mut stopped) = oneshot::channel::<()>();
    let shared = Arc::clone(&driver);
    let reporter = tokio::spawn(async move {
        while tokio::time::timeout(TICK, &mut stopped).await.is_err() {
            let mut driver = Arc::clone(&shared).lock_owned().await;
            let _ = tokio::task::spawn_blocking(move || driver.tick()).await;
        }
    });
    let lost = Arc::new(AtomicBool::new(false));
    let (flag, watched) = (Arc::clone(&lost), dir.clone());
    let mut result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = term.recv() => (),
                _ = interrupt.recv() => (),
                () = guard(watched, device) => flag.store(true, Ordering::Relaxed),
            }
        })
        .await;
    if lost.load(Ordering::Relaxed) {
        result = Err(io::Error::other("the mount has disappeared, start again"));
    }
    fs::remove_file(plugin)?;
    drop(stop);
    let _ = reporter.await;
    let mut driver = driver.lock_owned().await;
    driver.leave();
    // Releases the directory before the unmount.
    drop(driver);
    result.and(session.umount_and_join())
}
