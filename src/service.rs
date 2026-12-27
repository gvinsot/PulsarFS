use crate::fs::{Attr, Change, Entry, MAX_IO, ROOT, Reply, Request, Seek};
use crate::journal::{Head, MAX_CHECKPOINT, Volume};
use crate::rpc::{
    MAINTENANCE_TIMEOUT, MAX_FRAME, call, configure, decode, encode, invalid, receive, send,
};
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::num::NonZeroU64;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

const HELP: &str = "pulsarfs replica DIR PAIR
pulsarfs primary DIR PAIR REPLICA_SOCKET
pulsarfs reclaim DIR PAIR REPLICA_SOCKET  (unmount all clients and stop primary first)
pulsarfs mount API_SOCKET MOUNTPOINT
pulsarfs docker API_SOCKET MOUNTPOINT [PLUGIN_SOCKET]
pulsarfs (sync|quota|history) API_SOCKET
pulsarfs compact API_SOCKET [--keep-digests COUNT]  (permanently drops older digests if set)
pulsarfs (create|mkdir|ls|cat|rm|rmdir) API_SOCKET PATH
pulsarfs stat API_SOCKET PATH [ino|links]
pulsarfs ln API_SOCKET EXISTING NEW
pulsarfs symlink API_SOCKET TARGET NEW
pulsarfs readlink API_SOCKET PATH
pulsarfs write API_SOCKET PATH OFFSET TEXT
pulsarfs append API_SOCKET PATH TEXT
pulsarfs truncate API_SOCKET PATH SIZE
pulsarfs punch API_SOCKET PATH OFFSET LENGTH
pulsarfs seek API_SOCKET PATH OFFSET (data|hole)
pulsarfs mv API_SOCKET FROM TO";

pub fn timestamp(time: SystemTime) -> io::Result<u64> {
    let duration = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(invalid)?;
    duration.as_nanos().try_into().map_err(invalid)
}

// Only short frames are control messages. A journal digest can start with
// any byte, including the compact tag followed by a plausible count.
const COMPACT: u8 = b'C';
const INSTALL: &[u8] = b"I";

fn receive_image(peer: &UnixStream) -> io::Result<Vec<u8>> {
    let mut image = Vec::new();
    loop {
        let chunk = receive(peer)?;
        if chunk.is_empty() {
            return Ok(image);
        }
        if chunk.len() > MAX_CHECKPOINT - image.len() {
            return Err(invalid("oversized checkpoint transfer"));
        }
        image.extend_from_slice(&chunk);
    }
}

pub(crate) fn replica(volume: &mut Volume, peer: &UnixStream) -> io::Result<()> {
    send(peer, &encode(&volume.head()?)?)?;
    loop {
        let bytes = receive(peer)?;
        match bytes.as_slice() {
            [] => return Ok(()),
            [COMPACT, limit @ ..] if bytes.len() < 32 => volume.compact(decode(limit)?)?,
            INSTALL => volume.install(&receive_image(peer)?)?,
            _ => {
                volume.append(&bytes)?;
            }
        }
        send(peer, &encode(&volume.head()?)?)?;
    }
}

fn replicate(volume: &Volume, peer: &UnixStream, seq: u64, bytes: &[u8]) -> io::Result<()> {
    send(peer, bytes)?;
    let ack: Head = decode(&receive(peer)?)?;
    if ack.seq != seq {
        return Err(invalid("unexpected replica sequence"));
    }
    volume.check_prefix(&ack)
}

fn reconnect(volume: &Volume, path: &Path) -> io::Result<UnixStream> {
    let peer = UnixStream::connect(path)?;
    configure(&peer, 5)?;
    let head: Head = decode(&receive(&peer)?)?;
    volume.check_prefix(&head)?;
    let mut synced = head.seq;
    if synced < volume.base() {
        // The missing prefix no longer exists as individual records. Send
        // the checkpoint in bounded frames and require its durable ACK first.
        let image = volume.image()?;
        configure(&peer, MAINTENANCE_TIMEOUT)?;
        send(&peer, INSTALL)?;
        for chunk in image.chunks(MAX_FRAME) {
            send(&peer, chunk)?;
        }
        synced = volume.base();
        replicate(volume, &peer, synced, &[])?;
        configure(&peer, 5)?;
    }
    for previous in synced..volume.head()?.seq {
        let seq = previous + 1;
        replicate(volume, &peer, seq, &volume.record(seq)?)?;
    }
    Ok(peer)
}

/// Bring the replica up to the local head, which resolves any change whose
/// acknowledgment was lost.
fn synchronize(volume: &mut Volume, path: &Path) -> io::Result<UnixStream> {
    let peer = reconnect(volume, path)?;
    volume.confirm()?;
    Ok(peer)
}

fn disconnected(err: io::Error) -> io::Error {
    eprintln!("replication: {err}");
    io::Error::from_raw_os_error(libc::EIO)
}

/// The primary serializes requests from both mounts. Check the peer before
/// touching local state. A lost ACK leaves an uncertain result: on the next
/// request reconnect() resends the missing suffix, never the client operation.
pub(crate) fn execute(volume: &mut Volume, path: &Path, request: Request) -> io::Result<Reply> {
    let peer = synchronize(volume, path).map_err(disconnected)?;
    let result = match request {
        Request::Compact(keep) => {
            // Both services already have the same head. Compact independently
            // so the common case only transfers the command and acknowledgment.
            configure(&peer, MAINTENANCE_TIMEOUT)?;
            let command = encode(&(COMPACT, keep))?;
            replicate(volume, &peer, volume.head()?.seq, &command).map_err(disconnected)?;
            // Local cleanup can outlast the replica's idle connection timeout.
            let _ = send(&peer, &[]);
            return volume.compact(keep).map(|()| Reply::Done);
        }
        Request::Change(change) => {
            let bytes = volume.prepare(change, timestamp(SystemTime::now())?)?;
            volume.append(&bytes).and_then(|reply| {
                replicate(volume, &peer, volume.head()?.seq, &bytes).map_err(disconnected)?;
                volume.confirm()?;
                Ok(reply)
            })
        }
        query => volume.query(query),
    };
    // Empty frame ends the session. The last durable ACK already decided the result.
    let _ = send(&peer, &[]);
    result
}

// An unreachable host can block each attempt for several seconds. Changes and
// sync always try the replica, but reads wait this long after a failure.
const READ_RETRY: Duration = Duration::from_secs(15);

/// Synchronize before a read while the replica is available. During an outage,
/// answer from the last state confirmed by both nodes. A divergent replica is
/// not an outage and still requires an operator.
pub(crate) fn read(
    volume: &mut Volume,
    path: &Path,
    retry_at: &mut Option<Instant>,
    request: Request,
) -> io::Result<Reply> {
    if retry_at.is_none_or(|time| Instant::now() >= time) {
        *retry_at = None;
        match synchronize(volume, path) {
            Ok(peer) => {
                let _ = send(&peer, &[]);
            }
            Err(e) if e.kind() != io::ErrorKind::InvalidData && volume.has_confirmed() => {
                eprintln!("replication: {e}, serving confirmed data");
                *retry_at = Some(Instant::now() + READ_RETRY);
            }
            Err(e) => return Err(disconnected(e)),
        }
    }
    volume.query_confirmed(request)
}

fn serve(dir: &Path, pair: &str, peer: Option<&Path>) -> io::Result<()> {
    let (role, socket) = if peer.is_some() {
        ("primary", "api.sock")
    } else {
        ("replica", "replica.sock")
    };
    let mut volume = Volume::open(dir, pair, role)?;
    let path = dir.join(socket);
    // Only the owner of the volume lock may replace a stale socket.
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_socket())
    {
        std::fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    eprintln!("{role} {} (seq {})", path.display(), volume.head()?.seq);
    let mut retry_at = None;
    for incoming in listener.incoming() {
        let stream = incoming?;
        let mut handle = |volume: &mut Volume| -> io::Result<()> {
            configure(&stream, 5)?;
            match peer {
                None => replica(volume, &stream),
                Some(peer) => {
                    let result = match decode(&receive(&stream)?)? {
                        // Only the standalone command may originate this
                        // record, never a request from a running mount.
                        Request::Change(Change::Reclaim) => {
                            Err(io::Error::from_raw_os_error(libc::EPERM))
                        }
                        request @ (Request::Change(_) | Request::Compact(_) | Request::Sync) => {
                            execute(volume, peer, request).inspect(|_| retry_at = None)
                        }
                        query => read(volume, peer, &mut retry_at, query),
                    }
                    .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO));
                    send(&stream, &encode(&result)?)
                }
            }
        };
        if let Err(e) = handle(&mut volume) {
            eprintln!("{role}: {e}");
        }
        volume.head()?;
    }
    Ok(())
}

fn reclaim(dir: &Path, pair: &str, replica: &Path) -> io::Result<()> {
    let mut volume = Volume::open_existing_primary(dir, pair)?;
    let Reply::Quota {
        unlinked_bytes,
        unlinked_inodes,
        ..
    } = volume.query(Request::Quota)?
    else {
        return Err(invalid("expected quota"));
    };
    // A previous attempt may have published the record locally but lost
    // the replica's ACK. A no-op retry still completes synchronization.
    let request = if unlinked_inodes == 0 {
        Request::Sync
    } else {
        Request::Change(Change::Reclaim)
    };
    execute(&mut volume, replica, request)?;
    writeln!(
        io::stdout(),
        "reclaimed_bytes={unlinked_bytes} reclaimed_inodes={unlinked_inodes}"
    )
}

fn text(input: &OsStr) -> io::Result<&str> {
    input
        .to_str()
        .ok_or_else(|| invalid("expected UTF-8 argument"))
}

fn number(input: &OsStr) -> io::Result<u64> {
    text(input)?.parse().map_err(invalid)
}

fn lookup_path(socket: &Path, path: &[u8], follow: bool) -> io::Result<Attr> {
    let request = Request::Resolve {
        path: path.to_vec(),
        follow,
    };
    let Reply::Attr(attr) = call(socket, request)? else {
        return Err(invalid("expected attribute"));
    };
    Ok(attr)
}

fn resolve(socket: &Path, path: &[u8]) -> io::Result<u64> {
    Ok(lookup_path(socket, path, true)?.ino)
}

fn entry(socket: &Path, path: &OsStr) -> io::Result<Entry> {
    let mut parts = path.as_bytes().rsplitn(2, |&b| b == b'/');
    let name = parts.next().unwrap().to_vec();
    let parent = match parts.next() {
        None | Some(b"") => ROOT,
        Some(path) => resolve(socket, path)?,
    };
    Ok(Entry { parent, name })
}

fn cat(socket: &Path, ino: u64) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let mut offset = 0;
    loop {
        let request = Request::Read {
            ino,
            offset,
            size: MAX_IO as u32,
        };
        let Reply::Data(bytes) = call(socket, request)? else {
            return Err(invalid("expected data"));
        };
        out.write_all(&bytes)?;
        if bytes.len() < MAX_IO {
            return Ok(());
        }
        offset += bytes.len() as u64;
    }
}

pub fn run(args: Vec<OsString>) -> io::Result<()> {
    if args.is_empty() || args[0] == "--help" {
        println!("{HELP}");
        return Ok(());
    }
    let [cmd, socket, rest @ ..] = args.as_slice() else {
        return Err(invalid(HELP));
    };
    let cmd = text(cmd)?;
    let socket = Path::new(socket);
    let change = match (cmd, rest) {
        ("primary", [pair, peer]) => return serve(socket, text(pair)?, Some(Path::new(peer))),
        ("replica", [pair]) => return serve(socket, text(pair)?, None),
        ("reclaim", [pair, peer]) => return reclaim(socket, text(pair)?, Path::new(peer)),
        ("mount", [dir]) => return crate::mount::session(socket, Path::new(dir))?.run(),
        ("docker", [dir] | [dir, _]) => {
            let plugin = rest
                .get(1)
                .map_or_else(|| Path::new("/run/docker/plugins/pulsarfs.sock"), Path::new);
            return crate::docker::serve(socket, Path::new(dir), plugin);
        }
        ("sync", []) => return call(socket, Request::Sync).map(|_| ()),
        ("history", []) => {
            let Reply::History {
                seq,
                checkpoint,
                first_digest,
            } = call(socket, Request::History)?
            else {
                return Err(invalid("expected journal history"));
            };
            return writeln!(
                io::stdout(),
                "seq={seq} checkpoint={checkpoint} first_digest={first_digest}"
            );
        }
        ("quota", []) => {
            let Reply::Quota {
                bytes,
                inodes,
                unlinked_bytes,
                unlinked_inodes,
            } = call(socket, Request::Quota)?
            else {
                return Err(invalid("expected quota"));
            };
            return writeln!(
                io::stdout(),
                "bytes={bytes} inodes={inodes} unlinked_bytes={unlinked_bytes} unlinked_inodes={unlinked_inodes}"
            );
        }
        ("compact", []) => return call(socket, Request::Compact(None)).map(|_| ()),
        ("compact", [flag, count]) if flag == "--keep-digests" => {
            let keep = NonZeroU64::new(number(count)?)
                .ok_or_else(|| invalid("--keep-digests requires a positive count"))?;
            return call(socket, Request::Compact(Some(keep))).map(|_| ());
        }
        ("cat", [path]) => return cat(socket, resolve(socket, path.as_bytes())?),
        ("readlink", [path]) => {
            let link = lookup_path(socket, path.as_bytes(), false)?;
            let Reply::Data(target) = call(socket, Request::Readlink(link.ino))? else {
                return Err(invalid("expected link target"));
            };
            let mut out = io::stdout().lock();
            out.write_all(&target)?;
            return out.write_all(b"\n");
        }
        ("stat", [path] | [path, _]) => {
            let attr = lookup_path(socket, path.as_bytes(), false)?;
            return match rest.get(1).map(|s| s.as_bytes()) {
                None => writeln!(io::stdout(), "size={} blocks={}", attr.size, attr.blocks),
                Some(b"ino") => writeln!(io::stdout(), "{}", attr.ino),
                Some(b"links") => writeln!(io::stdout(), "{}", attr.links),
                _ => Err(invalid(HELP)),
            };
        }
        ("seek", [path, offset, whence]) => {
            let whence = match text(whence)? {
                "data" => Seek::Data,
                "hole" => Seek::Hole,
                _ => return Err(invalid(HELP)),
            };
            let request = Request::Seek {
                ino: resolve(socket, path.as_bytes())?,
                offset: number(offset)?,
                whence,
            };
            let Reply::Offset(position) = call(socket, request)? else {
                return Err(invalid("expected offset"));
            };
            return writeln!(io::stdout(), "{position}");
        }
        ("ls", [path]) => {
            let request = Request::List(resolve(socket, path.as_bytes())?);
            let Reply::Entries(entries) = call(socket, request)? else {
                return Err(invalid("expected entries"));
            };
            let mut out = io::stdout().lock();
            for (name, _, _) in entries.into_iter().skip(2) {
                out.write_all(&name)?;
                out.write_all(b"\n")?;
            }
            return Ok(());
        }
        ("mkdir" | "create", [path]) => Change::Create {
            entry: entry(socket, path)?,
            dir: cmd == "mkdir",
            mode: if cmd == "mkdir" { 0o700 } else { 0o600 },
        },
        ("rm" | "rmdir", [path]) => Change::Remove {
            entry: entry(socket, path)?,
            dir: cmd == "rmdir",
        },
        ("append", [path, data]) => Change::Write {
            ino: resolve(socket, path.as_bytes())?,
            offset: None,
            data: data.as_bytes().to_vec(),
        },
        ("write", [path, offset, data]) => Change::Write {
            ino: resolve(socket, path.as_bytes())?,
            offset: Some(number(offset)?),
            data: data.as_bytes().to_vec(),
        },
        ("truncate", [path, size]) => Change::Set {
            ino: resolve(socket, path.as_bytes())?,
            size: Some(number(size)?),
            mode: None,
            mtime: None,
        },
        ("punch", [path, offset, length]) => Change::Punch {
            ino: resolve(socket, path.as_bytes())?,
            offset: number(offset)?,
            length: number(length)?,
        },
        ("ln", [from, to]) => Change::Link {
            ino: lookup_path(socket, from.as_bytes(), false)?.ino,
            entry: entry(socket, to)?,
        },
        ("symlink", [target, to]) => Change::Symlink {
            entry: entry(socket, to)?,
            target: target.as_bytes().to_vec(),
        },
        ("mv", [from, to]) => Change::Rename {
            from: entry(socket, from)?,
            to: entry(socket, to)?,
            no_replace: false,
        },
        _ => return Err(invalid(HELP)),
    };
    call(socket, Request::Change(change))?;
    Ok(())
}
