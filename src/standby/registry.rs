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
) -> io::Result<()> {
    // Never hold the registry lock across socket reads or writes.
    let cmd = request(stream, pair)?;
    let result = (|| {
        let mut registry = registry.lock().unwrap();
        let mut list = entries(dir)?;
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
                    reply.ticket = entry.ticket;
                    return Ok(reply);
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
                let entry = list
                    .get(&disk)
                    .filter(|e| e.ticket == ticket)
                    .ok_or_else(|| invalid("unknown or revoked standby"))?;
                reply.assignment = entry
                    .claim
                    .filter(|(slot, _)| disks[slot.slot()] == Some(disk));
                if let Some(report) = report {
                    registry.reports.insert(disk, (Instant::now(), report));
                }
            }
            Command::List => {
                for (disk, entry) in list {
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
