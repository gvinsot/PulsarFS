//! Rules for the composition of a pool, without any processes.
use super::*;
use crate::journal::Head;
use crate::mandate::{Action, Answer, Authority, Id, Message, Origin, reconfigure};
use crate::pool::{ARBITER, Config, Health, Kind, Pool, Report, Seat, Situation, Step};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn seat(host: &str, id: u128, votes: bool) -> Option<Seat> {
    Some(Seat {
        host: host.into(),
        id,
        votes,
    })
}

fn config(term: u64, version: u64, seats: [Option<Seat>; 3]) -> Config {
    Config {
        pool: 7,
        term,
        version,
        seats,
        leaving: None,
        allowance: None,
        drained: Default::default(),
    }
}

fn message(node: Id, disk: u128, term: u64, config: &Config, action: Action) -> Message {
    let mut disks = [None; 2];
    disks[node.slot()] = Some(disk);
    Message {
        membership: None,
        pair: "pair".into(),
        node,
        term,
        action,
        disks,
        new: false,
        config: Some(config.clone()),
    }
}

fn heads(dir: &Path) -> [Head; 2] {
    let mut volume = Volume::open_member(dir, "pair").unwrap();
    let first = volume.head().unwrap();
    commit(&mut volume, create(ROOT, b"x", false));
    [first, volume.head().unwrap()]
}

struct Arbiter {
    root: tempfile::TempDir,
    file: PathBuf,
}

impl Arbiter {
    fn new() -> Self {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("c")).unwrap();
        let file = root.path().join("pool");
        fs::write(&file, "h1 x data,arbiter h1\n").unwrap();
        Self { root, file }
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("c")
    }

    fn open(&self) -> Authority {
        let kind = Kind::Arbiter;
        Authority::open_pooled(&self.dir(), "pair", kind, "h3", &self.file, false).unwrap()
    }
}

#[test]
fn only_holders_of_the_current_composition_get_votes() {
    let arbiter = Arbiter::new();
    let [_, head] = heads(&arbiter.root.path().join("v"));
    let voter = arbiter.open();
    let own = voter.disk().unwrap();
    let ask = |voter: &Authority, message: Message| -> Answer { voter.answer(&message) };
    let seats = [
        seat("h1", 1, true),
        seat("h2", 2, true),
        seat("h3", own, true),
    ];
    let old = config(1, 1, seats.clone());
    let campaign = || Action::Campaign(head.clone(), true);
    let renew = || Action::Renew(Some(head.clone()));
    assert!(ask(&voter, message(Id::A, 1, 1, &old, campaign())).granted);

    // The primary replaces the other copy. The new one has no vote yet.
    let mut new = config(1, 2, seats);
    new.seats[1] = seat("h4", 4, false);
    assert!(ask(&voter, message(Id::A, 1, 1, &new, renew())).granted);
    drop(voter);
    let voter = arbiter.open();
    for (id, sent) in [(2, &old), (2, &new), (4, &new), (9, &new)] {
        let answer = ask(&voter, message(Id::B, id, 5, sent, campaign()));
        assert!(!answer.granted, "{id}");
        // The former holder learns why.
        assert_eq!(answer.offer.unwrap().config, Some(new.clone()));
    }
    let mut foreign = config(9, 9, new.seats.clone());
    foreign.pool = 8;
    assert!(!ask(&voter, message(Id::A, 1, 9, &foreign, renew())).granted);
    // Messages of the same primary can overtake each other.
    assert!(ask(&voter, message(Id::A, 1, 1, &old, renew())).granted);
    let known = ask(&voter, message(Id::A, 1, 1, &new, renew()))
        .offer
        .unwrap();
    assert_eq!(known.config, Some(new.clone()));

    // With its vote, the new copy can win a later election.
    new.version = 3;
    new.seats[1] = seat("h4", 4, true);
    assert!(ask(&voter, message(Id::A, 1, 1, &new, renew())).granted);
    let release = message(Id::A, 1, 1, &new, Action::Resign);
    assert!(ask(&voter, release).granted);
    assert!(ask(&voter, message(Id::B, 4, 2, &new, campaign())).granted);
}

#[test]
fn a_former_arbiter_forgets_its_rights_and_can_return() {
    let arbiter = Arbiter::new();
    let [first, head] = heads(&arbiter.root.path().join("v"));
    let voter = arbiter.open();
    let own = voter.disk().unwrap();
    let mut seats = [
        seat("h1", 1, true),
        seat("h2", 2, true),
        seat("h3", own, true),
    ];
    let old = config(4, 1, seats.clone());
    let campaign = Action::Campaign(head.clone(), true);
    assert!(
        voter
            .answer(&message(Id::A, 1, 4, &old, campaign.clone()))
            .granted
    );
    let prove = Action::Prove(head.clone(), Origin::Both);
    assert!(voter.answer(&message(Id::A, 1, 4, &old, prove)).granted);
    // It keeps its state while it has a vote.
    let seed =
        |config: &Config| message(Id::A, 1, config.term, config, Action::Seed(first.clone()));
    assert!(!voter.answer(&seed(&old)).granted);
    assert_eq!(voter.proof(), Some(head.clone()));
    // It then votes in an election that nobody wins.
    let resign = message(Id::A, 1, 4, &old, Action::Resign);
    assert!(voter.answer(&resign).granted);
    assert!(voter.answer(&message(Id::B, 2, 6, &old, campaign)).granted);

    // The others go on with a lower term. A renewal alone is not enough...
    let renew = |config: &Config| message(Id::A, 1, config.term, config, Action::Renew(None));
    assert!(!voter.answer(&renew(&config(5, 1, seats.clone()))).granted);
    // ... but without a seat, the vote of this service does not matter.
    seats[ARBITER] = seat("h4", 5, true);
    let mut new = config(5, 3, seats);
    assert!(voter.answer(&renew(&new)).granted);
    let id = voter.disk().unwrap();
    assert_ne!(id, own);
    assert_eq!(voter.proof(), None);
    assert_eq!(voter.arbiter_role(), "reserve");
    drop(voter);

    // It can get a seat again, as a new holder.
    let voter = arbiter.open();
    assert_eq!(voter.disk(), Some(id));
    new.version = 4;
    new.seats[ARBITER] = seat("h3", id, false);
    assert!(voter.answer(&renew(&new)).granted);
    assert_eq!(voter.arbiter_role(), "joining");
    assert!(voter.answer(&seed(&new)).granted);
    assert_eq!(voter.proof(), Some(first));
    new.version = 5;
    new.seats[ARBITER] = seat("h3", id, true);
    assert!(voter.answer(&renew(&new)).granted);
    assert_eq!(voter.arbiter_role(), "arbiter");
}

#[test]
fn a_pool_and_a_pair_do_not_share_a_directory() {
    let arbiter = Arbiter::new();
    drop(arbiter.open());
    assert!(Authority::open(&arbiter.dir(), "pair", None, false).is_err());
    let hosts = ["x", "y", "z"].map(String::from);
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(arbiter.dir(), fs::Permissions::from_mode(0o700)).unwrap();
    let error = reconfigure(&arbiter.dir(), "pair", 1, hosts).unwrap_err();
    assert!(error.to_string().contains("pool"), "{error}");
    let other = Authority::open_pooled(
        &arbiter.dir(),
        "pair",
        Kind::Arbiter,
        "h4",
        &arbiter.file,
        false,
    );
    assert!(other.is_err());
}

const LIST: &str = "set lost 30s
h1 east data,arbiter 1
h2 west data,arbiter 2
h3 north data,arbiter 3
h4 south data,arbiter 4 # reserve
h5 east data,arbiter 5
h6 south arbiter 6
";

/// h1 leads, h2 has the other copy and h3 is the arbiter.
struct Plan {
    pool: Pool,
    config: Config,
    health: Report,
    synced: bool,
    learner: Option<&'static str>,
}

impl Plan {
    fn new(heads: &[Head; 2]) -> Self {
        let pool = Pool::parse(LIST, Path::new("/")).unwrap();
        let mut health = Report::new();
        for (index, host) in pool.hosts.iter().enumerate() {
            for (kind, offset) in [(Kind::Copy, 1), (Kind::Arbiter, 11)] {
                let status = Health {
                    alive: true,
                    up: Duration::from_secs(15),
                    id: index as u128 + offset,
                    head: (kind == Kind::Copy).then(|| heads[0].clone()),
                    free: 1 << 40,
                    ..Health::default()
                };
                health.insert((host.name.clone(), kind), status);
            }
        }
        let seats = [
            seat("h1", 1, true),
            seat("h2", 2, true),
            seat("h3", 13, true),
        ];
        Self {
            pool,
            config: config(1, 1, seats),
            health,
            synced: true,
            learner: None,
        }
    }

    fn copy(&mut self, host: &str) -> &mut Health {
        self.health.get_mut(&(host.into(), Kind::Copy)).unwrap()
    }

    fn lose(&mut self, host: &str, seconds: u64) {
        for kind in [Kind::Copy, Kind::Arbiter] {
            let health = self.health.get_mut(&(host.into(), kind)).unwrap();
            health.alive = false;
            health.down = Duration::from_secs(seconds);
        }
    }

    fn step(&self) -> (Option<Step>, String) {
        let situation = Situation {
            config: &self.config,
            pool: &self.pool,
            health: &self.health,
            own: Id::A,
            synced: self.synced,
            bytes: 1 << 30,
            learner: self.learner,
        };
        let (step, missing) = situation.plan(|head| Some(1 - head.seq));
        (step, missing.join("; "))
    }

    fn expect(&self, slot: usize, host: &str) {
        assert_eq!(
            self.step(),
            (Some(Step::Seat(slot, host.into())), String::new())
        );
    }
}

#[test]
fn the_best_reserve_gets_a_copy() {
    let tmp = tempdir().unwrap();
    let heads = heads(&tmp.path().join("v"));
    let mut plan = Plan::new(&heads);
    assert_eq!(plan.step(), (None, String::new()));
    plan.lose("h2", 29);
    plan.synced = false;
    assert_eq!(plan.step(), (None, String::new()));
    plan.lose("h2", 30);
    // Another failure domain is more important than a recent copy.
    plan.copy("h5").head = Some(heads[1].clone());
    plan.expect(1, "h4");
    plan.pool.hosts[4].domain = "far".into();
    plan.expect(1, "h5");
    // Do not waste a transfer that has begun.
    plan.learner = Some("h4");
    plan.expect(1, "h4");
    plan.learner = None;
    plan.copy("h5").flaps = 1;
    plan.expect(1, "h4");
    plan.copy("h4").problem = true;
    // An interruption doubles the time that a host has to be stable.
    plan.copy("h5").up = Duration::from_secs(20);
    plan.expect(1, "h5");

    // The arbiter becomes a copy only if another host can replace it.
    plan.copy("h4").free = 1 << 30;
    plan.lose("h5", 1);
    plan.expect(1, "h3");
    plan.lose("h6", 1);
    plan.expect(1, "h3");
    plan.lose("h4", 1);
    let (step, missing) = plan.step();
    assert_eq!(step, None);
    assert!(
        missing.contains("copy missing: h2 does not answer"),
        "{missing}"
    );
    assert!(
        missing.contains("h3 is the only possible arbiter"),
        "{missing}"
    );
}

#[test]
fn a_holder_without_its_storage_is_replaced_at_once() {
    let tmp = tempdir().unwrap();
    let heads = heads(&tmp.path().join("v"));
    let mut plan = Plan::new(&heads);
    plan.synced = false;
    // The host answers, but its directory is new. It is a reserve like others.
    plan.copy("h2").id = 99;
    plan.expect(1, "h2");
    // It cannot get a vote with the seat of the lost directory either.
    plan.config.seats[1] = seat("h2", 2, false);
    plan.expect(1, "h2");
    plan.config.seats[1] = seat("h2", 99, false);
    assert_eq!(plan.step().0, Some(Step::Finish(1)));
}

#[test]
fn a_host_never_has_two_votes() {
    let seats = [
        seat("h1", 1, true),
        seat("h3", 3, false),
        seat("h3", 13, true),
    ];
    let mut config = config(1, 6, seats);
    assert_eq!(config.voters(), 2);
    config.admit(1);
    assert_eq!(
        [0, 1, 2].map(|slot| config.votes(slot)),
        [true, true, false]
    );
    let arbiter = seat("h3", 13, true).unwrap();
    assert_eq!(config.seats[ARBITER], None);
    assert_eq!(config.leaving, Some((ARBITER, arbiter.clone())));
    // A usual change does not touch the arbiter.
    config.seats[ARBITER] = seat("h4", 14, false);
    config.admit(ARBITER);
    assert_eq!((config.voters(), &config.leaving), (3, &None));

    // An earlier version stored both votes. Only the copy counts now, and
    // the primary looks for another arbiter.
    config.seats[ARBITER] = Some(arbiter);
    assert_eq!(config.find(13), Some((ARBITER, false)));
    assert_eq!(config.voters(), 2);
    let tmp = tempdir().unwrap();
    let mut plan = Plan::new(&heads(&tmp.path().join("v")));
    plan.config = config;
    plan.lose("h2", 40);
    plan.expect(ARBITER, "h6");
}

#[test]
fn both_remaining_voters_must_work_for_a_change() {
    let tmp = tempdir().unwrap();
    let heads = heads(&tmp.path().join("v"));
    let mut plan = Plan::new(&heads);
    plan.lose("h3", 60);
    // A host that cannot hold a copy is the best arbiter.
    plan.expect(ARBITER, "h6");
    plan.synced = false;
    assert_eq!(plan.step().0, None);
    plan.lose("h2", 60);
    assert_eq!(plan.step().0, None);

    // A copy can only leave after the other one has taken over the lead.
    let mut plan = Plan::new(&heads);
    plan.config.drained.insert("h1".into());
    assert_eq!(plan.step().0, Some(Step::Resign));
    plan.synced = false;
    assert_eq!(plan.step().0, None);

    // Two roles on one host are only a transition.
    let mut plan = Plan::new(&heads);
    plan.config.seats[1] = seat("h3", 3, true);
    plan.expect(ARBITER, "h6");
    // An unfinished change comes first, also for the next primary.
    plan.config.seats[1] = seat("h4", 4, false);
    assert_eq!(plan.step().0, Some(Step::Finish(1)));
    plan.lose("h4", 60);
    plan.synced = false;
    assert!(matches!(plan.step().0, Some(Step::Seat(1, _))));
}

#[test]
fn a_wrong_pool_file_is_refused() {
    let parse = |text| Pool::parse(text, Path::new("/")).is_err();
    for text in [
        "h1 east data",
        "h1 east other 1",
        "h1 east data 1\nh1 west data 2",
        "h1 east data 1\nh2 west data 1",
        "h/1 east data 1",
        "set lost 4s",
        "set other 4s",
    ] {
        assert!(parse(text), "{text}");
    }
}
