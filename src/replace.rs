//! Coordinate an operator (or an automatic selector) on the elected host.
//! The CLI owns deployment. Only the serving volume thread can authorize a
//! change, using the same witness decision and rebuild as a prepared disk.
mod host;

use crate::fs::{Reply, Request};
use crate::mandate::{Id, Status};
use crate::rpc::{call, configure, decode, invalid, receive, send};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Serialize, Deserialize)]
pub struct Plan {
    pub pair: String,
    pub member: Id,
    pub term: u64,
    pub instance: u128,
    pub disk: u128,
    pub old: Option<u128>,
    pub witness: PathBuf,
    pub volumes: Vec<Vec<u8>>,
    pub bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Install {
    pub term: u64,
    pub old: Option<u128>,
    pub disk: u128,
    pub name: Id,
}

// The zero-length pair is invalid in all voter messages. This probe cannot
// cast a vote, learn a disk or refresh a promise, including during dry runs.
pub const PROBE: &[u8] = b"\0PulsarFS-route-1";

pub fn probe(path: &Path) -> io::Result<u128> {
    let stream = UnixStream::connect(path)?;
    configure(&stream, 2)?;
    send(&stream, PROBE)?;
    decode(&receive(&stream)?)
}

pub fn route(dir: &Path, disk: u128) -> PathBuf {
    dir.join(format!(".ha/{disk:032x}/peer"))
}

pub fn switch(link: &Path, target: &Path) -> io::Result<()> {
    if !link.is_symlink() && link.try_exists()? {
        return Err(invalid("foreign file at peer route"));
    }
    let tmp = link.with_extension("next");
    if tmp.is_symlink() {
        fs::remove_file(&tmp)?;
    }
    symlink(std::path::absolute(target)?, &tmp)?;
    fs::rename(tmp, link)?;
    File::open(link.parent().unwrap())?.sync_all()
}

// All consumers (election, heartbeat, relay and replication) follow the same
// private link. Keep a managed route across an ordinary service restart.
pub fn initialize(dir: &Path, peer: &Path) -> io::Result<PathBuf> {
    let private = dir.join(".ha");
    if !private.is_dir() {
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        File::open(dir)?.sync_all()?;
    }
    if private.is_symlink() {
        return Err(invalid("unexpected symlink for .ha"));
    }
    let link = private.join("peer");
    let base = std::path::absolute(&private)?;
    if !fs::read_link(&link).is_ok_and(|p| p.starts_with(base)) {
        switch(&link, peer)?;
    }
    Ok(link)
}

fn status(api: &Path) -> io::Result<Status> {
    let Reply::Status(status) = call(api, Request::Status)? else {
        return Err(invalid("expected node status"));
    };
    Ok(status)
}

fn elected(api: &Path, lost: Id) -> io::Result<Plan> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let s = status(api)?;
        if s.role == "primary" {
            if s.primary == Some(lost) {
                return Err(invalid("cannot replace the elected source"));
            }
            if let Reply::ReplacementPlan(plan) = call(api, Request::ReplacementPlan)? {
                return Ok(plan);
            }
            return Err(invalid("incompatible survivor"));
        }
        if Instant::now() >= deadline {
            return Err(invalid(format!("no elected source: {s}")));
        }
        thread::sleep(Duration::from_millis(300));
    }
}

// Count the actual checkpoint and journal files outside the volume thread.
// Allow for working blocks, per-file allocation, the binary and a reserve.
// Concurrent degraded writes can still exhaust a disk during the transfer.
fn required(dir: &Path, plan: &Plan) -> io::Result<u64> {
    let mut total = fs::metadata("/proc/self/exe")?.len() + 16 * 1024 * 1024;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_name() == "format" || path.extension().is_some_and(|ext| ext == "log") {
            total = total
                .saturating_add(entry.metadata()?.len())
                .saturating_add(4096);
        }
    }
    Ok(total.saturating_add(plan.bytes))
}

#[derive(Default)]
struct Progress {
    last: Option<(Instant, u64, u64)>,
}

impl Progress {
    fn show(&mut self, source: &Status, target: &Status) {
        let lag = source.seq.saturating_sub(target.seq);
        let mut eta = "unknown".to_string();
        let mut transfer = "waiting".to_string();
        if let Some((done, total)) = target.transfer.or(source.transfer) {
            transfer = format!("{done}/{total}");
            if let Some((start, previous, size)) = self.last
                && total == size
                && done > previous
            {
                let seconds = (total - done) as f64 * start.elapsed().as_secs_f64()
                    / (done - previous) as f64;
                eta = format!("{:.0}s", seconds.ceil());
            } else {
                self.last = Some((Instant::now(), done, total));
            }
        }
        println!(
            "transfer={transfer} lag={lag} eta={eta} stage={} source={:?} target={:?}",
            target.role, source.reason, target.reason
        );
    }
}

// An authorization reply may be lost after the durable roster change.
// Inspect the new mandate on the same survivor before resuming the wait.
fn refresh(api: &Path, plan: &mut Plan, disk: u128) -> io::Result<()> {
    let lost = match plan.member {
        Id::A => Id::B,
        Id::B => Id::A,
    };
    let next = elected(api, lost)?;
    if next.pair != plan.pair || next.disk != plan.disk || next.old != Some(disk) {
        return Err(invalid("replacement is not confirmed on this survivor"));
    }
    *plan = next;
    Ok(())
}

fn monitor(api: &Path, remote: &Path, plan: &mut Plan, disk: u128) -> io::Result<()> {
    let mut progress = Progress::default();
    loop {
        let source = status(api)?;
        if source.role != "primary" || source.term != plan.term || source.disk != Some(plan.disk) {
            refresh(api, plan, disk)?;
            continue;
        }
        let target = status(remote)
            .map_err(|_| invalid("target unavailable, repeat the same command to resume"))?;
        if target.disk != Some(disk) {
            return Err(invalid("target disk changed"));
        }
        progress.show(&source, &target);
        if source.copies == 2
            && source.confirmed == Some(source.seq)
            && target.role == "replica"
            && target.term == source.term
            && target.confirmed.is_some_and(|seq| seq >= source.seq)
        {
            return Ok(());
        }
        if target.role == "damaged" || target.reason.contains("No space left") {
            return Err(io::Error::other(target.reason));
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// Install a reserve through the same inventory and private routes as
/// replacement. Registration never changes the roster or a peer link.
pub fn standby(action: &str, args: &[OsString]) -> io::Result<()> {
    let usage = || invalid("node (prepare|check|remove) HOST [--config FILE] [--preload RATE]");
    let [host, rest @ ..] = args else {
        return Err(usage());
    };
    let host = host.to_str().ok_or_else(usage)?;
    let mut file = Path::new("/etc/pulsarfs/replace.json");
    let mut rate = 0;
    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        let value = flags.next().ok_or_else(usage)?;
        if flag == "--config" {
            file = Path::new(value);
        } else if action == "prepare" && flag == "--preload" {
            rate = crate::service::size(value.to_str().ok_or_else(usage)?)?;
            if rate == 0 {
                return Err(usage());
            }
        } else {
            return Err(usage());
        }
    }
    let cfg: host::Config = serde_json::from_slice(&fs::read(file)?).map_err(invalid)?;
    let target = cfg.select(host)?;
    let dir = Path::new(&cfg.source.volume);
    let api = Path::new(&cfg.source.sockets).join("api.sock");
    let lock = File::open(dir.join(".ha"))?;
    lock.try_lock()
        .map_err(|_| invalid("management operation already in progress"))?;
    let Reply::ReplacementPlan(plan) = call(&api, Request::ReplacementPlan)? else {
        return Err(invalid("run on the elected primary"));
    };
    let inspected = target.inspect(&cfg, &plan, plan.member.other(), probe(&plan.witness)?)?;
    if inspected.disk.is_some() && !inspected.standby {
        return Err(invalid("target already holds a data node"));
    }
    if action == "prepare" {
        if status(&api)?.copies != 2 || inspected.free < required(dir, &plan)? {
            return Err(invalid(
                "preparation needs both copies and sufficient target space",
            ));
        }
        println!("{}", target.reserve(&cfg, &plan, rate)?);
    } else {
        let disk = inspected
            .disk
            .ok_or_else(|| invalid("standby not prepared"))?;
        if action == "check" {
            println!("{}", target.check("check", disk)?);
        } else {
            crate::standby::revoke(&plan.witness, &plan.pair, disk)?;
            target.retire(&cfg, disk)?;
        }
    }
    Ok(())
}

pub fn run(args: &[OsString]) -> io::Result<()> {
    let usage = || invalid("node replace (a|b) HOST [--config FILE] [--dry-run]");
    let [slot, host, rest @ ..] = args else {
        return Err(usage());
    };
    let slot = slot
        .to_str()
        .ok_or_else(usage)?
        .to_ascii_lowercase()
        .parse()?;
    let host = host.to_str().ok_or_else(usage)?;
    let mut file = Path::new("/etc/pulsarfs/replace.json");
    let mut flags = rest.iter();
    let mut dry = false;
    while let Some(flag) = flags.next() {
        if flag == "--dry-run" {
            dry = true;
        } else if flag == "--config" {
            file = Path::new(flags.next().ok_or_else(usage)?);
        } else {
            return Err(usage());
        }
    }
    let cfg: host::Config = serde_json::from_slice(&fs::read(file)?).map_err(invalid)?;
    let target = cfg.select(host)?;
    let dir = Path::new(&cfg.source.volume);
    let api = Path::new(&cfg.source.sockets).join("api.sock");
    let private = dir.join(".ha");
    let lock = File::open(&private)?;
    let job = private.join("job");
    if !dry {
        // One lock per surviving voter, shared by automatic and manual callers.
        // An observer never starts another operation after waiting.
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::Error(e)) => return Err(e),
                Err(fs::TryLockError::WouldBlock) => {
                    println!("replacement in progress: {}", status(&api)?);
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }
    let mut plan = elected(&api, slot)?;
    let witness = probe(&plan.witness)?;
    let inspected = target.inspect(&cfg, &plan, slot, witness)?;
    let (free, credit, prepared) = (inspected.free, inspected.credit, inspected.disk);
    let required = required(dir, &plan)?.saturating_sub(credit);
    let volumes = plan
        .volumes
        .iter()
        .map(|name| String::from_utf8_lossy(name))
        .collect::<Vec<_>>();
    println!(
        "pair={} source={} term={} lost={slot} target={host} path={} filesystem={} volumes={volumes:?} required={required} available={free}",
        plan.pair, plan.member, plan.term, target.dir, target.uuid
    );
    let key = |disk: u128| format!("{slot} {host} {} {disk:032x}", target.dir);
    let current = private.join("current");
    let requested = prepared.map(key);
    let pending = job.try_exists()?;
    if pending && Some(fs::read_to_string(&job)?) != requested {
        return Err(invalid(format!(
            "another replacement is pending: {}",
            status(&api)?
        )));
    }
    if !pending && status(&api)?.copies == 2 {
        if let Some(id) = prepared
            && Some(id) == plan.old
            && fs::read_to_string(current.as_path()).is_ok_and(|s| Some(s) == requested)
        {
            if !dry {
                monitor(&api, &route(dir, id).with_file_name("api"), &mut plan, id)?;
                println!("copies=2 synchronous lag=0 eta=0s disk={id:032x}");
            }
            return Ok(());
        }
        // The last heartbeat can predate the loss. Wait out that promise.
        thread::sleep(crate::mandate::LEASE);
        if status(&api)?.copies == 2 {
            return Err(invalid("both copies are already online"));
        }
    }
    if free < required {
        return Err(invalid("insufficient space on target"));
    }
    if dry {
        println!("dry run, no changes");
        return Ok(());
    }

    let disk = target.provision(&cfg, &plan, slot, witness, &inspected)?;
    let remote = route(dir, disk).with_file_name("api");
    if !inspected.standby {
        let deadline = Instant::now() + Duration::from_secs(30);
        let copy = loop {
            if let Ok(Reply::Identity {
                pair,
                member,
                status,
            }) = call(&remote, Request::Discover)
            {
                if pair != plan.pair || member != slot || status.disk != Some(disk) {
                    return Err(invalid("wrong pair, slot or disk on the target API"));
                }
                break status;
            }
            if Instant::now() >= deadline {
                return Err(invalid("new node did not start"));
            }
            thread::sleep(Duration::from_millis(250));
        };
        println!("disk={disk:032x} stage={}", copy.role);
        if plan.old != Some(disk) && copy.role != "new" {
            return Err(invalid("target is not a new disk"));
        }
    }
    if !pending {
        let tmp = private.join("job.tmp");
        let mut f = File::create(&tmp)?;
        f.write_all(key(disk).as_bytes())?;
        f.sync_all()?;
        fs::rename(tmp, &job)?;
        lock.sync_all()?;
    }
    if plan.old != Some(disk) {
        match call(
            &api,
            Request::Install(Install {
                term: plan.term,
                old: plan.old,
                disk,
                name: slot,
            }),
        ) {
            Ok(Reply::StandbyReplacement { full }) => println!(
                "{}",
                if full {
                    "standby: full rebuild required"
                } else {
                    "standby: incremental catch-up"
                }
            ),
            Ok(_) => (),
            Err(e) => refresh(&api, &mut plan, disk).map_err(|check| {
                io::Error::other(format!(
                    "authorization failed ({e}): {check}, check quorum and repeat the same command"
                ))
            })?,
        }
    }
    if inspected.standby {
        // A reserve has no client API until the witness assigns its slot.
        let deadline = Instant::now() + Duration::from_secs(120);
        while !status(&remote).is_ok_and(|s| s.disk == Some(disk)) {
            if Instant::now() >= deadline {
                return Err(invalid("standby unavailable, repeat the same command"));
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
    monitor(&api, &remote, &mut plan, disk)?;
    cfg.witness.publish(slot, disk)?;
    // Publication requires another network round trip. Recheck the live
    // mandate and both heads before recording success.
    monitor(&api, &remote, &mut plan, disk)?;
    fs::rename(job, current)?;
    lock.sync_all()?;
    println!("copies=2 synchronous lag=0 eta=0s disk={disk:032x}");
    Ok(())
}
