//! The machines that the operator authorizes, what each one reports about
//! itself, and the choice of three of them for the roles.
use super::Slot;
use super::charter::{Certificate, Charter, Member, authorized};
use crate::mandate::Status;
use crate::pool::{Pool, Roles};
use crate::rpc::invalid;
use crate::service::size;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// One line of the list:
/// `NAME [domain=NAME] [roles=data,witness] [dir=PATH] [free=SIZE] [id=ID]
/// [former=ID,ID] [added=yes]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub name: String,
    /// Machines that can fail together. By default each one is on its own.
    pub domain: String,
    pub data: bool,
    pub witness: bool,
    /// The only directory that may hold a role on this machine.
    pub dir: Option<PathBuf>,
    /// Free space that a machine needs before it gets a copy.
    pub free: u64,
    /// By default, the first identity that a machine shows is trusted. A new
    /// value lets another directory take the place of a lost one.
    pub id: Option<u128>,
    /// Identities of lost directories. They prove earlier votes, and open
    /// nothing.
    pub former: Vec<u128>,
    /// This host came after the choice of the first roles. It had no vote.
    pub added: bool,
}

impl Host {
    pub fn new(name: String) -> Self {
        Self {
            domain: name.clone(),
            name,
            data: false,
            witness: false,
            dir: None,
            free: 0,
            id: None,
            former: Vec::new(),
            added: false,
        }
    }

    /// Without a role, a machine only relays the requests of its clients.
    pub fn stores(&self) -> bool {
        self.data || self.witness
    }

    pub fn may(&self, slot: Slot) -> bool {
        match slot {
            Slot::A | Slot::B => self.data,
            Slot::C => self.witness,
        }
    }
}

pub fn check_name(name: &str) -> io::Result<()> {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    // A ballot stores the name together with the identity.
    if name.is_empty() || name.len() > 200 || name.starts_with('.') || !name.bytes().all(valid) {
        return Err(invalid(format!("invalid host or domain name {name:?}")));
    }
    Ok(())
}

pub fn parse(text: &str) -> io::Result<Vec<Host>> {
    let mut hosts: Vec<Host> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default();
        let mut words = line.split_whitespace();
        let Some(name) = words.next() else { continue };
        if name.contains('=') {
            continue; // Read by `settings`.
        }
        let host = (|| {
            check_name(name)?;
            if hosts.iter().any(|host| host.name == name) {
                return Err(invalid(format!("host {name} appears twice")));
            }
            let mut host = Host::new(name.into());
            for word in words {
                match word.split_once('=') {
                    Some(("domain", domain)) => {
                        check_name(domain)?;
                        host.domain = domain.into();
                    }
                    Some(("roles", roles)) => {
                        for role in roles.split(',') {
                            match role {
                                "data" => host.data = true,
                                "witness" => host.witness = true,
                                _ => return Err(invalid(format!("unknown role {role:?}"))),
                            }
                        }
                    }
                    Some(("dir", dir)) if dir.starts_with('/') => host.dir = Some(dir.into()),
                    Some(("free", free)) => host.free = size(free)?,
                    Some(("id", id)) => {
                        host.id = Some(u128::from_str_radix(id, 16).map_err(invalid)?);
                    }
                    Some(("former", ids)) => {
                        for id in ids.split(',') {
                            let id = u128::from_str_radix(id, 16).map_err(invalid)?;
                            host.former.push(id);
                        }
                    }
                    Some(("added", "yes")) => host.added = true,
                    _ => return Err(invalid(format!("unexpected {word:?}"))),
                }
            }
            Ok(host)
        })();
        hosts.push(host.map_err(|e| invalid(format!("host list, line {}: {e}", i + 1)))?);
    }
    Ok(hosts)
}

/// Settings for the automatic recovery, as lines of a
/// [pool file](crate::pool::Pool).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery(String);

/// The optional line `recovery=automatic [lost=TIME] [stable=TIME]
/// [reserve=SIZE] [preload=TIME]`.
pub fn settings(text: &str) -> io::Result<Option<Recovery>> {
    let mut found = None;
    for (i, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default();
        let mut words = line.split_whitespace();
        let Some(first) = words.next().filter(|word| word.contains('=')) else {
            continue;
        };
        let wrong = |e: &dyn std::fmt::Display| invalid(format!("host list, line {}: {e}", i + 1));
        if first != "recovery=automatic" || found.is_some() {
            return Err(wrong(&"expected one line `recovery=automatic [OPTIONS]`"));
        }
        let mut lines = String::new();
        for word in words {
            let (name, value) = word
                .split_once('=')
                .ok_or_else(|| wrong(&format!("unexpected {word:?}")))?;
            lines += &format!("set {name} {value}\n");
        }
        Pool::parse(&lines, Path::new("/")).map_err(|e| wrong(&e))?;
        found = Some(Recovery(lines));
    }
    Ok(found)
}

impl Recovery {
    /// The storage hosts for the service of this one. `path` leads to the
    /// sockets of a host.
    pub fn pool(&self, hosts: &[Host], path: impl Fn(&str) -> PathBuf) -> String {
        let mut text = self.0.clone();
        for host in hosts.iter().filter(|host| host.stores()) {
            let roles = match (host.data, host.witness) {
                (true, true) => "data,arbiter",
                (true, false) => "data",
                _ => "arbiter",
            };
            text += &format!(
                "{} {} {roles} {} {}\n",
                host.name,
                host.domain,
                path(&host.name).display(),
                host.free
            );
        }
        text
    }
}

/// The machines whose majority chooses the first roles. Clients come and go,
/// so they do not count. Neither do reserves that the operator added later.
pub fn electorate(hosts: &[Host]) -> Vec<String> {
    let mut names: Vec<_> = hosts
        .iter()
        .filter(|host| host.stores() && !host.added)
        .map(|host| host.name.clone())
        .collect();
    names.sort();
    names
}

/// What a machine tells about itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub name: String,
    pub id: u128,
    /// The same for all containers and services on one running kernel.
    pub machine: String,
    pub dir: PathBuf,
    pub free: u64,
    pub electorate: Vec<String>,
    pub certificate: Option<Certificate>,
    /// The role whose service runs here now.
    pub running: Option<Slot>,
    /// Answer of the local copy.
    pub status: Option<Status>,
    /// Answer of the local service, if the primary assigns the roles.
    pub roles: Option<Roles>,
    /// A directory of a copy exists, with or without a role.
    pub copy: bool,
    pub standby: Option<String>,
    pub problem: String,
}

/// A machine as another one sees it: the report of its authorized identity, or
/// why there is none.
pub type Seen = Result<Report, String>;
pub type Known = BTreeMap<String, u128>;

/// Why this machine cannot get the given role now.
pub fn refusal(host: &Host, seen: Option<&Seen>, known: &Known, slot: Slot) -> Option<String> {
    if !host.may(slot) {
        return Some(match slot {
            Slot::C => "not authorized as witness".into(),
            _ => "not authorized to store data".into(),
        });
    }
    let report = match seen {
        None => return Some("no answer yet".into()),
        Some(Err(e)) => return Some(e.clone()),
        Some(Ok(report)) => report,
    };
    if let Some(expected) = authorized(std::slice::from_ref(host), known, &host.name)
        && expected != report.id
    {
        return Some(format!(
            "identity {:032x} is not the recorded one ({expected:032x})",
            report.id
        ));
    }
    if let Some(dir) = &host.dir
        && *dir != report.dir
    {
        return Some(format!(
            "directory {} is not the authorized one ({})",
            report.dir.display(),
            dir.display()
        ));
    }
    if slot != Slot::C && report.free < host.free {
        return Some(format!(
            "only {} bytes are free, {} are necessary",
            report.free, host.free
        ));
    }
    // A directory from an earlier use must never get a role by itself.
    if report.copy && report.certificate.is_none() {
        return Some("this directory already contains a copy".into());
    }
    None
}

/// Choose the first machines of the list that can hold the two copies and the
/// witness. The witness preferably goes where no copy could.
pub fn assign(
    hosts: &[Host],
    seen: &BTreeMap<String, Seen>,
    known: &Known,
) -> Result<Charter, String> {
    let names = electorate(hosts);
    let able = |slot| -> Vec<(usize, &Host, &Report)> {
        hosts
            .iter()
            .enumerate()
            .filter(|(_, host)| names.contains(&host.name))
            .filter(|(_, host)| refusal(host, seen.get(&host.name), known, slot).is_none())
            .filter_map(|(i, host)| Some((i, host, seen.get(&host.name)?.as_ref().ok()?)))
            .collect()
    };
    let (copies, witnesses) = (able(Slot::A), able(Slot::C));
    let online = seen.values().flatten();
    if let Some(report) = online
        .filter(|report| names.contains(&report.name))
        .find(|report| report.electorate != names)
    {
        return Err(format!(
            "host {} has another list of storage hosts. Use the same list everywhere",
            report.name
        ));
    }
    let apart = |x: &(usize, &Host, &Report), y: &(usize, &Host, &Report)| {
        x.1.name != y.1.name && x.1.domain != y.1.domain && x.2.machine != y.2.machine
    };
    let mut best = None;
    for (n, a) in copies.iter().enumerate() {
        for b in copies[n + 1..].iter().filter(|b| apart(a, b)) {
            for c in witnesses.iter().filter(|c| apart(a, c) && apart(b, c)) {
                let rank = (c.1.data, a.0, b.0, c.0);
                if best.as_ref().is_none_or(|(old, _)| rank < *old) {
                    best = Some((rank, [a, b, c]));
                }
            }
        }
    }
    if let Some((_, chosen)) = best {
        return Ok(Charter {
            generation: 1,
            members: chosen.map(|(_, host, report)| Member {
                name: host.name.clone(),
                id: report.id,
            }),
        });
    }
    let mut reason =
        "not initialized: two hosts for data and a third one as witness are necessary, \
         on different machines and in different failure domains"
            .to_string();
    for host in hosts.iter().filter(|host| host.stores()) {
        let seen = seen.get(&host.name);
        let refused: Vec<_> = [Slot::A, Slot::C]
            .into_iter()
            .filter(|&slot| host.may(slot))
            .filter_map(|slot| refusal(host, seen, known, slot))
            .collect();
        reason += &match refused.first() {
            Some(cause) => format!("; {}: {cause}", host.name),
            None => {
                let machine = seen.and_then(|s| s.as_ref().ok()).map(|r| &r.machine);
                format!(
                    "; {}: available (domain {}, machine {})",
                    host.name,
                    host.domain,
                    machine.map_or("-", |m| m)
                )
            }
        };
    }
    Err(reason)
}
