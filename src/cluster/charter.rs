//! The durable choice of the three machines that hold the roles.
//!
//! Before it exists, there are no voters to decide. A majority of all storage
//! hosts of the list chooses it once, with a single-decree Paxos vote. Each
//! host stores its promise and what it accepted before it answers. Any two
//! majorities share a host, so no other choice can follow, whatever fails,
//! restarts or proposes at the same time. The three members must also accept.
//! Their ballots then contain the charter, and only they elect the primary.
//!
//! Every acceptance is signed. A host only believes a charter together with
//! the signatures of a majority and of all three members, whoever sends it.
use super::hosts::{Host, Known, electorate};
use super::identity::{Seal, Secret};
use super::{SLOTS, Slot};
use crate::mandate::{load, store};
use crate::rpc::invalid;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

const RECORD: &str = "instance";
const ACCEPT: &str = "PulsarFS charter 1";
/// Honest hosts count the attempts one by one. This keeps a faulty host from
/// using up the numbers, even if it proposes until its disk wears out.
const JUMP: u64 = 1 << 32;
/// How far a refusal alone can raise the number of the next attempt.
const HINT: u64 = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub name: String,
    pub id: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Charter {
    pub generation: u32,
    /// Copy A, copy B and the witness.
    pub members: [Member; 3],
}

/// Generation of a choice that only founds the cluster. Afterwards the
/// primary changes the composition, see [`crate::pool`].
pub const AUTOMATIC: u32 = 0;

impl Charter {
    pub fn is_automatic(&self) -> bool {
        self.generation == AUTOMATIC
    }

    pub fn member(&self, slot: Slot) -> &Member {
        &self.members[slot as usize]
    }

    pub fn slot(&self, name: &str) -> Option<Slot> {
        SLOTS.into_iter().find(|&s| self.member(s).name == name)
    }

    /// Host labels for the ballots. A directory with another identity can
    /// never exchange votes with this membership.
    pub fn labels(&self) -> [String; 3] {
        self.members
            .each_ref()
            .map(|m| format!("{}.{:032x}", m.name, m.id))
    }

    /// Check a proposal against the local list.
    fn check(&self, hosts: &[Host]) -> Result<(), String> {
        let mut domains = Vec::new();
        for slot in SLOTS {
            let member = self.member(slot);
            let host = hosts.iter().find(|host| host.name == member.name);
            let Some(host) = host.filter(|host| host.may(slot)) else {
                return Err(format!("host {} may not have role {slot}", member.name));
            };
            if domains.contains(&&host.domain) {
                return Err(format!("two roles in failure domain {}", host.domain));
            }
            domains.push(&host.domain);
        }
        Ok(())
    }
}

/// Unique for each attempt of each host: a number and the identity.
pub type Ballot = (u64, u128);

/// What the signature of an acceptance covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    cluster: String,
    electorate: Vec<String>,
    ballot: Ballot,
    charter: Charter,
}

/// A charter that anybody can check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Certificate {
    choice: Choice,
    seals: Vec<(String, Seal)>,
}

/// Who may use the name of this host: the operator decides, or else the first
/// identity that its own route led to.
pub fn authorized(hosts: &[Host], known: &Known, name: &str) -> Option<u128> {
    let host = hosts.iter().find(|host| host.name == name)?;
    host.id.or_else(|| known.get(name).copied())
}

impl Certificate {
    pub fn charter(&self) -> &Charter {
        &self.choice.charter
    }

    /// The list of this host decides who has a vote, never the certificate:
    /// a few storage hosts could otherwise name themselves as all voters.
    /// Only identities that this instance knows itself count, or that the
    /// operator declared as former ones.
    fn verify(&self, voter: &Record, hosts: &[Host]) -> Result<(), String> {
        let known = &voter.known;
        let Choice {
            electorate: signed,
            charter,
            ..
        } = &self.choice;
        if self.choice.cluster != voter.cluster || charter.generation > 1 {
            return Err("the roles belong to another cluster".into());
        }
        if !signed.is_sorted_by(|a, b| a < b) {
            return Err("invalid list of voters".into());
        }
        charter.check(hosts)?;
        let mut signers = Known::new();
        for (name, seal) in &self.seals {
            let id = seal.signer(ACCEPT, &self.choice);
            let id = id.map_err(|e| format!("host {name}: {e}"))?;
            if !signed.contains(name) || signers.insert(name.clone(), id).is_some() {
                return Err(format!("host {name} has no vote"));
            }
        }
        let host = |name: &str| hosts.iter().find(|host| host.name == name);
        let trusted = |name: &str, id: u128| {
            authorized(hosts, known, name) == Some(id)
                || host(name).is_some_and(|host| host.former.contains(&id))
        };
        for member in &charter.members {
            if signers.get(&member.name) != Some(&member.id) {
                return Err(format!("host {} did not accept its role", member.name));
            }
            // This machine may have been replaced since. Without the former
            // identity, the others must form the majority.
            let replaced = host(&member.name)
                .and_then(|host| host.id)
                .is_some_and(|id| id != member.id)
                || charter.is_automatic() && known.contains_key(&member.name);
            let own = member.name == voter.name;
            if !replaced && !own && !trusted(&member.name, member.id) {
                return Err(format!("the identity of host {} is not known", member.name));
            }
        }
        let voters = electorate(hosts);
        let count = signers
            .iter()
            .filter(|(name, id)| voters.contains(name) && trusted(name, **id))
            .count();
        // The list may have changed since. The votes must be a majority of
        // the voters then and of those that this list still names.
        let majority = signed.len().max(voters.len()) / 2 + 1;
        if count < majority {
            return Err(format!(
                "only {count} of {majority} necessary signatures are from known voters. If the list \
                 changed since, it needs former=ID for replaced hosts and added=yes for later ones"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub cluster: String,
    pub name: String,
    secret: Secret,
    /// The first identity that each host showed on its own route.
    pub known: Known,
    /// The directory of the role existed once. If it is missing, it is lost.
    pub installed: bool,
    pub certificate: Option<Certificate>,
    // Who votes. It cannot change between the first promise and the choice.
    electorate: Vec<String>,
    promised: Ballot,
    accepted: Option<(Ballot, Charter)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub from: Member,
    pub electorate: Vec<String>,
    pub ballot: Ballot,
    /// Without a value, only ask for a promise.
    pub value: Option<Charter>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Vote {
    /// With the last value that this host accepted.
    Promise(Option<(Ballot, Charter)>),
    /// Signed with the ballot, so that votes of different attempts never add up.
    Accepted(Seal),
    /// The choice was already made.
    Chosen(Certificate),
    /// With the highest promise, for the next attempt.
    Refused(String, Ballot),
}

impl Record {
    pub fn load(dir: &Path) -> io::Result<Option<Self>> {
        load(dir, RECORD).map_err(|e| {
            invalid(format!(
                "cannot read the identity in {}: {e}. Version 1.0.5 stored it without a key",
                dir.display()
            ))
        })
    }

    pub fn id(&self) -> u128 {
        self.secret.id()
    }

    pub fn charter(&self) -> Option<&Charter> {
        self.certificate.as_ref().map(Certificate::charter)
    }

    pub fn sign(&self, purpose: &str, value: &impl Serialize) -> io::Result<Seal> {
        self.secret.sign(purpose, value)
    }

    pub fn create(dir: &Path, cluster: &str, name: &str) -> io::Result<Self> {
        let secret = Secret::create()?;
        let record = Self {
            cluster: cluster.into(),
            name: name.into(),
            known: Known::from([(name.into(), secret.id())]),
            secret,
            installed: false,
            certificate: None,
            electorate: Vec::new(),
            promised: (0, 0),
            accepted: None,
        };
        record.save(dir)?;
        Ok(record)
    }

    /// Update the file first, then the memory.
    pub fn update(&mut self, dir: &Path, change: impl FnOnce(&mut Self)) -> io::Result<()> {
        let mut next = self.clone();
        change(&mut next);
        next.save(dir)?;
        *self = next;
        Ok(())
    }

    fn save(&self, dir: &Path) -> io::Result<()> {
        store(dir, RECORD, self)
    }

    /// Remember who answered on the route to a host, never who called. Before
    /// the choice, a storage host that lost its disk has forgotten its
    /// promises, so its new identity has no vote.
    pub fn meet(&mut self, dir: &Path, hosts: &[Host], who: &Member) -> io::Result<()> {
        let Some(host) = hosts.iter().find(|h| h.name == who.name) else {
            return Ok(());
        };
        let known = self.known.get(&who.name);
        let replaceable = known.is_none()
            || !host.stores()
            || host.id == Some(who.id)
            || self
                .charter()
                .is_some_and(|c| c.is_automatic() || c.slot(&who.name).is_none());
        if known != Some(&who.id) && replaceable && host.id.is_none_or(|id| id == who.id) {
            self.update(dir, |r| {
                r.known.insert(who.name.clone(), who.id);
            })?;
        }
        Ok(())
    }

    /// Take over the choice of the cluster, if its signatures prove it.
    pub fn learn(&mut self, dir: &Path, hosts: &[Host], new: &Certificate) -> io::Result<()> {
        if self.charter() == Some(new.charter()) {
            return Ok(());
        }
        new.verify(self, hosts)
            .map_err(|e| invalid(format!("its roles are not proven: {e}")))?;
        if self.certificate.is_some() {
            return Err(invalid(
                "this host belongs to a cluster with other roles. Keep its directory for diagnosis",
            ));
        }
        self.adopt(dir, new)
    }

    /// Take over a choice that the caller has verified.
    pub fn adopt(&mut self, dir: &Path, new: &Certificate) -> io::Result<()> {
        if self.certificate.is_some() {
            return Err(invalid("this host already belongs to a cluster"));
        }
        let [a, b, witness] = &new.charter().members;
        eprintln!(
            "instance: roles assigned: a={} b={} witness={}",
            a.name, b.name, witness.name
        );
        self.update(dir, |r| r.certificate = Some(new.clone()))
    }

    /// The next attempt of this host. A refusal can report any number, so it
    /// only counts within limits.
    pub fn next_ballot(&self, seen: Ballot) -> io::Result<Ballot> {
        let own = self.promised.0;
        let number = own.max(seen.0.min(own.saturating_add(HINT)));
        let number = number
            .checked_add(1)
            .ok_or_else(|| invalid("no numbers are left for another attempt"))?;
        Ok((number, self.id()))
    }

    /// Vote on the first roles. A promise or acceptance is durable. The
    /// caller has checked that the message comes from `proposal.from`.
    pub fn vote(&mut self, dir: &Path, hosts: &[Host], proposal: &Proposal) -> Vote {
        if let Some(certificate) = &self.certificate {
            return Vote::Chosen(certificate.clone());
        }
        let result = self.judge(dir, hosts, proposal);
        result.unwrap_or_else(|reason| Vote::Refused(reason, self.promised))
    }

    fn judge(&mut self, dir: &Path, hosts: &[Host], proposal: &Proposal) -> Result<Vote, String> {
        let failed = |e: io::Error| format!("cannot store the vote: {e}");
        let names = electorate(hosts);
        if !names.contains(&self.name) || !names.contains(&proposal.from.name) {
            return Err("only the storage hosts of the list vote".into());
        }
        if proposal.electorate != names
            || !self.electorate.is_empty() && self.electorate != proposal.electorate
        {
            return Err("the first roles are chosen with another list of storage hosts".into());
        }
        let check = |member: &Member| match authorized(hosts, &self.known, &member.name) {
            Some(id) if id == member.id => Ok(()),
            Some(_) => Err(format!("host {} has a new identity", member.name)),
            None => Err(format!("the identity of host {} is not known", member.name)),
        };
        check(&proposal.from)?;
        let ballot = proposal.ballot;
        if ballot.1 != proposal.from.id {
            return Err("this attempt belongs to another host".into());
        }
        if ballot.0 > self.promised.0.saturating_add(JUMP) {
            return Err("the number of this attempt is too high".into());
        }
        let Some(value) = &proposal.value else {
            if ballot <= self.promised {
                return Err("another attempt has started".into());
            }
            self.update(dir, |r| {
                r.promised = ballot;
                r.electorate = names;
            })
            .map_err(failed)?;
            return Ok(Vote::Promise(self.accepted.clone()));
        };
        if ballot < self.promised {
            return Err("another attempt has started".into());
        }
        value.check(hosts)?;
        if let Some(member) = value.members.iter().find(|m| !names.contains(&m.name)) {
            return Err(format!("host {} came after the first roles", member.name));
        }
        value.members.iter().try_for_each(check)?;
        if let Some((last, old)) = &self.accepted
            && *last == ballot
            && old != value
        {
            return Err("this attempt already has other roles".into());
        }
        let choice = Choice {
            cluster: self.cluster.clone(),
            electorate: names.clone(),
            ballot,
            charter: value.clone(),
        };
        let seal = self.sign(ACCEPT, &choice).map_err(failed)?;
        self.update(dir, |r| {
            r.promised = ballot;
            r.electorate = names;
            r.accepted = Some((ballot, value.clone()));
        })
        .map_err(failed)?;
        Ok(Vote::Accepted(seal))
    }
}

/// Run one attempt. `ask` delivers a proposal to a host, including this one.
/// Return the proven choice, or why there is none yet and the highest promise.
pub fn propose(
    voter: &Record,
    hosts: &[Host],
    ballot: Ballot,
    wanted: Charter,
    ask: impl Fn(&str, &Proposal) -> Result<Vote, String>,
) -> Result<Certificate, (String, Ballot)> {
    let names = electorate(hosts);
    let majority = names.len() / 2 + 1;
    let mut highest = ballot;
    let mut reasons = String::new();
    let mut note = |host: &str, reason: &str| reasons += &format!("; {host}: {reason}");
    let proven = |certificate: &Certificate| {
        certificate
            .verify(voter, hosts)
            .map_err(|e| format!("its roles are not proven: {e}"))
    };
    let mut proposal = Proposal {
        from: Member {
            name: voter.name.clone(),
            id: voter.id(),
        },
        electorate: names.clone(),
        ballot,
        value: None,
    };

    let mut promises = 0;
    let mut earlier: Option<(Ballot, Charter)> = None;
    for host in &names {
        match ask(host, &proposal) {
            Ok(Vote::Promise(accepted)) => {
                promises += 1;
                if accepted.as_ref().map(|a| a.0) > earlier.as_ref().map(|a| a.0) {
                    earlier = accepted;
                }
            }
            Ok(Vote::Chosen(certificate)) => match proven(&certificate) {
                Ok(()) => return Ok(certificate),
                Err(e) => note(host, &e),
            },
            Ok(Vote::Refused(reason, promised)) => {
                highest = highest.max(promised);
                note(host, &reason);
            }
            Ok(Vote::Accepted(_)) => note(host, "unexpected answer"),
            Err(e) => note(host, &e),
        }
    }
    if promises < majority {
        let reason = format!("{promises} of {majority} necessary hosts agree{reasons}");
        return Err((reason, highest));
    }

    // An earlier value may already have a majority that did not answer.
    let value = earlier.map_or(wanted, |(_, charter)| charter);
    proposal.value = Some(value.clone());
    let choice = Choice {
        cluster: voter.cluster.clone(),
        electorate: names.clone(),
        ballot,
        charter: value,
    };
    let mut seals = Vec::new();
    for host in &names {
        match ask(host, &proposal) {
            Ok(Vote::Accepted(seal)) => match seal.signer(ACCEPT, &choice) {
                Ok(id) if authorized(hosts, &voter.known, host) == Some(id) => {
                    seals.push((host.clone(), seal));
                }
                _ => note(host, "invalid signature"),
            },
            Ok(Vote::Chosen(certificate)) => match proven(&certificate) {
                Ok(()) => return Ok(certificate),
                Err(e) => note(host, &e),
            },
            Ok(Vote::Refused(reason, promised)) => {
                highest = highest.max(promised);
                note(host, &reason);
            }
            Ok(Vote::Promise(_)) => note(host, "unexpected answer"),
            Err(e) => note(host, &e),
        }
    }
    let certificate = Certificate { choice, seals };
    if let Err(e) = proven(&certificate) {
        let members = &certificate.charter().members;
        let names = members.each_ref().map(|m| m.name.as_str()).join(", ");
        let reason = format!(
            "the proposed hosts {names} and a majority must accept their roles: {e}{reasons}"
        );
        return Err((reason, highest));
    }
    Ok(certificate)
}
