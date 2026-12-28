use super::charter::*;
use super::hosts::*;
use super::*;
use std::cell::RefCell;
use tempfile::{TempDir, tempdir, tempdir_in};

const LIST: &str = "
# name  attributes
h1 roles=data,witness domain=r1 free=1K
h2 roles=data,witness domain=r2
h3 roles=data,witness domain=r3
w4 domain=r1
";

fn report(name: &str, hosts: &[Host]) -> Report {
    Report {
        name: name.into(),
        id: name.bytes().fold(0, |id, b| id * 256 + u128::from(b)),
        machine: format!("m-{name}"),
        dir: "/srv/pulsarfs".into(),
        free: 1 << 20,
        electorate: electorate(hosts),
        charter: None,
        running: None,
        status: None,
        copy: false,
        standby: None,
        problem: String::new(),
    }
}

fn all(hosts: &[Host]) -> BTreeMap<String, Seen> {
    let seen = |host: &Host| (host.name.clone(), Ok(report(&host.name, hosts)));
    hosts.iter().map(seen).collect()
}

fn names(charter: &Charter) -> [&str; 3] {
    charter.members.each_ref().map(|m| m.name.as_str())
}

#[test]
fn the_list_is_strict() {
    let hosts = parse(LIST).unwrap();
    assert_eq!(hosts.len(), 4);
    assert_eq!((hosts[0].free, hosts[0].domain.as_str()), (1024, "r1"));
    assert!(!hosts[3].stores());
    assert_eq!(electorate(&hosts), ["h1", "h2", "h3"]);
    for bad in [
        "a\na",
        "a roles=manager",
        "a role=data",
        "a dir=relative",
        "../a",
        "a domain=",
        "a id=xyz",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn roles_go_to_three_independent_machines() {
    let hosts = parse(LIST).unwrap();
    let mut seen = all(&hosts);
    let known = Known::new();
    let charter = assign(&hosts, &seen, &known).unwrap();
    assert_eq!(names(&charter), ["h1", "h2", "h3"]);

    // A host that can only be the witness is preferred for it.
    let hosts = parse(&format!("{LIST}\nw5 roles=witness")).unwrap();
    let charter = assign(&hosts, &all(&hosts), &known).unwrap();
    assert_eq!(names(&charter), ["h1", "h2", "w5"]);

    // Two services on one kernel, one failure domain, or a full disk.
    let hosts = parse(LIST).unwrap();
    seen.get_mut("h3").unwrap().as_mut().unwrap().machine = "m-h1".into();
    let reason = assign(&hosts, &seen, &known).unwrap_err();
    assert!(reason.contains("h3: available (domain r3, machine m-h1)"));
    let near = parse(&LIST.replace("r3", "r2")).unwrap();
    assert!(assign(&near, &all(&near), &known).is_err());
    let mut seen = all(&hosts);
    seen.get_mut("h1").unwrap().as_mut().unwrap().free = 1000;
    // This host can still be the witness.
    let charter = assign(&hosts, &seen, &known).unwrap();
    assert_eq!(names(&charter), ["h2", "h3", "h1"]);
}

#[test]
fn every_refusal_has_a_reason() {
    let hosts = parse(&LIST.replace("domain=r3", "domain=r3 dir=/mnt/disk")).unwrap();
    let known = Known::from([("h1".into(), 7)]);
    let mut seen = all(&hosts);
    seen.insert("h2".into(), Err("no route".into()));
    let reason = assign(&hosts, &seen, &known).unwrap_err();
    for part in [
        "h1: identity",
        "h2: offline: no route",
        "h3: directory /srv/pulsarfs is not the authorized one (/mnt/disk)",
    ] {
        assert!(reason.contains(part), "{part}: {reason}");
    }
    assert!(!reason.contains("w4"));

    // Different lists have majorities that do not overlap.
    let hosts = parse(LIST).unwrap();
    let mut seen = all(&hosts);
    let other = seen.get_mut("h2").unwrap().as_mut().unwrap();
    other.electorate.push("h9".into());
    let reason = assign(&hosts, &seen, &Known::new()).unwrap_err();
    assert!(reason.contains("h2 has another list"), "{reason}");
}

/// Every vote is synchronized several times. Without a power failure, memory
/// tests the same logic.
fn directory() -> TempDir {
    tempdir_in("/dev/shm").unwrap_or_else(|_| tempdir().unwrap())
}

struct Lab {
    dirs: Vec<TempDir>,
    hosts: Vec<Host>,
    records: Vec<RefCell<Record>>,
}

impl Lab {
    fn new(count: usize) -> Self {
        let list: String = (0..count)
            .map(|i| format!("h{i} roles=data,witness\n"))
            .collect();
        let dirs: Vec<_> = (0..count).map(|_| directory()).collect();
        let create = |i: usize| {
            let name = format!("h{i}");
            Record::create(dirs[i].path(), "lab", &name, None).unwrap()
        };
        Self {
            hosts: parse(&list).unwrap(),
            records: (0..count).map(|i| RefCell::new(create(i))).collect(),
            dirs,
        }
    }

    fn member(&self, i: usize) -> Member {
        let record = self.records[i].borrow();
        Member {
            name: record.name.clone(),
            id: record.id,
        }
    }

    fn charter(&self, slots: [usize; 3]) -> Charter {
        Charter {
            generation: 1,
            members: slots.map(|i| self.member(i)),
        }
    }

    /// `deliver` decides whether the request and the reply arrive.
    fn attempt(
        &self,
        from: usize,
        wanted: Charter,
        seen: Ballot,
        deliver: impl Fn() -> (bool, bool),
    ) -> Result<Charter, (String, Ballot)> {
        let ballot = self.records[from].borrow().next_ballot(seen);
        let proposal = Proposal {
            from: self.member(from),
            electorate: electorate(&self.hosts),
            ballot,
            value: None,
        };
        propose(&proposal, wanted, |host, proposal| {
            let i = self.hosts.iter().position(|h| h.name == host).unwrap();
            let (request, reply) = deliver();
            if !request {
                return Err("lost".into());
            }
            // Restart before every request: only the file counts.
            let mut record = Record::load(self.dirs[i].path()).unwrap().unwrap();
            let vote = record.vote(self.dirs[i].path(), &self.hosts, proposal);
            *self.records[i].borrow_mut() = record;
            if reply { Ok(vote) } else { Err("lost".into()) }
        })
    }
}

#[test]
fn concurrent_proposals_have_one_result() {
    for seed in 0..40u32 {
        let lab = Lab::new(3 + seed as usize % 4);
        let count = lab.hosts.len();
        let random = RefCell::new(
            blake3::Hasher::new()
                .update(&seed.to_le_bytes())
                .finalize_xof(),
        );
        let next = |limit: usize| {
            let mut byte = [0];
            random.borrow_mut().fill(&mut byte);
            usize::from(byte[0]) % limit
        };
        let mut chosen: Option<Charter> = None;
        let mut highest = (0, 0);
        for round in 0..40 {
            let from = next(count);
            let first = next(count);
            let wanted = lab.charter([first, (first + 1) % count, (first + 2) % count]);
            // The network is unreliable at first, and works at the end.
            let quality = if round < 30 { 3 } else { usize::MAX };
            let deliver = || (next(100) % quality != 1, next(100) % quality != 1);
            let deliver = || if round < 30 { deliver() } else { (true, true) };
            match lab.attempt(from, wanted, highest, deliver) {
                Ok(charter) => {
                    let old = chosen.get_or_insert_with(|| charter.clone());
                    assert_eq!(*old, charter, "seed {seed}");
                    if next(4) == 0 {
                        let mut record = lab.records[from].borrow_mut();
                        record.learn(lab.dirs[from].path(), &charter).unwrap();
                    }
                }
                Err((_, seen)) => highest = highest.max(seen),
            }
        }
        assert!(chosen.is_some(), "seed {seed}");
    }
}

#[test]
fn a_minority_and_an_absent_member_choose_nothing() {
    let lab = Lab::new(5);
    let reached = RefCell::new(0);
    // Only the first two of five hosts answer.
    let deliver = || {
        *reached.borrow_mut() += 1;
        (*reached.borrow() <= 2, true)
    };
    let (reason, _) = lab
        .attempt(0, lab.charter([0, 1, 2]), (0, 0), deliver)
        .unwrap_err();
    assert!(reason.contains("2 of 3 necessary hosts agree"), "{reason}");

    // A majority accepts, but the future witness does not answer.
    let lab = Lab::new(5);
    let sent = RefCell::new(0);
    let deliver = || {
        *sent.borrow_mut() += 1;
        (*sent.borrow() != 5 + 3, true)
    };
    let wanted = lab.charter([0, 1, 2]);
    let (reason, seen) = lab.attempt(0, wanted.clone(), (0, 0), deliver).unwrap_err();
    assert!(reason.contains("h0, h1, h2"), "{reason}");
    // Another host must complete the same proposal, not its own.
    let other = lab.attempt(4, lab.charter([4, 3, 2]), seen, || (true, true));
    assert_eq!(other.unwrap(), wanted);
}

#[test]
fn a_host_without_its_directory_has_no_vote() {
    let lab = Lab::new(3);
    let mut voter = lab.records[0].borrow_mut();
    let dir = lab.dirs[0].path();
    voter.meet(dir, &lab.hosts, &lab.member(1)).unwrap();
    let mut proposal = Proposal {
        from: Member {
            name: "h1".into(),
            id: 99,
        },
        electorate: electorate(&lab.hosts),
        ballot: (1, 99),
        value: None,
    };
    let Vote::Refused(reason, _) = voter.vote(dir, &lab.hosts, &proposal) else {
        panic!("the new identity has a vote");
    };
    assert!(reason.contains("new identity"), "{reason}");

    // The set of voters cannot change after the first promise.
    proposal.from = lab.member(1);
    let vote = voter.vote(dir, &lab.hosts, &proposal);
    assert_eq!(vote, Vote::Promise(None));
    let more = parse("h0 roles=data\nh1 roles=data\nh2 roles=data\nh3 roles=data").unwrap();
    proposal.electorate = electorate(&more);
    proposal.ballot = (2, 99);
    let vote = voter.vote(dir, &more, &proposal);
    assert!(matches!(vote, Vote::Refused(reason, _) if reason.contains("another list")));

    // A choice is final, and another one is a conflict.
    let charter = Charter {
        generation: 1,
        members: [0, 1, 2].map(|i| Member {
            name: format!("h{i}"),
            id: i,
        }),
    };
    voter.learn(dir, &charter).unwrap();
    voter.learn(dir, &charter).unwrap();
    let mut other = charter.clone();
    other.members.swap(0, 1);
    assert!(voter.learn(dir, &other).is_err());
    let vote = voter.vote(dir, &lab.hosts, &proposal);
    assert_eq!(vote, Vote::Chosen(charter));
}
