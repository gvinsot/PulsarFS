//! Read a confirmed prefix on a connection thread. A concurrent compaction
//! can unlink suffix records. In that case abandon this attempt and retry.
use super::*;
use crate::journal::{Digest, Source, Volume};
use crate::rpc::{MAINTENANCE_TIMEOUT, MAX_FRAME};
use std::io::Read;
use std::time::Instant;

#[derive(Serialize, Deserialize)]
pub(super) enum Fetch {
    Info,
    Snapshot {
        disk: u128,
        ticket: u128,
        head: Option<Head>,
        rate: u64,
    },
}

#[derive(Serialize, Deserialize)]
pub(super) struct Info {
    pub name: Id,
    pub disk: Option<u128>,
    pub seq: u64,
    pub primary: bool,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    head: Head,
    image: Option<(Digest, u64)>,
}

pub(crate) fn export(
    stream: &UnixStream,
    authority: &Authority,
    witness: &Path,
    snapshot: impl FnOnce(Option<Head>) -> io::Result<Source>,
) -> io::Result<()> {
    let (pair, name) = authority.identity();
    let status = authority.status();
    let primary = authority.is_serving() && status.copies == 2;
    let Fetch::Snapshot {
        disk,
        ticket,
        head,
        rate,
    } = request(stream, &pair)?
    else {
        return respond(
            stream,
            Ok(Info {
                name,
                disk: status.disk,
                seq: status.seq,
                primary,
            }),
        );
    };
    let source = (|| {
        if !primary || rate == 0 {
            return Err(invalid(
                "preloading needs a synchronized primary and positive rate",
            ));
        }
        let registration = query(witness, &pair, Command::Poll(disk, ticket, None))?;
        if registration.assignment.is_some() || registration.disks[name.slot()] != status.disk {
            return Err(invalid("unavailable registration or wrong source disk"));
        }
        snapshot(head)
    })();
    let mut source = match source {
        Err(e) => return respond::<Plan>(stream, Err(e)),
        Ok(source) => source,
    };
    configure(stream, MAINTENANCE_TIMEOUT)?;
    respond(
        stream,
        Ok(Plan {
            head: source.head(source.last()),
            image: source
                .image
                .as_ref()
                .map(|image| (image.digest(), image.len)),
        }),
    )?;
    let mut pacer = Pacer {
        stream,
        start: Instant::now(),
        rate,
        bytes: 0,
    };
    if let Some(mut image) = source.image.take() {
        let mut buf = vec![0; MAX_FRAME];
        loop {
            let count = image.read(&mut buf)?;
            if count == 0 {
                break;
            }
            pacer.write(&buf[..count])?;
        }
        send(stream, &[])?;
    }
    for previous in source.first..source.last() {
        pacer.write(&source.record(previous + 1)?)?;
        send(stream, &[])?;
    }
    send(stream, &[])
}

struct Pacer<'a> {
    stream: &'a UnixStream,
    start: Instant,
    rate: u64,
    bytes: u64,
}

impl Pacer<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        // At most a tenth of a second per frame (one second at 1 B/s).
        let chunk = (self.rate / 10).clamp(1, 128 * 1024) as usize;
        for bytes in data.chunks(chunk) {
            self.bytes += bytes.len() as u64;
            let due = Duration::from_secs_f64(self.bytes as f64 / self.rate as f64);
            thread::sleep(due.saturating_sub(self.start.elapsed()));
            send(self.stream, bytes)?;
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Seal {
    disk: u128,
    ticket: u128,
    pub head: Head,
    pub digest: Digest,
    pub time: u64,
    generation: u128,
}

impl Seal {
    pub fn path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{:032x}.image", self.generation))
    }

    pub fn validate(&self, config: &Config, volume: &Volume) -> io::Result<()> {
        if self.disk != config.disk || self.ticket != config.ticket {
            return Err(invalid("foreign standby checkpoint"));
        }

        if volume.head()? != self.head || volume.image()?.digest() != self.digest {
            return Err(invalid("divergent standby checkpoint"));
        }
        Ok(())
    }
}

// Reap interrupted scratch volumes only when their marker matches this
// installation. Never touch a member, a foreign directory or an image.
pub(super) fn cleanup(dir: &Path, config: &Config) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir()
            && path.extension().is_some_and(|ext| ext == "work")
            && !path.join(crate::journal::MANDATE).try_exists()?
            && load::<u128>(&path, "reserved").is_ok_and(|id| id == Some(config.disk))
        {
            fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

// Temporary work is never opened as a node. Publish a hard link to the
// immutable image before atomically switching the seal. A failed transfer
// cannot overwrite the previous verified checkpoint.
fn scratch<T>(
    dir: &Path,
    config: &Config,
    base: Option<&Seal>,
    run: impl FnOnce(&mut Volume, &Path) -> io::Result<T>,
) -> io::Result<T> {
    let path = dir.join(format!("{:032x}.work", random()?));
    if path.try_exists()? {
        return Err(invalid("scratch directory collision"));
    }
    // A hard link pins the exact immutable image; no second local
    // copy is needed just to inspect it or to replay a short suffix.
    let prepare = || {
        if let Some(seal) = base {
            fs::DirBuilder::new().mode(0o700).create(&path)?;
            store(&path, "reserved", &config.disk)?;
            fs::hard_link(seal.path(dir), path.join("format"))?;
        }
        let mut volume = Volume::open_member(&path, &config.pair)?;
        if let Some(seal) = base {
            seal.validate(config, &volume)?;
        } else {
            store(&path, "reserved", &config.disk)?;
        }
        run(&mut volume, &path)
    };
    let result = prepare();
    fs::remove_dir_all(path)?;
    result
}

pub(super) fn verify(dir: &Path, config: &Config, seal: &Seal) -> io::Result<()> {
    scratch(dir, config, Some(seal), |_, _| Ok(()))
}

pub(super) fn refresh(
    dir: &Path,
    config: &Config,
    peer: &Path,
    old: Option<&Seal>,
    report: &std::sync::Weak<Mutex<Report>>,
) -> io::Result<Seal> {
    let stream = connect(
        peer,
        &config.pair,
        Fetch::Snapshot {
            disk: config.disk,
            ticket: config.ticket,
            rate: config.rate,
            head: old.map(|s| s.head.clone()),
        },
    )?;
    configure(&stream, MAINTENANCE_TIMEOUT)?;
    let plan: Plan = answer(&stream)?;
    let active = || report.upgrade().ok_or_else(|| invalid("standby activated"));
    let next = || -> io::Result<Vec<u8>> {
        let bytes = receive(&stream)?;
        active()?.lock().unwrap().received += bytes.len() as u64;
        Ok(bytes)
    };
    let base = if plan.image.is_some() {
        if let Some(seal) = old {
            verify(dir, config, seal)?;
        }
        None
    } else {
        old
    };
    scratch(dir, config, base, |volume, work| {
        if let Some((digest, total)) = plan.image {
            let mut partial = volume.partial(&digest, total)?;
            loop {
                let bytes = next()?;
                if bytes.is_empty() {
                    break;
                }
                partial.write(&bytes)?;
            }
            volume.finish(partial)?;
        }
        while volume.head()?.seq < plan.head.seq {
            let mut record = Vec::new();
            loop {
                let chunk = next()?;
                if chunk.is_empty() {
                    break;
                }
                if record.len() + chunk.len() > MAX_FRAME {
                    return Err(invalid("oversized standby record"));
                }
                record.extend_from_slice(&chunk);
            }
            volume.append(&record)?;
        }
        if !next()?.is_empty() || volume.head()? != plan.head {
            return Err(invalid("incomplete standby snapshot"));
        }
        volume.compact(None)?;
        let mut image = volume.image()?;
        io::copy(&mut image, &mut io::sink())?;
        let seal = Seal {
            disk: config.disk,
            ticket: config.ticket,
            head: plan.head,
            digest: image.digest(),
            time: unix_time(),
            generation: random()?,
        };
        active()?;
        fs::hard_link(work.join("format"), seal.path(dir))?;
        File::open(dir)?.sync_all()?;
        Ok(seal)
    })
}
