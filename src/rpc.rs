//! One operation per private Unix socket connection. The same framing is
//! used locally and over OpenSSH stream forwarding.
use crate::fs::{self, Change, Reply, Request};
use crate::lease::Action;
use crate::mandate::{Access, Id, Status};
use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(test)]
pub(crate) mod tests;

pub const MAX_FRAME: usize = 2 * 1024 * 1024;
// One durable change. The host may first write back unrelated dirty pages,
// which takes several seconds on a slow or shared disk. A stopped process
// closes its socket, so this only delays the detection of a silent network.
pub const PEER_TIMEOUT: u64 = 30;
pub const MAINTENANCE_TIMEOUT: u64 = 120;
// The primary bounds its own wait by the volume size, which clients do not know.
const COMPACT_TIMEOUT: u64 = 24 * 60 * 60;
// Reject older replicas before publishing records they cannot replay.
const MAGIC: &[u8; 4] = b"PF13";

pub fn invalid(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

pub fn encode<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    postcard::to_stdvec(value).map_err(invalid)
}

pub fn decode<T: DeserializeOwned>(data: &[u8]) -> io::Result<T> {
    let (value, rest) = postcard::take_from_bytes(data).map_err(invalid)?;
    if !rest.is_empty() {
        return Err(invalid("trailing bytes"));
    }
    Ok(value)
}

/// Decode the next value of a stream that holds a sequence of values.
pub fn read_value<T: DeserializeOwned>(input: &mut impl Read) -> io::Result<T> {
    let (value, _) = postcard::from_io((input, &mut [])).map_err(invalid)?;
    Ok(value)
}

pub fn send(stream: &UnixStream, bytes: &[u8]) -> io::Result<()> {
    write_frame(stream, bytes)
}

fn write_frame(mut stream: impl Write, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FRAME {
        return Err(invalid("frame too large"));
    }
    stream.write_all(MAGIC)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(bytes)
}

pub fn receive(stream: &UnixStream) -> io::Result<Vec<u8>> {
    read_frame(stream)
}

fn read_frame(mut stream: impl Read) -> io::Result<Vec<u8>> {
    let mut magic = [0; 4];
    stream.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("invalid protocol version"));
    }
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if len > MAX_FRAME {
        return Err(invalid("frame too large"));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn configure(stream: &UnixStream, seconds: u64) -> io::Result<()> {
    let timeout = Some(Duration::from_secs(seconds));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)
}

pub fn call(socket: &Path, request: Request) -> io::Result<Reply> {
    // Transport failures must not look like file errors (e.g. ENOENT for
    // a disconnected socket would tell FUSE the file itself disappeared).
    let exchange = || -> io::Result<fs::Result<Reply>> {
        let stream = UnixStream::connect(socket)?;
        let timeout = match request.inner() {
            Request::Compact(_) => COMPACT_TIMEOUT,
            // A lease must cover several attempts, and one worker per mount
            // sends all lock requests. Neither may wait for too long.
            Request::Lease(..)
            | Request::OpenLocks
            | Request::Report { .. }
            | Request::GetLock { .. }
            | Request::Change(Change::SetLock { .. } | Change::CloseLocks(_)) => 15,
            // Other requests queue behind a compaction or a checkpoint transfer.
            _ => MAINTENANCE_TIMEOUT,
        };
        configure(&stream, timeout)?;
        send(&stream, &encode(&request)?)?;
        decode(&receive(&stream)?)
    };
    let result = exchange().map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
    result.map_err(io::Error::from_raw_os_error)
}

/// Client of a fixed primary or of an elected pair. The mount, leases,
/// lock worker and Docker API share one high-water mark for elections.
#[derive(Clone)]
pub struct Client {
    socket: PathBuf,
    election: Option<Arc<Election>>,
    session: Arc<Session>,
}

/// The replicated identity of a mount. All requests carry it once it exists,
/// so that the primary can exclude this client without its cooperation.
#[derive(Default)]
struct Session {
    id: OnceLock<u128>,
    // Closes the session after the end of this process.
    watcher: Mutex<Option<Child>>,
}

struct Election {
    pair: String,
    other: PathBuf,
    known: Mutex<Known>,
}

#[derive(Default, Clone, Copy)]
struct Known {
    term: u64,
    primary: Option<Id>,
    confirmed: u64,
}

// Keep this match exhaustive. A new operation needs an explicit access
// policy before the client can decide whether it may retry a lost reply.
pub fn needs_write(request: &Request) -> bool {
    match request {
        Request::As(_, request) => needs_write(request),
        Request::Change(_)
        | Request::Lease(_, Action::Create { .. } | Action::OpenWrite(_))
        | Request::OpenLocks
        | Request::Compact(_)
        | Request::Sync
        | Request::Degraded(_)
        | Request::Install(_)
        | Request::Replace(..) => true,
        Request::Lease(_, Action::Open(_) | Action::Close(_) | Action::Renew(_) | Action::End)
        | Request::Lookup(_)
        | Request::Stat(_)
        | Request::List { .. }
        | Request::Read { .. }
        | Request::Seek { .. }
        | Request::Readlink(_)
        | Request::Resolve { .. }
        | Request::Quota
        | Request::History
        | Request::GetLock { .. }
        | Request::Volume(_)
        | Request::Status
        // Without write access, the primary still notes that it does not
        // know the volumes of this node. Repeating a report is harmless.
        | Request::Report { .. }
        | Request::Sessions(_)
        | Request::ReplacementPlan
        | Request::Discover => false,
    }
}

/// Whether only an operator needs this, and never a mount or a driver. Keep
/// this match exhaustive as well: a new operation needs a decision here.
pub fn administrative(request: &Request) -> bool {
    match request {
        Request::As(_, request) => administrative(request),
        Request::Change(change) => matches!(change, Change::Fence(_)),
        Request::Compact(_)
        | Request::Degraded(_)
        | Request::Replace(..)
        | Request::ReplacementPlan
        | Request::Install(_) => true,
        Request::Lookup(_)
        | Request::Stat(_)
        | Request::List { .. }
        | Request::Read { .. }
        | Request::Sync
        | Request::Seek { .. }
        | Request::Readlink(_)
        | Request::Resolve { .. }
        | Request::Quota
        | Request::History
        | Request::Lease(..)
        | Request::OpenLocks
        | Request::GetLock { .. }
        | Request::Volume(_)
        | Request::Status
        | Request::Discover
        | Request::Report { .. }
        | Request::Sessions(_) => false,
    }
}

// Cover a five-second election, including the staggered candidacies.
// Keep the entire exchange shorter than a lease renewal interval.
const BUDGET: Duration = Duration::from_secs(9);
const PROBE: Duration = Duration::from_millis(750);
const RETRY: Duration = Duration::from_millis(150);

/// SO_RCVTIMEO alone restarts on every partial read. Recompute the remaining
/// time for every syscall so a stalled tunnel cannot trickle bytes forever.
struct Connection {
    stream: UnixStream,
    deadline: Instant,
}

impl Connection {
    fn connect(path: &Path, deadline: Instant) -> io::Result<Self> {
        // On Linux a full Unix socket backlog returns EAGAIN immediately.
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        net::connect(&fd, &SocketAddrUnix::new(path)?)?;
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(false)?;
        Ok(Self { stream, deadline })
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }

    fn exchange(&mut self, bytes: &[u8]) -> io::Result<fs::Result<Reply>> {
        write_frame(&mut *self, bytes)?;
        decode(&read_frame(self)?)
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buf)
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Client {
    pub fn fixed(socket: &Path) -> io::Result<Self> {
        Ok(Self {
            socket: std::path::absolute(socket)?,
            election: None,
            session: Arc::default(),
        })
    }

    pub fn elected(pair: &str, a: &Path, b: &Path) -> io::Result<Self> {
        if pair.is_empty() || a == b {
            return Err(invalid(
                "expected a pair name and two different API sockets",
            ));
        }
        // Either SSH forward may be absent, or be recreated later.
        Ok(Self {
            socket: std::path::absolute(a)?,
            session: Arc::default(),
            election: Some(Arc::new(Election {
                pair: pair.into(),
                other: std::path::absolute(b)?,
                known: Mutex::default(),
            })),
        })
    }

    pub fn arguments(&self) -> Vec<&std::ffi::OsStr> {
        match &self.election {
            None => vec![self.socket.as_os_str()],
            Some(e) => vec![
                "--ha".as_ref(),
                e.pair.as_ref(),
                self.socket.as_os_str(),
                e.other.as_os_str(),
            ],
        }
    }

    pub fn can_reconnect(&self) -> bool {
        self.election.is_some() || self.socket.parent().is_some_and(Path::exists)
    }

    /// The session of this client and its clones. Opened on first use: it
    /// needs a change, but a mount can start while only reads are possible.
    pub fn session(&self) -> io::Result<u128> {
        let mut watcher = self.session.watcher.lock().unwrap();
        if let Some(&id) = self.session.id.get() {
            return Ok(id);
        }
        let Reply::Session(id) = self.call(Request::OpenLocks)? else {
            return Err(invalid("expected session"));
        };
        let child = Command::new(std::env::current_exe()?)
            .arg("watch-locks")
            .args(self.arguments())
            .arg(id.to_string())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        *watcher = Some(child);
        eprintln!("PulsarFS session {id:032x}");
        self.session.id.get_or_init(|| id);
        Ok(id)
    }

    /// Give a clean unmount a chance to finish cleanup before the services
    /// are stopped.
    pub fn end_session(&self) {
        if let Some(mut child) = self.session.watcher.lock().unwrap().take() {
            // wait() closes the pipe.
            let _ = child.wait();
        }
    }

    pub fn call(&self, request: Request) -> io::Result<Reply> {
        let request = match self.session.id.get() {
            Some(&id) => Request::As(id, Box::new(request)),
            None => request,
        };
        let Some(election) = &self.election else {
            return call(&self.socket, request);
        };
        let deadline = Instant::now() + BUDGET;
        let bytes = encode(&request)?;
        let write = needs_write(&request);
        let mut scan = false;
        while Instant::now() < deadline {
            if let Some((mut connection, access)) = election.route(&self.socket, deadline, scan)? {
                if write && access == Access::Read {
                    return Err(io::Error::from_raw_os_error(libc::EROFS));
                }
                // Retry a query on a new connection. Lease messages change
                // the server's turn even when no journal record is written.
                let replayable = !write && !matches!(request.inner(), Request::Lease(..));
                connection.deadline = if replayable {
                    deadline.min(Instant::now() + 3 * PROBE)
                } else {
                    deadline
                };
                match connection.exchange(&bytes) {
                    Ok(Ok(Reply::Reroute)) => (), // rejected before execution
                    Ok(Ok(reply)) => return Ok(reply),
                    Ok(Err(libc::EIO)) | Err(_) if !replayable => {
                        let op = match request.inner() {
                            Request::Change(Change::Write { offset: None, .. }) => "append",
                            Request::Change(Change::Rename { .. }) => "rename",
                            Request::Change(Change::Make { .. })
                            | Request::Lease(_, Action::Create { .. }) => "create",
                            Request::Lease(..) => "lease update",
                            Request::Sync => "sync",
                            _ => "change",
                        };
                        eprintln!(
                            "PulsarFS could not confirm the {op}. Check the confirmed state before retrying."
                        );
                        return Err(io::Error::from_raw_os_error(libc::EIO));
                    }
                    Ok(Err(errno)) => return Err(io::Error::from_raw_os_error(errno)),
                    Err(_) => (),
                }
            }
            scan = true;
            std::thread::sleep(RETRY.min(deadline.saturating_duration_since(Instant::now())));
        }
        Err(io::Error::from_raw_os_error(libc::EHOSTUNREACH))
    }
}

impl Election {
    fn probe(&self, id: Id, path: &Path, deadline: Instant) -> io::Result<(Connection, Status)> {
        let mut connection = Connection::connect(path, deadline.min(Instant::now() + PROBE))?;
        let Ok(Reply::Identity {
            pair,
            member,
            status,
        }) = connection.exchange(&encode(&Request::Discover)?)?
        else {
            return Err(invalid("expected an elected PulsarFS node"));
        };
        if pair != self.pair || member != id {
            return Err(invalid(format!(
                "wrong pair or member on {}",
                path.display()
            )));
        }
        Ok((connection, status))
    }

    fn route(
        &self,
        a: &Path,
        deadline: Instant,
        scan: bool,
    ) -> io::Result<Option<(Connection, Access)>> {
        let previous = *self.known.lock().unwrap();
        let mut order = [(Id::A, a), (Id::B, self.other.as_path())];
        if previous.primary == Some(Id::B) {
            order.reverse();
        }
        let mut candidate = None;
        let mut highest = previous.term;
        // A managed replacement publishes an independent API forward at
        // the witness. Try it only if neither original path still serves.
        let via = order.map(|(id, path)| (id, path.as_os_str().to_owned()));
        let via = via.map(|(id, mut path)| {
            path.push(".via-c");
            (id, PathBuf::from(path))
        });
        for (index, (id, path)) in order
            .into_iter()
            .chain(via.iter().map(|(id, path)| (*id, path.as_path())))
            .enumerate()
        {
            if index >= 2 && candidate.is_some() {
                break;
            }
            let (connection, status) = match self.probe(id, path, deadline) {
                Ok(result) => result,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(e),
                Err(_) => continue,
            };
            highest = highest.max(status.term);
            if status.access == Access::None || status.term < highest {
                continue;
            }
            if status.role != "primary"
                || status.primary != Some(id)
                || status.term == 0
                || status.confirmed.is_none_or(|seq| seq > status.seq)
            {
                return Err(invalid("invalid PulsarFS mandate"));
            }
            if candidate
                .as_ref()
                .is_some_and(|(_, _, old): &(_, _, Status)| old.term == status.term)
            {
                return Err(invalid("conflicting PulsarFS mandates"));
            }
            let cached = previous.primary == Some(id) && previous.term == status.term;
            candidate = Some((id, connection, status));
            if cached && !scan {
                break;
            }
        }

        // Other threads may have discovered a promotion during these probes.
        let mut known = self.known.lock().unwrap();
        if highest > known.term {
            known.term = highest;
            known.primary = None;
        }
        let Some((id, connection, status)) = candidate else {
            return Ok(None);
        };
        if status.term < known.term {
            return Ok(None);
        }
        let confirmed = status.confirmed.expect("verified primary");
        if confirmed < known.confirmed && known.confirmed > previous.confirmed {
            // A concurrent request observed a newer snapshot. Probe again.
            return Ok(None);
        }
        if known.primary.is_some_and(|old| old != id) || confirmed < known.confirmed {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        known.primary = Some(id);
        known.confirmed = confirmed;
        Ok(Some((connection, status.access)))
    }
}
