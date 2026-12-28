//! The durable choice of the three machines that hold the roles.
//!
//! Before it exists, there are no voters to decide. A majority of all storage
//! hosts of the list chooses it once, with a single-decree Paxos vote. Each
//! host stores its promise and what it accepted before it answers. Any two
//! majorities share a host, so no other choice can follow, whatever fails,
//! restarts or proposes at the same time. The three members must also accept.
//! Their ballots then contain the charter, and only they elect the primary.
use super::hosts::{Host, Known, electorate};
use super::{SLOTS, Slot};
use crate::mandate::{load, random, store};
use crate::rpc::invalid;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

const RECORD: &str = "instance";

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

impl Charter {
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
            if host.id.is_some_and(|id| id != member.id) {
                return Err(format!("host {} has another identity", member.name));
            }
            if domains.contains(&&host.domain) {
                return Err(format!("two roles in failure domain {}", host.domain));
            }
            domains.push(&host.domain);
        }
        Ok(())
    }
}

/// Unique for each attempt of each host.
pub type Ballot = (u64, u128);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub cluster: String,
    pub name: String,
    pub id: u128,
    /// The first identity that each storage host showed.
    pub known: Known,
    /// The directory of the role existed once. If it is missing, it is lost.
    pub installed: bool,
    pub charter: Option<Charter>,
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
    Accepted,
    /// The choice was already made.
    Chosen(Charter),
    /// With the highest promise, for the next attempt.
    Refused(String, Ballot),
}

impl Record {
    pub fn load(dir: &Path) -> io::Result<Option<Self>> {
        load(dir, RECORD)
    }

    pub fn create(dir: &Path, cluster: &str, name: &str, id: Option<u128>) -> io::Result<Self> {
        let record = Self {
            cluster: cluster.into(),
            name: name.into(),
            id: id.map_or_else(random, Ok)?,
            known: Known::new(),
            // A replacement for a lost machine must not start as a new one.
            installed: id.is_some(),
            charter: None,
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

    /// Remember who a storage host is. Before the choice, a host that lost its
    /// disk has forgotten its promises, so its new identity has no vote.
    pub fn meet(&mut self, dir: &Path, hosts: &[Host], who: &Member) -> io::Result<()> {
        let Some(host) = hosts.iter().find(|h| h.name == who.name && h.stores()) else {
            return Ok(());
        };
        let known = self.known.get(&who.name);
        let replaceable = known.is_none()
            || host.id == Some(who.id)
            || self
                .charter
                .as_ref()
                .is_some_and(|c| c.slot(&who.name).is_none());
        if known != Some(&who.id) && replaceable && host.id.is_none_or(|id| id == who.id) {
            self.update(dir, |r| {
                r.known.insert(who.name.clone(), who.id);
            })?;
        }
        Ok(())
    }

    /// Take over the choice of the cluster.
    pub fn learn(&mut self, dir: &Path, charter: &Charter) -> io::Result<()> {
        match &self.charter {
            Some(own) if own == charter => Ok(()),
            Some(_) => Err(invalid(
                "this host belongs to a cluster with other roles. Keep its directory for diagnosis",
            )),
            None => {
                eprintln!(
                    "instance: roles assigned: a={} b={} witness={}",
                    charter.members[0].name, charter.members[1].name, charter.members[2].name
                );
                self.update(dir, |r| {
                    r.charter = Some(charter.clone());
                    // The identities in the charter are the authorized ones.
                    for member in &charter.members {
                        r.known.insert(member.name.clone(), member.id);
                    }
                })
            }
        }
    }

    /// The next attempt of this host.
    pub fn next_ballot(&self, seen: Ballot) -> Ballot {
        (self.promised.0.max(seen.0) + 1, self.id)
    }

    /// Vote on the first roles. A promise or acceptance is durable.
    pub fn vote(&mut self, dir: &Path, hosts: &[Host], proposal: &Proposal) -> Vote {
        if let Some(charter) = &self.charter {
            return Vote::Chosen(charter.clone());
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
        self.meet(dir, hosts, &proposal.from).map_err(failed)?;
        if self.known.get(&proposal.from.name) != Some(&proposal.from.id) {
            return Err(format!("host {} has a new identity", proposal.from.name));
        }
        let ballot = proposal.ballot;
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
        for member in &value.members {
            let known = self.known.get(&member.name);
            if known.is_some_and(|&id| id != member.id)
                || member.name == self.name && member.id != self.id
            {
                return Err(format!("host {} has another identity", member.name));
            }
        }
        self.update(dir, |r| {
            r.promised = ballot;
            r.electorate = names;
            r.accepted = Some((ballot, value.clone()));
        })
        .map_err(failed)?;
        Ok(Vote::Accepted)
    }
}

/// Run one attempt. `ask` delivers a proposal to a host, including this one.
/// Return the choice, or why there is none yet and the highest promise.
pub fn propose(
    template: &Proposal,
    wanted: Charter,
    ask: impl Fn(&str, &Proposal) -> Result<Vote, String>,
) -> Result<Charter, (String, Ballot)> {
    let hosts = &template.electorate;
    let majority = hosts.len() / 2 + 1;
    let mut highest = template.ballot;
    let mut reasons = String::new();
    let mut note = |host: &str, reason: &str| reasons += &format!("; {host}: {reason}");

    let mut promises = 0;
    let mut earlier: Option<(Ballot, Charter)> = None;
    for host in hosts {
        match ask(host, template) {
            Ok(Vote::Promise(accepted)) => {
                promises += 1;
                if accepted.as_ref().map(|a| a.0) > earlier.as_ref().map(|a| a.0) {
                    earlier = accepted;
                }
            }
            Ok(Vote::Chosen(charter)) => return Ok(charter),
            Ok(Vote::Refused(reason, promised)) => {
                highest = highest.max(promised);
                note(host, &reason);
            }
            Ok(Vote::Accepted) => note(host, "unexpected answer"),
            Err(e) => note(host, &e),
        }
    }
    if promises < majority {
        let reason = format!("{promises} of {majority} necessary hosts agree{reasons}");
        return Err((reason, highest));
    }

    // An earlier value may already have a majority that did not answer.
    let value = earlier.map_or(wanted, |(_, charter)| charter);
    let proposal = Proposal {
        value: Some(value.clone()),
        ..template.clone()
    };
    let mut accepted = Vec::new();
    for host in hosts {
        match ask(host, &proposal) {
            Ok(Vote::Accepted) => accepted.push(host),
            Ok(Vote::Chosen(charter)) => return Ok(charter),
            Ok(Vote::Refused(reason, promised)) => {
                highest = highest.max(promised);
                note(host, &reason);
            }
            Ok(Vote::Promise(_)) => note(host, "unexpected answer"),
            Err(e) => note(host, &e),
        }
    }
    let complete = value.members.iter().all(|m| accepted.contains(&&m.name));
    if accepted.len() < majority || !complete {
        let names = value.members.each_ref().map(|m| m.name.as_str()).join(", ");
        let reason =
            format!("the proposed hosts {names} and a majority must accept their roles{reasons}");
        return Err((reason, highest));
    }
    Ok(value)
}
