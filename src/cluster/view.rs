//! The state of the cluster for operators and monitoring, as one instance
//! sees it. One line for the cluster, then one for each host.
use super::hosts::refusal;
use super::{SLOTS, Slot, State};
use crate::mandate::Access;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct View {
    cluster: String,
    state: String,
    generation: u32,
    automatic: bool,
    term: u64,
    primary: String,
    copies: u8,
    /// Hosts of copy A, copy B and the witness.
    members: [String; 3],
    reason: String,
    hosts: Vec<Line>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Line {
    name: String,
    online: bool,
    role: String,
    service: String,
    copy: String,
    seq: Option<u64>,
    domain: String,
    data: String,
    witness: String,
    free: Option<u64>,
    id: Option<u128>,
    disk: Option<u128>,
    machine: String,
    standby: Option<String>,
    dir: String,
    reason: String,
}

fn dash() -> String {
    "-".into()
}

impl View {
    pub(super) fn reserve(&self, name: &str, id: u128) -> std::io::Result<()> {
        let local = self
            .hosts
            .iter()
            .find(|h| h.name == name && h.id == Some(id))
            .ok_or_else(|| crate::rpc::invalid("wrong local instance"))?;
        if self.automatic {
            return Err(crate::rpc::invalid(
                "the primary prepares the reserves of this cluster itself",
            ));
        }
        if self.generation == 0 || local.role != "reserve" || local.data != "yes" {
            return Err(crate::rpc::invalid("expected an eligible data reserve"));
        }
        for member in &self.members {
            if !self.hosts.iter().any(|h| {
                h.name == *member
                    && h.online
                    && h.domain != local.domain
                    && h.machine != local.machine
            }) {
                return Err(crate::rpc::invalid(
                    "all three roles must be online and independent of the reserve",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn new(state: &State) -> Self {
        let charter = state.record.charter();
        let primary = state.primary();
        let mut names: Vec<_> = state.hosts.iter().map(|host| host.name.clone()).collect();
        for holder in SLOTS.into_iter().filter_map(|slot| state.host_of(slot)) {
            if !names.iter().any(|name| name == holder) {
                names.push(holder.into());
            }
        }
        if !names.contains(&state.record.name) {
            names.push(state.record.name.clone());
        }
        let hosts: Vec<_> = names.iter().map(|name| Line::new(state, name)).collect();

        // The primary knows best why changes or reads are not possible.
        let mut reasons = Vec::new();
        for slot in SLOTS {
            if charter.is_none() {
                break;
            }
            let Some(name) = state.host_of(slot) else {
                reasons.push(format!("nobody has role {slot}"));
                continue;
            };
            match state.online(name) {
                None => reasons.push(format!("host {name} with role {slot} is offline")),
                Some(report) if !state.runs(report, slot) => reasons.push(format!(
                    "role {slot} does not run on host {name}: {}",
                    report.problem
                )),
                _ => (),
            }
        }
        if let Some((_, status)) = primary
            && !status.reason.is_empty()
        {
            reasons.push(status.reason.clone());
        }
        let label = match (charter, primary.map(|(_, status)| status)) {
            (None, _) => {
                reasons.push(state.problem.clone());
                "waiting"
            }
            (_, None) => {
                reasons.push("no primary answers this host".into());
                "unavailable"
            }
            (_, Some(status)) => match status.access {
                Access::None => "unavailable",
                Access::Read => "read-only",
                Access::Write if status.copies == 2 && reasons.is_empty() => "ready",
                Access::Write => "degraded",
            },
        };
        reasons.push(state.conflict());
        reasons.push(state.list_problem.clone());
        reasons.retain(|reason| !reason.is_empty());
        Self {
            cluster: state.record.cluster.clone(),
            state: label.into(),
            generation: charter.map_or(0, |c| c.generation),
            automatic: state.is_automatic(),
            term: primary.map_or(0, |(_, status)| status.term),
            primary: primary
                .and_then(|(slot, _)| state.host_of(slot))
                .map_or_else(dash, String::from),
            copies: primary.map_or(0, |(_, status)| status.copies),
            members: SLOTS.map(|slot| state.host_of(slot).map_or_else(dash, String::from)),
            reason: reasons.join("; "),
            hosts,
        }
    }
}

impl Line {
    fn new(state: &State, name: &str) -> Self {
        let host = state.host(name);
        let seen = state.seen.get(name);
        let report = seen.and_then(|seen| seen.as_ref().ok());
        let slot = state.roles(name).first().copied();
        let automatic = state.is_automatic();
        let config = state.composition.as_ref();
        let evacuated = config.is_some_and(|config| config.drained.contains(name));
        let status = report.and_then(|report| report.status.as_ref());
        let known = &state.record.known;
        let refused = |slot| host.and_then(|host| refusal(host, seen, known, slot));
        let eligible = |slot| {
            match host {
                Some(host) if host.may(slot) => match refused(slot) {
                    None => "yes",
                    Some(_) => "blocked",
                },
                _ => "no",
            }
            .to_string()
        };
        let service = match (report, status) {
            (None, _) => dash(),
            (Some(report), _) if automatic => match (&report.roles, slot) {
                (None, _) if report.copy => "starting".into(),
                (None, _) => dash(),
                (Some(roles), Some(Slot::C)) if roles.arbiter == "arbiter" => "witness".into(),
                (Some(roles), Some(Slot::C)) => roles.arbiter.clone(),
                (Some(roles), _) => roles.copy.clone(),
            },
            (Some(_), Some(status)) => status.role.clone(),
            (Some(report), None) => match report.running {
                Some(Slot::C) => "witness".into(),
                Some(_) => "starting".into(),
                None => dash(),
            },
        };
        let copy = match (report, slot, status) {
            (None, ..) => "unknown",
            (_, Some(Slot::A | Slot::B), Some(status)) => match status.role.as_str() {
                "new" => "new",
                "rebuilding" => "rebuilding",
                "damaged" => "damaged",
                "primary" => "current",
                _ if state.primary().is_some_and(|(_, s)| s.copies == 2) => "current",
                _ => "behind",
            },
            (_, Some(Slot::A | Slot::B), None) => "unknown",
            (Some(report), ..) if report.copy => "unused",
            _ => "none",
        };
        let mut reasons = Vec::new();
        match (host, seen) {
            (None, _) => reasons.push("not in the list of authorized hosts".to_string()),
            (Some(_), None) => reasons.push("no answer yet".into()),
            (Some(_), Some(Err(e))) => reasons.push(e.clone()),
            (Some(host), Some(Ok(_))) => {
                for slot in [Slot::A, Slot::C] {
                    if host.may(slot)
                        && let Some(reason) = refused(slot)
                        && !reasons.contains(&reason)
                    {
                        reasons.push(reason);
                    }
                }
            }
        }
        if let Some(report) = report {
            reasons.push(report.problem.clone());
        }
        // The cluster line already has the reason of the primary.
        if let Some(status) = status.filter(|status| status.role != "primary") {
            reasons.push(status.reason.clone());
        }
        reasons.retain(|reason| !reason.is_empty());
        Self {
            name: name.into(),
            online: report.is_some(),
            role: match (slot, host) {
                (Some(slot), _) => slot.to_string(),
                (None, None) => "unlisted".into(),
                (None, _) if evacuated => "evacuated".into(),
                (None, Some(host)) if host.stores() => "reserve".into(),
                _ => "client".into(),
            },
            service,
            copy: copy.into(),
            seq: status.map(|status| status.seq),
            domain: host.map_or_else(dash, |host| host.domain.clone()),
            data: eligible(Slot::A),
            witness: eligible(Slot::C),
            free: report.map(|report| report.free),
            // An operator needs the identity of a lost holder.
            id: report.map(|report| report.id).or_else(|| {
                let charter = state.record.charter().filter(|_| !automatic)?;
                Some(charter.member(slot?).id)
            }),
            disk: status.and_then(|status| status.disk),
            standby: report.and_then(|r| r.standby.clone()),
            machine: report.map_or_else(dash, |report| report.machine.clone()),
            dir: report.map_or_else(dash, |report| report.dir.display().to_string()),
            reason: reasons.join("; "),
        }
    }
}

fn number(value: Option<u64>) -> String {
    value.map_or_else(dash, |value| value.to_string())
}

fn hex(value: Option<u128>) -> String {
    value.map_or_else(dash, |value| format!("{value:032x}"))
}

impl fmt::Display for View {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let [a, b, witness] = &self.members;
        writeln!(
            f,
            "cluster={} state={} generation={} term={} primary={} copies={}{} a={a} b={b} witness={witness} reason={:?}",
            self.cluster,
            self.state,
            self.generation,
            self.term,
            self.primary,
            self.copies,
            if self.automatic {
                " recovery=automatic"
            } else {
                ""
            },
            self.reason
        )?;
        for host in &self.hosts {
            write!(
                f,
                "host={} online={} role={} service={} copy={} seq={} domain={} data={} witness={} free={} id={} disk={} machine={} dir={:?} reason={:?}",
                host.name,
                host.online,
                host.role,
                host.service,
                host.copy,
                number(host.seq),
                host.domain,
                host.data,
                host.witness,
                number(host.free),
                hex(host.id),
                hex(host.disk),
                host.machine,
                host.dir,
                host.reason
            )?;
            if let Some(standby) = &host.standby {
                write!(f, " standby={standby}")?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}
