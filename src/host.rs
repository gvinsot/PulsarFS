//! One host of a pool. The command is the same whatever the host does: it runs
//! a copy and an arbiter, and the composition decides which of them has a
//! vote. The others are reserves.
use crate::journal::Volume;
use crate::mandate::{Authority, Voter, lock_directory};
use crate::node::{Endpoint, Node, Service, Slot, listen};
use crate::pool::{Kind, Pool};
use crate::rpc::invalid;
use crate::service::bind;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

/// Time before a copy that failed is opened again.
const REOPEN: Duration = Duration::from_secs(5);

fn create_private(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
        Ok(()) => {
            let parent = dir.canonicalize()?;
            fs::File::open(parent.parent().ok_or_else(|| invalid("no parent"))?)?.sync_all()
        }
    }
}

/// Serve the copy until it fails or is not usable any more.
fn run_copy(
    dir: &Path,
    pair: &str,
    host: &str,
    file: &Path,
    arbiter: &Arc<Authority>,
    slot: &Slot,
) -> io::Result<()> {
    let volume = Volume::open_member(dir, pair)?;
    let authored = volume.was_primary();
    let authority = Authority::open_pooled(dir, pair, Kind::Copy, host, file, authored)?;
    let authority = Arc::new(authority);
    authority.set_arbiter(arbiter);
    let node = Node::pooled(volume, Arc::clone(&authority))?;
    let (events, receiver) = sync_channel(0);
    for voter in [Voter::Peer, Voter::Witness] {
        authority.keep(voter);
    }
    authority.survey();
    *slot.lock().unwrap() = Some(Service {
        authority: Arc::clone(&authority),
        events: events.clone(),
        arbiter: Some(Arc::clone(arbiter)),
    });
    let result = node.run(&receiver, &events);
    // Threads that still have a request must not use the directory any more.
    authority.close();
    *slot.lock().unwrap() = None;
    result
}

/// Keep a copy that does not belong to the history of the pool.
fn put_aside(dir: &Path, copy: &Path) -> io::Result<()> {
    let time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(invalid)?;
    let target = dir.join(format!("copy.kept-{}", time.as_millis()));
    fs::rename(copy, &target)?;
    fs::File::open(dir)?.sync_all()?;
    eprintln!("host: the old copy is kept in {}", target.display());
    Ok(())
}

pub fn serve(dir: &Path, pair: &str, host: &str, file: &Path) -> io::Result<()> {
    if Pool::load(file)?.host(host).is_none() {
        return Err(invalid(format!("{host} is not in the pool file")));
    }
    create_private(dir)?;
    let _lock = lock_directory(dir)?;
    let (copy, arbiter) = (dir.join("copy"), dir.join("arbiter"));
    create_private(&arbiter)?;
    let _arbiter_lock = lock_directory(&arbiter)?;
    let arbiter = Authority::open_pooled(&arbiter, pair, Kind::Arbiter, host, file, false)?;
    let arbiter = Arc::new(arbiter);

    let votes = bind(&dir.join("witness.sock"))?;
    let voter = Arc::clone(&arbiter);
    thread::spawn(move || {
        for stream in votes.incoming() {
            let Ok(stream) = stream else {
                thread::sleep(Duration::from_millis(200));
                continue;
            };
            let voter = Arc::clone(&voter);
            thread::spawn(move || voter.respond(&stream));
        }
    });
    let slot: Slot = Arc::new(Mutex::new(None));
    listen(bind(&dir.join("peer.sock"))?, &slot, Endpoint::Peer);
    listen(bind(&dir.join("submit.sock"))?, &slot, Endpoint::Submission);
    listen(bind(&dir.join("api.sock"))?, &slot, Endpoint::Client);
    eprintln!("host {host} {}", dir.display());
    loop {
        // A damaged copy must not stop the arbiter of this host.
        match run_copy(&copy, pair, host, file, &arbiter, &slot) {
            Ok(()) => put_aside(dir, &copy)?,
            Err(e) => {
                eprintln!("host: the copy is not available: {e}");
                thread::sleep(REOPEN);
            }
        }
    }
}
