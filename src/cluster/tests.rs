use super::charter::*;
use super::hosts::*;
use super::identity::*;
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
        certificate: None,
        running: None,
        status: None,
        roles: None,
        copy: false,
        standby: None,
        problem: String::new(),
    }
}

#[test]
fn automatic_recovery_is_one_strict_line() {
    assert_eq!(settings(LIST).unwrap(), None);
    let text = format!("recovery=automatic lost=6s preload=1m # comment\n{LIST}");
    let hosts = parse(&text).unwrap();
    assert_eq!(hosts, parse(LIST).unwrap());
    let recovery = settings(&text).unwrap().unwrap();
    // Only storage hosts can get a role.
    let pool = recovery.pool(&hosts, |name| Path::new("hosts").join(name));
    let pool = crate::pool::Pool::parse(&pool, Path::new("/x")).unwrap();
    let names: Vec<_> = pool.hosts.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["h1", "h2", "h3"]);
    assert_eq!(pool.hosts[1].path, Path::new("/x/hosts/h2"));
    assert_eq!(pool.lost, Duration::from_secs(6));
    assert_eq!(pool.preload, Some(Duration::from_secs(60)));
    for bad in [
        "recovery=maybe",
        "lost=6s",
        "recovery=automatic lost",
        "recovery=automatic lost=1s",
        "recovery=automatic other=1s",
        "recovery=automatic\nrecovery=automatic",
    ] {
        assert!(settings(bad).is_err(), "{bad}");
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
    seen.insert("h2".into(), Err("offline: no route".into()));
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
            Record::create(dirs[i].path(), "lab", &name).unwrap()
        };
        let lab = Self {
            hosts: parse(&list).unwrap(),
            records: (0..count).map(|i| RefCell::new(create(i))).collect(),
            dirs,
        };
        for i in 0..count {
            for other in 0..count {
                lab.introduce(i, &lab.member(other));
            }
        }
        lab
    }

    /// What a survey on the route to this host does.
    fn introduce(&self, i: usize, who: &Member) {
        let mut record = self.records[i].borrow_mut();
        record.meet(self.dirs[i].path(), &self.hosts, who).unwrap();
    }

    fn proposal(&self, from: usize, number: u64, value: Option<Charter>) -> Proposal {
        let from = self.member(from);
        Proposal {
            electorate: electorate(&self.hosts),
            ballot: (number, from.id),
            from,
            value,
        }
    }

    fn vote(&self, i: usize, proposal: &Proposal) -> Vote {
        let mut record = self.records[i].borrow_mut();
        record.vote(self.dirs[i].path(), &self.hosts, proposal)
    }

    fn refused(&self, i: usize, proposal: &Proposal, text: &str) {
        match self.vote(i, proposal) {
            Vote::Refused(reason, _) => assert!(reason.contains(text), "{reason}"),
            vote => panic!("{vote:?} instead of {text}"),
        }
    }

    fn member(&self, i: usize) -> Member {
        let record = self.records[i].borrow();
        Member {
            name: record.name.clone(),
            id: record.id(),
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
    ) -> Result<Certificate, (String, Ballot)> {
        let voter = self.records[from].borrow().clone();
        let ballot = voter.next_ballot(seen).unwrap();
        propose(&voter, &self.hosts, ballot, wanted, |host, proposal| {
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
                Ok(proof) => {
                    let old = chosen.get_or_insert_with(|| proof.charter().clone());
                    assert_eq!(old, proof.charter(), "seed {seed}");
                    if next(4) == 0 {
                        let mut record = lab.records[from].borrow_mut();
                        record
                            .learn(lab.dirs[from].path(), &lab.hosts, &proof)
                            .unwrap();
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
    assert_eq!(*other.unwrap().charter(), wanted);
}

#[test]
fn a_host_without_its_directory_has_no_vote() {
    let lab = Lab::new(3);
    let mut proposal = lab.proposal(1, 1, None);
    proposal.from.id = 99;
    proposal.ballot.1 = 99;
    lab.refused(0, &proposal, "new identity");
    // The first answer on the route counts, and a caller cannot replace it.
    lab.introduce(0, &proposal.from);
    lab.refused(0, &proposal, "new identity");

    // The set of voters cannot change after the first promise.
    let proposal = lab.proposal(1, 1, None);
    assert_eq!(lab.vote(0, &proposal), Vote::Promise(None));
    let more = parse("h0 roles=data\nh1 roles=data\nh2 roles=data\nh3 roles=data").unwrap();
    let mut proposal = lab.proposal(1, 2, None);
    proposal.electorate = electorate(&more);
    let mut voter = lab.records[0].borrow_mut();
    let vote = voter.vote(lab.dirs[0].path(), &more, &proposal);
    assert!(matches!(vote, Vote::Refused(reason, _) if reason.contains("another list")));
}

#[test]
fn an_attempt_belongs_to_one_host_and_one_value() {
    let lab = Lab::new(3);
    let charter = lab.charter([0, 1, 2]);
    let mut foreign = lab.proposal(1, 1, None);
    foreign.ballot.1 = lab.member(2).id;
    lab.refused(0, &foreign, "belongs to another host");
    foreign.value = Some(charter.clone());
    lab.refused(0, &foreign, "belongs to another host");

    // No peer can use up the numbers, neither in a request nor in a refusal.
    for number in [u64::MAX, (1 << 32) + 1] {
        for value in [None, Some(charter.clone())] {
            lab.refused(0, &lab.proposal(1, number, value), "too high");
        }
    }
    let next = lab.records[0].borrow().next_ballot((u64::MAX, 0)).unwrap();
    assert_eq!(next, (1001, lab.member(0).id));
    let vote = lab.vote(0, &lab.proposal(1, 1, None));
    assert_eq!(vote, Vote::Promise(None));
    assert_eq!(lab.records[0].borrow().next_ballot((0, 0)).unwrap().0, 2);

    // Repeating an acceptance is harmless, but its value cannot change.
    let accept = lab.proposal(1, 1, Some(charter));
    assert!(matches!(lab.vote(0, &accept), Vote::Accepted(_)));
    assert!(matches!(lab.vote(0, &accept), Vote::Accepted(_)));
    let other = lab.proposal(1, 1, Some(lab.charter([1, 0, 2])));
    lab.refused(0, &other, "already has other roles");
}

#[test]
fn only_a_proven_charter_is_believed() {
    let lab = Lab::new(5);
    let proof = lab.attempt(0, lab.charter([0, 1, 2]), (0, 0), || (true, true));
    let proof = proof.unwrap();
    let dir = directory();
    let mut hosts = lab.hosts.clone();
    hosts.extend(parse("w9").unwrap());
    let mut guest = Record::create(dir.path(), "lab", "w9").unwrap();
    let mut learn = |hosts: &[Host], proof: &Certificate| {
        let result = guest.learn(dir.path(), hosts, proof);
        assert_eq!(result.is_ok(), guest.charter().is_some());
        result.map_err(|e| e.to_string())
    };
    // Nobody has introduced these hosts yet.
    let reason = learn(&hosts, &proof).unwrap_err();
    assert!(
        reason.contains("identity of host h0 is not known"),
        "{reason}"
    );
    for (i, host) in hosts.iter_mut().take(5).enumerate() {
        host.id = Some(lab.member(i).id);
    }

    // Postcard has no field names, so change the parts by their position.
    type Raw = ((String, Vec<String>, Ballot, Charter), Vec<(String, Seal)>);
    let raw: Raw = decode(&encode(&proof).unwrap()).unwrap();
    let mut refuse = |change: &dyn Fn(&mut Raw), text: &str| {
        let mut raw = raw.clone();
        change(&mut raw);
        let forged: Certificate = decode(&encode(&raw).unwrap()).unwrap();
        let reason = learn(&hosts, &forged).unwrap_err();
        assert!(reason.contains(text), "{text}: {reason}");
    };
    refuse(&|raw| raw.1.clear(), "h0 did not accept");
    refuse(&|raw| raw.0.3.members.swap(0, 1), "invalid signature");
    refuse(&|raw| raw.0.2.0 += 1, "invalid signature");
    refuse(&|raw| raw.0.0 = "other".into(), "another cluster");
    refuse(&|raw| drop(raw.1.remove(2)), "h2 did not accept");
    refuse(&|raw| raw.1.push(raw.1[0].clone()), "has no vote");

    // A machine that signs everything itself has only one identity, and an
    // authorized client is no voter.
    let own = tempdir().unwrap();
    let thief = Record::create(own.path(), "lab", "h4").unwrap();
    let sign_all = |raw: &mut Raw| {
        for member in &mut raw.0.3.members {
            member.id = thief.id();
        }
        let seal = thief.sign("PulsarFS charter 1", &raw.0).unwrap();
        raw.1 = raw.0.1.iter().map(|n| (n.clone(), seal.clone())).collect();
    };
    refuse(&sign_all, "only 0 of 3 necessary signatures");
    let clients = parse("h0 roles=data\nh1 roles=data\nh2 roles=witness\nh3\nh4").unwrap();
    let mut few = hosts.clone();
    for (host, role) in few.iter_mut().zip(&clients) {
        (host.data, host.witness) = (role.data, role.witness);
    }
    // Three of five signatures remain, exactly the members.
    learn(&few, &proof).unwrap();
    learn(&hosts, &proof).unwrap();
}

#[test]
fn a_replaced_machine_does_not_hide_the_roles() {
    let lab = Lab::new(3);
    let proof = lab.attempt(0, lab.charter([0, 1, 2]), (0, 0), || (true, true));
    let proof = proof.unwrap();
    let dir = directory();
    let mut fresh = Record::create(dir.path(), "lab", "h0").unwrap();
    let mut hosts = lab.hosts.clone();
    for i in [1, 2] {
        let who = lab.member(i);
        fresh.meet(dir.path(), &hosts, &who).unwrap();
    }
    // The operator authorizes the new directory of this host. The two other
    // signatures are still a majority.
    hosts[0].id = Some(fresh.id());
    fresh.learn(dir.path(), &hosts, &proof).unwrap();

    // Another result can only mean that the same names formed two clusters.
    let other = Lab::new(3);
    let mut hosts = other.hosts.clone();
    for (i, host) in hosts.iter_mut().enumerate() {
        host.id = Some(other.member(i).id);
    }
    let proof = other.attempt(0, other.charter([1, 0, 2]), (0, 0), || (true, true));
    let result = fresh.learn(dir.path(), &hosts, &proof.unwrap());
    assert!(result.unwrap_err().to_string().contains("other roles"));
}

#[test]
fn only_the_operator_declares_former_identities_and_later_hosts() {
    // Three of four hosts are a majority, and the fourth one is offline.
    let lab = Lab::new(4);
    let proof = lab.attempt(0, lab.charter([0, 1, 2]), (0, 0), || (true, true));
    let proof = proof.unwrap();
    let old = lab.member(0).id;
    let dir = directory();
    let mut fresh = Record::create(dir.path(), "lab", "h0").unwrap();
    for i in [1, 2] {
        let who = lab.member(i);
        fresh.meet(dir.path(), &lab.hosts, &who).unwrap();
    }
    let mut learn = |hosts: &[Host]| {
        let result = fresh.learn(dir.path(), hosts, &proof);
        result.map_err(|e| e.to_string())
    };
    let reason = learn(&lab.hosts).unwrap_err();
    assert!(reason.contains("only 2 of 3"), "{reason}");
    let mut hosts = lab.hosts.clone();
    hosts[0].former = vec![5, old];
    // Two hosts more than voted: three of six are no majority.
    let later = parse("h4 roles=data\nh5 roles=data").unwrap();
    hosts.extend(later);
    let reason = learn(&hosts).unwrap_err();
    assert!(reason.contains("only 3 of 4"), "{reason}");
    for host in &mut hosts[4..] {
        host.added = true;
    }
    assert_eq!(electorate(&hosts), ["h0", "h1", "h2", "h3"]);
    learn(&hosts).unwrap();

    // The former identity itself gets no access.
    assert_ne!(authorized(&hosts, &fresh.known, "h0"), Some(old));
}

#[test]
fn a_few_hosts_cannot_name_themselves_as_all_voters() {
    let lab = Lab::new(7);
    // The three last hosts follow the protocol among themselves.
    let own: Vec<_> = lab.hosts[4..].to_vec();
    let forge = |hosts: &[Host], records: &[(usize, &Record)], charter: Charter| {
        let voter = records[0].1;
        let ballot = voter.next_ballot((0, 0)).unwrap();
        propose(voter, hosts, ballot, charter, |host, proposal| {
            let (_, record) = records
                .iter()
                .find(|(i, _)| lab.hosts[*i].name == host)
                .unwrap();
            let dir = directory();
            let mut record = (*record).clone();
            Ok(record.vote(dir.path(), hosts, proposal))
        })
        .unwrap()
    };
    let records: Vec<Record> = (4..7).map(|i| lab.records[i].borrow().clone()).collect();
    let mut parts: Vec<_> = records
        .iter()
        .enumerate()
        .map(|(i, r)| (i + 4, r))
        .collect();
    let refused = |proof: &Certificate, list: &[Host], text: &str| {
        let mut honest = lab.records[0].borrow().clone();
        let result = honest.learn(lab.dirs[0].path(), list, proof);
        let reason = result.unwrap_err().to_string();
        assert!(reason.contains(text), "{reason}");
        assert!(honest.charter().is_none());
    };
    refused(
        &forge(&own, &parts, lab.charter([4, 5, 6])),
        &lab.hosts,
        "only 3 of 4",
    );

    // An invented former identity of a fourth host does not help either.
    let dir = directory();
    let fake = Record::create(dir.path(), "lab", "h3").unwrap();
    let mut hosts = lab.hosts[3..].to_vec();
    for (host, i) in hosts.iter_mut().zip(3..) {
        host.id = Some(lab.member(i).id);
    }
    // The real host was replaced, so its own signature is not necessary.
    let mut list = lab.hosts.clone();
    list[3].id = hosts[0].id;
    hosts[0].id = Some(fake.id());
    let mut charter = lab.charter([3, 4, 5]);
    charter.members[0].id = fake.id();
    parts.insert(0, (3, &fake));
    refused(&forge(&hosts, &parts, charter), &list, "only 3 of 4");
}

/// Three holders and a client, without the services of their roles.
struct Machines {
    _root: TempDir,
    all: Vec<Arc<Instance>>,
}

impl Machines {
    fn new() -> Self {
        Self::founded(1)
    }

    fn founded(generation: u32) -> Self {
        let root = directory();
        let list = "h0 roles=data\nh1 roles=data\nh2 roles=witness\nh3 roles=data\nw\n";
        let hosts = parse(list).unwrap();
        fs::create_dir(root.path().join("routes")).unwrap();
        let all: Vec<_> = hosts
            .iter()
            .map(|host| {
                let dir = root.path().join(&host.name);
                enroll(&dir, "lab", &host.name).unwrap();
                let record = Record::load(&dir).unwrap().unwrap();
                let routes = root.path().join("routes");
                let socket = routes.join(format!("{}.sock", host.name));
                std::os::unix::fs::symlink(dir.join(SOCKET), socket).unwrap();
                let instance = Instance::new(record, dir, "m".into(), routes);
                let mut state = instance.state.lock().unwrap();
                state.hosts = hosts.clone();
                if generation == AUTOMATIC {
                    state.recovery = settings("recovery=automatic").unwrap();
                }
                drop(state);
                instance.observe();
                Arc::new(instance)
            })
            .collect();
        for instance in &all {
            instance.listen().unwrap();
            for other in &all {
                let who = other.own();
                let mut state = instance.state.lock().unwrap();
                let State { record, hosts, .. } = &mut *state;
                record.meet(&instance.dir, hosts, &who).unwrap();
            }
        }
        let machines = Self { _root: root, all };
        let voter = machines.all[0].state.lock().unwrap().record.clone();
        let members = [0, 1, 2].map(|i| machines.all[i].own());
        let wanted = Charter {
            generation,
            members,
        };
        let ballot = voter.next_ballot((0, 0)).unwrap();
        let proof = propose(&voter, &hosts, ballot, wanted, |host, proposal| {
            let call = Call::Vote(Box::new(proposal.clone()));
            match machines.all[0].ask(host, call) {
                Ok((Answer::Vote(vote), _)) => Ok(*vote),
                other => Err(format!("{other:?}")),
            }
        });
        let proof = proof.unwrap();
        for instance in &machines.all {
            let mut state = instance.state.lock().unwrap();
            let learned = state.record.learn(&instance.dir, &hosts, &proof);
            learned.unwrap();
        }
        for (i, slot) in SLOTS.into_iter().enumerate() {
            let dir = machines.all[i].dir.join(slot.directory());
            fs::create_dir(&dir).unwrap();
            machines.all[i].state.lock().unwrap().running = Some(slot);
        }
        machines
    }

    fn connect(&self, from: usize, slot: Slot, port: Port) -> Result<UnixStream, String> {
        let call = Call::Connect {
            generation: 1,
            slot,
            port,
        };
        match self.all[from].ask(&format!("h{}", slot as usize), call) {
            Ok((Answer::Connected, stream)) => Ok(stream),
            Ok((Answer::Refused(reason), _)) => Err(reason),
            other => panic!("{other:?}"),
        }
    }
}

/// A service that repeats every frame.
fn echo(path: &Path) {
    let listener = bind(path).unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            thread::spawn(move || {
                while let Ok(bytes) = receive(&stream) {
                    send(&stream, &bytes).unwrap();
                }
            });
        }
    });
}

#[test]
fn only_the_copies_reach_votes_and_replication() {
    let m = Machines::new();
    echo(&m.all[0].dir.join("data/peer.sock"));
    echo(&m.all[0].dir.join("data/api.sock"));
    echo(&m.all[2].dir.join("witness/witness.sock"));
    for from in [2, 4] {
        let reason = m.connect(from, Slot::A, Port::Peer).unwrap_err();
        assert!(reason.contains("only the other copy"), "{reason}");
    }
    let reason = m.connect(4, Slot::C, Port::Witness).unwrap_err();
    assert!(reason.contains("only a copy"), "{reason}");
    m.connect(1, Slot::A, Port::Peer).unwrap();
    for from in [0, 1] {
        m.connect(from, Slot::C, Port::Witness).unwrap();
    }

    // A reserve only prepares its copy. The tags are Info for a copy, and
    // Register, Poll, List and Remove for the witness.
    let magic = crate::standby::MAGIC;
    let owned = crate::standby::OWNED;
    let command = |body: &[u8]| {
        let mut frame = encode(&("version", "lab")).unwrap();
        frame.extend(body);
        frame
    };
    let mut named = encode(&"h3").unwrap();
    named.extend([1, 7, 8, 0]);
    let ports = [
        (Slot::A, Port::Peer, command(&[0]), magic, command(&[0])),
        (
            Slot::C,
            Port::Witness,
            command(&[1, 7, 8, 0]),
            owned,
            command(&named),
        ),
    ];
    for (slot, port, sent, kind, received) in ports {
        let stream = m.connect(3, slot, port).unwrap();
        for frame in [magic, &sent] {
            send(&stream, frame).unwrap();
        }
        // The witness learns the authenticated name of the reserve.
        for frame in [kind, &received] {
            assert_eq!(receive(&stream).unwrap(), frame);
        }
        // One command, then nothing that a voter could understand.
        let _ = send(&stream, magic);
        assert!(receive(&stream).is_err());
        for frames in [
            [magic, &command(&[3, 7])],
            [b"vote".as_slice(), &sent],
            [owned, &received],
            [magic, b"vote"],
        ] {
            let stream = m.connect(3, slot, port).unwrap();
            for frame in frames {
                let _ = send(&stream, frame);
            }
            assert!(receive(&stream).is_err(), "{frames:?}");
        }
    }

    // Everybody uses files, but only the copies administrate them.
    let administration = [
        Request::Degraded(None),
        Request::Replace(Id::B, 7),
        Request::ReplacementPlan,
        Request::Compact(None),
        Request::As(1, Box::new(Request::Change(crate::fs::Change::Fence(2)))),
    ];
    let refusal = encode(&crate::fs::Result::<Reply>::Err(libc::EPERM)).unwrap();
    for request in administration {
        let bytes = encode(&request).unwrap();
        for (from, expected) in [(1, &bytes), (3, &refusal), (4, &refusal)] {
            let stream = m.connect(from, Slot::A, Port::Api).unwrap();
            // Also as the second request of a connection.
            let discover = encode(&Request::Discover).unwrap();
            send(&stream, &discover).unwrap();
            assert_eq!(receive(&stream).unwrap(), discover);
            send(&stream, &bytes).unwrap();
            assert_eq!(receive(&stream).unwrap(), *expected, "{request:?}");
        }
    }
}

#[test]
fn a_name_without_its_key_opens_nothing() {
    let m = Machines::new();
    echo(&m.all[2].dir.join("witness/witness.sock"));
    let socket = m.all[2].dir.join(SOCKET);
    let secret = |i: usize| m.all[i].state.lock().unwrap().record.clone();
    let letter = |from: &str, to: &str, challenge| Letter {
        cluster: "lab".into(),
        from: from.into(),
        to: to.into(),
        challenge,
        nonce: [1; 32],
        call: Call::Connect {
            generation: 1,
            slot: Slot::C,
            port: Port::Witness,
        },
    };
    let attempt = |signer: usize, make: &dyn Fn(Nonce) -> Letter| {
        let opened = exchange(&socket, |challenge| {
            let letter = make(challenge);
            let seal = secret(signer).sign(CALL, &letter)?;
            Ok(Opening::Signed(Box::new(letter), seal))
        });
        match opened.unwrap().0 {
            Answer::Refused(reason) => reason,
            answer => format!("{answer:?}"),
        }
    };
    assert_eq!(attempt(0, &|c| letter("h0", "h2", c)), "Connected");
    // The client uses the name of a copy.
    let reason = attempt(4, &|c| letter("h0", "h2", c));
    assert!(reason.contains("not the authorized one"), "{reason}");
    // Another host repeats an old call, or passes on one that it received.
    let reason = attempt(0, &|_| letter("h0", "h2", [0; 32]));
    assert!(reason.contains("this route leads to"), "{reason}");
    let reason = attempt(0, &|c| letter("h0", "h1", c));
    assert!(reason.contains("this route leads to"), "{reason}");

    // The signature covers the contents.
    let answer = exchange(&socket, |challenge| {
        let mut letter = letter("w", "h2", challenge);
        let seal = secret(4).sign(CALL, &letter)?;
        letter.from = "h0".into();
        Ok(Opening::Signed(Box::new(letter), seal))
    });
    assert!(matches!(answer.unwrap().0, Answer::Refused(r) if r.contains("signature")));

    // Nobody can propose for another host.
    let state = m.all[0].state.lock().unwrap();
    let proposal = Proposal {
        from: m.all[0].own(),
        electorate: electorate(&state.hosts),
        ballot: (9, m.all[0].id),
        value: None,
    };
    drop(state);
    let call = Call::Vote(Box::new(proposal));
    let (answer, _) = m.all[3].ask("h1", call).unwrap();
    assert!(matches!(answer, Answer::Refused(r) if r.contains("another host")));

    // A forged report changes neither identities nor roles.
    let client = &m.all[4];
    let mut state = client.state.lock().unwrap();
    let before = state.record.charter().cloned();
    let known = state.record.known.clone();
    let mut report = state.online("w").unwrap().clone();
    drop(state);
    report.certificate = None;
    let who = Member {
        name: "h0".into(),
        id: client.id,
    };
    let holder = &m.all[1];
    state = holder.state.lock().unwrap();
    holder.note(&mut state, &report, &who);
    assert_eq!(state.record.known["h0"], known["h0"]);
    assert_eq!(state.record.charter().cloned(), before);
}

#[test]
fn most_storage_hosts_prove_the_roles_after_the_first_holders_are_gone() {
    let try_with = |generation, reports: usize, wrong_identity: bool| {
        let m = Machines::founded(generation);
        let w = &m.all[4];
        let mut state = w.state.lock().unwrap();
        let proof = state.record.certificate.take().unwrap();
        // Two founders have returned with new directories since.
        for name in ["h0", "h2"] {
            state.record.known.insert(name.into(), 7);
        }
        let hosts = state.hosts.clone();
        let refused = state.record.learn(&w.dir, &hosts, &proof);
        assert!(refused.is_err());
        for (i, name) in ["h0", "h1", "h2", "h3"].into_iter().enumerate() {
            let mut answer = report(name, &hosts);
            answer.id = state.record.known[name];
            if wrong_identity {
                answer.id += 1;
            }
            answer.certificate = (i < reports).then(|| proof.clone());
            state.seen.insert(name.into(), Ok(answer));
        }
        confirmed(&state.record, &hosts, &state.seen, &proof)
    };
    assert!(try_with(AUTOMATIC, 3, false));
    assert!(!try_with(AUTOMATIC, 2, false));
    assert!(!try_with(AUTOMATIC, 4, true));
    // With fixed roles, the operator has to name the former identities.
    assert!(!try_with(1, 4, false));
}

#[test]
fn only_data_hosts_reach_the_votes_of_automatic_recovery() {
    use super::routes::Access;
    for port in [Port::Peer, Port::Witness, Port::Api] {
        assert_eq!(port.admit_member(true), Ok(Access::Full));
    }
    assert_eq!(Port::Api.admit_member(false), Ok(Access::Files));
    for port in [Port::Peer, Port::Witness, Port::Submit] {
        assert!(port.admit_member(false).is_err());
    }
}

#[test]
fn a_former_holder_on_the_route_stops_no_role() {
    let m = Machines::new();
    let b = &m.all[1];
    let mut state = b.state.lock().unwrap();
    let mut answer = report("h0", &state.hosts);
    answer.machine = "same".into();
    let real = m.all[0].own();
    let old = Member {
        name: "h0".into(),
        id: 5,
    };

    let witness = report("h2", &state.hosts);
    state.seen.insert("h2".into(), Ok(witness));
    answer.id = old.id;
    b.receive(&mut state, answer.clone(), &old);
    assert!(state.online("h0").is_none());
    assert_eq!(state.blocked(Slot::B, "same"), None);
    let reason = state.seen["h0"].as_ref().unwrap_err();
    assert!(reason.contains("is not the recorded one"), "{reason}");

    // The real holder on this machine does have priority.
    answer.id = real.id;
    b.receive(&mut state, answer, &real);
    let reason = state.blocked(Slot::B, "same").unwrap();
    assert!(reason.contains("same machine"), "{reason}");
    // Its last report counts no longer when the operator replaces it.
    let index = state.hosts.iter().position(|h| h.name == "h0").unwrap();
    state.hosts[index].id = Some(9);
    assert!(state.online("h0").is_none());
    assert_eq!(state.blocked(Slot::B, "same"), None);
}

#[test]
fn a_machine_with_an_unauthorized_identity_still_reports_itself() {
    let m = Machines::new();
    let own = &m.all[3];
    for change in [Some(9), None] {
        let mut state = own.state.lock().unwrap();
        match change {
            Some(_) => state.hosts.iter_mut().for_each(|host| host.id = change),
            None => state.hosts.clear(),
        }
        assert!(state.online("h3").is_none());
        drop(state);
        let answer = own.handle(&m.all[1].own(), Call::Survey);
        assert!(matches!(answer, Ok((Answer::Report(_), None))));
    }
}

#[test]
fn a_witness_cannot_lead_clients_to_itself() {
    let m = Machines::founded(AUTOMATIC);
    // Whatever the witness puts on its sockets, its instance forwards there.
    let member = m.all[2].dir.join(MEMBER);
    fs::create_dir(&member).unwrap();
    for name in ["api.sock", "a.api", "b.api"] {
        echo(&member.join(name));
    }
    let client = &m.all[4];
    let member = |i: usize| m.all[i].own();
    let seats = [0, 1, 2].map(|i| (member(i).name, member(i).id));
    let genuine = crate::mandate::first(&seats);
    let mut forged = genuine.clone();
    forged.term = 99;
    forged.seats.swap(0, 2);

    let mut state = client.state.lock().unwrap();
    let answer = |state: &State, i: usize, config: &Config| {
        let mut answer = report(&member(i).name, &state.hosts);
        answer.id = member(i).id;
        answer.roles = Some(Roles {
            config: Some(config.clone()),
            lines: Vec::new(),
            copy: "primary".into(),
            arbiter: "reserve".into(),
        });
        let Reply::Identity { status, .. } = crate::rpc::tests::identity(Id::A, config.term) else {
            unreachable!()
        };
        answer.status = Some(status);
        answer
    };
    let rogue = answer(&state, 2, &forged);
    state.follow(&rogue, &member(2));
    client.receive(&mut state, rogue, &member(2));
    assert_eq!(state.host_of(Slot::A), Some("h0"));
    assert!(state.primary().is_none());
    // The same report counts if it comes from a host that may store data.
    let copy = answer(&state, 1, &genuine);
    state.follow(&copy, &member(1));
    client.receive(&mut state, copy, &member(1));
    assert_eq!(state.composition, Some(genuine));
    assert!(state.primary().is_some());
    drop(state);

    for port in [Port::ReplacementA, Port::ReplacementB] {
        let error = client.open(&Target::Role(Slot::C, port)).unwrap_err();
        assert!(error.to_string().contains("fixed roles"), "{error}");
    }
}

#[test]
fn the_list_takes_no_role_away() {
    let m = Machines::founded(AUTOMATIC);
    let h1 = &m.all[1];
    let seats = [0, 1, 2].map(|i| (m.all[i].name.clone(), m.all[i].id));
    h1.state.lock().unwrap().composition = Some(crate::mandate::first(&seats));
    let list = h1.dir.join("list");
    let try_list = |text: &str| {
        fs::write(&list, format!("recovery=automatic\n{text}")).unwrap();
        h1.reload(&list);
        let state = h1.state.lock().unwrap();
        let data = state.host("h0").unwrap().data;
        (data, state.list_problem.clone())
    };
    let rest = "h1 roles=data\nh2 roles=witness\nh3 roles=data\nw\n";
    // The holder of a copy remains one, so clients and votes still reach it.
    for text in [rest.to_string(), format!("h0 roles=witness\n{rest}")] {
        let (data, problem) = try_list(&text);
        assert!(data && problem.contains("h0"), "{problem}");
    }
    // Afterwards, the list decides.
    let mut state = h1.state.lock().unwrap();
    state.composition.as_mut().unwrap().seats[0]
        .as_mut()
        .unwrap()
        .host = "h3".into();
    drop(state);
    let (data, problem) = try_list(&format!("h0 roles=witness\n{rest}"));
    assert!(!data && problem.is_empty(), "{problem}");
    let pool = fs::read_to_string(h1.dir.join(POOL)).unwrap();
    assert!(pool.contains("h0 h0 arbiter "), "{pool}");
}
