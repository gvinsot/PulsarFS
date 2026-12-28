//! Deployment on the three authenticated hosts. No file names from the
//! replicated namespace and no credentials are interpolated into commands.
use super::*;
use std::process::{Command, Stdio};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub source: Source,
    pub witness: Witness,
    pub targets: Vec<Target>,
}

// Inventory always names the public node directory. A former standby
// keeps its ballot, journal and private routes in the assigned member.
#[derive(Deserialize)]
#[serde(try_from = "String")]
pub(super) struct Source {
    pub sockets: String,
    pub volume: String,
}

impl TryFrom<String> for Source {
    type Error = io::Error;

    fn try_from(sockets: String) -> io::Result<Self> {
        if !path(&sockets) {
            return Err(invalid("invalid source directory"));
        }
        let dir = Path::new(&sockets);
        let volume = if dir.join("standby").try_exists()? {
            let member = crate::standby::assigned_member(dir)?;
            if member.canonicalize()? != member {
                return Err(invalid("ambiguous standby member directory"));
            }
            member.to_string_lossy().into_owned()
        } else {
            sockets.clone()
        };
        if !path(&volume) {
            return Err(invalid("source path too long for a private peer socket"));
        }
        Ok(Self { sockets, volume })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Witness {
    pub host: String,
    pub dir: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub host: String,
    pub dir: String,
    machine: String,
    pub uuid: String,
}

pub(super) struct Host {
    machine: String,
    uuid: String,
    arch: String,
    pub free: u64,
    pub credit: u64,
    pub disk: Option<u128>,
    pub standby: bool,
}

fn word(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn path(value: &str) -> bool {
    // Leave room for /.ha/<32 hex digits>/peer in Linux's 107-byte
    // pathname limit, including when a standby adds /node/member.
    value.starts_with('/')
        && value.len() <= 65
        && value[1..]
            .split('/')
            .all(|s| word(s) && s != "." && s != "..")
}

impl Config {
    pub fn select(&self, host: &str) -> io::Result<&Target> {
        let mut matches = self.targets.iter().filter(|t| t.host == host);
        let target = matches
            .next()
            .ok_or_else(|| invalid("host not authorized"))?;
        if matches.next().is_some()
            || host == self.witness.host
            || ![host, &self.witness.host, &target.machine, &target.uuid]
                .into_iter()
                .all(word)
            || ![&self.witness.dir, &target.dir]
                .into_iter()
                .all(|p| p.len() <= 60 && path(p))
        {
            return Err(invalid(
                "ambiguous target or invalid host, identity or absolute path",
            ));
        }
        Ok(target)
    }
}

fn output(command: &mut Command) -> io::Result<String> {
    let result = command.output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "{}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(String::from_utf8(result.stdout)
        .map_err(invalid)?
        .trim()
        .to_owned())
}

fn script(host: Option<&str>, action: &str, root: &str, args: &[&str]) -> io::Result<String> {
    const SCRIPT: &str = include_str!("host.sh");
    if !path(root) || !args.iter().all(|arg| word(arg) || path(arg)) {
        return Err(invalid("invalid host preparation arguments"));
    }
    let mut command = if let Some(host) = host {
        let mut ssh = Command::new("ssh");
        let body = SCRIPT.replace('\'', "'\\''");
        ssh.args([
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=10",
            host,
        ])
        .arg(format!(
            "sh -c '{body}' sh {action} {root} {}",
            args.join(" ")
        ));
        ssh
    } else {
        let mut shell = Command::new("sh");
        shell.args(["-c", SCRIPT, "sh", action, root]).args(args);
        shell
    };
    if matches!(action, "prepare" | "reserve") {
        command.stdin(Stdio::from(File::open("/proc/self/exe")?));
    }
    output(&mut command)
        .map_err(|e| io::Error::other(format!("{} {action}: {e}", host.unwrap_or("source"))))
}

fn inspect(host: Option<&str>, root: &str, action: &str, args: &[&str]) -> io::Result<Host> {
    let text = script(host, action, root, args)?;
    let fields = text.split_whitespace().collect::<Vec<_>>();
    let [machine, uuid, arch, disk, credit, kind, free] = fields.as_slice() else {
        return Err(invalid("missing or ambiguous host or filesystem identity"));
    };
    if machine.len() != 32
        || !machine.bytes().all(|b| b.is_ascii_hexdigit())
        || machine.bytes().all(|b| b == b'0')
        || !word(uuid)
    {
        return Err(invalid("invalid machine ID or filesystem UUID"));
    }
    Ok(Host {
        machine: machine.to_ascii_lowercase(),
        uuid: uuid.to_ascii_lowercase(),
        arch: arch.to_string(),
        standby: *kind == "standby",
        free: free.parse().map_err(invalid)?,
        credit: credit.parse().map_err(invalid)?,
        disk: if *disk == "none" {
            None
        } else {
            Some(u128::from_str_radix(disk, 16).map_err(invalid)?)
        },
    })
}

impl Target {
    fn owner(&self, plan: &Plan, slot: Id) -> String {
        format!(
            "{}-{}-{}-{slot}-{:032x}",
            self.machine, self.uuid, plan.pair, plan.disk
        )
    }

    fn reserve_owner(&self, plan: &Plan) -> String {
        format!("{}-{}-{}-standby", self.machine, self.uuid, plan.pair)
    }

    pub fn inspect(&self, cfg: &Config, plan: &Plan, slot: Id, witness: u128) -> io::Result<Host> {
        let source = inspect(None, &cfg.source.volume, "inspect", &[])?;
        let witness = inspect(
            Some(&cfg.witness.host),
            &cfg.witness.dir,
            "inspect",
            &[&format!("{witness:032x}")],
        )?;
        let target = inspect(
            Some(&self.host),
            &self.dir,
            "target",
            &[&self.owner(plan, slot), &self.reserve_owner(plan)],
        )?;
        if target.machine != self.machine || target.uuid != self.uuid || source.arch != target.arch
        {
            return Err(invalid("wrong target machine, filesystem or architecture"));
        }
        for (a, b) in [(&source, &witness), (&source, &target), (&witness, &target)] {
            if a.machine == b.machine || a.uuid == b.uuid {
                return Err(invalid(
                    "data disks and witness require independent machines and filesystems",
                ));
            }
        }
        Ok(target)
    }

    pub fn reserve(&self, cfg: &Config, plan: &Plan, rate: u64) -> io::Result<String> {
        let checksum = output(Command::new("sha256sum").arg(std::env::current_exe()?))?;
        let disk = script(
            Some(&self.host),
            "reserve",
            &self.dir,
            &[
                &self.reserve_owner(plan),
                &plan.pair,
                "standby",
                checksum
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| invalid("missing checksum"))?,
                &self.machine,
                &self.uuid,
                &rate.to_string(),
            ],
        )?;
        let id = u128::from_str_radix(&disk, 16).map_err(invalid)?;
        if disk != format!("{id:032x}") || plan.old == Some(id) || id == plan.disk {
            return Err(invalid("invalid standby disk"));
        }
        let c = &cfg.witness;
        script(
            Some(&c.host),
            "forward",
            &c.dir,
            &[&disk, &self.host, &self.dir, "witness"],
        )?;
        script(
            None,
            "forward",
            &cfg.source.volume,
            &[
                &disk,
                &self.host,
                &self.dir,
                "preload",
                &cfg.source.sockets,
                &plan.member.to_string(),
                &plan.member.other().to_string(),
            ],
        )?;
        self.check("register", id)
    }

    pub fn check(&self, action: &str, disk: u128) -> io::Result<String> {
        script(
            Some(&self.host),
            action,
            &self.dir,
            &[&format!("{disk:032x}")],
        )
    }

    pub fn retire(&self, cfg: &Config, disk: u128) -> io::Result<()> {
        let disk = format!("{disk:032x}");
        let c = &cfg.witness;
        for (host, dir, unit) in [
            (Some(self.host.as_str()), &self.dir, "node"),
            (Some(c.host.as_str()), &c.dir, "witness"),
            (None, &cfg.source.volume, "preload"),
        ] {
            script(host, "retire", dir, &[unit, &disk])?;
        }
        Ok(())
    }

    pub fn provision(
        &self,
        cfg: &Config,
        plan: &Plan,
        slot: Id,
        witness: u128,
        inspection: &Host,
    ) -> io::Result<u128> {
        let checksum = output(Command::new("sha256sum").arg(std::env::current_exe()?))?;
        let checksum = checksum
            .split_whitespace()
            .next()
            .ok_or_else(|| invalid("missing checksum"))?;
        let prepared = inspection.disk;
        if inspection.standby && prepared.is_none() {
            return Err(invalid("finish standby preparation first"));
        }
        let (owner, name) = if inspection.standby {
            (self.reserve_owner(plan), "standby".into())
        } else {
            (self.owner(plan, slot), slot.to_string())
        };
        let disk = script(
            Some(&self.host),
            if prepared.is_some() {
                "resume"
            } else {
                "prepare"
            },
            &self.dir,
            &[
                &owner,
                &plan.pair,
                &name,
                checksum,
                &self.machine,
                &self.uuid,
                &format!("{:032x}", prepared.unwrap_or_default()),
            ],
        )?;
        let id = u128::from_str_radix(&disk, 16).map_err(invalid)?;
        if id == plan.disk || disk != format!("{id:032x}") {
            return Err(invalid("invalid target disk"));
        }
        let c = &cfg.witness;
        script(
            Some(&c.host),
            "forward",
            &c.dir,
            &[&disk, &self.host, &self.dir, "witness"],
        )?;
        script(
            None,
            "forward",
            &cfg.source.volume,
            &[&disk, &self.host, &self.dir, "peer", &cfg.source.sockets],
        )?;
        script(
            Some(&self.host),
            "start",
            &self.dir,
            &[
                &disk,
                &plan.pair,
                &name,
                &format!("{:032x}", plan.instance),
                &format!("{witness:032x}"),
            ],
        )?;
        Ok(id)
    }
}

impl Witness {
    pub fn publish(&self, slot: Id, disk: u128) -> io::Result<()> {
        script(
            Some(&self.host),
            "publish",
            &self.dir,
            &[&format!("{disk:032x}"), &slot.to_string()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standby_source_requires_a_durable_assignment_and_its_own_volume() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let source = || Source::try_from(dir.to_str().unwrap().to_owned());
        assert_eq!(Path::new(&source().unwrap().volume), dir);

        File::create(dir.join("standby")).unwrap();
        let member = dir.join("member");
        fs::create_dir(&member).unwrap();
        File::create(member.join("reserved")).unwrap();
        File::create(member.join(crate::journal::MANDATE)).unwrap();
        assert!(source().is_err());
        crate::mandate::store(dir, "assigned", &Id::A).unwrap();
        let assigned = source().unwrap();
        assert_eq!(Path::new(&assigned.sockets), dir);
        assert_eq!(Path::new(&assigned.volume), member);

        fs::rename(&member, dir.join("elsewhere")).unwrap();
        symlink("elsewhere", &member).unwrap();
        assert!(source().is_err());
    }

    #[test]
    fn only_a_single_authorized_ssh_alias_and_canonical_paths_are_accepted() {
        let config = |host: &str, dir: &str| {
            let target = serde_json::json!({
                "host":host, "dir":dir, "machine":"machine", "uuid":"uuid"
            });
            serde_json::from_value::<Config>(serde_json::json!({
                "source":"/srv/a", "witness":{"host":"C","dir":"/srv/c"},
                "targets":[target,{"host":"D","dir":"/srv/d","machine":"machine","uuid":"uuid"}]
            }))
            .unwrap()
        };
        assert!(config("E", "/srv/e").select("E").is_ok());
        assert!(config("E", "/srv/e").select("F").is_err());
        assert!(config("D", "/srv/e").select("D").is_err());
        for host in ["C", "-oProxyCommand", "D;id", "D\nE"] {
            assert!(config(host, "/srv/d").select(host).is_err());
        }
        for dir in [
            "/",
            "/srv/../a",
            "/srv/d $x",
            "/srv/d:peer",
            "/srv/%h",
            "relative",
        ] {
            assert!(config("E", dir).select("E").is_err());
        }
    }
}
