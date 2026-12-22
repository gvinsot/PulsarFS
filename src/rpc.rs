//! One operation per private Unix socket connection. The same framing is
//! used locally and over OpenSSH stream forwarding.
use crate::fs::{self, Reply, Request};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const MAX_FRAME: usize = 2 * 1024 * 1024;
pub const MAINTENANCE_TIMEOUT: u64 = 120;
// Attribute replies now include allocated sectors. Reject mixed versions
// before executing a mutation whose reply the caller cannot decode.
const MAGIC: &[u8; 4] = b"PFS2";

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
            Request::Compact | Request::Sync => MAINTENANCE_TIMEOUT,
            _ => 15,
        };
        configure(&stream, timeout)?;
        send(&stream, &encode(&request)?)?;
        decode(&receive(&stream)?)
    };
    let result = exchange().map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
    result.map_err(io::Error::from_raw_os_error)
}
