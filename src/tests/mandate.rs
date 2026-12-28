use super::*;
use crate::journal::Head;
use crate::mandate::{Action, Allowance, Answer, Authority, Id, Message, Origin, Voter};
use crate::node::Node;
use std::path::Path;
use std::sync::Arc;

fn head(volume: &Volume) -> Head {
    volume.head().unwrap()
}

fn volume(dir: &Path, pair: &str, changes: &[&[u8]]) -> Volume {
    let mut volume = Volume::open_member(dir, pair).unwrap();
    for name in changes {
        commit(&mut volume, create(ROOT, name, false));
    }
    volume
}

fn message(node: Id, term: u64, action: Action) -> Message {
    Message {
        membership: None,
        pair: "pair".into(),
        node,
        term,
        action,
        disks: [Some(1), Some(2)],
        new: false,
        config: None,
    }
}

/// A voter without any rules of its own, which knows the given state.
fn agree(socket: &Path, proof: Option<Head>, head: Option<Head>) {
    let listener = UnixListener::bind(socket).unwrap();
    let socket = socket.to_path_buf();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let message: Message = rpc::decode(&rpc::receive(&stream).unwrap()).unwrap();
            let answer = Answer {
                granted: true,
                term: message.term,
                reason: String::new(),
                proof: proof.clone(),
                report: socket.ends_with("c").then(crate::mandate::Report::strict),
                head: head.clone(),
                copy: socket.ends_with("b").then(|| crate::mandate::Copy {
                    disk: 2,
                    stage: crate::mandate::Stage::Ready,
                    problem: String::new(),
                }),
                offer: None,
            };
            rpc::send(&stream, &rpc::encode(&answer).unwrap()).unwrap();
        }
        drop(socket);
    });
}

/// Hold an election in which both other voters always agree.
fn elect(
    volume: Volume,
    dir: &Path,
    pair: &str,
    proof: Option<Head>,
    peer: Option<Head>,
) -> (Result<(), String>, Arc<Authority>) {
    let sockets = tempdir().unwrap();
    let [b, c] = ["b", "c"].map(|name| sockets.path().join(name));
    agree(&b, None, peer);
    agree(&c, proof, None);
    let authority = Arc::new(Authority::open(dir, pair, Some(Id::A), false).unwrap());
    let mut node = Node::new(volume, Arc::clone(&authority), Id::A, &b, &c).unwrap();
    (node.elect(1), authority)
}

#[test]
fn two_votes_do_not_promote_an_unsuitable_copy() {
    let tmp = tempdir().unwrap();
    let names: [&[u8]; 3] = [b"x", b"y", b"z"];
    let current = volume(&tmp.path().join("current"), "pair", &names);
    let foreign = volume(&tmp.path().join("foreign"), "other", &names);
    let divergent = volume(&tmp.path().join("divergent"), "pair", &[b"q"]);
    let proof = head(&current);
    let case = |name: &str, pair, changes, proof, peer| {
        let dir = tmp.path().join(name);
        let (result, authority) = elect(volume(&dir, pair, changes), &dir, pair, proof, peer);
        assert_eq!(authority.is_serving(), result.is_ok());
        // A refused copy never uses its votes.
        assert_eq!(authority.term().is_some(), result.is_ok());
        assert_eq!(
            fs::read_dir(&dir)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().path().extension() == Some("log".as_ref()))
                .count(),
            changes.len()
        );
        result.err().unwrap_or_default()
    };
    let ok = case("intact", "pair", &names, Some(proof.clone()), None);
    assert_eq!(ok, "");
    let old = case("old", "pair", &names[..2], Some(proof.clone()), None);
    assert!(old.contains("too old"), "{old}");
    let old = case("older", "pair", &names[..1], None, Some(proof.clone()));
    assert!(old.contains("newer"), "{old}");
    let empty = case("empty", "pair", &[], None, None);
    assert!(empty.contains("nothing proves"), "{empty}");
    let other = case("other", "other", &names, Some(proof), None);
    assert!(other.contains("another pair"), "{other}");
    let other = case("peer", "pair", &names, None, Some(head(&foreign)));
    assert!(other.contains("uncertain history"), "{other}");
    let branch = case("branch", "pair", &names, None, Some(head(&divergent)));
    assert!(branch.contains("Keep both journals"), "{branch}");

    // Damage that appears after the service has loaded the journal.
    let dir = tmp.path().join("damaged");
    let damaged = volume(&dir, "pair", &names);
    let proof = head(&damaged);
    let path = dir.join("0000000000000002.log");
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, &bytes).unwrap();
    let (result, authority) = elect(damaged, &dir, "pair", Some(proof), None);
    assert!(result.unwrap_err().contains("damaged"));
    assert!(!authority.is_serving());
    assert!(authority.next_term().is_none());
    assert_eq!(authority.status().role, "damaged");
}

#[test]
fn votes_and_proofs_survive_a_restart() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("c");
    fs::create_dir(&dir).unwrap();
    let copy = volume(&tmp.path().join("a"), "pair", &[b"x"]);
    let empty = volume(&tmp.path().join("b"), "pair", &[]);
    let open = || Authority::open(&dir, "pair", None, false).unwrap();
    let granted = |voter: &Authority, message: Message| voter.answer(&message).granted;
    let campaign = |volume: &Volume, binding| Action::Campaign(head(volume), binding);

    let voter = open();
    // A question does not use the vote.
    assert!(granted(&voter, message(Id::B, 1, campaign(&copy, false))));
    assert!(granted(&voter, message(Id::A, 1, campaign(&copy, true))));
    assert!(!granted(&voter, message(Id::B, 1, campaign(&copy, true))));
    assert!(!granted(&voter, message(Id::B, 2, campaign(&copy, true))));
    assert!(granted(
        &voter,
        message(Id::A, 1, Action::Renew(Some(head(&copy))))
    ));
    assert!(!granted(
        &voter,
        message(Id::B, 1, Action::Renew(Some(head(&copy))))
    ));
    let prove = Action::Prove(head(&copy), Origin::Both);
    assert!(!granted(&voter, message(Id::B, 1, prove.clone())));
    assert!(granted(&voter, message(Id::A, 1, prove)));
    let mut foreign = message(Id::A, 3, campaign(&copy, true));
    foreign.pair = "other".into();
    let answer = voter.answer(&foreign);
    assert!(!answer.granted && answer.proof.is_none());

    // The restarted voter does not know when it last renewed its promise.
    let voter = open();
    assert!(!granted(&voter, message(Id::B, 2, campaign(&copy, true))));
    assert!(granted(
        &voter,
        message(Id::A, 1, Action::Renew(Some(head(&copy))))
    ));
    assert!(granted(&voter, message(Id::A, 1, Action::Resign)));
    assert!(!granted(&voter, message(Id::B, 2, campaign(&empty, true))));
    assert!(granted(&voter, message(Id::B, 2, campaign(&copy, true))));
    // The old primary is rejected, also after another restart.
    for voter in [voter, open()] {
        assert!(!granted(
            &voter,
            message(Id::A, 1, Action::Renew(Some(head(&copy))))
        ));
        assert!(!granted(
            &voter,
            message(Id::A, 2, Action::Renew(Some(head(&copy))))
        ));
        assert!(granted(
            &voter,
            message(Id::B, 2, Action::Renew(Some(head(&copy))))
        ));
    }

    // A damaged vote is not a missing one.
    let path = dir.join("mandate");
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(path, bytes).unwrap();
    assert!(Authority::open(&dir, "pair", None, false).is_err());
}

#[test]
fn a_vote_for_the_other_copy_ends_an_election() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let copy = volume(&dir, "pair", &[b"x"]);
    let authority = Authority::open(&dir, "pair", Some(Id::A), false).unwrap();
    let campaign = Action::Campaign(head(&copy), true);
    authority.stand(1).unwrap();
    assert!(authority.stand(1).is_err());
    assert!(authority.answer(&message(Id::B, 2, campaign)).granted);
    let votes = [(Voter::Witness, std::time::Duration::MAX / 2)];
    assert!(authority.win(1, &votes).is_err());
    assert!(authority.next_term().is_none());
    assert!(authority.is_replica(2) && !authority.is_replica(1));
}

#[test]
fn the_witness_orders_proofs_and_elections() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("c");
    fs::create_dir(&dir).unwrap();
    let names: [&[u8]; 3] = [b"x", b"y", b"z"];
    let copies: Vec<_> = (0..=3)
        .map(|n| {
            head(&volume(
                &tmp.path().join(n.to_string()),
                "pair",
                &names[..n],
            ))
        })
        .collect();
    let open = || Authority::open(&dir, "pair", None, false).unwrap();
    let ask = |voter: &Authority, node, term, action| voter.answer(&message(node, term, action));
    let alone = |n: usize| Action::Prove(copies[n].clone(), Origin::Alone(1));
    let both = |n: usize| Action::Prove(copies[n].clone(), Origin::Both);
    let vote = |n: usize| Action::Campaign(copies[n].clone(), true);
    let allow = |changes| {
        Action::Allow(Some(Allowance {
            seconds: 3600,
            changes,
        }))
    };

    let voter = open();
    assert!(ask(&voter, Id::A, 1, vote(1)).granted);
    assert!(ask(&voter, Id::A, 1, both(1)).granted);
    // Both copies are the default.
    assert!(!ask(&voter, Id::A, 1, alone(2)).granted);
    assert!(!ask(&voter, Id::B, 1, allow(None)).granted);
    assert!(ask(&voter, Id::A, 1, allow(Some(1))).granted);
    let voter = open();
    assert!(ask(&voter, Id::A, 1, alone(2)).granted);
    let refused = ask(&voter, Id::A, 1, alone(3));
    assert!(refused.reason.contains("limit of 1 changes"));
    assert_eq!(refused.proof.as_ref(), Some(&copies[2]));

    // The other copy won with the vote of the first one, without the change
    // that the witness knows about. It gets no support, also after a restart.
    for voter in [voter, open()] {
        let answer = ask(&voter, Id::B, 2, Action::Renew(Some(copies[1].clone())));
        assert!(answer.reason.contains("only copy a"), "{}", answer.reason);
        assert!(!ask(&voter, Id::B, 2, Action::Renew(None)).granted);
        assert!(!ask(&voter, Id::B, 2, both(1)).granted);
        assert!(!ask(&voter, Id::B, 2, allow(None)).granted);
        // The first copy still has its mandate.
        assert!(ask(&voter, Id::A, 1, alone(2)).granted);
    }
    let voter = open();
    let renew = Action::Renew(Some(copies[2].clone()));
    assert!(ask(&voter, Id::B, 2, renew).granted);
    // From now on, the first one cannot complete a change.
    assert!(!ask(&voter, Id::A, 1, alone(3)).granted);
    assert!(!ask(&voter, Id::A, 1, allow(None)).granted);
    assert_eq!(voter.proof().as_ref(), Some(&copies[2]));
    // Equal copies start a new count.
    assert!(!ask(&voter, Id::B, 2, alone(3)).granted);
    assert!(ask(&voter, Id::B, 2, both(2)).granted);
    assert!(ask(&voter, Id::B, 2, alone(3)).granted);

    // A copy cannot replace the witness.
    let dir = tmp.path().join("1");
    let copy = Authority::open(&dir, "pair", Some(Id::B), false).unwrap();
    assert!(ask(&copy, Id::A, 1, vote(1)).granted);
    assert!(!ask(&copy, Id::A, 1, allow(None)).granted);
    assert!(!ask(&copy, Id::A, 1, alone(1)).granted);
    assert!(copy.proof().is_none());
}

#[test]
fn proofs_of_the_previous_version_stay_valid() {
    let tmp = tempdir().unwrap();
    let copy = volume(&tmp.path().join("a"), "pair", &[b"x"]);
    let dir = tmp.path().join("c");
    fs::create_dir(&dir).unwrap();
    let body = rpc::encode(&head(&copy)).unwrap();
    let bytes = [blake3::hash(&body).as_bytes().as_slice(), &body].concat();
    fs::write(dir.join("proof"), &bytes).unwrap();
    let voter = Authority::open(&dir, "pair", None, false).unwrap();
    assert_eq!(voter.proof(), Some(head(&copy)));
    drop(voter);
    fs::write(dir.join("proof"), &bytes[..bytes.len() - 1]).unwrap();
    assert!(Authority::open(&dir, "pair", None, false).is_err());
}

#[test]
fn expired_votes_and_released_terms_cannot_be_reused() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let copy = volume(&dir, "pair", &[b"x"]);
    let a = Authority::open(&dir, "pair", Some(Id::A), false).unwrap();
    a.stand(1).unwrap();
    assert!(a.win(1, &[]).is_err());
    let expired = [(Voter::Witness, std::time::Duration::ZERO)];
    assert!(a.win(1, &expired).is_err());
    assert!(a.finish_promotion(1).is_err());

    let witness = tempdir().unwrap();
    let open = || Authority::open(witness.path(), "pair", None, false).unwrap();
    let c = open();
    assert!(c.answer(&a.campaign(1, head(&copy), true)).granted);
    thread::sleep(crate::mandate::LEASE);
    // No new ballot yet. A delayed report is still not a heartbeat.
    let late = a.prove(1, head(&copy), Origin::Both);
    assert!(!c.answer(&late).granted);
    assert!(c.proof().is_none());
    assert!(c.answer(&a.resign(1)).granted);
    for c in [c, open()] {
        for action in [
            Action::Renew(Some(head(&copy))),
            Action::Prove(head(&copy), Origin::Both),
            Action::Allow(Some(Allowance {
                seconds: 60,
                changes: None,
            })),
            Action::Replicate(head(&copy)),
            Action::Forward,
        ] {
            let late = Message {
                action,
                ..a.resign(1)
            };
            assert!(!c.answer(&late).granted);
        }
        assert!(c.proof().is_none());
    }
}

#[test]
fn membership_is_durable_and_fences_old_or_conflicting_placements() {
    use crate::mandate::reconfigure;
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let copy = volume(&dir, "pair", &[]);
    let c = tempdir().unwrap();
    let open = || Authority::open(c.path(), "pair", None, false).unwrap();
    let old = Authority::open(&dir, "pair", Some(Id::A), false).unwrap();
    assert!(open().answer(&old.campaign(1, head(&copy), true)).granted);
    let hosts = ["alpha", "beta", "gamma"].map(String::from);
    assert!(reconfigure(&dir, "pair", 1, hosts.clone()).is_err());
    drop(copy);
    let voters = [&dir as &Path, c.path()];
    for path in voters {
        assert!(reconfigure(path, "other", 1, hosts.clone()).is_err());
        assert!(reconfigure(path, "pair", 1, ["a", "b", "b"].map(String::from)).is_err());
        reconfigure(path, "pair", 2, hosts.clone()).unwrap();
        reconfigure(path, "pair", 2, hosts.clone()).unwrap();
        assert!(reconfigure(path, "pair", 1, hosts.clone()).is_err());
    }
    let copy = volume(&dir, "pair", &[]);
    let new = Authority::open(&dir, "pair", Some(Id::A), false).unwrap();
    let term = new.next_term().unwrap();
    assert_eq!(term, (2 << 32) + 1);
    let different = tempdir().unwrap();
    Authority::open(different.path(), "pair", None, false).unwrap();
    reconfigure(
        different.path(),
        "pair",
        2,
        ["a", "b", "c"].map(String::from),
    )
    .unwrap();
    let other = Authority::open(different.path(), "pair", None, false).unwrap();
    let campaign = new.campaign(term, head(&copy), true);
    assert!(!other.answer(&campaign).granted);
    assert!(
        !open()
            .answer(&old.campaign(term, head(&copy), true))
            .granted
    );
    assert!(open().answer(&campaign).granted);
    assert!(!open().answer(&old.allow(1, None)).granted);
    assert_eq!(open().status().term, term);
}

#[test]
fn witness_retries_one_replacement_and_rejects_a_stale_competitor() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("c");
    fs::create_dir(&dir).unwrap();
    let copy = volume(&tmp.path().join("a"), "pair", &[b"x"]);
    let open = || Authority::open(&dir, "pair", None, false).unwrap();
    let voter = open();
    let vote = message(Id::A, 1, Action::Campaign(head(&copy), true));
    assert!(voter.answer(&vote).granted);
    let first = message(Id::A, 1, Action::Replace(3));
    let competing = message(Id::A, 1, Action::Replace(4));
    assert!(voter.answer(&first).granted);
    drop(voter);
    let voter = open();
    assert!(voter.answer(&first).granted);
    assert!(!voter.answer(&competing).granted);
    assert!(voter.answer(&message(Id::A, 1, Action::Resign)).granted);
    let mut next = message(Id::B, 2, Action::Campaign(head(&copy), false));
    assert!(!voter.answer(&next).granted);
    next.disks[1] = Some(4);
    assert!(!voter.answer(&next).granted);
    next.disks[1] = Some(3);
    assert!(voter.answer(&next).granted);
}
