//! One worker per mount serializes lock RPCs. Waiting requests keep their
//! FUSE replies here, leaving both the FUSE loop and the primary free to
//! handle unlock, close, and interrupt requests (even on the same mount).
use crate::fs::{Change, Reply, Request};
use crate::locks::{EOF, Lock, Owner};
use crate::rpc::{self, invalid};
use fuser::{Errno, LockType, ReplyEmpty, ReplyLock, RequestId};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

pub(super) enum Event {
    Get(Lock, ReplyLock),
    Set(RequestId, Lock, LockType, bool, ReplyEmpty),
    Interrupt(RequestId),
    Close(Owner, ReplyEmpty),
    Shutdown(Sender<()>),
}

pub(super) fn worker(api: rpc::Client) -> io::Result<Sender<Event>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().name("locks".into()).spawn(move || {
        let mut client = Client {
            api,
            session: None,
            serial: 0,
            active: BTreeMap::new(),
            closing: BTreeSet::new(),
            waiting: VecDeque::new(),
        };
        client.run(rx);
    })?;
    Ok(tx)
}

// Only the mount holds the write end of this LOCAL pipe. EOF confirms
// unmount or process death, even SIGKILL. A broken SSH connection cannot
// cause EOF. If the entire host is lost, keep grants until offline reclaim.
pub(crate) fn watch(api: &rpc::Client, id: u128) -> io::Result<()> {
    io::copy(&mut io::stdin().lock(), &mut io::sink())?;
    let mut delay = Duration::from_millis(100);
    loop {
        match api.call(Request::Change(Change::CloseLocks(id))) {
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EIO | libc::EROFS | libc::EHOSTUNREACH)
                ) && api.can_reconnect() =>
            {
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_secs(30));
            }
            Err(e) if e.raw_os_error() != Some(libc::ESTALE) => return Err(e),
            _ => return Ok(()),
        }
    }
}

struct Pending {
    id: RequestId,
    lock: Lock,
    reply: ReplyEmpty,
    retry: Instant,
}

struct Client {
    api: rpc::Client,
    session: Option<(u128, Child)>,
    serial: u64,
    // Owners that may hold locks, including grants whose reply was lost.
    active: BTreeMap<Owner, bool>,
    closing: BTreeSet<Owner>,
    waiting: VecDeque<Pending>,
}

impl Client {
    fn session(&mut self) -> io::Result<u128> {
        if let Some((id, _)) = self.session {
            return Ok(id);
        }
        let Reply::Session(id) = self.api.call(Request::OpenLocks)? else {
            return Err(invalid("expected lock session"));
        };
        let watcher = Command::new(std::env::current_exe()?)
            .arg("watch-locks")
            .args(self.api.arguments())
            .arg(id.to_string())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        self.session = Some((id, watcher));
        Ok(id)
    }

    fn set(&mut self, lock: Lock, unlock: bool) -> io::Result<()> {
        let id = self.session()?;
        self.serial += 1;
        let change = Change::SetLock {
            id,
            serial: self.serial,
            lock,
            unlock,
        };
        let result = match self.api.call(Request::Change(change)) {
            Err(e) if unlock && e.raw_os_error() == Some(libc::ENOENT) => Ok(Reply::Done),
            result => result,
        };
        if result.is_ok() && unlock && lock.start == 0 && lock.end == EOF {
            self.active.remove(&lock.owner);
            self.closing.remove(&lock.owner);
        } else if !unlock
            && (result.is_ok()
                || result
                    .as_ref()
                    .is_err_and(|e| e.raw_os_error() == Some(libc::EIO)))
        {
            self.active.insert(lock.owner, lock.write);
        }
        result.map(|_| ())
    }

    fn close(&mut self, owner: Owner) -> io::Result<()> {
        if self.active.contains_key(&owner) {
            // A close cannot be repeated by the application. Retry until
            // confirmed, before letting a recycled kernel owner take a lock.
            self.closing.insert(owner);
            self.set(Lock::whole(owner), true)?;
        }
        Ok(())
    }

    fn attempt(&mut self, mut pending: Pending, wait: bool) {
        let lock = pending.lock;
        let result = (|| {
            if self.closing.contains(&lock.owner) {
                self.close(lock.owner)?;
            }
            // Linux flock upgrades drop the shared lock before competing.
            if lock.owner.flock && lock.write && self.active.get(&lock.owner) == Some(&false) {
                self.set(lock, true)?;
            }
            self.set(lock, false)
        })();
        match result {
            Ok(()) => pending.reply.ok(),
            Err(e) if wait && e.raw_os_error() == Some(libc::EAGAIN) => {
                pending.retry = Instant::now() + Duration::from_millis(50);
                self.waiting.push_back(pending);
            }
            Err(e) => pending.reply.error(e.into()),
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Shutdown(done) => {
                if let Some((_, mut child)) = self.session.take() {
                    // wait() closes the pipe. Give a clean unmount a chance
                    // to finish cleanup before the services are stopped.
                    let _ = child.wait();
                }
                let _ = done.send(());
            }
            Event::Get(lock, reply) => {
                let result = self
                    .session()
                    .and_then(|id| self.api.call(Request::GetLock { id, lock }));
                match result {
                    Ok(Reply::Conflict(Some(l))) => {
                        let typ = if l.write {
                            LockType::Write
                        } else {
                            LockType::Read
                        };
                        reply.locked(l.start, l.end, typ, l.pid);
                    }
                    Ok(Reply::Conflict(None)) => reply.locked(0, 0, LockType::Unlock, 0),
                    Ok(_) => reply.error(Errno::EIO),
                    Err(e) => reply.error(e.into()),
                }
            }
            Event::Set(_, lock, LockType::Unlock, _, reply) => match self.set(lock, true) {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e.into()),
            },
            Event::Set(id, lock, _, wait, reply) => self.attempt(
                Pending {
                    id,
                    lock,
                    reply,
                    retry: Instant::now(),
                },
                wait,
            ),
            Event::Interrupt(id) => {
                if let Some(i) = self.waiting.iter().position(|p| p.id == id) {
                    self.waiting.remove(i).unwrap().reply.error(Errno::EINTR);
                }
            }
            Event::Close(owner, reply) => match self.close(owner) {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e.into()),
            },
        }
    }

    fn run(&mut self, rx: Receiver<Event>) {
        let mut cleanup = Instant::now();
        loop {
            let now = Instant::now();
            let mut timeout = Duration::from_secs(60);
            if !self.closing.is_empty() {
                if cleanup <= now {
                    for owner in self.closing.clone() {
                        let _ = self.close(owner);
                    }
                    cleanup = Instant::now() + Duration::from_secs(1);
                }
                timeout = cleanup.saturating_duration_since(now);
            }
            if let Some(first) = self.waiting.front() {
                timeout = timeout.min(first.retry.saturating_duration_since(now));
            }
            match rx.recv_timeout(timeout) {
                Ok(event @ Event::Shutdown(_)) => {
                    self.handle(event);
                    return;
                }
                Ok(event) => self.handle(event),
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
            if self
                .waiting
                .front()
                .is_some_and(|p| p.retry <= Instant::now())
            {
                let pending = self.waiting.pop_front().unwrap();
                self.attempt(pending, true);
            }
        }
    }
}
