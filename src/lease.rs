//! Tracks which inodes the mounts still hold open, so that the primary can
//! free an unlinked inode as soon as nobody uses it.
//!
//! Open files are not journaled. Each client (a mount or `pulsarfs cat`)
//! repeats its complete set at every renewal. This rebuilds the state after
//! a primary restart and repairs any lost or uncertain message.
use crate::fs::{Attr, Entry, Ids, Reply, Request};
use crate::rpc::{self, invalid};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// A silent client loses its references after this time. It must cover
/// several renewals, each with a full RPC timeout.
pub const LEASE: Duration = Duration::from_secs(60);
const RENEW: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(1);

/// The primary can still read a request after its client timed out. Turns
/// increase with every message, so a late one never undoes a newer one.
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub struct Token {
    pub session: u128,
    pub turn: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Action {
    Open(u64),
    // Create and open in one step: another node may unlink the new name
    // before a separate open request arrives.
    Create { entry: Entry, mode: u16, owner: Ids },
    Close(u64),
    // The complete set of open inodes. This also starts a session.
    Renew(BTreeSet<u64>),
    End,
    // Same lifetime as Open, but require a writable primary at admission.
    OpenWrite(u64),
}

struct Lease {
    turn: u64,
    expires: Duration,
    open: BTreeSet<u64>,
}

/// The primary's view of all clients.
pub struct Leases {
    // Advanced by the service loop, see `advance`.
    now: Duration,
    // Last inode created before this process started.
    inherited: u64,
    sessions: HashMap<u128, Lease>,
}

impl Leases {
    pub fn new(inherited: u64) -> Self {
        Self {
            now: Duration::ZERO,
            inherited,
            sessions: HashMap::new(),
        }
    }

    pub fn now(&self) -> Duration {
        self.now
    }

    /// The caller limits each step, so that time spent on one long operation
    /// does not expire clients whose renewals are waiting in the queue.
    pub fn advance(&mut self, elapsed: Duration) {
        self.now += elapsed;
        self.sessions.retain(|id, lease| {
            let live = lease.expires > self.now;
            if !live && !lease.open.is_empty() {
                let count = lease.open.len();
                eprintln!("primary: client {id:032x} expired with {count} open inodes");
            }
            live
        });
    }

    /// Check the order and extend the lease. ENOTCONN asks the client to
    /// send its complete set first: the primary may have forgotten it.
    pub fn admit(&mut self, token: Token, action: &Action) -> io::Result<()> {
        let expires = self.now + LEASE;
        if let Some(lease) = self.sessions.get_mut(&token.session) {
            if token.turn <= lease.turn {
                return Err(io::Error::from_raw_os_error(libc::ESTALE));
            }
            lease.turn = token.turn;
            lease.expires = expires;
        } else if let Action::Renew(_) = action {
            let lease = Lease {
                turn: token.turn,
                expires,
                open: BTreeSet::new(),
            };
            self.sessions.insert(token.session, lease);
        } else {
            return Err(io::Error::from_raw_os_error(libc::ENOTCONN));
        }
        Ok(())
    }

    pub fn open(&mut self, session: u128, ino: u64) {
        if let Some(lease) = self.sessions.get_mut(&session) {
            lease.open.insert(ino);
        }
    }

    pub fn close(&mut self, session: u128, ino: u64) {
        if let Some(lease) = self.sessions.get_mut(&session) {
            lease.open.remove(&ino);
        }
    }

    pub fn replace(&mut self, session: u128, open: BTreeSet<u64>) {
        if let Some(lease) = self.sessions.get_mut(&session) {
            lease.open = open;
        }
    }

    pub fn end(&mut self, session: u128) {
        self.sessions.remove(&session);
    }

    /// After a restart, wait one lease before freeing older inodes: a client
    /// may still have them open and not have renewed yet. Inodes created
    /// since then can only be open in a session that this process has seen.
    pub fn unused(&self, ino: u64) -> bool {
        (ino > self.inherited || self.now >= LEASE)
            && !self.sessions.values().any(|s| s.open.contains(&ino))
    }
}

struct Client {
    api: rpc::Client,
    session: u128,
    turn: u64,
    // Number of local handles for each inode.
    open: BTreeMap<u64, u64>,
    ended: bool,
}

impl Client {
    fn send(&mut self, action: Action) -> io::Result<Reply> {
        self.turn += 1;
        let token = Token {
            session: self.session,
            turn: self.turn,
        };
        self.api.call(Request::Lease(token, action))
    }

    fn renew(&mut self) -> io::Result<()> {
        if !self.ended {
            let open = self.open.keys().copied().collect();
            self.send(Action::Renew(open))?;
        }
        Ok(())
    }

    fn open(&mut self, action: Action) -> io::Result<Attr> {
        let mut result = self.send(action.clone());
        if matches!(&result, Err(e) if e.raw_os_error() == Some(libc::ENOTCONN)) {
            self.renew()?;
            result = self.send(action);
        }
        let Reply::Attr(attr) = result? else {
            return Err(invalid("expected attribute"));
        };
        *self.open.entry(attr.ino).or_default() += 1;
        Ok(attr)
    }
}

/// Client side of a lease, renewed by a background thread until dropped.
/// The lock keeps messages in the order of their turns.
pub struct Session {
    client: Arc<Mutex<Client>>,
    wake: Sender<()>,
}

impl Session {
    pub fn new(socket: &Path) -> io::Result<Self> {
        Self::connect(rpc::Client::fixed(socket)?)
    }

    pub fn connect(api: rpc::Client) -> io::Result<Self> {
        let mut id = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut id)?;
        let mut client = Client {
            api,
            session: u128::from_ne_bytes(id),
            turn: 0,
            open: BTreeMap::new(),
            ended: false,
        };
        client.renew()?;
        let client = Arc::new(Mutex::new(client));
        let (wake, events) = channel();
        let renewer = Arc::clone(&client);
        thread::spawn(move || {
            let mut wait = RENEW;
            while events.recv_timeout(wait) != Err(RecvTimeoutError::Disconnected) {
                let result = renewer.lock().unwrap().renew();
                wait = if result.is_ok() { RENEW } else { RETRY };
            }
        });
        Ok(Self { client, wake })
    }

    fn acquire(&self, action: Action) -> io::Result<Attr> {
        let result = self.client.lock().unwrap().open(action);
        if matches!(&result, Err(e) if e.raw_os_error() == Some(libc::EIO)) {
            // The primary may have recorded an open that failed here.
            let _ = self.wake.send(());
        }
        result
    }

    pub fn holds(&self, ino: u64) -> bool {
        self.client.lock().unwrap().open.contains_key(&ino)
    }

    pub fn open(&self, ino: u64) -> io::Result<Attr> {
        self.acquire(Action::Open(ino))
    }

    pub fn open_write(&self, ino: u64) -> io::Result<Attr> {
        self.acquire(Action::OpenWrite(ino))
    }

    pub fn create(&self, entry: Entry, mode: u16, owner: Ids) -> io::Result<Attr> {
        self.acquire(Action::Create { entry, mode, owner })
    }

    /// Never fails: if the primary cannot be reached, the next successful
    /// renewal omits the inode.
    pub fn close(&self, ino: u64) {
        let mut client = self.client.lock().unwrap();
        let Some(count) = client.open.get_mut(&ino) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            client.open.remove(&ino);
            if client.send(Action::Close(ino)).is_err() {
                let _ = self.wake.send(());
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Ok(mut client) = self.client.lock() {
            client.ended = true;
            // If this is lost, the lease expires on its own.
            let _ = client.send(Action::End);
        }
    }
}
