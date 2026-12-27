//! One operation per private Unix socket connection. The same framing is
//! used locally and over OpenSSH stream forwarding.
use crate::fs::{self, Change, Reply, Request};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const MAX_FRAME: usize = 2 * 1024 * 1024;
// One durable change. The host may first write back unrelated dirty pages,
// which takes several seconds on a slow or shared disk. A stopped process
// closes its socket, so this only delays the detection of a silent network.
pub const PEER_TIMEOUT: u64 = 30;
pub const MAINTENANCE_TIMEOUT: u64 = 120;
// The primary bounds its own wait by the volume size, which clients do not know.
const COMPACT_TIMEOUT: u64 = 24 * 60 * 60;
// Reject older replicas before publishing records they cannot replay.
const MAGIC: &[u8; 4] = b"PF10";

pub fn invalid(reason: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

pub fn encode<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    postcard::to_stdvec(value).map_err(invalid)
}

pub fn decode<T: DeserializeOwned>(data: &[u8]) -> io::Result<T> {
    let (value, rest) = postcard::take_from_bytes(data).map_err(invalid)?;
    if !rest.is_empty() {
        return Err(invalid("trailing bytes"));
    }
    Ok(value)
}

/// Decode the next value of a stream that holds a sequence of values.
pub fn read_value<T: DeserializeOwned>(input: &mut impl Read) -> io::Result<T> {
    let (value, _) = postcard::from_io((input, &mut [])).map_err(invalid)?;
    Ok(value)
}

pub fn send(mut stream: &UnixStream, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FRAME {
        return Err(invalid("frame too large"));
    }
    stream.write_all(MAGIC)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(bytes)
}

pub fn receive(mut stream: &UnixStream) -> io::Result<Vec<u8>> {
    let mut magic = [0; 4];
    stream.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("invalid protocol version"));
    }
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if len > MAX_FRAME {
        return Err(invalid("frame too large"));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn configure(stream: &UnixStream, seconds: u64) -> io::Result<()> {
    let timeout = Some(Duration::from_secs(seconds));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)
}

pub fn call(socket: &Path, request: Request) -> io::Result<Reply> {
    // Transport failures must not look like file errors (e.g. ENOENT for
    // a disconnected socket would tell FUSE the file itself disappeared).
    let exchange = || -> io::Result<fs::Result<Reply>> {
        let stream = UnixStream::connect(socket)?;
        let timeout = match request {
            Request::Compact(_) => COMPACT_TIMEOUT,
            // A lease must cover several attempts, and one worker per mount
            // sends all lock requests. Neither may wait for too long.
            Request::Lease(..)
            | Request::OpenLocks
            | Request::GetLock { .. }
            | Request::Change(Change::SetLock { .. } | Change::CloseLocks(_)) => 15,
            // Other requests queue behind a compaction or a checkpoint transfer.
            _ => MAINTENANCE_TIMEOUT,
        };
        configure(&stream, timeout)?;
        send(&stream, &encode(&request)?)?;
        decode(&receive(&stream)?)
    };
    let result = exchange().map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
    result.map_err(io::Error::from_raw_os_error)
}
