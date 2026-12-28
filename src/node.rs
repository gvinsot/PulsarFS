//! A copy that can become primary. One thread owns the volume and handles the
//! requests of clients or of the current primary, one at a time. Votes have
//! their own threads, so that long operations do not end a mandate.
use crate::fs::{Reply, Request};
use crate::journal::{Head, Source, Volume};
use crate::mandate::{
    Access, Action, Allowance, Answer, Authority, Id, Message, Origin, RENEW, STORE, Voter, ask,
    ask_all, failpoint,
};
use crate::rpc::{PEER_TIMEOUT, configure, decode, encode, invalid, receive, send};
use crate::service::{Link, Primary, bind, certify, follow};
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(200);

enum Event {
    Client {
        stream: UnixStream,
        request: Request,
        term: u64,
        discovered: bool,
    },
    Snapshot(Option<Head>, SyncSender<io::Result<Source>>),
    Inspected(UnixStream, u64, Request, io::Result<Answer>),
    // The connection thread has already accepted this mandate.
    Session(UnixStream, Message),
}

pub(crate) struct Node {
    primary: Primary,
    authority: Arc<Authority>,
    peer: PathBuf,
    witness: PathBuf,
    name: Id,
    // Next attempt to be elected, or to reach the other copy as primary.
    retry_at: Instant,
}

/// Compare the local copy with all the evidence. Return whether the last
/// local change is known to be on both copies, or why this copy must not
/// become primary. Votes alone never replace this check.
pub(crate) fn examine(
    volume: &Volume,
    authority: &Authority,
    answers: &[(Voter, Answer)],
) -> Result<bool, String> {
    let head = volume.head().map_err(|e| e.to_string())?;
    let mut certain = !authority.authored() || volume.confirmed().as_ref() == Some(&head);
    let mut established = false;
    let mut equal = false;
    let keep = "Keep both journals for diagnosis";
    for (voter, answer) in answers {
        if let (Voter::Peer, Some(peer)) = (voter, &answer.head) {
            if peer.seq > head.seq {
                return Err(format!(
                    "the other copy is newer ({} instead of {}) and must become primary",
                    peer.seq, head.seq
                ));
            }
            volume
                .check_prefix(peer)
                .map_err(|e| format!("uncertain history, no copy can be chosen: {e}. {keep}"))?;
            equal = *peer == head;
            certain |= equal;
            established = true;
        }
        established |= *voter == Voter::Witness && answer.proof.is_some();
    }
    let proofs = answers
        .iter()
        .filter_map(|(_, answer)| Some((answer.proof.clone()?, equal)));
    // A primary does not update its own proof, and compaction can drop the
    // digest it needs. Then a more recent external proof is sufficient.
    let own = authority.proof().map(|proof| (proof, true));
    for (proof, optional) in proofs.chain(own) {
        if proof.seq > head.seq {
            return Err(format!(
                "this copy is too old: it ends at {}, but later changes up to {} are confirmed. {keep}",
                head.seq, proof.seq
            ));
        }
        if optional && !volume.retains(proof.seq) {
            continue;
        }
        volume.check_prefix(&proof).map_err(|e| {
            format!(
                "this copy does not contain the confirmed change {}: {e}. {keep}",
                proof.seq
            )
        })?;
        certain |= proof == head;
    }
    if !established {
        let mut reason =
            "nothing proves that this copy is current, start the other copy as well".to_string();
        for (_, answer) in answers.iter().filter(|(_, a)| !a.reason.is_empty()) {
            reason += &format!("; {}", answer.reason);
        }
        return Err(reason);
    }
    Ok(certain)
}

impl Node {
    pub(crate) fn new(
        volume: Volume,
        authority: Arc<Authority>,
        name: Id,
        peer: &Path,
        witness: &Path,
    ) -> io::Result<Self> {
        authority.publish(&volume);
        let link = Link::Elected {
            socket: peer.into(),
            witness: witness.into(),
            authority: Arc::clone(&authority),
        };
        Ok(Self {
            primary: Primary::new(volume, link)?,
            authority,
            peer: peer.into(),
            witness: witness.into(),
            name,
            // Both copies often start together. Let one of them go first.
            retry_at: Instant::now() + delay(name) - delay(Id::A),
        })
    }

    fn voters(&self) -> [(Voter, &Path); 2] {
        [(Voter::Peer, &self.peer), (Voter::Witness, &self.witness)]
    }

    /// Try to become primary. Every step can be interrupted: a restart only
    /// finds a stored vote, which the next election replaces.
    pub(crate) fn elect(&mut self, term: u64) -> Result<(), String> {
        let head = self.primary.volume.head().map_err(|e| e.to_string())?;
        let survey = ask_all(
            &self.voters(),
            &self.authority.campaign(term, head.clone(), false),
            RENEW,
        );
        let mut answers = Vec::new();
        for (voter, _, answer) in survey {
            let answer = self.authority.screen(voter, answer);
            self.authority.saw(answer.term);
            self.authority.note(&answer);
            answers.push((voter, answer));
        }
        if answers.is_empty() {
            return Err(no_votes(&answers));
        }
        let first = self.authority.is_new();
        if !first {
            examine(&self.primary.volume, &self.authority, &answers)?;
        }
        let voters: Vec<_> = self
            .voters()
            .into_iter()
            .filter(|(voter, _)| answers.iter().any(|(v, a)| v == voter && a.granted))
            .collect();
        if voters.is_empty() || first && voters.len() < 2 {
            return Err(no_votes(&answers));
        }

        self.authority.stand(term).map_err(|e| e.to_string())?;
        failpoint("voted");
        let ballots = ask_all(&voters, &self.authority.campaign(term, head, true), STORE);
        let mut votes = Vec::new();
        for (voter, sent, answer) in ballots {
            let answer = self.authority.screen(voter, answer);
            self.authority.saw(answer.term);
            if answer.granted && answer.term == term {
                votes.push((voter, sent));
            }
            answers.retain(|(v, _)| *v != voter);
            answers.push((voter, answer));
        }
        if votes.is_empty() || first && votes.len() < 2 {
            return Err(no_votes(&answers));
        }
        self.authority.start_pair(&answers)?;
        self.authority
            .win(term, &votes)
            .map_err(|e| e.to_string())?;
        failpoint("elected");
        self.promote(term, &votes, &answers).inspect_err(|_| {
            // Do not make the other copy wait for the end of the promises.
            self.authority.abandon();
            ask_all(&self.voters(), &self.authority.resign(term), RENEW);
        })
    }

    fn promote(
        &mut self,
        term: u64,
        votes: &[(Voter, Duration)],
        answers: &[(Voter, Answer)],
    ) -> Result<(), String> {
        let volume = &mut self.primary.volume;
        let certain = examine(volume, &self.authority, answers)?;
        if let Err(e) = volume.verify() {
            let reason = format!("this copy is damaged and cannot become primary: {e}");
            self.authority.set_fault(reason.clone());
            return Err(reason);
        }
        let failed = |e: io::Error| format!("promotion failed: {e}");
        if certain {
            volume.confirm().map_err(failed)?;
        }
        if let Some(head) = volume.confirmed() {
            // Keep what this copy knows for a restart: the next line makes
            // its last record uncertain without such a proof.
            self.authority.keep_proof(&head, self.name, Origin::Known)?;
        }
        // From now on, the last record can be missing on the other copy.
        self.authority.set_authored(true).map_err(failed)?;
        failpoint("marked");
        self.authority.publish(volume);
        if let Some(head) = volume.confirmed() {
            // A later primary must not hide what this one shows. One of the
            // voters of this term also takes part in every later election.
            // The witness gets a proof before the first change in any case.
            let voted = |voter| votes.iter().any(|(v, _)| *v == voter);
            let voters: Vec<_> = self
                .voters()
                .into_iter()
                .filter(|(voter, _)| *voter == Voter::Witness || voted(*voter))
                .collect();
            let stored = ask_all(
                &voters,
                &self.authority.prove(term, head, Origin::Known),
                STORE,
            );
            if !stored.iter().any(|(v, _, a)| voted(*v) && a.granted) {
                return Err("no voter could store the last confirmed change".into());
            }
        }
        failpoint("proven");
        self.primary.promoted().map_err(failed)?;
        self.authority.set_reason("");
        self.authority.finish_promotion(term)?;
        eprintln!("node: copy {} is primary in term {term}", self.name);
        Ok(())
    }

    fn session(&mut self, stream: &UnixStream, message: &Message) -> io::Result<()> {
        let volume = &mut self.primary.volume;
        let Action::Replicate(primary) = &message.action else {
            return Err(invalid("expected a replication session"));
        };
        if !self.authority.is_replica(message.term) {
            return Err(invalid("the mandate of this primary has ended"));
        }
        if *primary == volume.head()? {
            certify(volume, &self.authority)?;
        }
        self.authority.publish(volume);
        let mut answer = self.authority.answer(message);
        answer.head = Some(volume.head()?);
        send(stream, &encode(&answer)?)?;
        follow(volume, stream, Some((&self.authority, message)))
    }

    fn respond(&mut self, term: u64, request: Request, discovered: bool) -> io::Result<Reply> {
        // A request can sit in the queue across an election. Only a
        // rejection before execution permits an HA client to reroute it.
        let current = self.authority.status();
        if discovered {
            if current.term != term || current.access == Access::None {
                return Ok(Reply::Reroute);
            }
            if current.access == Access::Read && crate::rpc::needs_write(&request) {
                return Err(io::Error::from_raw_os_error(libc::EROFS));
            }
        }
        if current.term != term || !self.authority.is_serving() {
            return Err(io::Error::from_raw_os_error(
                if self.authority.knows_primary() {
                    libc::EREMOTE
                } else {
                    libc::EIO
                },
            ));
        }
        let reply = match request {
            Request::Degraded(allowance) => self.set_degraded(allowance)?,
            Request::ReplacementPlan => {
                let (pair, member) = self.authority.identity();
                let volume = &self.primary.volume;
                Reply::ReplacementPlan(crate::replace::Plan {
                    pair,
                    member,
                    term,
                    instance: self.authority.instance,
                    disk: self.authority.disk().unwrap(),
                    old: self.authority.peer_disk(),
                    witness: std::path::absolute(&self.witness)?,
                    volumes: volume.volume_names(),
                    bytes: volume.bytes(),
                })
            }
            request => self.primary.request(request)?,
        };
        // A durable ACK may have been queued while the process was
        // suspended. Never return success under a different or expired
        // mandate. EIO means unknown outcome, never safe to reroute.
        if self.authority.term() != Some(term) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(reply)
    }

    /// Only the witness stores the setting: nobody can use the degraded mode
    /// without it, and it applies at once to whichever copy is primary.
    fn set_degraded(&mut self, allowance: Option<Allowance>) -> io::Result<Reply> {
        let failed = |code| io::Error::from_raw_os_error(code);
        let term = self.authority.term().ok_or_else(|| failed(libc::EIO))?;
        let message = self.authority.allow(term, allowance);
        let answer = ask(&self.witness, &message, STORE).map_err(|_| failed(libc::EHOSTUNREACH))?;
        self.authority.note(&answer);
        if !answer.granted {
            eprintln!("node: degraded mode not changed: {}", answer.reason);
            return Err(failed(libc::EPERM));
        }
        Ok(Reply::Done)
    }

    /// Authorize a new disk for the other copy. The witness goes first: the
    /// old disk needs its vote or this one, and gets neither afterwards. After
    /// an interruption, the same command completes the remaining steps.
    fn replace(
        &mut self,
        term: u64,
        request: Request,
        answer: io::Result<Answer>,
    ) -> io::Result<Reply> {
        let failed = |code| io::Error::from_raw_os_error(code);
        let (name, disk, route) = match request {
            Request::Install(install) => {
                if install.term != term
                    || install.old != self.authority.peer_disk()
                    || self.authority.peer_alive() && install.old != Some(install.disk)
                {
                    return Err(failed(libc::EBUSY));
                }
                (
                    install.name,
                    install.disk,
                    Some(crate::replace::route(&self.authority.dir, install.disk)),
                )
            }
            Request::Replace(name, disk) => (name, disk, None),
            _ => return Err(failed(libc::EINVAL)),
        };
        if name == self.name {
            return Err(failed(libc::EINVAL));
        }
        if route.is_none() && self.authority.dir.join(".ha/job").try_exists()? {
            return Err(failed(libc::EBUSY));
        }
        if self.authority.term() != Some(term) || !self.authority.is_serving() {
            return Err(failed(libc::EIO));
        }
        let answer = answer.map_err(|_| failed(libc::EHOSTUNREACH))?;
        if let Err(reason) = self.authority.may_replace(&answer, disk) {
            eprintln!("node: disk {disk:032x} not accepted: {reason}");
            return Err(failed(libc::ENODEV));
        }
        let (message, reply) = match answer.copy.map(|copy| copy.stage) {
            Some(crate::mandate::Stage::Standby(ticket)) => {
                let volume = &self.primary.volume;
                let mut full = true;
                if let Some(head) = answer.head {
                    // Only a sealed reserve of this registration may fall back
                    // across a gap in history. Never do this for a manual import.
                    if volume.retains(head.seq) {
                        volume
                            .check_prefix(&head)
                            .map_err(|_| failed(libc::EINVAL))?;
                    }
                    full = head.seq < volume.base();
                }
                (
                    self.authority
                        .message(term, Action::UseStandby(disk, ticket, full)),
                    Reply::StandbyReplacement { full },
                )
            }
            _ => (self.authority.replacement(term, disk), Reply::Done),
        };
        self.authority.fence(term, disk)?;
        let answer = ask(&self.witness, &message, STORE).map_err(|_| failed(libc::EHOSTUNREACH))?;
        if !answer.granted {
            eprintln!("node: replacement not recorded: {}", answer.reason);
            return Err(failed(libc::EPERM));
        }
        failpoint("replacing");
        if let Some(route) = route {
            crate::replace::switch(&self.peer, &route)?;
        }
        self.authority.replace(disk)?;
        if self.authority.term() != Some(term) {
            return Err(failed(libc::EIO));
        }
        Ok(reply)
    }

    /// Whether an attempt can complete the last change or reach both copies.
    fn can_progress(&self) -> io::Result<bool> {
        let head = self.primary.volume.head()?;
        let alone = self.primary.volume.confirmed().as_ref() != Some(&head)
            && self.authority.may_continue_alone(head.seq).is_ok();
        Ok(alone || self.authority.peer_alive() && !self.authority.is_synced())
    }

    fn handle(&mut self, event: Event, events: &SyncSender<Event>) {
        let result = match event {
            Event::Snapshot(head, reply) => {
                let volume = &self.primary.volume;
                let result = (|| {
                    if !self.authority.is_serving()
                        || !self.authority.is_synced()
                        || !volume.has_confirmed_head()
                    {
                        return Err(invalid("waiting for two synchronized copies"));
                    }
                    if let Some(head) = &head
                        && volume.retains(head.seq)
                    {
                        volume.check_prefix(head)?;
                    }
                    volume.source(head.map_or(0, |h| h.seq))
                })();
                let _ = reply.send(result);
                return;
            }
            Event::Client {
                stream,
                request: request @ (Request::Replace(..) | Request::Install(_)),
                term,
                discovered,
            } if self.authority.term() == Some(term)
                && self.authority.is_serving()
                && (!discovered || self.authority.status().access == Access::Write) =>
            {
                // A reserve may need to read back a large image. Clients and
                // elections must never queue behind that check.
                let (peer, disk) = match &request {
                    Request::Install(i) => {
                        (crate::replace::route(&self.authority.dir, i.disk), i.disk)
                    }
                    Request::Replace(_, disk) => (self.peer.clone(), *disk),
                    _ => unreachable!(),
                };
                let message = self.authority.message(term, Action::Inspect(disk));
                let events = events.clone();
                thread::spawn(move || {
                    let result = ask(
                        &peer,
                        &message,
                        Duration::from_secs(crate::rpc::MAINTENANCE_TIMEOUT),
                    );
                    let _ = events.send(Event::Inspected(stream, term, request, result));
                });
                return;
            }
            Event::Inspected(stream, term, request, answer) => {
                let result = self
                    .replace(term, request, answer)
                    .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO));
                encode(&result).and_then(|bytes| send(&stream, &bytes))
            }
            Event::Client {
                stream,
                request,
                term,
                discovered,
            } => {
                let result = self
                    .respond(term, request, discovered)
                    .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO));
                encode(&result).and_then(|bytes| send(&stream, &bytes))
            }
            Event::Session(stream, message) => {
                let result =
                    configure(&stream, PEER_TIMEOUT).and_then(|()| self.session(&stream, &message));
                self.authority.set_progress(None);
                match result {
                    // The primary explains why it ended the session.
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
                    result => {
                        let problem = result.as_ref().err().map(|e| e.to_string());
                        self.authority.set_problem(problem.unwrap_or_default());
                        result
                    }
                }
            }
        };
        if let Err(e) = result {
            eprintln!("node: {e}");
        }
    }

    pub(crate) fn tick(&mut self, elapsed: Duration) -> io::Result<()> {
        // Stop after a disk error. The next start determines what was stored.
        self.primary.volume.head()?;
        self.authority.publish(&self.primary.volume);
        if self.authority.is_serving() {
            if Instant::now() >= self.retry_at && self.can_progress()? {
                // Resume changes without waiting for a client.
                let _ = self.primary.request(Request::Sync);
                self.retry_at = Instant::now() + RENEW;
            }
            self.primary.reclaim(elapsed);
        } else if Instant::now() >= self.retry_at
            && let Some(term) = self.authority.next_term()
            && let Err(reason) = self.elect(term)
        {
            self.authority.set_reason(&reason);
            self.retry_at = Instant::now() + delay(self.name);
        }
        self.authority.publish(&self.primary.volume);
        self.primary.volume.head()?;
        Ok(())
    }
}

/// Time between two elections, different for each copy to avoid a tie.
fn delay(name: Id) -> Duration {
    Duration::from_millis(match name {
        Id::A => 500,
        Id::B => 1100,
    })
}

fn no_votes(answers: &[(Voter, Answer)]) -> String {
    let mut reason = "no mandate, two of three votes are necessary".to_string();
    for (voter, name) in [(Voter::Peer, "other copy"), (Voter::Witness, "witness")] {
        let answer = answers.iter().find(|(v, _)| *v == voter);
        let detail = answer.map_or("no answer", |(_, answer)| &answer.reason);
        reason += &format!("; {name}: {detail}");
    }
    reason
}

/// Read a message from the other copy. Everything except a replication
/// session is answered here, even while the volume is busy.
fn vote(
    stream: UnixStream,
    authority: &Authority,
    events: &SyncSender<Event>,
    witness: &Path,
) -> io::Result<()> {
    configure(&stream, 5)?;
    let bytes = receive(&stream)?;
    if bytes == crate::replace::PROBE {
        return send(&stream, &encode(&authority.instance)?);
    }
    if bytes == crate::standby::MAGIC {
        return crate::standby::export(&stream, authority, witness, |head| {
            let (sender, receiver) = sync_channel(1);
            events
                .send(Event::Snapshot(head, sender))
                .map_err(io::Error::other)?;
            receiver.recv().map_err(io::Error::other)?
        });
    }
    let mut message: Message = decode(&bytes)?;
    if matches!(message.action, Action::Inspect(_)) {
        message.action = Action::Renew(None);
    }
    let answer = authority.answer(&message);
    if matches!(message.action, Action::Forward) {
        if !answer.granted {
            return Err(invalid(answer.reason));
        }
        let request = decode(&receive(&stream)?)?;
        let event = Event::Client {
            stream,
            request,
            term: message.term,
            discovered: false,
        };
        return events.send(event).map_err(io::Error::other);
    }
    if answer.granted && matches!(message.action, Action::Replicate(_)) {
        let event = Event::Session(stream, message);
        return events.send(event).map_err(io::Error::other);
    }
    send(&stream, &encode(&answer)?)
}

fn admit(
    stream: UnixStream,
    authority: &Authority,
    events: &SyncSender<Event>,
    relay: Option<&Path>,
) -> io::Result<()> {
    configure(&stream, 5)?;
    let initial = authority.status();
    let bytes = receive(&stream)?;
    let request = decode(&bytes)?;
    if let Request::Status = request {
        let reply: crate::fs::Result<Reply> = Ok(Reply::Status(authority.status()));
        return send(&stream, &encode(&reply)?);
    }
    let (request, term, discovered) = if let Request::Discover = request {
        let (pair, member) = authority.identity();
        let status = authority.status();
        let term = status.term;
        let available = status.access != Access::None;
        let reply: crate::fs::Result<Reply> = Ok(Reply::Identity {
            pair,
            member,
            status,
        });
        send(&stream, &encode(&reply)?)?;
        if !available {
            return Ok(());
        }
        // The socket path may be replaced at any time. Bind the operation
        // to the very connection on which the client verified our identity.
        let bytes = match receive(&stream) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            result => result?,
        };
        (decode(&bytes)?, term, true)
    } else if authority.is_new() {
        // A rebuilding copy must not relay, or queue work for later
        // execution when a slow verification finally completes.
        let reply: crate::fs::Result<Reply> = Err(libc::EIO);
        return send(&stream, &encode(&reply)?);
    } else if let Some(path) = relay
        && authority.is_replica(initial.term)
    {
        // Relay once, outside the volume thread. The primary can now
        // replicate back to this node while the client waits for its ACK.
        let peer = UnixStream::connect(path)?;
        configure(&peer, crate::rpc::MAINTENANCE_TIMEOUT)?;
        send(&peer, &encode(&authority.forward(initial.term))?)?;
        send(&peer, &bytes)?;
        return send(&stream, &receive(&peer)?);
    } else {
        (request, initial.term, false)
    };
    let event = Event::Client {
        stream,
        request,
        term,
        discovered,
    };
    events.send(event).map_err(io::Error::other)
}

#[derive(Clone)]
enum Endpoint {
    Peer(PathBuf),
    Client(Option<PathBuf>),
}

fn listen(
    listener: UnixListener,
    authority: &Arc<Authority>,
    events: &SyncSender<Event>,
    endpoint: Endpoint,
) {
    let (authority, events) = (Arc::clone(authority), events.clone());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                // For example too many open files. Let other threads finish.
                thread::sleep(TICK);
                continue;
            };
            let (authority, events) = (Arc::clone(&authority), events.clone());
            let endpoint = endpoint.clone();
            thread::spawn(move || {
                let result = match endpoint {
                    Endpoint::Peer(witness) => vote(stream, &authority, &events, &witness),
                    Endpoint::Client(relay) => admit(stream, &authority, &events, relay.as_deref()),
                };
                if let Err(e) = result {
                    eprintln!("node: {e}");
                }
            });
        }
    });
}

pub(crate) fn serve(
    dir: &Path,
    pair: &str,
    name: Id,
    peer: &Path,
    witness: &Path,
) -> io::Result<()> {
    serve_at(dir, dir, pair, name, peer, witness)
}

pub(crate) fn serve_at(
    dir: &Path,
    sockets: &Path,
    pair: &str,
    name: Id,
    peer: &Path,
    witness: &Path,
) -> io::Result<()> {
    let volume = Volume::open_member(dir, pair)?;
    // A former fixed primary cannot know whether its last change arrived.
    let authority = Authority::open(dir, pair, Some(name), volume.was_primary())?;
    let authority = Arc::new(authority);
    let route = crate::replace::initialize(dir, peer)?;
    let peer = route.as_path();
    let peers = bind(&sockets.join("peer.sock"))?;
    let path = sockets.join("api.sock");
    let clients = bind(&path)?;
    let submissions = bind(&sockets.join("submit.sock"))?;
    let seq = volume.head()?.seq;
    let mut node = Node::new(volume, Arc::clone(&authority), name, peer, witness)?;
    eprintln!("node {name} {} (seq {seq})", path.display());
    let (sender, events) = sync_channel(0);
    listen(peers, &authority, &sender, Endpoint::Peer(witness.into()));
    listen(clients, &authority, &sender, Endpoint::Client(None));
    listen(
        submissions,
        &authority,
        &sender,
        Endpoint::Client(Some(peer.into())),
    );
    for (voter, socket) in [(Voter::Peer, peer), (Voter::Witness, witness)] {
        authority.keep(voter, socket);
    }
    let mut last = Instant::now();
    loop {
        match events.recv_timeout(TICK) {
            Ok(event) => node.handle(event, &sender),
            Err(RecvTimeoutError::Timeout) => (),
            Err(e) => return Err(io::Error::other(e)),
        }
        let now = Instant::now();
        node.tick((now - last).min(Duration::from_secs(1)))?;
        last = now;
    }
}
