//! Bring a copy up to date while the primary continues to serve its clients.
//!
//! A copy that lacks a checkpoint or many changes gets them from a separate
//! thread, which only reads files that cannot change. It sends the checkpoint
//! in pieces that survive a restart on either side, then the later changes,
//! and lets a new copy read everything back. The thread that owns the volume
//! only sends what remains, so both journals end at the same change before
//! the new copy gets a vote and confirms anything.
use crate::journal::{Digest, Head, Image, MANDATE, Source, Volume, is_blank};
use crate::mandate::{Authority, Id, failpoint};
use crate::rpc::{
    MAINTENANCE_TIMEOUT, MAX_FRAME, configure, decode, encode, invalid, receive, send,
};
use crate::service::{INSTALL, VERIFY, maintenance_timeout};
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;

/// Clients can wait for this many changes to be copied.
pub const TAIL: u64 = 64;
/// If new changes arrive faster than they are copied, let clients wait after
/// this many transfers.
pub const ROUNDS: u32 = 5;

/// Send what the replica does not have yet, without the final empty frame.
/// The caller sends that one only if the image was intact until its end.
pub fn send_image(
    mut image: Image,
    peer: &UnixStream,
    wait: impl FnOnce() -> io::Result<()>,
    mut sent: impl FnMut(u64),
) -> io::Result<()> {
    send(peer, INSTALL)?;
    send(peer, &encode(&(image.digest(), image.len))?)?;
    wait()?;
    let mut skip: u64 = decode(&receive(peer)?)?;
    if skip > image.len {
        return Err(invalid("the replica has more than the whole checkpoint"));
    }
    let mut chunk = vec![0; MAX_FRAME];
    loop {
        // The read that reports the end of the file also verifies the image,
        // including the part that is not sent.
        let mut len = 0;
        let mut ended = false;
        while len < chunk.len() && !ended {
            let more = image.read(&mut chunk[len..])?;
            ended = more == 0;
            len += more;
        }
        let known = skip.min(len as u64);
        skip -= known;
        if known < len as u64 {
            send(peer, &chunk[known as usize..len])?;
        }
        sent(len as u64);
        if ended {
            return Ok(());
        }
    }
}

pub fn receive_image(
    volume: &mut Volume,
    peer: &UnixStream,
    mandate: Option<(&Authority, u64)>,
) -> io::Result<()> {
    let (digest, total): (Digest, u64) = decode(&receive(peer)?)?;
    let mut partial = volume.partial(&digest, total)?;
    if partial.done != 0 {
        eprintln!(
            "replica: the transfer resumes at byte {} of {total}",
            partial.done
        );
    }
    send(peer, &encode(&partial.done)?)?;
    if mandate.is_none() {
        configure(peer, MAINTENANCE_TIMEOUT)?;
    }
    loop {
        if let Some((authority, term)) = mandate {
            authority.set_progress(false, Some((partial.done, total)));
            authority.wait(peer, || authority.is_replica(term))?;
        }
        let chunk = receive(peer)?;
        if chunk.is_empty() {
            break;
        }
        partial.write(&chunk)?;
        failpoint("received");
    }
    failpoint("transferred");
    volume.finish(partial)?;
    failpoint("installed");
    Ok(())
}

/// The receiving end of a transfer: the other copy, or a reserve on this host.
#[derive(Clone)]
pub struct Target {
    pub authority: Arc<Authority>,
    pub host: Option<String>,
}

impl Target {
    pub fn is_reserve(&self) -> bool {
        self.host.is_some()
    }

    pub fn alive(&self) -> bool {
        match &self.host {
            Some(host) => self.authority.host_alive(host),
            None => self.authority.peer_alive(),
        }
    }

    /// Stop waiting for an acknowledgment if the other host has disappeared.
    pub fn wait(&self, peer: &UnixStream) -> io::Result<()> {
        self.authority.wait(peer, || self.alive())
    }
}

struct Job {
    source: Source,
    target: Target,
    peer: UnixStream,
    /// Let the other copy read everything back at the end.
    verify: bool,
    done: u64,
    total: u64,
}

impl Job {
    fn advance(&mut self, bytes: u64) {
        self.done += bytes;
        let progress = (self.done.min(self.total), self.total);
        let reserve = self.target.is_reserve();
        self.target.authority.set_progress(reserve, Some(progress));
    }

    /// Send a message after which the other copy must end at this change.
    fn exchange(&self, seq: u64, bytes: &[u8]) -> io::Result<()> {
        if !self.target.alive() {
            return Err(invalid("the peer promise has expired"));
        }
        send(&self.peer, bytes)?;
        self.target.wait(&self.peer)?;
        let ack: Head = decode(&receive(&self.peer)?)?;
        if ack != self.source.head(seq) {
            return Err(invalid(format!(
                "the other copy has a different history at change {seq}"
            )));
        }
        Ok(())
    }

    fn run(&mut self) -> io::Result<()> {
        if let Some(image) = self.source.image.take() {
            let peer = self.peer.try_clone()?;
            let target = self.target.clone();
            let wait = || target.wait(&peer);
            send_image(image, &peer, wait, |bytes| self.advance(bytes))?;
            self.exchange(self.source.first, &[])?;
        }
        for previous in self.source.first..self.source.last() {
            let bytes = self.source.record(previous + 1)?;
            self.exchange(previous + 1, &bytes)?;
            self.advance(bytes.len() as u64);
        }
        if self.verify {
            self.exchange(self.source.last(), VERIFY)?;
        }
        // End the session. Every step was already acknowledged.
        let _ = send(&self.peer, &[]);
        Ok(())
    }
}

/// Send everything after this change in the background, over a connection on
/// which the other copy has accepted a replication session.
pub fn start(
    volume: &Volume,
    target: &Target,
    peer: UnixStream,
    seq: u64,
    verify: bool,
) -> io::Result<()> {
    let source = volume.source(seq)?;
    configure(&peer, maintenance_timeout(volume))?;
    let mut job = Job {
        total: source.len()?,
        source,
        target: target.clone(),
        peer,
        verify,
        done: 0,
    };
    let name = target.host.as_deref().unwrap_or("the other copy");
    eprintln!("replication: sending {} bytes to {name}", job.total);
    job.advance(0);
    let spawned = thread::Builder::new().spawn(move || {
        let result = job.run();
        let reserve = job.target.is_reserve();
        job.target.authority.end_transfer(reserve, result);
    });
    if let Err(e) = spawned {
        target.authority.set_progress(target.is_reserve(), None);
        return Err(e);
    }
    Ok(())
}

/// Create a directory for a copy that has lost its disk, and return the
/// identifier to authorize. A checkpoint of the pair, for example from an
/// older backup, reduces the transfer to the changes after it. Repeating the
/// command with the same arguments completes an interrupted one.
pub fn prepare(dir: &Path, pair: &str, name: Id, checkpoint: Option<&Path>) -> io::Result<u128> {
    let used = || {
        invalid("this directory already belongs to a copy, keep it and choose an empty location")
    };
    // Never turn a volume with fixed roles into a voter by mistake.
    if dir.try_exists()? && !dir.join(MANDATE).try_exists()? && !is_blank(dir)? {
        return Err(used());
    }
    let mut volume = Volume::open_member(dir, pair)?;
    let authority = Authority::open(dir, pair, Some(name), false)?;
    if !authority.is_new() {
        return Err(used());
    }
    if let Some(path) = checkpoint
        && volume.head()?.seq == 0
    {
        volume.import(path)?;
    }
    Ok(authority.disk().expect("data node"))
}
