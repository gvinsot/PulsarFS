//! Docker's VolumeDriver v1 API. All nodes mount the same PulsarFS tree.
//! Docker bind-mounts one directory per volume into each container.
use crate::fs::{Change, Entry, Ids, Kind, Limits, New, Reply, Request as Op};
use crate::rpc::{Client, invalid};
use crate::{mount, service};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::Uri;
use axum::{Json, Router, routing::post};
use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, openat, statat, unlinkat};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Mutex;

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

const NAMESPACE: &str = ".pulsarfs-docker";

/// Resolve relative to the mounted descriptor even if a concurrent unmount
/// exposes a local directory. Existing namespaces require no write access.
fn namespace(mount: &File) -> io::Result<File> {
    let open = || {
        openat(
            mount,
            NAMESPACE,
            OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    };
    let fd = match open() {
        Err(rustix::io::Errno::NOENT) => {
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
    users: HashMap<String, HashSet<String>>,
}

impl Driver {
    fn open(api: Client, mountpoint: &Path, mount: &File) -> io::Result<Self> {
        let driver = Self {
            api,
            handle: namespace(mount)?,
            root: mountpoint.join(NAMESPACE),
            users: HashMap::new(),
        };
        driver.check_mount()?;
        Ok(driver)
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
        Ok(current)
    }

    fn create(&self, name: &str, path: &Path, options: &Options) -> io::Result<()> {
        if matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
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
                "volume exists with other limits, change them with pulsarfs limit",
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

        // Do not touch the backing store on Unmount. Docker must be able to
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
        let path = self.root.join(&name);
        match method {
            "/VolumeDriver.Create" => {
                self.create(&name, &path, &Options::parse(opts.unwrap_or_default())?)?;
            }
            "/VolumeDriver.Get" | "/VolumeDriver.Mount" | "/VolumeDriver.Path" => {
                // A local directory, even one with the right name, is never
                // sufficient evidence for a new container binding.
                let lookup = Op::Lookup(Entry {
                    parent: self.handle.metadata()?.ino(),
                    name: name.as_bytes().into(),
                });
                let Reply::Attr(volume) = self.api.call(lookup)? else {
                    return Err(invalid("expected PulsarFS volume attributes"));
                };
                if volume.kind != Kind::Directory
                    || self.directory(&name, &path)?.ino() != volume.ino
                {
                    return Err(invalid("PulsarFS volume changed"));
                }
                if method == "/VolumeDriver.Get" {
                    return Ok(json!({"Volume": {"Name": name, "Mountpoint": path}, "Err": ""}));
                }
                if method == "/VolumeDriver.Mount" {
                    self.users.entry(name).or_default().insert(id);
                }
                return Ok(json!({"Mountpoint": path, "Err": ""}));
            }
            "/VolumeDriver.Unmount" => {
                if let Some(users) = self.users.get_mut(&name) {
                    users.remove(&id);
                    if users.is_empty() {
                        self.users.remove(&name);
                    }
                }
            }
            "/VolumeDriver.Remove" => {
                if self.users.contains_key(&name) {
                    return Err(invalid("volume in use on this node"));
                }
                // Never recursively delete a shared tree.
                match unlinkat(&self.handle, name.as_str(), AtFlags::REMOVEDIR) {
                    Err(rustix::io::Errno::NOENT) => {}
                    result => result?,
                }
            }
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
    Json(result.unwrap_or_else(|e| json!({"Err": e.to_string()})))
}

#[tokio::main(flavor = "current_thread")]
pub async fn serve(api: Client, dir: &Path, plugin: &Path) -> io::Result<()> {
    let dir = dir.canonicalize()?;
    if dir.to_str().is_none() {
        return Err(invalid("Docker requires a UTF-8 mount path"));
    }
    let before = dir.metadata()?.dev();
    let session = mount::session(&api, &dir, true)?.spawn()?;
    let mount = File::open(&dir)?;
    if mount.metadata()?.dev() == before
        || rustix::fs::fstatfs(&mount)?.f_type != libc::FUSE_SUPER_MAGIC
    {
        return Err(invalid("PulsarFS mount unavailable"));
    }
    let driver = Driver::open(api, &dir, &mount)?;
    drop(mount);
    let app = Router::new()
        .route("/{method}", post(dispatch))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(Arc::new(Mutex::new(driver)));
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let listener = UnixListener::bind(plugin)?;
    fs::set_permissions(plugin, fs::Permissions::from_mode(0o600))?;
    eprintln!("docker {} on {}", plugin.display(), dir.display());
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = term.recv() => (),
                _ = interrupt.recv() => (),
            }
        })
        .await;
    fs::remove_file(plugin)?;
    session.umount_and_join()?;
    result
}
