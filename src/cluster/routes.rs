//! Private sockets that lead to the current holder of a role. Services and
//! clients keep the same local path, wherever the role is.
use super::{Answer, Call, Instance, Slot, ask};
use crate::rpc::{configure, invalid};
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

    fn serves(self, slot: Slot) -> bool {
        matches!(
            self,
            Port::Witness | Port::ReplacementA | Port::ReplacementB
        ) == (slot == Slot::C)
    }
}

/// Where a local socket leads.
#[derive(Debug, Clone, Copy)]
pub enum Target {
    Role(Slot, Port),
    /// The other copy, from the point of view of the local one.
    Peer,
    /// The local copy or, elsewhere, first the one that is primary.
    Submit,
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
    for stream in [client, server] {
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(None)?;
    }
    thread::scope(|scope| {
        scope.spawn(|| {
            let _ = io::copy(&mut &*client, &mut &*server);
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

impl Instance {
    /// Connect to the local service of a role for another host.
    pub fn local(&self, slot: Slot, port: Port, generation: u32) -> io::Result<UnixStream> {
        let state = self.state.lock().unwrap();
        let current = state
            .record
            .charter
            .as_ref()
            .is_some_and(|c| c.generation == generation);
        if !current || state.running != Some(slot) || !port.serves(slot) {
            return Err(invalid(format!("role {slot} does not run on this host")));
        }
        drop(state);
        UnixStream::connect(self.dir.join(port.path()))
    }

    fn reach(&self, slot: Slot, port: Port) -> io::Result<UnixStream> {
        let state = self.state.lock().unwrap();
        let charter = state.record.charter.as_ref();
        let charter = charter.ok_or_else(|| invalid("the cluster has no roles yet"))?;
        let (generation, name) = (charter.generation, charter.member(slot).name.clone());
        drop(state);
        if name == self.name {
            return self.local(slot, port, generation);
        }
        let call = Call::Connect {
            from: self.name.clone(),
            cluster: self.cluster.clone(),
            generation,
            slot,
            port,
        };
        match ask(&self.socket(&name), &call)? {
            (Answer::Connected, stream) => Ok(stream),
            (Answer::Refused(reason), _) => Err(invalid(reason)),
            _ => Err(invalid("unexpected answer")),
        }
    }

    fn open(&self, target: Target) -> io::Result<UnixStream> {
        match target {
            Target::Role(slot, port) => self.reach(slot, port),
            Target::Peer => {
                let running = self.state.lock().unwrap().running;
                let other = match running {
                    Some(Slot::A) => Slot::B,
                    Some(Slot::B) => Slot::A,
                    _ => return Err(invalid("this host has no copy")),
                };
                self.reach(other, Port::Peer)
            }
            Target::Submit => {
                let (first, second) = self.state.lock().unwrap().entry();
                // Nothing has been sent yet, so another copy can be tried.
                self.reach(first, Port::Submit)
                    .or_else(|_| self.reach(second, Port::Submit))
                    .or_else(|_| self.reach(Slot::C, Port::ReplacementA))
                    .or_else(|_| self.reach(Slot::C, Port::ReplacementB))
            }
        }
    }

    pub fn route(self: &Arc<Self>, name: &str, target: Target) -> io::Result<()> {
        let listener = bind(&self.dir.join(name))?;
        let instance = Arc::clone(self);
        thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else {
                    thread::sleep(super::TICK);
                    continue;
                };
                let instance = Arc::clone(&instance);
                thread::spawn(move || {
                    // The client sees a closed connection, like without a
                    // tunnel. `pulsarfs cluster` explains the cause.
                    if let Ok(server) = instance.open(target) {
                        let _ = splice(&client, &server);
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
