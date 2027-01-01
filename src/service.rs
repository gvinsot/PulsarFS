use crate::fs::{Attr, Change, Entry, Ids, Limits, MAX_IO, MODE, New, ROOT, Reply, Request, Seek};
use crate::journal::{Head, Volume};
use crate::lease::{Action, Leases, Session, Token};
use crate::locks::Mounts;
use crate::mandate::{
    Access, Allowance, Authority, Degraded, Id, Message, Stage, Status, failpoint,
};
use crate::rebuild::{self, Target};
use crate::rpc::{
    MAINTENANCE_TIMEOUT, PEER_TIMEOUT, call, configure, decode, encode, invalid, receive, send,
};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

// Longest interval between checks for expired leases, and the most time that
// a single request can take from the leases of waiting clients.
const TICK: Duration = Duration::from_secs(1);

const HELP: &str = "pulsarfs replica DIR PAIR
pulsarfs primary DIR PAIR REPLICA_SOCKET
pulsarfs node DIR PAIR (a|b) PEER_SOCKET WITNESS_SOCKET  (votes decide which copy is primary)
pulsarfs node prepare HOST [--preload BYTES_PER_SECOND] [--config FILE]
pulsarfs node (check|remove) HOST [--config FILE]
pulsarfs node replace (a|b) HOST [--dry-run] [--config FILE]
pulsarfs witness DIR PAIR  (third vote, stores no files)
pulsarfs instance DIR CLUSTER HOST HOST_LIST ROUTES_DIR [GATE_SOCKET]  (one per machine: takes a role if assigned)
pulsarfs enroll DIR CLUSTER HOST  (optional: create the directory of an instance, prints ID)
pulsarfs cluster CLUSTER_SOCKET  (roles, eligibility and state of all machines)
pulsarfs reconfigure DIR PAIR GENERATION HOST_A HOST_B HOST_C  (offline, all three voters stopped)
pulsarfs standby prepare INSTANCE_DIR [BYTES_PER_SECOND]
pulsarfs standby prepare DIR PAIR A_PEER B_PEER WITNESS_SOCKET [BYTES_PER_SECOND]
pulsarfs standby (run|check|stop) DIR
pulsarfs standby status WITNESS_SOCKET PAIR
pulsarfs standby remove WITNESS_SOCKET PAIR DISK
pulsarfs prepare DIR PAIR (a|b) [CHECKPOINT_FILE]  (new directory for a lost copy, prints DISK)
pulsarfs replace API_SOCKET (a|b) DISK  (on the primary: rebuild this copy on the new disk)
pulsarfs host DIR PAIR HOST POOL_FILE  (any role in a pool, the primary assigns the seats)
pulsarfs form API_SOCKET  (once: start a pool from the copy on this host)
pulsarfs (evacuate|readmit) API_SOCKET HOST  (move the roles of a host elsewhere, or allow it again)
pulsarfs roles API_SOCKET  (holders of the seats, reserves and missing roles)
pulsarfs diagnose DIR PAIR [OTHER_DIR]  (offline and read-only: compare journals)
pulsarfs status API_SOCKET
pulsarfs degraded API_SOCKET (allow DURATION [CHANGES]|deny)  (changes on one copy, can lose data)
pulsarfs sessions API_SOCKET [VOLUME]  (mounts with locks, and Docker nodes)
pulsarfs fence API_SOCKET ID  (exclude a lost session or node: frees its locks and volumes)
pulsarfs reclaim DIR PAIR REPLICA_SOCKET  (offline: ignores open files, unmount all clients first)
pulsarfs mount API MOUNTPOINT [--allow-other]  (default as root)
pulsarfs docker API MOUNTPOINT [PLUGIN_SOCKET] [--attach NAME=INO ...]
pulsarfs docker-volumes API [--json] [NAME[=INO] ...]  (list or verify NAME=INO, --json includes permissions, usage and limits)
pulsarfs docker-limit API NAME=INO SIZE INODES  (change both limits of a verified Docker volume)
pulsarfs docker-access API NAME=INO UID:GID MODE  (set owner, group and octal mode on the directory only)
  API is API_SOCKET, --ha PAIR A_API_SOCKET B_API_SOCKET or --pool PAIR POOL_FILE
pulsarfs (sync|history) API_SOCKET
pulsarfs quota API_SOCKET [PATH]
pulsarfs volume API_SOCKET NEW [SIZE INODES]  (creates a directory with its own limits)
pulsarfs limit API_SOCKET VOLUME SIZE INODES
pulsarfs compact API_SOCKET [--keep-digests COUNT]  (permanently drops older digests if set)
pulsarfs (create|mkdir|ls|cat|rm|rmdir) API_SOCKET PATH
pulsarfs stat API_SOCKET PATH [ino|links|owner|mode]
pulsarfs chown API_SOCKET PATH UID:GID
pulsarfs chmod API_SOCKET PATH MODE  (octal)
pulsarfs ln API_SOCKET EXISTING NEW
pulsarfs symlink API_SOCKET TARGET NEW
pulsarfs readlink API_SOCKET PATH
pulsarfs write API_SOCKET PATH OFFSET TEXT
pulsarfs append API_SOCKET PATH [TEXT]  (default: standard input)
pulsarfs truncate API_SOCKET PATH SIZE
pulsarfs punch API_SOCKET PATH OFFSET LENGTH
pulsarfs seek API_SOCKET PATH OFFSET (data|hole)
pulsarfs mv API_SOCKET FROM TO
SIZE is in bytes or ends in K, M, G or T (powers of 1024).";

pub fn timestamp(time: SystemTime) -> io::Result<u64> {
    let duration = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(invalid)?;
    duration.as_nanos().try_into().map_err(invalid)
}

// Only short frames are control messages. A journal digest can start with
// any byte, including the compact tag followed by a plausible count.
const COMPACT: u8 = b'C';
// The digest and length of an image follow. The replica answers how many
// bytes it already has, and gets the others in frames, ended by an empty one.
pub(crate) const INSTALL: &[u8] = b"I";
// Only between elected nodes. Send back a record that the primary lacks, and
// confirm that the primary has everything in the replica's journal.
const FETCH: u8 = b'F';
const CERTIFY: &[u8] = b"K";
// Read all files back. Then, once nothing is missing, give a new copy its vote.
pub(crate) const VERIFY: &[u8] = b"V";
const ADMIT: &[u8] = b"M";

/// Time to rewrite a checkpoint, assuming at least 8 MiB/s of disk throughput.
pub(crate) fn maintenance_timeout(volume: &Volume) -> u64 {
    MAINTENANCE_TIMEOUT + volume.bytes() / (8 * 1024 * 1024)
}

pub(crate) fn replica(volume: &mut Volume, peer: &UnixStream) -> io::Result<()> {
    send(peer, &encode(&volume.head()?)?)?;
    follow(volume, peer, None)
}

/// Handle the messages of one session. With votes, each one must come from
/// the current primary, and shows that it has the whole local journal.
pub(crate) fn follow(
    volume: &mut Volume,
    peer: &UnixStream,
    mandate: Option<(&Authority, &Message)>,
) -> io::Result<()> {
    let message = mandate.map(|(_, message)| message);
    let mandate = mandate.map(|(authority, message)| (authority, message.term));
    loop {
        if let Some((authority, term)) = mandate {
            authority.wait(peer, || authority.is_replica(term))?;
        }
        let bytes = receive(peer)?;
        if let Some((authority, term)) = mandate {
            if !authority.is_replica(term) {
                return Err(invalid("the mandate of this primary has ended"));
            }
            if let [FETCH, seq @ ..] = bytes.as_slice()
                && bytes.len() < 32
            {
                send(peer, &volume.record(decode(seq)?)?)?;
                continue;
            }
            certify(volume, authority)?;
        }
        match bytes.as_slice() {
            [] => return Ok(()),
            [COMPACT, limit @ ..] if bytes.len() < 32 => volume.compact(decode(limit)?)?,
            INSTALL => rebuild::receive_image(volume, peer, mandate)?,
            CERTIFY if mandate.is_some() => (),
            VERIFY | ADMIT if mandate.is_some() => {
                let (Some((authority, _)), Some(message)) = (mandate, message) else {
                    unreachable!();
                };
                if bytes == VERIFY {
                    volume.verify()?;
                    authority.set_verified();
                    failpoint("verified");
                } else {
                    authority.admit(message)?;
                    failpoint("admitted");
                }
            }
            _ => {
                volume.append(&bytes)?;
            }
        }
        if let Some((authority, term)) = mandate {
            // A disk stall or checkpoint transfer can outlast the promise.
            // A later session will reconcile an unacknowledged record.
            if !authority.is_replica(term) {
                return Err(invalid("the mandate expired during replication"));
            }
            certify(volume, authority)?;
            if !authority.is_replica(term) {
                return Err(invalid("the mandate expired before acknowledgment"));
            }
        }
        send(peer, &encode(&volume.head()?)?)?;
    }
}

/// Record that both copies contain the entire local journal.
pub(crate) fn certify(volume: &mut Volume, authority: &Authority) -> io::Result<()> {
    if volume.confirmed() != Some(volume.head()?) {
        volume.confirm()?;
    }
    authority.set_authored(false)?;
    authority.publish(volume);
    Ok(())
}

/// How the primary reaches the other copy.
pub(crate) enum Link {
    /// Operators assigned the roles.
    Fixed(PathBuf),
    /// The primary needs a valid mandate for each session. The authority also
    /// knows how to reach the other copy and the witness.
    Elected(Target),
}

impl Link {
    /// Also return whether the other copy still has to be admitted.
    fn connect(&self, volume: &mut Volume) -> io::Result<(UnixStream, Head, bool)> {
        let (socket, elected) = match self {
            Link::Fixed(socket) => (Some(socket.clone()), None),
            Link::Elected(target) => (
                target.authority.route(crate::mandate::Voter::Peer),
                Some(target),
            ),
        };
        let socket = socket.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "nobody holds the second copy")
        })?;
        if let Some(Target { authority, .. }) = elected {
            authority.check_peer_seat()?;
            if !authority.peer_alive() {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    authority.peer_problem(),
                ));
            }
            authority.may_transfer(false)?;
        }
        let peer = UnixStream::connect(socket)?;
        // An idle replica answers at once. Do not wait longer for a lost host.
        configure(&peer, 5)?;
        let Some(target) = elected else {
            let head = decode(&receive(&peer)?)?;
            volume.check_prefix(&head)?;
            return Ok((peer, head, false));
        };
        let authority = &target.authority;
        send(&peer, &authority.replicate(volume.head()?)?)?;
        self.wait(&peer)?;
        let answer: crate::mandate::Answer = decode(&receive(&peer)?)?;
        let stage = authority.check_session(&answer)?;
        let Some(head) = answer.head.filter(|_| answer.granted) else {
            return Err(io::Error::other(format!(
                "the other copy refused: {}",
                answer.reason
            )));
        };
        if stage == Stage::Ready {
            self.pull(volume, &peer, &head)?;
        }
        volume.check_prefix(&head)?;
        let missing = volume.head()?.seq - head.seq;
        if stage == Stage::New
            || head.seq < volume.base()
            || missing > rebuild::TAIL && authority.transfers(false) < rebuild::ROUNDS
        {
            // Clients wait for this thread, so another one sends the data.
            rebuild::start(volume, target, peer, head.seq, stage == Stage::New)?;
            return Err(crate::mandate::busy());
        }
        Ok((peer, head, stage == Stage::Verified))
    }

    /// Take over changes that a previous primary stored but never confirmed.
    /// This node cannot have accepted others since: that needs both copies.
    fn pull(&self, volume: &mut Volume, peer: &UnixStream, head: &Head) -> io::Result<()> {
        while volume.head()?.seq < head.seq {
            let seq = volume.head()?.seq + 1;
            send(peer, &encode(&(FETCH, seq))?)?;
            let bytes = receive(peer).map_err(|e| {
                invalid(format!(
                    "the other copy is ahead ({}) and cannot send change {seq}: {e}",
                    head.seq
                ))
            })?;
            if !volume.is_next(&bytes)? {
                return Err(invalid(format!(
                    "the copies have different histories before change {seq}"
                )));
            }
            // The record proves that the other copy has the local journal.
            volume.confirm()?;
            volume.append_unconfirmed(&bytes)?;
            // The other copy must know that this change is now on both nodes
            // before any client sees it, in case it becomes primary again.
            replicate(volume, self, peer, seq, CERTIFY)?;
            volume.confirm()?;
        }
        Ok(())
    }

    /// Stop waiting for an acknowledgment if the other host has disappeared.
    fn wait(&self, peer: &UnixStream) -> io::Result<()> {
        match self {
            Link::Fixed(_) => Ok(()),
            Link::Elected(target) => target.wait(peer),
        }
    }

    /// Continue without the other copy if the operator allows it. Complete
    /// all local changes first, then accept `more` new ones.
    fn continue_alone(&self, volume: &mut Volume, err: io::Error, more: u64) -> io::Result<()> {
        let err = self.failed(err);
        let Link::Elected(Target { authority, .. }) = self else {
            return Err(err);
        };
        let head = volume.head()?;
        if authority.may_continue_alone(head.seq + more).is_err() {
            return Err(err);
        }
        if volume.confirmed().as_ref() != Some(&head) {
            authority.commit_alone(volume).map_err(|e| {
                authority.set_synced(Err(&e));
                err
            })?;
        }
        failpoint("witnessed");
        Ok(())
    }

    fn failed(&self, err: io::Error) -> io::Error {
        if let Link::Elected(Target { authority, .. }) = self {
            authority.set_synced(Err(&err));
        } else {
            eprintln!("replication: {err}");
        }
        io::Error::from_raw_os_error(libc::EIO)
    }
}

fn replicate(
    volume: &Volume,
    link: &Link,
    peer: &UnixStream,
    seq: u64,
    bytes: &[u8],
) -> io::Result<()> {
    match link {
        Link::Elected(target) => exchange(volume, target, peer, seq, bytes),
        Link::Fixed(_) => {
            send(peer, bytes)?;
            acknowledged(volume, peer, seq)
        }
    }
}

fn exchange(
    volume: &Volume,
    target: &Target,
    peer: &UnixStream,
    seq: u64,
    bytes: &[u8],
) -> io::Result<()> {
    if !target.alive() {
        return Err(invalid("the peer promise has expired"));
    }
    send(peer, bytes)?;
    target.wait(peer)?;
    acknowledged(volume, peer, seq)
}

fn acknowledged(volume: &Volume, peer: &UnixStream, seq: u64) -> io::Result<()> {
    let ack: Head = decode(&receive(peer)?)?;
    if ack.seq != seq {
        return Err(invalid("unexpected replica sequence"));
    }
    volume.check_prefix(&ack)
}

/// How far a reserve is from being a complete copy.
pub(crate) enum Prepared {
    /// It has verified all files and ends at the same change.
    Complete,
    /// A separate thread sends what it lacks.
    Busy,
    /// Its contents do not belong to the history of this copy.
    Foreign(String),
}

/// Bring the copy on a host without a vote up to date. It confirms nothing:
/// the caller must not count its acknowledgments as a second copy.
pub(crate) fn prepare(volume: &Volume, target: &Target, id: u128) -> io::Result<Prepared> {
    let authority = &target.authority;
    let host = target.host.as_ref().ok_or_else(|| invalid("no host"))?;
    match authority.may_transfer(true) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Prepared::Busy),
        result => result?,
    }
    let peer = UnixStream::connect(authority.socket(host)?)?;
    configure(&peer, 5)?;
    send(&peer, &authority.replicate(volume.head()?)?)?;
    target.wait(&peer)?;
    let answer: crate::mandate::Answer = decode(&receive(&peer)?)?;
    let copy = answer.copy.filter(|copy| copy.disk == id);
    let (Some(copy), Some(head), true) = (copy, answer.head, answer.granted) else {
        return Err(io::Error::other(format!(
            "{host} does not accept changes: {}",
            answer.reason
        )));
    };
    if let Err(e) = volume.check_prefix(&head) {
        return Ok(Prepared::Foreign(e.to_string()));
    }
    let end = volume.head()?.seq;
    let new = copy.stage == Stage::New;
    if new
        || head.seq < volume.base()
        || end - head.seq > rebuild::TAIL && authority.transfers(true) < rebuild::ROUNDS
    {
        rebuild::start(volume, target, peer, head.seq, new)?;
        return Ok(Prepared::Busy);
    }
    configure(&peer, PEER_TIMEOUT)?;
    for previous in head.seq..end {
        let seq = previous + 1;
        exchange(volume, target, &peer, seq, &volume.record(seq)?)?;
    }
    let _ = send(&peer, &[]);
    Ok(Prepared::Complete)
}

fn reconnect(volume: &mut Volume, link: &Link) -> io::Result<UnixStream> {
    let (peer, head, admit) = link.connect(volume)?;
    configure(&peer, PEER_TIMEOUT)?;
    let mut synced = head.seq;
    if synced < volume.base() {
        // The missing prefix no longer exists as individual records. Send
        // the checkpoint in bounded frames and require its durable ACK first.
        let image = volume.image()?;
        configure(&peer, maintenance_timeout(volume))?;
        rebuild::send_image(image, &peer, || link.wait(&peer), |_| ())?;
        synced = volume.base();
        replicate(volume, link, &peer, synced, &[])?;
        configure(&peer, PEER_TIMEOUT)?;
    }
    for previous in synced..volume.head()?.seq {
        let seq = previous + 1;
        replicate(volume, link, &peer, seq, &volume.record(seq)?)?;
    }
    if admit {
        replicate(volume, link, &peer, volume.head()?.seq, ADMIT)?;
    }
    Ok(peer)
}

/// Bring the replica up to the local head, which resolves any change whose
/// acknowledgment was lost.
fn synchronize(volume: &mut Volume, link: &Link) -> io::Result<UnixStream> {
    let peer = reconnect(volume, link)?;
    volume.confirm()?;
    if let Link::Elected(Target { authority, .. }) = link {
        authority.set_synced(Ok(volume.head()?));
    }
    Ok(peer)
}

/// The primary serializes requests from both mounts. Check the peer before
/// touching local state. A lost ACK leaves an uncertain result: on the next
/// request reconnect() resends the missing suffix, never the client operation.
pub(crate) fn execute(volume: &mut Volume, link: &Link, request: Request) -> io::Result<Reply> {
    let peer = match synchronize(volume, link) {
        Ok(peer) => Some(peer),
        // The other copy must confirm a compaction.
        Err(e) if matches!(request, Request::Compact(_)) => return Err(link.failed(e)),
        Err(e) => {
            let more = matches!(request.inner(), Request::Change(_) | Request::OpenLocks);
            link.continue_alone(volume, e, more.into())?;
            None
        }
    };
    // Check this only now: the synchronization can complete an exclusion.
    let (excluded, request) = match request {
        Request::As(id, request) => (!volume.table().contains(id), *request),
        request => (false, request),
    };
    let request = match request {
        Request::OpenLocks => {
            // A delayed cleanup must never match another mount, even if an
            // operator reuses the same socket path for a different volume.
            Request::Change(Change::OpenLocks(crate::mandate::random()?))
        }
        other => other,
    };
    let result = match request {
        _ if excluded => Err(io::Error::from_raw_os_error(libc::ESTALE)),
        Request::Compact(keep) => {
            let peer = peer.ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
            // Both services already have the same head. Compact independently
            // so the common case only transfers the command and acknowledgment.
            configure(&peer, maintenance_timeout(volume))?;
            let command = encode(&(COMPACT, keep))?;
            replicate(volume, link, &peer, volume.head()?.seq, &command)
                .map_err(|e| link.failed(e))?;
            // Local cleanup can outlast the replica's idle connection timeout.
            let _ = send(&peer, &[]);
            return volume.compact(keep).map(|()| Reply::Done);
        }
        Request::Change(change) => {
            let bytes = volume.prepare(change, timestamp(SystemTime::now())?)?;
            if let Link::Elected(Target { authority, .. }) = link
                && !authority.is_serving()
            {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            volume.append_unconfirmed(&bytes).and_then(|reply| {
                failpoint("published");
                let head = volume.head()?;
                let sent = match &peer {
                    Some(peer) => replicate(volume, link, peer, head.seq, &bytes),
                    None => Err(io::Error::other("the other copy is offline")),
                };
                if let Err(e) = sent {
                    link.continue_alone(volume, e, 0)?;
                    return Ok(reply);
                }
                failpoint("replicated");
                volume.confirm()?;
                if let Link::Elected(Target { authority, .. }) = link {
                    authority.set_synced(Ok(head));
                }
                Ok(reply)
            })
        }
        query => volume.query(query),
    };
    // Empty frame ends the session. The last durable ACK already decided the result.
    if let Some(peer) = peer {
        let _ = send(&peer, &[]);
    }
    result
}

// An unreachable host can block each attempt for several seconds. Changes and
// sync always try the replica, but reads and reclamation wait this long after
// a failure.
pub(crate) const OUTAGE_RETRY: Duration = Duration::from_secs(15);

/// Synchronize before a read while the replica is available. During an outage,
/// answer from the last state confirmed by both nodes. A divergent replica is
/// not an outage and still requires an operator.
pub(crate) fn read(
    volume: &mut Volume,
    link: &Link,
    retry_at: &mut Option<Instant>,
    request: Request,
) -> io::Result<Reply> {
    if matches!(link, Link::Elected(_)) {
        // The mandate excludes another primary, and the volume hides changes
        // that may not be on both copies. Only an unknown state needs the peer.
        if !volume.has_confirmed() {
            let peer = synchronize(volume, link).map_err(|e| link.failed(e))?;
            let _ = send(&peer, &[]);
        }
        return volume.query_confirmed(request);
    }
    if retry_at.is_none_or(|time| Instant::now() >= time) {
        *retry_at = None;
        match synchronize(volume, link) {
            Ok(peer) => {
                let _ = send(&peer, &[]);
            }
            Err(e) if e.kind() != io::ErrorKind::InvalidData && volume.has_confirmed() => {
                eprintln!("replication: {e}, serving confirmed data");
                *retry_at = Some(Instant::now() + OUTAGE_RETRY);
            }
            Err(e) => return Err(link.failed(e)),
        }
    }
    volume.query_confirmed(request)
}

fn scoped(session: Option<u128>, request: Request) -> Request {
    match session {
        Some(id) => Request::As(id, Box::new(request)),
        None => request,
    }
}

/// The only writer of the shared tree. Requests are handled one at a time.
pub(crate) struct Primary {
    pub(crate) volume: Volume,
    link: Link,
    leases: Leases,
    // Set while reads are served without contacting the replica.
    retry_at: Option<Instant>,
    // Earliest lease time for the next attempt after a failed reclamation.
    reclaim_at: Duration,
    // Lease time of the last request of each session.
    seen: HashMap<u128, Duration>,
    // The last report of each session, and whether it is recorded. A node
    // can use a volume without a record while changes are not possible, and
    // only the primary at that time knows it. So each new primary waits for a
    // report from every node before it removes a volume.
    reports: HashMap<u128, (u64, bool)>,
}

impl Primary {
    pub(crate) fn new(volume: Volume, link: Link) -> io::Result<Self> {
        Ok(Self {
            leases: Leases::new(volume.issued()?),
            volume,
            link,
            retry_at: None,
            reclaim_at: Duration::ZERO,
            seen: HashMap::new(),
            reports: HashMap::new(),
        })
    }

    /// Forget everything that only a primary tracks. The clients send their
    /// open files again, as after a restart.
    pub(crate) fn promoted(&mut self) -> io::Result<()> {
        self.leases = Leases::new(self.volume.issued()?);
        self.reclaim_at = Duration::ZERO;
        self.seen.clear();
        self.reports.clear();
        Ok(())
    }

    fn status(&self) -> io::Result<Status> {
        let confirmed = self.volume.confirmed().map(|head| head.seq);
        let (access, reason) = match (confirmed, self.retry_at) {
            (None, _) => (Access::None, "no contact with the replica since startup"),
            (_, Some(_)) => (Access::Read, "the replica is offline"),
            _ => (Access::Write, ""),
        };
        Ok(Status {
            role: "primary".into(),
            term: 0,
            primary: None::<Id>,
            seq: self.volume.head()?.seq,
            confirmed,
            access,
            copies: if access == Access::Write { 2 } else { 1 },
            unreplicated: 0,
            degraded: Degraded::Off,
            transfer: None,
            disk: None,
            reason: reason.into(),
        })
    }

    fn execute(&mut self, request: Request) -> io::Result<Reply> {
        let reply = match request.inner() {
            Request::Change(_)
            | Request::Compact(_)
            | Request::Sync
            | Request::OpenLocks
            | Request::GetLock { .. } => {
                execute(&mut self.volume, &self.link, request).inspect(|_| self.retry_at = None)
            }
            _ => read(&mut self.volume, &self.link, &mut self.retry_at, request),
        }?;
        if self.retry_at.is_none() {
            // The replica is back: do not wait to free postponed inodes.
            self.reclaim_at = Duration::ZERO;
        }
        Ok(reply)
    }

    fn lease(&mut self, session: Option<u128>, token: Token, action: Action) -> io::Result<Reply> {
        if session.is_some_and(|id| !self.volume.table().contains(id)) {
            // An excluded mount cannot use its open files any more.
            self.leases.end(token.session);
            return match action {
                Action::End => Ok(Reply::Done),
                _ => Err(io::Error::from_raw_os_error(libc::ESTALE)),
            };
        }
        self.leases.admit(token, &action)?;
        let request = match action {
            Action::Open(ino) | Action::OpenWrite(ino) => Request::Stat(ino),
            Action::Create { entry, mode, owner } => Request::Change(Change::Make {
                entry,
                new: New::File,
                mode,
                owner,
            }),
            // These work without the replica: they do not read the volume.
            Action::Close(ino) => {
                self.leases.close(token.session, ino);
                return Ok(Reply::Done);
            }
            Action::Renew(open) => {
                self.leases.replace(token.session, open);
                return Ok(Reply::Done);
            }
            Action::End => {
                self.leases.end(token.session);
                return Ok(Reply::Done);
            }
        };
        let reply = self.execute(scoped(session, request))?;
        if let Reply::Attr(attr) = &reply {
            self.leases.open(token.session, attr.ino);
        }
        Ok(reply)
    }

    /// Every node has told this primary which volumes it uses.
    fn verified(&self, session: u128) -> bool {
        self.reports.get(&session).is_some_and(|r| r.1)
    }

    /// Record the volumes that the containers of a Docker node use.
    fn report(&mut self, session: u128, serial: u64, mounts: Mounts) -> io::Result<Reply> {
        let stale = || io::Error::from_raw_os_error(libc::ESTALE);
        if !self.volume.table().contains(session) {
            return Err(stale());
        }
        let (node, _) = self.volume.table().node_of(session).ok_or_else(stale)?;
        let nodes = &self.volume.table().nodes;
        self.reports
            .retain(|id, _| nodes.values().any(|n| n.session == *id));
        // A delayed report must not hide a newer one.
        if self.reports.get(&session).is_some_and(|r| serial < r.0) {
            return Err(stale());
        }
        // Whatever happens next, this node may use unrecorded volumes.
        self.reports.insert(session, (serial, false));
        let mounts = self.volume.existing(mounts);
        let recorded = |primary: &Self| {
            let volume = &primary.volume;
            volume.has_confirmed_head()
                && volume.table().node_of(session).map(|(_, n)| &n.mounts) == Some(&mounts)
        };
        if !recorded(self) {
            let change = Change::Mounts {
                node,
                mounts: mounts.clone(),
            };
            match self.execute(scoped(Some(session), Request::Change(change))) {
                Err(e) if matches!(e.raw_os_error(), Some(libc::EIO | libc::EROFS)) => {
                    return Ok(Reply::Reported(false));
                }
                result => result?,
            };
        }
        let recorded = recorded(self);
        self.reports.insert(session, (serial, recorded));
        Ok(Reply::Reported(recorded))
    }

    pub(crate) fn request(&mut self, request: Request) -> io::Result<Reply> {
        let (session, request) = match request {
            Request::As(id, request) => (Some(id), *request),
            request => (None, request),
        };
        if let Some(id) = session.filter(|&id| self.volume.table().contains(id)) {
            if !self.seen.contains_key(&id) {
                let table = self.volume.table();
                self.seen.retain(|id, _| table.contains(*id));
            }
            self.seen.insert(id, self.leases.now());
        }
        match request {
            // Only this service and the standalone command may originate
            // these records, never a request from a running mount.
            Request::Change(
                Change::Reclaim
                | Change::Purge { .. }
                | Change::OpenLocks(_)
                | Change::Mounts { .. },
            )
            | Request::As(..) => Err(io::Error::from_raw_os_error(libc::EPERM)),
            Request::Lease(token, action) => self.lease(session, token, action),
            Request::Report { serial, mounts } => match session {
                Some(id) => self.report(id, serial, mounts),
                None => Err(io::Error::from_raw_os_error(libc::EPERM)),
            },
            // The recorded references are checked with the change itself.
            Request::Change(change)
                if self.volume.removes_volume(&change)
                    && !self
                        .volume
                        .table()
                        .nodes
                        .values()
                        .all(|n| self.verified(n.session)) =>
            {
                Err(io::Error::from_raw_os_error(libc::EBUSY))
            }
            Request::Sessions(_) => {
                let mut reply = self.execute(scoped(session, request))?;
                if let Reply::Sessions(list) = &mut reply {
                    for info in list {
                        let last = self.seen.get(&info.session);
                        info.silent = last.map(|&at| (self.leases.now() - at).as_secs());
                        info.verified = info.node.is_some() && self.verified(info.session);
                    }
                }
                Ok(reply)
            }
            Request::Status => self.status().map(Reply::Status),
            // Fixed roles have no witness that could keep the proof.
            Request::Degraded(_)
            | Request::Replace(..)
            | Request::Form
            | Request::Evacuate(..)
            | Request::Roles
            | Request::ReplacementPlan
            | Request::Install(_) => Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
            request => self.execute(scoped(session, request)),
        }
    }

    /// Free unlinked inodes that no client holds open, on both volumes. Call
    /// this between requests, so that the next one can use the space.
    pub(crate) fn reclaim(&mut self, elapsed: Duration) {
        self.leases.advance(elapsed);
        if self.leases.now() < self.reclaim_at
            || self.retry_at.is_some_and(|time| Instant::now() < time)
        {
            return;
        }
        let inodes: BTreeSet<_> = self
            .volume
            .unlinked()
            .filter(|&ino| self.leases.unused(ino))
            .collect();
        if inodes.is_empty() {
            return;
        }
        // An uncertain change can already include these inodes. Resolve it
        // first and look again before the next request.
        let request = if self.volume.is_behind() {
            Request::Sync
        } else {
            Request::Change(Change::Purge { inodes })
        };
        if let Err(e) = self.execute(request) {
            eprintln!("primary: reclamation postponed: {e}");
            self.reclaim_at = self.leases.now() + OUTAGE_RETRY;
        }
    }

    fn respond(&mut self, stream: &UnixStream) -> io::Result<()> {
        configure(stream, 5)?;
        let result = self
            .request(decode(&receive(stream)?)?)
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO));
        send(stream, &encode(&result)?)
    }

    pub(crate) fn run(mut self, listener: UnixListener) -> io::Result<()> {
        // Accept in a separate thread to wake up for expired leases and
        // postponed reclamation even when no client connects.
        let (sender, streams) = sync_channel(0);
        thread::spawn(move || {
            for stream in listener.incoming() {
                if sender.send(stream).is_err() {
                    return;
                }
            }
        });
        let mut last = Instant::now();
        loop {
            match streams.recv_timeout(TICK) {
                Ok(stream) => {
                    if let Err(e) = self.respond(&stream?) {
                        eprintln!("primary: {e}");
                    }
                }
                Err(RecvTimeoutError::Timeout) => (),
                Err(e) => return Err(io::Error::other(e)),
            }
            let now = Instant::now();
            self.reclaim((now - last).min(TICK));
            last = now;
            self.volume.head()?;
        }
    }
}

/// Only the owner of the volume lock may replace a stale socket.
pub(crate) fn bind(path: &Path) -> io::Result<UnixListener> {
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_socket())
    {
        std::fs::remove_file(path)?;
    }
    UnixListener::bind(path)
}

fn serve(dir: &Path, pair: &str, peer: Option<&Path>) -> io::Result<()> {
    let (role, socket) = if peer.is_some() {
        ("primary", "api.sock")
    } else {
        ("replica", "replica.sock")
    };
    let mut volume = Volume::open(dir, pair, role)?;
    let path = dir.join(socket);
    let listener = bind(&path)?;
    eprintln!("{role} {} (seq {})", path.display(), volume.head()?.seq);
    if let Some(peer) = peer {
        return Primary::new(volume, Link::Fixed(peer.into()))?.run(listener);
    }
    for incoming in listener.incoming() {
        let stream = incoming?;
        // The primary first synchronizes its own copy of each record.
        if let Err(e) =
            configure(&stream, PEER_TIMEOUT).and_then(|()| replica(&mut volume, &stream))
        {
            eprintln!("{role}: {e}");
        }
        volume.head()?;
    }
    Ok(())
}

fn reclaim(dir: &Path, pair: &str, replica: &Path) -> io::Result<()> {
    let mut volume = Volume::open_existing_primary(dir, pair)?;
    let Reply::Quota {
        unlinked_bytes,
        unlinked_inodes,
        ..
    } = volume.query(Request::Quota)?
    else {
        return Err(invalid("expected quota"));
    };
    // A previous attempt may have published the record locally but lost
    // the replica's ACK. A no-op retry still completes synchronization.
    let request = if unlinked_inodes == 0 && !volume.has_lock_sessions() {
        Request::Sync
    } else {
        Request::Change(Change::Reclaim)
    };
    execute(&mut volume, &Link::Fixed(replica.into()), request)?;
    writeln!(
        io::stdout(),
        "reclaimed_bytes={unlinked_bytes} reclaimed_inodes={unlinked_inodes}"
    )
}

fn text(input: &OsStr) -> io::Result<&str> {
    input
        .to_str()
        .ok_or_else(|| invalid("expected UTF-8 argument"))
}

fn number(input: &OsStr) -> io::Result<u64> {
    text(input)?.parse().map_err(invalid)
}

/// A byte count, optionally with a binary suffix.
pub fn size(input: &str) -> io::Result<u64> {
    let (digits, shift) = match input.as_bytes().last().map(u8::to_ascii_uppercase) {
        Some(b'K') => (&input[..input.len() - 1], 10),
        Some(b'M') => (&input[..input.len() - 1], 20),
        Some(b'G') => (&input[..input.len() - 1], 30),
        Some(b'T') => (&input[..input.len() - 1], 40),
        _ => (input, 0),
    };
    digits
        .parse::<u64>()
        .map_err(invalid)?
        .checked_mul(1 << shift)
        .ok_or_else(|| invalid("size too large"))
}

/// A numeric user or group. Names can differ between the nodes.
pub fn id(input: &str) -> io::Result<u32> {
    match input.parse().map_err(invalid)? {
        u32::MAX => Err(invalid("user or group out of range")),
        id => Ok(id),
    }
}

fn owner(input: &OsStr) -> io::Result<Ids> {
    let (uid, gid) = text(input)?
        .split_once(':')
        .ok_or_else(|| invalid("expected UID:GID"))?;
    Ok(Ids {
        uid: id(uid)?,
        gid: id(gid)?,
    })
}

pub fn mode(input: &str) -> io::Result<u16> {
    u16::from_str_radix(input, 8)
        .ok()
        .filter(|&mode| mode <= MODE)
        .ok_or_else(|| invalid("expected an octal mode up to 7777"))
}

/// A number of seconds, or a number with a unit.
pub(crate) fn duration(input: &str) -> io::Result<u64> {
    let (digits, unit) = match input.as_bytes().last() {
        Some(b's') => (&input[..input.len() - 1], 1),
        Some(b'm') => (&input[..input.len() - 1], 60),
        Some(b'h') => (&input[..input.len() - 1], 60 * 60),
        Some(b'd') => (&input[..input.len() - 1], 24 * 60 * 60),
        _ => (input, 1),
    };
    digits
        .parse::<NonZeroU64>()
        .map_err(invalid)?
        .get()
        .checked_mul(unit)
        .ok_or_else(|| invalid("duration too long"))
}

fn limits(bytes: &OsStr, inodes: &OsStr) -> io::Result<Limits> {
    let limits = Limits {
        bytes: size(text(bytes)?)?,
        inodes: number(inodes)?,
    };
    limits.check().map_err(io::Error::from_raw_os_error)?;
    Ok(limits)
}

fn lookup_path(socket: &Path, path: &[u8], follow: bool) -> io::Result<Attr> {
    let request = Request::Resolve {
        path: path.to_vec(),
        follow,
    };
    let Reply::Attr(attr) = call(socket, request)? else {
        return Err(invalid("expected attribute"));
    };
    Ok(attr)
}

fn resolve(socket: &Path, path: &[u8]) -> io::Result<u64> {
    Ok(lookup_path(socket, path, true)?.ino)
}

fn entry(socket: &Path, path: &OsStr) -> io::Result<Entry> {
    let mut parts = path.as_bytes().rsplitn(2, |&b| b == b'/');
    let name = parts.next().unwrap().to_vec();
    let parent = match parts.next() {
        None | Some(b"") => ROOT,
        Some(path) => resolve(socket, path)?,
    };
    Ok(Entry { parent, name })
}

/// Create an inode that belongs to the caller, like on a mount.
fn make(socket: &Path, path: &OsStr, new: New, mode: u16) -> io::Result<Change> {
    Ok(Change::Make {
        entry: entry(socket, path)?,
        new,
        mode,
        owner: Ids::current()?,
    })
}

fn cat(socket: &Path, ino: u64) -> io::Result<()> {
    // Another client may delete the file before the last read.
    let session = Session::new(socket)?;
    session.open(ino)?;
    let mut out = io::stdout().lock();
    let mut offset = 0;
    loop {
        let request = Request::Read {
            ino,
            offset,
            size: MAX_IO as u32,
        };
        let Reply::Data(bytes) = call(socket, request)? else {
            return Err(invalid("expected data"));
        };
        out.write_all(&bytes)?;
        if bytes.len() < MAX_IO {
            return Ok(());
        }
        offset += bytes.len() as u64;
    }
}

/// Append standard input in the order of arrival, one full record at a time.
fn append(socket: &Path, ino: u64) -> io::Result<()> {
    let mut input = io::stdin().lock();
    loop {
        let mut data = Vec::new();
        input.by_ref().take(MAX_IO as u64).read_to_end(&mut data)?;
        if data.is_empty() {
            return Ok(());
        }
        let change = Change::Write {
            ino,
            offset: None,
            data,
        };
        call(socket, Request::Change(change))?;
    }
}

/// Stream a directory one page at a time. Advance past the last entry even
/// when the caller ignores every name on the page.
pub(crate) fn read_dir(
    ino: u64,
    mut request: impl FnMut(Request) -> io::Result<Reply>,
    mut visit: impl FnMut(&[u8], u64, crate::fs::Kind) -> io::Result<()>,
) -> io::Result<()> {
    let mut after = None;
    loop {
        let Reply::Entries(entries, more) = request(Request::List { ino, after })? else {
            return Err(invalid("expected entries"));
        };
        for (name, id, kind) in &entries {
            if name != b"." && name != b".." {
                visit(name, *id, *kind)?;
            }
        }
        if !more {
            return Ok(());
        }
        let Some((last, _, _)) = entries.into_iter().last() else {
            return Err(invalid("empty directory page"));
        };
        after = Some(last);
    }
}

fn list(socket: &Path, ino: u64) -> io::Result<()> {
    let mut out = io::stdout().lock();
    read_dir(
        ino,
        |op| call(socket, op),
        |name, _, _| {
            out.write_all(name)?;
            out.write_all(b"\n")
        },
    )
}

pub fn run(args: Vec<OsString>) -> io::Result<()> {
    if args.is_empty() || args[0] == "--help" {
        println!("{HELP}");
        return Ok(());
    }
    let [cmd, socket, rest @ ..] = args.as_slice() else {
        return Err(invalid(HELP));
    };
    let cmd = text(cmd)?;
    if cmd == "standby" {
        return crate::standby::cli(text(socket)?, rest);
    }
    let socket = Path::new(socket);
    if cmd == "node"
        && let Some(action @ ("prepare" | "check" | "remove")) = socket.to_str()
    {
        return crate::replace::standby(action, rest);
    }
    if cmd == "node" && socket == Path::new("replace") {
        return crate::replace::run(rest);
    }
    if cmd == "check-voter" && rest.is_empty() {
        println!("{:032x}", crate::replace::probe(socket)?);
        return Ok(());
    }
    if matches!(
        cmd,
        "mount" | "docker" | "docker-volumes" | "docker-limit" | "docker-access" | "watch-locks"
    ) {
        let (api, rest) = if socket == Path::new("--ha") {
            let [pair, a, b, rest @ ..] = rest else {
                return Err(invalid(HELP));
            };
            (
                crate::rpc::Client::elected(text(pair)?, Path::new(a), Path::new(b))?,
                rest,
            )
        } else if socket == Path::new("--pool") {
            let [pair, file, rest @ ..] = rest else {
                return Err(invalid(HELP));
            };
            let client = crate::rpc::Client::pooled(text(pair)?, Path::new(file))?;
            (client, rest)
        } else {
            (crate::rpc::Client::fixed(socket)?, rest)
        };
        match (cmd, rest) {
            ("watch-locks", [id]) => {
                return crate::mount::watch(&api, text(id)?.parse().map_err(invalid)?);
            }
            ("mount", [dir]) => {
                // Permissions decide who can access a mount started by root.
                let shared = Ids::current()?.uid == 0;
                return crate::mount::session(&api, Path::new(dir), shared)?.run();
            }
            ("mount", [dir, flag]) if flag == "--allow-other" => {
                return crate::mount::session(&api, Path::new(dir), true)?.run();
            }
            ("docker", [dir, options @ ..]) => {
                return crate::docker::serve(api, Path::new(dir), options);
            }
            ("docker-volumes", names) => {
                return crate::docker::discover(&api, names, io::stdout().lock());
            }
            ("docker-limit", [binding, bytes, inodes]) => {
                return crate::docker::limit(&api, binding, limits(bytes, inodes)?);
            }
            ("docker-access", [binding, ids, bits]) => {
                return crate::docker::access(&api, binding, owner(ids)?, mode(text(bits)?)?);
            }
            _ => return Err(invalid(HELP)),
        }
    }
    let change = match (cmd, rest) {
        ("primary", [pair, peer]) => return serve(socket, text(pair)?, Some(Path::new(peer))),
        ("replica", [pair]) => return serve(socket, text(pair)?, None),
        ("node", [pair, name, peer, witness]) => {
            let name = text(name)?.parse()?;
            return crate::node::serve(
                socket,
                text(pair)?,
                name,
                Path::new(peer),
                Path::new(witness),
            );
        }
        ("host", [pair, host, file]) => {
            return crate::host::serve(socket, text(pair)?, text(host)?, Path::new(file));
        }
        ("form", []) => {
            return match call(socket, Request::Form) {
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
                    Err(invalid("this host already belongs to a pool"))
                }
                result => result.map(|_| ()),
            };
        }
        ("evacuate" | "readmit", [host]) => {
            let request = Request::Evacuate(text(host)?.into(), cmd == "evacuate");
            return match call(socket, request) {
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                    Err(invalid("this host is not in the pool file of the primary"))
                }
                result => result.map(|_| ()),
            };
        }
        ("roles", []) => {
            let Reply::Roles(roles) = call(socket, Request::Roles)? else {
                return Err(invalid("expected roles"));
            };
            let mut out = io::stdout().lock();
            for line in roles.lines {
                writeln!(out, "{line}")?;
            }
            return writeln!(out, "local: copy={} arbiter={}", roles.copy, roles.arbiter);
        }
        ("witness", [pair]) => return crate::mandate::witness(socket, text(pair)?),
        ("reconfigure", [pair, generation, a, b, c]) => {
            return crate::mandate::reconfigure(
                socket,
                text(pair)?,
                text(generation)?.parse().map_err(invalid)?,
                [text(a)?.into(), text(b)?.into(), text(c)?.into()],
            );
        }
        ("instance", [cluster, host, list, routes, gate @ ..]) if gate.len() < 2 => {
            return crate::cluster::serve(
                socket,
                text(cluster)?,
                text(host)?,
                Path::new(list),
                Path::new(routes),
                gate.first().map(Path::new),
            );
        }
        ("enroll", [cluster, host]) => {
            let id = crate::cluster::enroll(socket, text(cluster)?, text(host)?)?;
            return writeln!(io::stdout(), "{id:032x}");
        }
        ("cluster", []) => {
            return write!(io::stdout(), "{}", crate::cluster::view(socket)?);
        }
        // Internal: an instance starts the service of its role. Never let it
        // outlive the instance, which decides whether it may run.
        ("role", [_, ..]) => {
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM))?;
            let parent: u32 = text(socket.as_os_str())?.parse().map_err(invalid)?;
            if std::os::unix::process::parent_id() != parent {
                return Err(invalid("the instance has stopped"));
            }
            return run(rest.to_vec());
        }
        ("prepare", [pair, name] | [pair, name, _]) => {
            let source = rest.get(2).map(Path::new);
            let disk = rebuild::prepare(socket, text(pair)?, text(name)?.parse()?, source)?;
            return writeln!(io::stdout(), "{disk:032x}");
        }
        ("replace", [name, disk]) => {
            let disk = u128::from_str_radix(text(disk)?, 16).map_err(invalid)?;
            let request = Request::Replace(text(name)?.parse()?, disk);
            return match call(socket, request) {
                Ok(Reply::StandbyReplacement { full }) => {
                    println!(
                        "{}",
                        if full {
                            "standby: full rebuild required"
                        } else {
                            "standby: incremental catch-up"
                        }
                    );
                    Ok(())
                }
                Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Err(invalid(
                    "the other copy does not answer with this new disk, check its status",
                )),
                Err(e) if e.raw_os_error() == Some(libc::EHOSTUNREACH) => Err(io::Error::other(
                    "the primary cannot reach both the new copy and the witness",
                )),
                Err(e) if e.raw_os_error() == Some(libc::EIO) => Err(io::Error::other(
                    "no current primary, or the result is unknown: repeat the same command",
                )),
                result => result.map(|_| ()),
            };
        }
        ("diagnose", [pair] | [pair, _]) => {
            let other = rest.get(1).map(Path::new);
            let report = crate::journal::diagnosis::report(socket, other, text(pair)?)?;
            return write!(io::stdout(), "{report}");
        }
        ("status", []) => {
            let Reply::Status(status) = call(socket, Request::Status)? else {
                return Err(invalid("expected status"));
            };
            return writeln!(io::stdout(), "{status}");
        }
        ("degraded", [action]) if action == "deny" => {
            return call(socket, Request::Degraded(None)).map(|_| ());
        }
        ("degraded", [action, limit @ ..]) if action == "allow" && matches!(limit.len(), 1 | 2) => {
            let changes = limit.get(1).map(|count| {
                let count: NonZeroU64 = text(count)?.parse().map_err(invalid)?;
                Ok::<_, io::Error>(count.get())
            });
            let allowance = Allowance {
                seconds: duration(text(&limit[0])?)?,
                changes: changes.transpose()?,
            };
            call(socket, Request::Degraded(Some(allowance)))?;
            eprintln!(
                "warning: while one copy is offline, changes are stored on a single disk. \
                 They are lost if it fails before the other copy returns"
            );
            return Ok(());
        }
        ("sessions", [] | [_]) => {
            let volume = match rest {
                [path] => Some(resolve(socket, path.as_bytes())?),
                _ => None,
            };
            let Reply::Sessions(list) = call(socket, Request::Sessions(volume))? else {
                return Err(invalid("expected sessions"));
            };
            let mut out = io::stdout().lock();
            for info in list {
                writeln!(out, "{info}")?;
            }
            return Ok(());
        }
        ("fence", [id]) => {
            let id = u128::from_str_radix(text(id)?, 16).map_err(invalid)?;
            return match call(socket, Request::Change(Change::Fence(id))) {
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Err(invalid(
                    "no such session or node, check with pulsarfs sessions",
                )),
                result => result.map(|_| ()),
            };
        }
        ("reclaim", [pair, peer]) => return reclaim(socket, text(pair)?, Path::new(peer)),
        ("sync", []) => return call(socket, Request::Sync).map(|_| ()),
        ("history", []) => {
            let Reply::History {
                seq,
                checkpoint,
                first_digest,
            } = call(socket, Request::History)?
            else {
                return Err(invalid("expected journal history"));
            };
            return writeln!(
                io::stdout(),
                "seq={seq} checkpoint={checkpoint} first_digest={first_digest}"
            );
        }
        ("quota", []) => {
            let Reply::Quota {
                bytes,
                inodes,
                unlinked_bytes,
                unlinked_inodes,
            } = call(socket, Request::Quota)?
            else {
                return Err(invalid("expected quota"));
            };
            return writeln!(
                io::stdout(),
                "bytes={bytes} inodes={inodes} unlinked_bytes={unlinked_bytes} unlinked_inodes={unlinked_inodes}"
            );
        }
        ("quota", [path]) => {
            let ino = resolve(socket, path.as_bytes())?;
            let Reply::Volume {
                limits,
                bytes,
                inodes,
                ..
            } = call(socket, Request::Volume(ino))?
            else {
                return Err(invalid("expected quota"));
            };
            return writeln!(
                io::stdout(),
                "bytes={bytes} inodes={inodes} max_bytes={} max_inodes={}",
                limits.bytes,
                limits.inodes
            );
        }
        ("compact", []) => return call(socket, Request::Compact(None)).map(|_| ()),
        ("compact", [flag, count]) if flag == "--keep-digests" => {
            let keep = NonZeroU64::new(number(count)?)
                .ok_or_else(|| invalid("--keep-digests requires a positive count"))?;
            return call(socket, Request::Compact(Some(keep))).map(|_| ());
        }
        ("cat", [path]) => return cat(socket, resolve(socket, path.as_bytes())?),
        ("readlink", [path]) => {
            let link = lookup_path(socket, path.as_bytes(), false)?;
            let Reply::Data(target) = call(socket, Request::Readlink(link.ino))? else {
                return Err(invalid("expected link target"));
            };
            let mut out = io::stdout().lock();
            out.write_all(&target)?;
            return out.write_all(b"\n");
        }
        ("stat", [path] | [path, _]) => {
            let attr = lookup_path(socket, path.as_bytes(), false)?;
            return match rest.get(1).map(|s| s.as_bytes()) {
                None => writeln!(io::stdout(), "size={} blocks={}", attr.size, attr.blocks),
                Some(b"ino") => writeln!(io::stdout(), "{}", attr.ino),
                Some(b"links") => writeln!(io::stdout(), "{}", attr.links),
                Some(b"mode") => writeln!(io::stdout(), "{:o}", attr.mode),
                Some(b"owner") => match attr.owner {
                    Some(Ids { uid, gid }) => writeln!(io::stdout(), "{uid}:{gid}"),
                    None => writeln!(io::stdout(), "none"),
                },
                _ => Err(invalid(HELP)),
            };
        }
        ("seek", [path, offset, whence]) => {
            let whence = match text(whence)? {
                "data" => Seek::Data,
                "hole" => Seek::Hole,
                _ => return Err(invalid(HELP)),
            };
            let request = Request::Seek {
                ino: resolve(socket, path.as_bytes())?,
                offset: number(offset)?,
                whence,
            };
            let Reply::Offset(position) = call(socket, request)? else {
                return Err(invalid("expected offset"));
            };
            return writeln!(io::stdout(), "{position}");
        }
        ("ls", [path]) => {
            return list(socket, resolve(socket, path.as_bytes())?);
        }
        ("append", [path]) => return append(socket, resolve(socket, path.as_bytes())?),
        ("volume", [path]) => make(socket, path, New::Volume(Limits::default()), 0o700)?,
        ("volume", [path, bytes, inodes]) => {
            make(socket, path, New::Volume(limits(bytes, inodes)?), 0o700)?
        }
        ("limit", [path, bytes, inodes]) => Change::Limit {
            ino: resolve(socket, path.as_bytes())?,
            limits: limits(bytes, inodes)?,
        },
        ("mkdir", [path]) => make(socket, path, New::Directory, 0o700)?,
        ("create", [path]) => make(socket, path, New::File, 0o600)?,
        ("chown", [path, ids]) => {
            let Ids { uid, gid } = owner(ids)?;
            Change::SetAttr {
                ino: resolve(socket, path.as_bytes())?,
                size: None,
                mode: None,
                mtime: None,
                uid: Some(uid),
                gid: Some(gid),
                unowned: None,
            }
        }
        ("chmod", [path, bits]) => Change::SetAttr {
            ino: resolve(socket, path.as_bytes())?,
            size: None,
            mode: Some(mode(text(bits)?)?),
            mtime: None,
            uid: None,
            gid: None,
            unowned: None,
        },
        ("rm" | "rmdir", [path]) => Change::Remove {
            entry: entry(socket, path)?,
            dir: cmd == "rmdir",
        },
        ("append", [path, data]) => Change::Write {
            ino: resolve(socket, path.as_bytes())?,
            offset: None,
            data: data.as_bytes().to_vec(),
        },
        ("write", [path, offset, data]) => Change::Write {
            ino: resolve(socket, path.as_bytes())?,
            offset: Some(number(offset)?),
            data: data.as_bytes().to_vec(),
        },
        ("truncate", [path, size]) => Change::Set {
            ino: resolve(socket, path.as_bytes())?,
            size: Some(number(size)?),
            mode: None,
            mtime: None,
        },
        ("punch", [path, offset, length]) => Change::Punch {
            ino: resolve(socket, path.as_bytes())?,
            offset: number(offset)?,
            length: number(length)?,
        },
        ("ln", [from, to]) => Change::Link {
            ino: lookup_path(socket, from.as_bytes(), false)?.ino,
            entry: entry(socket, to)?,
        },
        ("symlink", [target, to]) => {
            let target = target.as_bytes().to_vec();
            make(socket, to, New::Symlink(target), 0o777)?
        }
        ("mv", [from, to]) => Change::Rename {
            from: entry(socket, from)?,
            to: entry(socket, to)?,
            no_replace: false,
        },
        _ => return Err(invalid(HELP)),
    };
    call(socket, Request::Change(change))?;
    Ok(())
}
