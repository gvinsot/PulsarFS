//! What a Docker node must remember while its driver is stopped: its identity
//! in the shared tree, and the containers that use a volume. Docker does not
//! repeat this information after a restart of the driver.
use crate::locks::{MAX_ID, MAX_MOUNTS, Mounts};
use crate::rpc::invalid;
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

const STATE: &str = "state.json";

#[derive(Serialize, Deserialize)]
struct Mount {
    volume: String,
    id: String,
    ino: u64,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    node: String,
    machine: String,
    boot: String,
    mounts: Vec<Mount>,
}

pub(super) struct Local {
    dir: PathBuf,
    // Also the lock that excludes a second driver with the same identity.
    handle: File,
    pub node: u128,
    machine: String,
    boot: String,
    // Volume name and Docker's mount ID, with the directory they refer to.
    mounts: BTreeMap<(String, String), u64>,
}

fn line(path: &str) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

pub(super) fn hostname() -> String {
    // Linux limits it to 64 bytes.
    line("/proc/sys/kernel/hostname").unwrap_or_default()
}

impl Local {
    /// Next to the mount point, because each driver needs its own.
    pub fn beside(mountpoint: &Path) -> io::Result<Self> {
        let mut dir = mountpoint.as_os_str().to_owned();
        dir.push(".state");
        // Virtual machines copied from one image usually differ here.
        let machine = line("/etc/machine-id").unwrap_or_default();
        let boot = line("/proc/sys/kernel/random/boot_id")?;
        Self::open(Path::new(&dir), machine, boot)
    }

    pub fn open(dir: &Path, machine: String, boot: String) -> io::Result<Self> {
        match DirBuilder::new().mode(0o700).create(dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            result => {
                result?;
                File::open(dir.canonicalize()?.parent().unwrap())?.sync_all()?;
            }
        }
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let handle = File::from(rustix::fs::open(dir, flags, Mode::empty())?);
        handle.try_lock().map_err(|e| match e {
            fs::TryLockError::WouldBlock => invalid("another driver uses this mount point"),
            fs::TryLockError::Error(e) => e,
        })?;
        let mut local = Self {
            dir: dir.into(),
            handle,
            node: 0,
            machine,
            boot,
            mounts: BTreeMap::new(),
        };
        match fs::read(dir.join(STATE)) {
            Ok(bytes) => {
                let saved: Saved = serde_json::from_slice(&bytes).map_err(invalid)?;
                if saved.machine == local.machine {
                    local.node = u128::from_str_radix(&saved.node, 16).map_err(invalid)?;
                    // No container survives a restart of the computer.
                    if saved.boot == local.boot {
                        let mounts = saved.mounts.into_iter();
                        local.mounts = mounts.map(|m| ((m.volume, m.id), m.ino)).collect();
                    }
                } else {
                    eprintln!("docker: state of another computer, using a new node ID");
                }
            }
            // Never replace a state that cannot be read: it may list containers.
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            Err(_) => (),
        }
        while local.node == 0 {
            let mut id = [0; 16];
            File::open("/dev/urandom")?.read_exact(&mut id)?;
            local.node = u128::from_ne_bytes(id);
        }
        local.save()?;
        Ok(local)
    }

    fn save(&self) -> io::Result<()> {
        let mounts = self.mounts.iter().map(|((volume, id), &ino)| Mount {
            volume: volume.clone(),
            id: id.clone(),
            ino,
        });
        let saved = Saved {
            node: format!("{:032x}", self.node),
            machine: self.machine.clone(),
            boot: self.boot.clone(),
            mounts: mounts.collect(),
        };
        let temp = self.dir.join("state.new");
        let mut file = File::create(&temp)?;
        file.write_all(&serde_json::to_vec(&saved)?)?;
        file.sync_all()?;
        fs::rename(temp, self.dir.join(STATE))?;
        self.handle.sync_all()
    }

    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty()
    }

    pub fn mounts(&self) -> Mounts {
        let mounts = self.mounts.iter();
        mounts.map(|((_, id), &ino)| (ino, id.clone())).collect()
    }

    /// Add a container in memory. Return what to pass to `undo`.
    pub fn add(&mut self, volume: &str, id: &str, ino: u64) -> io::Result<Option<u64>> {
        if id.len() > MAX_ID {
            return Err(invalid("mount ID too long"));
        }
        let key = (volume.to_string(), id.to_string());
        if self.mounts.len() >= MAX_MOUNTS && !self.mounts.contains_key(&key) {
            return Err(invalid("too many mounted volumes on this node"));
        }
        Ok(self.mounts.insert(key, ino))
    }

    pub fn undo(&mut self, volume: &str, id: &str, previous: Option<u64>) {
        let key = (volume.to_string(), id.to_string());
        match previous {
            Some(ino) => self.mounts.insert(key, ino),
            None => self.mounts.remove(&key),
        };
    }

    pub fn commit(&self) -> io::Result<()> {
        self.save()
    }

    /// Remove a container durably. Return whether it was present.
    pub fn remove(&mut self, volume: &str, id: &str) -> io::Result<bool> {
        let key = (volume.to_string(), id.to_string());
        let Some(ino) = self.mounts.remove(&key) else {
            return Ok(false);
        };
        self.save().inspect_err(|_| {
            self.mounts.insert(key, ino);
        })?;
        Ok(true)
    }
}
