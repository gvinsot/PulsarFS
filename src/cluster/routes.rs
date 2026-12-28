//! Private sockets that lead to the current holder of a role. Services and
//! clients keep the same local path, wherever the role is.
use super::{Answer, Call, Instance, Slot};
use crate::fs::{Reply, Request};
use crate::rpc::{Client, administrative, configure, decode, encode, invalid, receive, send};
use crate::service::bind;
use serde::{Deserialize, Serialize};
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;

/// A socket of a role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Port {
    /// Discovery and diagnosis of a copy.
    Api,
    /// File operations through any copy.
    Submit,
    /// Replication and votes between copies.
    Peer,
    Witness,
    // These are forwards on the witness, never new services of its own.
    ReplacementA,
    ReplacementB,
}

impl Port {
    fn path(self) -> &'static str {
        match self {
            Port::Api => "data/api.sock",
            Port::Submit => "data/submit.sock",
            Port::Peer => "data/peer.sock",
            Port::Witness => "witness/witness.sock",
            Port::ReplacementA => "witness/.ha/a.api",
            Port::ReplacementB => "witness/.ha/b.api",
        }
    }

    /// The name of its socket on a host that can have any role.
    pub fn socket(self) -> &'static str {
        let path = self.path();
        path.rsplit('/').next().unwrap_or(path)
    }

    fn serves(self, slot: Slot) -> bool {
        matches!(
            self,
            Port::Witness | Port::ReplacementA | Port::ReplacementB
        ) == (slot == Slot::C)
    }
}

impl Port {
    /// Votes and records only pass between the holders of the roles. A
    /// reserve is the name of a host without a role that may store data.
    pub fn admit(
        self,
        caller: Option<Slot>,
        reserve: Option<String>,
        slot: Slot,
    ) -> Result<Access, String> {
        let copy = matches!(caller, Some(Slot::A | Slot::B));
        match (self, reserve.filter(|_| caller.is_none())) {
            (Port::Peer, Some(_)) => return Ok(Access::Preload),
            (Port::Witness, Some(name)) => return Ok(Access::Register(name)),
            _ => (),
        }
        match self {
            Port::Peer if !copy || caller == Some(slot) => {
                Err("only the other copy may replicate".into())
            }
            Port::Witness if !copy => Err("only a copy may ask for a vote".into()),
            _ if copy => Ok(Access::Full),
            _ => Ok(Access::Files),
        }
    }
}

impl Port {
    /// The same if the primary assigns the roles. Every host that may store
    /// data can become primary, and a host that was offline cannot know which
    /// one it is now. The services then check the composition themselves.
    pub fn admit_member(self, data: bool) -> Result<Access, String> {
        match self {
            _ if data => Ok(Access::Full),
            Port::Api => Ok(Access::Files),
            _ => Err("only hosts that may store data vote and replicate".into()),
        }
    }
}

/// What another machine may send to a local service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    Full,
    /// Everything that a mount or a driver needs.
    Files,
    /// One request of a reserve for confirmed contents.
    Preload,
    /// One command of this reserve about its own disk.
    Register(String),
}

/// Where a local socket leads.
#[derive(Debug, Clone)]
pub enum Target {
    Role(Slot, Port),
    /// The other copy, from the point of view of the local one.
    Peer,
    /// The local copy or, elsewhere, first the one that is primary.
    Submit,
    /// A service of this host, whatever its role is.
    Member(String, Port),
}

pub const ROUTES: [(&str, Target); 9] = [
    ("a-peer.sock", Target::Role(Slot::A, Port::Peer)),
    ("b-peer.sock", Target::Role(Slot::B, Port::Peer)),
    ("a.sock", Target::Role(Slot::A, Port::Api)),
    ("b.sock", Target::Role(Slot::B, Port::Api)),
    ("a.sock.via-c", Target::Role(Slot::C, Port::ReplacementA)),
    ("b.sock.via-c", Target::Role(Slot::C, Port::ReplacementB)),
    ("submit.sock", Target::Submit),
    ("peer.sock", Target::Peer),
    ("witness.sock", Target::Role(Slot::C, Port::Witness)),
];

/// Copy bytes in both directions until one end closes. The services bound
/// their own waiting time.
pub fn splice(client: &UnixStream, server: &UnixStream) -> io::Result<()> {
    join(client, server, || {
        io::copy(&mut &*client, &mut &*server).map(|_| ())
    })
}

/// The same for a host without a copy, which may use files but not change
/// the limits of the degraded mode, the disks, the history or other sessions.
fn restrict(client: &UnixStream, server: &UnixStream) -> io::Result<()> {
    join(client, server, || {
        loop {
            let bytes = receive(client)?;
            let request: Request = decode(&bytes)?;
            if administrative(&request) {
                let refusal: crate::fs::Result<Reply> = Err(libc::EPERM);
                return send(client, &encode(&refusal)?);
            }
            send(server, &bytes)?;
        }
    })
}

/// A reserve never sends a ballot or a record.
fn prepare(
    client: &UnixStream,
    server: &UnixStream,
    kind: &[u8],
    check: impl FnOnce(&[u8]) -> io::Result<Vec<u8>> + Send,
) -> io::Result<()> {
    join(client, server, || {
        let magic = receive(client)?;
        let command = receive(client)?;
        if magic != crate::standby::MAGIC {
            return Err(invalid("a reserve can only prepare its own copy"));
        }
        let command = check(&command)?;
        send(server, kind)?;
        send(server, &command)?;
        // Wait for the end. Nothing else may follow.
        receive(client).map(|_| ())
    })
}

pub fn relay(client: &UnixStream, server: &UnixStream, access: Access) -> io::Result<()> {
    match access {
        Access::Full => splice(client, server),
        Access::Files => restrict(client, server),
        Access::Preload => prepare(
            client,
            server,
            crate::standby::MAGIC,
            crate::standby::preload,
        ),
        Access::Register(owner) => prepare(client, server, crate::standby::OWNED, |frame| {
            crate::standby::own(frame, owner)
        }),
    }
}

fn join(
    client: &UnixStream,
    server: &UnixStream,
    requests: impl FnOnce() -> io::Result<()> + Send,
) -> io::Result<()> {
    for stream in [client, server] {
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(None)?;
    }
    thread::scope(|scope| {
        scope.spawn(|| {
            let _ = requests();
            // The service can still answer a request that has arrived.
            let _ = server.shutdown(Shutdown::Write);
        });
        let result = io::copy(&mut &*server, &mut &*client);
        for stream in [client, server] {
            let _ = stream.shutdown(Shutdown::Both);
        }
        result.map(|_| ())
    })
}

/// The witness forwards to api.sock. A successful connect can lead to a
/// replica, which cannot relay a request on that port. Use the same discovery
/// and single-execution rules as mounts, including on a lost write reply.
fn submit(client: &UnixStream, api: &Client) -> io::Result<()> {
    configure(client, 5)?;
    let request = decode(&receive(client)?)?;
    let result = api
        .call(request)
        .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO));
    send(client, &encode(&result)?)
}

impl Instance {
    /// Connect to the local service of a role for another host.
    pub fn local(&self, slot: Slot, port: Port, generation: u32) -> io::Result<UnixStream> {
        let state = self.state.lock().unwrap();
        let current = state
            .record
            .charter()
            .is_some_and(|c| c.generation == generation);
        if !current || state.running != Some(slot) || !port.serves(slot) {
            return Err(invalid(format!("role {slot} does not run on this host")));
        }
        drop(state);
        UnixStream::connect(self.dir.join(port.path()))
    }

    /// Connect to the local service that can have any role.
    pub fn member(&self, port: Port) -> io::Result<UnixStream> {
        if !self.state.lock().unwrap().is_automatic() {
            return Err(invalid("the roles of this cluster are fixed"));
        }
        UnixStream::connect(self.dir.join(super::MEMBER).join(port.socket()))
    }

    fn reach_member(&self, name: &str, port: Port) -> io::Result<UnixStream> {
        if name == self.name {
            return self.member(port);
        }
        let state = self.state.lock().unwrap();
        let host = state.host(name).ok_or_else(|| invalid("unknown host"))?;
        if let Some(report) = state.online(name)
            && host.dir.as_ref().is_some_and(|dir| *dir != report.dir)
        {
            return Err(invalid("another directory is authorized"));
        }
        drop(state);
        self.connect(name, Call::Member(port))
    }

    fn connect(&self, name: &str, call: Call) -> io::Result<UnixStream> {
        match self.ask(name, call)? {
            (Answer::Connected, stream) => Ok(stream),
            (Answer::Refused(reason), _) => Err(invalid(reason)),
            _ => Err(invalid("unexpected answer")),
        }
    }

    fn reach(&self, slot: Slot, port: Port) -> io::Result<UnixStream> {
        let state = self.state.lock().unwrap();
        if state.is_automatic() {
            // No replacement is managed through the arbiter here. Clients
            // would take any service on this route for a copy.
            if matches!(port, Port::ReplacementA | Port::ReplacementB) {
                return Err(invalid("this route only exists with fixed roles"));
            }
            let host = state.host_of(slot).map(String::from);
            drop(state);
            let host = host.ok_or_else(|| invalid(format!("nobody has role {slot}")))?;
            return self.reach_member(&host, port);
        }
        let charter = state.record.charter();
        let charter = charter.ok_or_else(|| invalid("the cluster has no roles yet"))?;
        let (generation, name) = (charter.generation, charter.member(slot).name.clone());
        drop(state);
        if name == self.name {
            return self.local(slot, port, generation);
        }
        let call = Call::Connect {
            generation,
            slot,
            port,
        };
        self.connect(&name, call)
    }

    pub(super) fn open(&self, target: &Target) -> io::Result<UnixStream> {
        match *target {
            Target::Role(slot, port) => self.reach(slot, port),
            Target::Member(ref host, port) => self.reach_member(host, port),
            Target::Peer => {
                let running = self.state.lock().unwrap().running;
                let other = match running {
                    Some(Slot::A) => Slot::B,
                    Some(Slot::B) => Slot::A,
                    _ => return Err(invalid("this host has no copy")),
                };
                self.reach(other, Port::Peer)
            }
            Target::Submit if self.state.lock().unwrap().is_automatic() => {
                // Any host can be primary, so the client looks for it.
                Err(invalid("no fixed copy"))
            }
            Target::Submit => {
                let (first, second) = self.state.lock().unwrap().entry();
                // Nothing has been sent yet, so another copy can be tried.
                self.reach(first, Port::Submit)
                    .or_else(|_| self.reach(second, Port::Submit))
            }
        }
    }

    /// The client that finds the primary, among two copies or all hosts.
    fn discovery(&self, pair: Client) -> io::Result<Client> {
        if !self.state.lock().unwrap().is_automatic() {
            return Ok(pair);
        }
        if let Some(client) = self.client.get() {
            return Ok(client.clone());
        }
        let list = self.dir.join(super::POOL);
        // A new machine writes the list just after it has learned the roles.
        for _ in 0..4 {
            if !list.exists() {
                thread::sleep(super::TICK);
            }
        }
        let client = Client::pooled(&self.cluster, &list)?;
        Ok(self.client.get_or_init(|| client).clone())
    }

    pub fn route(self: &Arc<Self>, name: &str, target: Target) -> io::Result<()> {
        let listener = bind(&self.dir.join(name))?;
        let fallback = if matches!(target, Target::Submit) {
            Some(Client::elected(
                &self.cluster,
                &self.dir.join("a.sock"),
                &self.dir.join("b.sock"),
            )?)
        } else {
            None
        };
        let instance = Arc::clone(self);
        let target = Arc::new(target);
        thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else {
                    thread::sleep(super::TICK);
                    continue;
                };
                let instance = Arc::clone(&instance);
                let fallback = fallback.clone();
                let target = Arc::clone(&target);
                thread::spawn(move || {
                    // The client sees a closed connection, like without a
                    // tunnel. `pulsarfs cluster` explains the cause.
                    if let Ok(server) = instance.open(&target) {
                        let _ = splice(&client, &server);
                    } else if let Some(api) = fallback {
                        // Do not queue a request from an unadmitted instance
                        // while discovery waits for the cluster to appear.
                        if instance.state.lock().unwrap().record.charter().is_none() {
                            return;
                        }
                        // Only connection setup failed. Never fall back after
                        // splice has started forwarding the client's bytes.
                        if let Ok(api) = instance.discovery(api) {
                            let _ = submit(&client, &api);
                        }
                    }
                });
            }
        });
        Ok(())
    }
}

/// Connect to another instance. It may have to store its vote on a slow disk.
pub fn dial(socket: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket)?;
    configure(&stream, 5)?;
    Ok(stream)
}
