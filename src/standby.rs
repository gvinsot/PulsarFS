//! A standby pulls snapshots, never sends a ballot, and has no client API.
//! Only the witness can turn an inspection into an assigned data slot.
mod registry;
mod transfer;

use crate::journal::{Head, Volume};
use crate::mandate::{
    self, Action, Answer, Authority, Copy, Id, Message, Stage, load, lock_directory, random, store,
    unix_time,
};
use crate::rpc::{configure, decode, encode, invalid, receive, send};
use crate::service::{bind, size};
use registry::{Command, query};
pub(crate) use registry::{Registry, registry};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
pub(crate) use transfer::export;
use transfer::{Fetch, Info, Seal};

// A zero-length pair is invalid in voter messages. Keep the existing voter
// framing and reject peers without this extension during preparation.
pub(crate) const MAGIC: &[u8] = b"\0PulsarFS-standby/1";

/// The instance of the witness puts the authenticated host name before the
/// command. A separate frame type keeps reserves from sending it themselves.
pub(crate) const OWNED: &[u8] = b"\0PulsarFS-reserve/1";

/// Check a request that a reserve sends to a copy.
pub(crate) fn preload(frame: &[u8]) -> io::Result<Vec<u8>> {
    decode::<(String, String, Fetch)>(frame).map(|_| frame.to_vec())
}

/// Check a command that a reserve sends to the witness, and add the name that
/// the instance has authenticated. Only an operator removes registrations.
pub(crate) fn own(frame: &[u8], owner: String) -> io::Result<Vec<u8>> {
    let (version, pair, command): (String, String, Command) = decode(frame)?;
    if matches!(command, Command::Remove(_)) {
        return Err(invalid("a reserve can only prepare its own copy"));
    }
    encode(&(version, pair, (owner, command)))
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn connect(path: &Path, pair: &str, request: impl Serialize) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    configure(&stream, 3)?;
    send(&stream, MAGIC)?;
    send(&stream, &encode(&(VERSION, pair, request))?)?;
    Ok(stream)
}

fn request<T: DeserializeOwned>(stream: &UnixStream, pair: &str) -> io::Result<T> {
    let (version, requested, operation): (String, String, T) = decode(&receive(stream)?)?;
    if version != VERSION || requested != pair {
        return Err(invalid("wrong standby version or pair"));
    }
    Ok(operation)
}

fn respond<T: Serialize>(stream: &UnixStream, result: io::Result<T>) -> io::Result<()> {
    send(stream, &encode(&result.map_err(|e| e.to_string()))?)
}

fn answer<T: DeserializeOwned>(stream: &UnixStream) -> io::Result<T> {
    decode::<Result<T, String>>(&receive(stream)?)?.map_err(invalid)
}

#[derive(Clone, Serialize, Deserialize)]
struct Config {
    pair: String,
    peers: [PathBuf; 2],
    witness: PathBuf,
    rate: u64,
    disk: u128,
    ticket: u128,
    // HA 04a establishes this independent reverse route on the surviving
    // host. The original host that exported both preload routes may be lost.
    survivor: Option<PathBuf>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Report {
    seq: u64,
    verified: u64,
    latest: u64,
    free: u64,
    received: u64,
    copying: bool,
    problem: String,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let state = if !self.problem.is_empty() {
            "error"
        } else if self.copying {
            "copying"
        } else if self.verified == 0 {
            "empty"
        } else if self.latest > self.seq {
            "behind"
        } else {
            "ready"
        };
        write!(
            f,
            "preparation={state} verified_at={} seq={} lag={} free_bytes={} received_bytes={} reason={:?}",
            self.verified,
            self.seq,
            self.latest.saturating_sub(self.seq),
            self.free,
            self.received,
            self.problem
        )
    }
}

fn free(dir: &Path) -> io::Result<u64> {
    let stat = rustix::fs::statvfs(dir)?;
    let free = stat.f_bavail.saturating_mul(stat.f_frsize);
    if free < 1024 * 1024 {
        return Err(invalid("less than 1 MiB free on standby disk"));
    }
    Ok(free)
}

impl Config {
    fn info(&self, name: Id) -> io::Result<Info> {
        let info: Info = answer(&connect(&self.peers[name.slot()], &self.pair, Fetch::Info)?)?;
        if info.name != name || info.disk.is_none() {
            return Err(invalid("wrong data slot"));
        }
        Ok(info)
    }

    fn poll(&self, report: Option<Report>) -> io::Result<registry::Response> {
        query(
            &self.witness,
            &self.pair,
            Command::Poll(self.disk, self.ticket, report),
        )
    }
}

fn config(dir: &Path) -> io::Result<Config> {
    load(dir, "standby")?.ok_or_else(|| invalid("not a prepared standby"))
}

pub(crate) fn summary(dir: &Path) -> Option<String> {
    if !dir.join("standby").exists() {
        return None;
    }
    Some(match control(dir, false) {
        Ok(status) => format!(
            "online {}",
            status
                .replacen("disk=", "standby_disk=", 1)
                .replacen(" seq=", " standby_seq=", 1)
                .replacen(" reason=", " standby_reason=", 1)
        ),
        Err(_) => "offline".into(),
    })
}

fn routes(instance: &Path) -> [PathBuf; 2] {
    ["a-peer.sock", "b-peer.sock"].map(|p| instance.join(p))
}

fn control(dir: &Path, stop: bool) -> io::Result<String> {
    let stream = UnixStream::connect(dir.join("peer.sock"))?;
    configure(&stream, 5)?;
    send(&stream, MAGIC)?;
    send(&stream, &encode(&stop)?)?;
    answer(&stream)
}

fn initialize(
    dir: &Path,
    pair: &str,
    peers: [PathBuf; 2],
    witness: PathBuf,
    rate: u64,
    survivor: Option<PathBuf>,
) -> io::Result<Config> {
    let fresh = match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    let cfg = if fresh {
        Config {
            pair: pair.into(),
            peers,
            witness,
            rate,
            disk: random()?,
            ticket: 0,
            survivor,
        }
    } else {
        let cfg = config(dir)?;
        if cfg.pair != pair
            || cfg.peers != peers
            || cfg.witness != witness
            || cfg.rate != rate
            || cfg.survivor != survivor
        {
            return Err(invalid("different standby configuration"));
        }
        cfg
    };
    free(dir)?;
    if fresh {
        let _lock = lock_directory(dir)?;
        store(dir, "standby", &cfg)?;
        File::open(
            dir.canonicalize()?
                .parent()
                .ok_or_else(|| invalid("no parent"))?,
        )?
        .sync_all()?;
    }
    Ok(cfg)
}

fn register(dir: &Path, mut cfg: Config) -> io::Result<u128> {
    let pair = &cfg.pair;
    if cfg.ticket == 0 {
        let _lock = lock_directory(dir)?;
        let disks = [cfg.info(Id::A)?.disk, cfg.info(Id::B)?.disk];
        // The first election can finish just before the witness learns
        // both disk identities from the first primary heartbeat.
        let deadline = Instant::now() + mandate::LEASE;
        while query(&cfg.witness, pair, Command::List)?
            .disks
            .contains(&None)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(100));
        }
        cfg.ticket = query(&cfg.witness, pair, Command::Register(cfg.disk, disks))?.ticket;
        store(dir, "standby", &cfg)?;
    } else if cfg.poll(None)?.assignment.is_some() {
        return Err(invalid("already assigned, use standby run"));
    }
    Ok(cfg.disk)
}

fn prepare(
    dir: &Path,
    pair: &str,
    peers: [PathBuf; 2],
    witness: PathBuf,
    rate: u64,
) -> io::Result<()> {
    let disk = register(dir, initialize(dir, pair, peers, witness, rate, None)?)?;
    if control(dir, false).is_err() {
        let log = File::options()
            .create(true)
            .append(true)
            .open(dir.join("service.log"))?;
        let mut child = std::process::Command::new(std::env::current_exe()?)
            .args(["standby", "run"])
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while control(dir, false).is_err() {
            if child.try_wait()?.is_some() || Instant::now() >= deadline {
                return Err(invalid("standby did not start, see service.log"));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    println!("{disk:032x}");
    Ok(())
}

pub(crate) fn revoke(witness: &Path, pair: &str, disk: u128) -> io::Result<()> {
    query(witness, pair, Command::Remove(disk)).map(|_| ())
}

pub(crate) fn cli(action: &str, args: &[OsString]) -> io::Result<()> {
    let text = |s: &OsString| {
        s.clone()
            .into_string()
            .map_err(|_| invalid("expected UTF-8 argument"))
    };
    let rate = |idx| -> io::Result<u64> {
        let Some(arg) = args.get(idx) else {
            return Ok(0);
        };
        let rate = size(&text(arg)?)?;
        if rate == 0 {
            return Err(invalid("standby rate must be positive"));
        }
        Ok(rate)
    };
    match (action, args) {
        // Internal steps of the managed deployment. Tunnels are keyed
        // by the stable disk ID, so enrollment follows initialization.
        ("init", [dir, pair, rate]) => {
            let dir = std::path::absolute(dir)?;
            let root = dir
                .parent()
                .ok_or_else(|| invalid("missing standby root"))?;
            let cfg = initialize(
                &dir,
                &text(pair)?,
                routes(root),
                root.join("witness"),
                text(rate)?.parse().map_err(invalid)?,
                Some(root.join("peer")),
            )?;
            println!("{:032x}", cfg.disk);
        }
        ("register", [dir]) => {
            let dir = Path::new(dir);
            let disk = register(dir, config(dir)?)?;
            println!("{disk:032x}");
        }
        ("prepare", [dir] | [dir, _]) => {
            let instance = Path::new(dir).canonicalize()?;
            let pair = crate::cluster::reserve(&instance)?;
            prepare(
                &instance.join("standby"),
                &pair,
                routes(&instance),
                instance.join("witness.sock"),
                rate(1)?,
            )?;
        }
        ("prepare", [dir, pair, a, b, witness] | [dir, pair, a, b, witness, _]) => {
            prepare(
                Path::new(dir),
                &text(pair)?,
                [std::path::absolute(a)?, std::path::absolute(b)?],
                std::path::absolute(witness)?,
                rate(5)?,
            )?;
        }
        ("run", [dir]) => return run(Path::new(dir), None),
        ("member", [dir, pair, slot]) => {
            return run(Path::new(dir), Some((text(pair)?, text(slot)?.parse()?)));
        }
        ("check", [dir]) => {
            let dir = Path::new(dir);
            let status = control(dir, false)?;
            let cfg = config(dir)?;
            free(dir)?;
            let registration = cfg.poll(None)?;
            if registration.assignment.is_some() {
                return Err(invalid("already assigned"));
            }
            // During replacement the preparing host may be down. The
            // surviving data slot supplies an independent reverse route.
            if !cfg.peers.iter().chain(&cfg.survivor).any(|path| {
                let info = connect(path, &cfg.pair, Fetch::Info)
                    .and_then(|stream| answer::<Info>(&stream));
                info.is_ok_and(|i| i.disk.is_some() && i.disk == registration.disks[i.name.slot()])
            }) {
                return Err(invalid("no authorized data slot reachable"));
            }
            if let Some(seal) = load(dir, "verified")? {
                transfer::verify(dir, &cfg, &seal)?;
            }
            println!("{status}");
        }
        ("stop", [dir]) => println!("{}", control(Path::new(dir), true)?),
        ("status", [witness, pair]) => print!(
            "{}",
            query(Path::new(witness), &text(pair)?, Command::List)?.status
        ),
        ("remove", [witness, pair, disk]) => {
            let disk = u128::from_str_radix(&text(disk)?, 16).map_err(invalid)?;
            revoke(Path::new(witness), &text(pair)?, disk)?;
        }
        _ => return Err(invalid("invalid standby command, see --help")),
    }
    Ok(())
}

fn inspect(
    stream: UnixStream,
    cfg: &Config,
    dir: &Path,
    seal: Option<&Seal>,
    donor: Id,
) -> io::Result<()> {
    let mut reply = Answer {
        offer: None,
        granted: false,
        term: 0,
        proof: None,
        report: None,
        head: None,
        copy: None,
        reason: "a standby cannot vote".into(),
    };
    let result = (|| {
        let registration = cfg.poll(None)?;
        let mut active = cfg.clone();
        if let Some(path) = &cfg.survivor {
            active.peers[donor.slot()] = path.clone();
        }
        if registration.assignment.is_some()
            || active.info(donor)?.disk != registration.disks[donor.slot()]
        {
            return Err(invalid("already assigned or wrong survivor"));
        }
        free(dir)?;
        if load::<Seal>(dir, "verified")?.as_ref() != seal {
            return Err(invalid("standby seal changed"));
        }
        if let Some(seal) = seal {
            transfer::verify(dir, cfg, seal)?;
            reply.head = Some(seal.head.clone());
        }
        reply.copy = Some(Copy {
            disk: cfg.disk,
            stage: Stage::Standby(cfg.ticket),
            problem: String::new(),
        });
        Ok(())
    })();
    if let Err(e) = result {
        reply.reason = e.to_string();
    }
    send(&stream, &encode(&reply)?)
}

pub(crate) fn assigned_member(dir: &Path) -> io::Result<PathBuf> {
    let member = dir.join("member");
    if load::<Id>(dir, "assigned")?.is_none()
        || !member.join(crate::journal::MANDATE).try_exists()?
        || !member.join("reserved").try_exists()?
    {
        return Err(invalid(
            "assigned disk is missing its original ballot or reservation",
        ));
    }
    Ok(member)
}

fn serve_member(dir: &Path, cfg: &Config, slot: Id) -> io::Result<()> {
    crate::node::serve_at(
        &assigned_member(dir)?,
        dir,
        &cfg.pair,
        slot,
        cfg.survivor
            .as_ref()
            .unwrap_or(&cfg.peers[slot.other().slot()]),
        &cfg.witness,
    )
}

fn activate(dir: &Path, cfg: &Config, slot: Id, full: bool, seal: Option<&Seal>) -> io::Result<()> {
    let member = dir.join("member");
    if member.try_exists()? && !member.join("reserved").try_exists()? {
        return Err(invalid("member directory already in use"));
    }
    let mut volume = Volume::open_member(&member, &cfg.pair)?;
    if !member.join("reserved").try_exists()? {
        File::create_new(member.join("reserved"))?.sync_all()?;
    }
    mandate::reserve(&member, &cfg.pair, slot, cfg.disk)?;
    if !full {
        let seal = seal.ok_or_else(|| invalid("missing verified image"))?;
        if volume.head()?.seq == 0 {
            // Install only in this newly reserved member directory. The
            // ballot with new=true is durable before format can change.
            let pending = member.join(".pending");
            let image = seal.path(dir);
            if pending.try_exists()? {
                // A crash between link and rename is safe to resume only
                // with the exact same sealed inode.
                use std::os::unix::fs::MetadataExt;
                let a = pending.symlink_metadata()?;
                let b = image.symlink_metadata()?;
                if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
                    return Err(invalid("unexpected pending checkpoint"));
                }
            } else {
                fs::hard_link(image, &pending)?;
            }
            fs::rename(pending, member.join("format"))?;
            File::open(&member)?.sync_all()?;
            drop(volume);
            volume = Volume::open_member(&member, &cfg.pair)?;
        }
        seal.validate(cfg, &volume)?;
    } else if volume.head()?.seq != 0 {
        return Err(invalid("full rebuild requires a fresh member directory"));
    }
    store(dir, "assigned", &slot)?;
    drop(volume);
    serve_member(dir, cfg, slot)
}

fn run(dir: &Path, member: Option<(String, Id)>) -> io::Result<()> {
    let _lock = lock_directory(dir)?;
    let mut cfg = config(dir)?;
    if let Some((pair, _)) = &member {
        if *pair != cfg.pair {
            return Err(invalid("standby of another cluster"));
        }
        let parent = dir
            .parent()
            .ok_or_else(|| invalid("no instance directory"))?;
        cfg.peers = routes(parent);
        cfg.witness = parent.join("witness.sock");
    }
    let check_slot = |slot| {
        if member
            .as_ref()
            .is_some_and(|(_, expected)| *expected != slot)
        {
            return Err(invalid("standby assigned to another slot"));
        }
        Ok(())
    };
    if cfg.ticket == 0 {
        return Err(invalid("finish standby preparation first"));
    }
    if let Some(slot) = load(dir, "assigned")? {
        check_slot(slot)?;
        return serve_member(dir, &cfg, slot);
    }
    transfer::cleanup(dir, &cfg)?;
    let mut seal: Option<Seal> = load(dir, "verified")?;
    let report = Arc::new(Mutex::new(Report::default()));
    let listener = bind(&dir.join("peer.sock"))?;
    listener.set_nonblocking(true)?;
    let mut worker: Option<thread::JoinHandle<io::Result<Seal>>> = None;
    let mut next = Instant::now();
    let mut frozen = next;
    let mut connection_problem = false;
    loop {
        if !dir.try_exists()? {
            return Ok(());
        }
        if Instant::now() >= next {
            next = Instant::now()
                + if Instant::now() < frozen {
                    Duration::from_millis(200)
                } else {
                    Duration::from_secs(1)
                };
            let mut status = report.lock().unwrap().clone();
            status.free = free(dir).unwrap_or_default();
            status.verified = seal.as_ref().map_or(0, |s| s.time);
            status.seq = seal.as_ref().map_or(0, |s| s.head.seq);
            status.copying = worker.is_some();
            match cfg.poll(Some(status.clone())) {
                Ok(registration) => {
                    if let Some((slot, full)) = registration.assignment {
                        check_slot(slot)?;
                        drop(listener);
                        // Cancel a background download without waiting for
                        // an unresponsive source to time out.
                        drop(report);
                        return activate(dir, &cfg, slot, full, seal.as_ref());
                    }
                    if connection_problem {
                        status.problem.clear();
                        connection_problem = false;
                    }
                    let mut reachable = false;
                    let mut primary = None;
                    for name in [Id::A, Id::B] {
                        if let Ok(info) = cfg.info(name)
                            && info.disk == registration.disks[name.slot()]
                        {
                            reachable = true;
                            status.latest = status.latest.max(info.seq);
                            if info.primary {
                                primary = Some(name);
                            }
                        }
                    }
                    if !reachable || status.free == 0 {
                        connection_problem = true;
                        status.problem = if reachable {
                            "insufficient standby space"
                        } else {
                            "no authorized data slot reachable"
                        }
                        .into();
                    } else if let Some(name) = primary
                        && cfg.rate > 0
                        && worker.is_none()
                        && status.latest > status.seq
                        && Instant::now() >= frozen
                    {
                        let (dir, cfg, old, progress) = (
                            dir.to_path_buf(),
                            cfg.clone(),
                            seal.clone(),
                            Arc::downgrade(&report),
                        );
                        worker = Some(thread::spawn(move || {
                            transfer::refresh(
                                &dir,
                                &cfg,
                                &cfg.peers[name.slot()],
                                old.as_ref(),
                                &progress,
                            )
                        }));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(e),
                Err(e) => {
                    connection_problem = true;
                    status.problem = e.to_string();
                }
            }
            let mut current = report.lock().unwrap();
            status.received = current.received;
            *current = status;
        }
        if worker.as_ref().is_some_and(|job| job.is_finished()) {
            match worker
                .take()
                .unwrap()
                .join()
                .map_err(|_| invalid("standby worker stopped"))?
            {
                Ok(new) if Instant::now() >= frozen => {
                    store(dir, "verified", &new)?;
                    if let Some(old) = seal.replace(new) {
                        fs::remove_file(old.path(dir))?;
                    }
                    report.lock().unwrap().problem.clear();
                }
                Ok(new) => fs::remove_file(new.path(dir))?,
                Err(e) => report.lock().unwrap().problem = e.to_string(),
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                configure(&stream, 3)?;
                let Ok(bytes) = receive(&stream) else {
                    continue;
                };
                if bytes == MAGIC {
                    let Ok(stop) = receive(&stream).and_then(|b| decode::<bool>(&b)) else {
                        continue;
                    };
                    let status = format!("disk={:032x} {}", cfg.disk, report.lock().unwrap());
                    let _ = respond(&stream, Ok(status));
                    if stop {
                        return Ok(());
                    }
                } else if let Ok(message) = decode::<Message>(&bytes)
                    && message.pair == cfg.pair
                    && matches!(message.action, Action::Inspect(disk) if disk == cfg.disk)
                {
                    next = Instant::now();
                    frozen = Instant::now() + Duration::from_secs(crate::rpc::MAINTENANCE_TIMEOUT);
                    let (dir, cfg, seal) = (dir.to_path_buf(), cfg.clone(), seal.clone());
                    thread::spawn(move || {
                        if let Err(e) = inspect(stream, &cfg, &dir, seal.as_ref(), message.node) {
                            eprintln!("standby inspection: {e}");
                        }
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40))
            }
            Err(e) => return Err(e),
        }
    }
}
