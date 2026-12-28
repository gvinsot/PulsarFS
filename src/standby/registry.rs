//! The witness owns registrations, separately from its ballot and proof.
//! A lost heartbeat can only make a monitoring result stale.
use super::*;
use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    ticket: u128,
    claim: Option<(Id, bool)>,
}

#[derive(Default)]
pub(crate) struct Registry {
    reports: BTreeMap<u128, (Instant, Report)>,
}

type Entries = BTreeMap<u128, Entry>;

/// The reserve that registered each disk through its instance. Written before
/// the registration, so that an entry is never without its owner. An owner
/// without an entry means nothing.
type Owners = BTreeMap<u128, String>;

fn owners(dir: &Path) -> io::Result<Owners> {
    Ok(load(dir, "standby-owners")?.unwrap_or_default())
}

/// A reserve writes this text, and the list shows it for all disks.
const REASON: usize = 300;

fn entries(dir: &Path) -> io::Result<Entries> {
    Ok(load(dir, "standbys")?.unwrap_or_default())
}

impl Registry {
    // Called with the ballot locked. Persist the plan first. Poll will not
    // release it until the corresponding disk is actually in the roster.
    pub(crate) fn claim(
        &mut self,
        dir: &Path,
        disk: u128,
        ticket: u128,
        slot: Id,
        full: bool,
    ) -> io::Result<()> {
        let mut list = entries(dir)?;
        let entry = list
            .get_mut(&disk)
            .filter(|e| e.ticket == ticket)
            .ok_or_else(|| invalid("standby registration revoked or foreign"))?;
        if let Some((old, _)) = entry.claim
            && old != slot
        {
            return Err(invalid("standby already assigned to another slot"));
        }
        entry.claim = Some((slot, full));
        store(dir, "standbys", &list)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Command {
    Register(u128, [Option<u128>; 2]),
    Poll(u128, u128, Option<Report>),
    List,
    Remove(u128),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Response {
    pub ticket: u128,
    pub assignment: Option<(Id, bool)>,
    pub disks: [Option<u128>; 2],
    pub status: String,
}

pub(super) fn query(witness: &Path, pair: &str, cmd: Command) -> io::Result<Response> {
    let durable = matches!(cmd, Command::Register(..) | Command::Remove(_));
    let stream = connect(witness, pair, cmd)?;
    if durable {
        // Registration and revocation include the witness directory sync.
        // Give these writes the same deadline as a durable vote.
        configure(&stream, mandate::STORE.as_secs())?;
    }
    answer(&stream)
}

pub(crate) fn registry(
    stream: &UnixStream,
    registry: &Mutex<Registry>,
    dir: &Path,
    pair: &str,
    disks: [Option<u128>; 2],
    owned: bool,
) -> io::Result<()> {
    // Never hold the registry lock across socket reads or writes.
    // The instance of the witness names the reserve: it only reaches the disk
    // that it registered itself, and at most one of them is available.
    let (owner, cmd) = if owned {
        let (owner, cmd): (String, Command) = request(stream, pair)?;
        (Some(owner), cmd)
    } else {
        (None, request(stream, pair)?)
    };
    let result = (|| {
        let mut registry = registry.lock().unwrap();
        let mut list = entries(dir)?;
        let mut owners = owners(dir)?;
        // Local and managed preparation has no instance, and no limits.
        let foreign =
            |disk: &u128, owners: &Owners| owner.is_some() && owners.get(disk) != owner.as_ref();
        let mut reply = Response {
            ticket: 0,
            assignment: None,
            disks,
            status: String::new(),
        };
        match cmd {
            Command::Register(disk, expected) => {
                if disks != expected || disks.contains(&None) || disks.contains(&Some(disk)) {
                    return Err(invalid("witness and data disks do not agree"));
                }
                // The reply to a successful registration may have been lost.
                if let Some(entry) = list.get(&disk) {
                    if foreign(&disk, &owners) {
                        return Err(invalid("another host has registered this disk"));
                    }
                    reply.ticket = entry.ticket;
                    return Ok(reply);
                }
                if let Some(owner) = &owner {
                    let other = list.iter().find(|(disk, entry)| {
                        entry.claim.is_none() && owners.get(disk) == Some(owner)
                    });
                    if let Some((old, _)) = other {
                        return Err(invalid(format!(
                            "host {owner} has already registered disk {old:032x}. Remove it on the \
                             witness with `pulsarfs standby remove`"
                        )));
                    }
                    owners.retain(|disk, _| list.contains_key(disk));
                    owners.insert(disk, owner.clone());
                    store(dir, "standby-owners", &owners)?;
                } else if owners.remove(&disk).is_some() {
                    store(dir, "standby-owners", &owners)?;
                }
                reply.ticket = random()?;
                list.insert(
                    disk,
                    Entry {
                        ticket: reply.ticket,
                        claim: None,
                    },
                );
                store(dir, "standbys", &list)?;
            }
            Command::Poll(disk, ticket, report) => {
                if foreign(&disk, &owners) {
                    return Err(invalid(
                        "this host has not registered this disk. Remove it on the witness and \
                         prepare the reserve again",
                    ));
                }
                let entry = list
                    .get(&disk)
                    .filter(|e| e.ticket == ticket)
                    .ok_or_else(|| invalid("unknown or revoked standby"))?;
                reply.assignment = entry
                    .claim
                    .filter(|(slot, _)| disks[slot.slot()] == Some(disk));
                if let Some(mut report) = report {
                    report.problem = report.problem.chars().take(REASON).collect();
                    registry.reports.insert(disk, (Instant::now(), report));
                }
            }
            Command::List => {
                for (disk, entry) in list {
                    if foreign(&disk, &owners) {
                        continue;
                    }
                    let report = registry.reports.get(&disk);
                    let online =
                        report.is_some_and(|(last, _)| last.elapsed() < Duration::from_secs(5));
                    let state = match entry.claim {
                        Some((slot, _)) if disks[slot.slot()] == Some(disk) => {
                            format!("assigned-{slot}")
                        }
                        Some(_) => "claimed".into(),
                        None if online => "online".into(),
                        None => "offline".into(),
                    };
                    let detail = report.map(|(_, r)| r.to_string()).unwrap_or_default();
                    reply
                        .status
                        .push_str(&format!("disk={disk:032x} state={state} {detail}\n"));
                }
            }
            Command::Remove(_) if owner.is_some() => {
                return Err(invalid("only an operator removes a registration"));
            }
            Command::Remove(disk) => {
                if list.get(&disk).is_some_and(|entry| entry.claim.is_some()) {
                    return Err(invalid("replacement has already started"));
                }
                list.remove(&disk);
                store(dir, "standbys", &list)?;
                registry.reports.remove(&disk);
            }
        }
        Ok(reply)
    })();
    respond(stream, result)
}

#[test]
fn assignments_require_the_registered_disk_and_ticket_and_cannot_switch_slots() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::default();
    let registered = Entries::from([(
        123,
        Entry {
            ticket: 456,
            claim: None,
        },
    )]);
    store(dir.path(), "standbys", &registered).unwrap();
    assert!(registry.claim(dir.path(), 123, 123, Id::B, false).is_err());
    assert!(registry.claim(dir.path(), 789, 456, Id::A, true).is_err());
    assert!(entries(dir.path()).unwrap()[&123].claim.is_none());
    registry.claim(dir.path(), 123, 456, Id::A, false).unwrap();
    let mut restarted = Registry::default();
    restarted.claim(dir.path(), 123, 456, Id::A, false).unwrap();
    assert!(restarted.claim(dir.path(), 123, 456, Id::B, true).is_err());
    assert_eq!(
        entries(dir.path()).unwrap()[&123].claim,
        Some((Id::A, false))
    );
}

#[cfg(test)]
struct Lab {
    dir: tempfile::TempDir,
    registry: Mutex<Registry>,
}

#[cfg(test)]
impl Lab {
    /// One command as the witness receives it.
    fn call(&self, owner: Option<&str>, command: Command) -> Result<Response, String> {
        let (client, server) = UnixStream::pair().unwrap();
        match owner {
            Some(owner) => {
                let frame = encode(&(VERSION, "pair", command)).unwrap();
                send(&client, &own(&frame, owner.into()).unwrap()).unwrap();
            }
            None => send(&client, &encode(&(VERSION, "pair", command)).unwrap()).unwrap(),
        }
        let disks = [Some(1), Some(2)];
        let dir = self.dir.path();
        let owned = owner.is_some();
        // The client reads the refusal.
        let _ = registry(&server, &self.registry, dir, "pair", disks, owned);
        answer(&client).map_err(|e| e.to_string())
    }

    fn register(&self, owner: Option<&str>, disk: u128) -> Result<u128, String> {
        let command = Command::Register(disk, [Some(1), Some(2)]);
        self.call(owner, command).map(|reply| reply.ticket)
    }

    fn files(&self) -> Vec<Option<Vec<u8>>> {
        ["standbys", "standby-owners"]
            .map(|name| std::fs::read(self.dir.path().join(name)).ok())
            .into()
    }
}

#[test]
fn a_reserve_only_reaches_its_own_registration() {
    let lab = Lab {
        dir: tempfile::tempdir().unwrap(),
        registry: Mutex::default(),
    };
    let (h3, h4) = (Some("h3"), Some("h4"));
    let ticket = lab.register(h3, 10).unwrap();
    // The first reply may have been lost.
    assert_eq!(lab.register(h3, 10).unwrap(), ticket);
    let local = lab.register(None, 20).unwrap();

    let before = lab.files();
    for disk in 100..110 {
        let reason = lab.register(h3, disk).unwrap_err();
        assert!(reason.contains("already registered"), "{reason}");
    }
    for disk in [10, 20] {
        let reason = lab.register(h4, disk).unwrap_err();
        assert!(reason.contains("another host"), "{reason}");
    }
    assert_eq!(lab.files(), before);
    let other = lab.register(h4, 30).unwrap();

    // The ticket of another disk is not sufficient.
    for (owner, disk, ticket) in [(h4, 10, ticket), (h3, 30, other), (h3, 20, local)] {
        let reason = lab.call(owner, Command::Poll(disk, ticket, None));
        assert!(reason.err().unwrap().contains("has not registered"));
    }
    let report = Report {
        seq: 1,
        verified: 0,
        latest: 1,
        free: 0,
        received: 0,
        copying: false,
        problem: "é".repeat(100_000),
    };
    lab.call(h3, Command::Poll(10, ticket, Some(report)))
        .unwrap();
    let list = lab.call(None, Command::List).unwrap().status;
    assert_eq!(list.matches('é').count(), REASON);
    let count = |owner| {
        let reply = lab.call(owner, Command::List).unwrap();
        reply.status.lines().count()
    };
    assert_eq!((count(h3), count(h4), count(None)), (1, 1, 3));
    let frame = encode(&(VERSION, "pair", Command::Remove(10))).unwrap();
    assert!(own(&frame, "h3".into()).is_err());

    // The operator frees the place for another disk.
    lab.call(None, Command::Remove(10)).unwrap();
    lab.register(h3, 11).unwrap();
    assert!(lab.register(h3, 10).is_err());
}
