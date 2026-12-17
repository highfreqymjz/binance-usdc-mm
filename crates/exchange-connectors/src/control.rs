//! Local owner-only control ingress. Typed evidence/decisions still pass the
//! same core transaction, risk and WAL checks as all other inputs.
use crate::Result;
use mm_core::engine::{Engine, Event};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Request {
    Event(Box<Event>),
}
pub struct Server {
    listener: UnixListener,
    path: PathBuf,
    maximum_bytes: usize,
    timeout: Duration,
}
impl Server {
    pub fn bind(path: &Path, maximum_bytes: usize, timeout: Duration) -> Result<Self> {
        if maximum_bytes == 0 {
            return Err("zero control byte bound".into());
        }
        // A socket with a listener belongs to an active owner and is never
        // unlinked. A process killed by a signal leaves its socket file
        // behind with nobody listening: a connection to it is refused, and
        // only then is the file removed (Tokyo 2026-12-17 02:32 UTC: the
        // Trader could not start after the 01:47 SIGSEGV).
        let listener = match UnixListener::bind(path) {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                match std::os::unix::net::UnixStream::connect(path) {
                    Err(probe) if probe.kind() == std::io::ErrorKind::ConnectionRefused => {
                        std::fs::remove_file(path).map_err(|e| format!("stale control socket: {e}"))?;
                        UnixListener::bind(path).map_err(|e| format!("control socket bind: {e}"))?
                    }
                    Ok(_) => return Err("control socket has an active owner".into()),
                    Err(probe) => return Err(format!("control socket bind: {e}; probe: {probe}")),
                }
            }
            other => other.map_err(|e| format!("control socket bind: {e}"))?,
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok(Self {
            listener,
            path: path.to_owned(),
            maximum_bytes,
            timeout,
        })
    }
    pub fn poll(&self, engine: &mut Engine, now_ns: u64, before_mutation: impl FnOnce()) -> Result<()> {
        let (mut stream, _) = match self.listener.accept() {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        let response = (|| -> Result<serde_json::Value> {
            let bytes = read_frame(&stream, self.maximum_bytes, self.timeout)?;
            let Request::Event(event) =
                serde_json::from_slice(&bytes).map_err(|_| "invalid control request")?;
            if !matches!(&*event, Event::Trip { .. } | Event::TripReduce { .. }) {
                return Err("production control permits trip requests only".into());
            }
            before_mutation();
            engine.apply(*event)?;
            let now = now_ns.max(engine.state().clock_ns);
            serde_json::to_value(mm_core::status::snapshot(engine.state(), now)?)
                .map_err(|e| e.to_string())
        })();
        let value = match response {
            Ok(v) => serde_json::json!({"ok":true,"result":v}),
            Err(e) => serde_json::json!({"ok":false,"error":e}),
        };
        let mut bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        // A disconnected local client cannot invalidate successfully committed facts.
        if stream.set_write_timeout(Some(self.timeout)).is_ok() {
            let _ = stream.write_all(&bytes);
        }
        Ok(())
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Bound the complete frame, including clients that trickle in partial input.
fn read_frame(stream: &UnixStream, maximum: usize, timeout: Duration) -> Result<Vec<u8>> {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(stream);
    let start = std::time::Instant::now();
    let mut bytes = Vec::new();
    loop {
        let left = timeout.checked_sub(start.elapsed()).filter(|v| !v.is_zero())
            .ok_or("local socket frame deadline exceeded")?;
        stream.set_read_timeout(Some(left)).map_err(|e| e.to_string())?;
        let chunk = reader.fill_buf().map_err(|e| e.to_string())?;
        if chunk.is_empty() { return Err("unterminated local socket frame".into()); }
        let end = chunk.iter().position(|b| *b == b'\n');
        let count = end.unwrap_or(chunk.len());
        if count > maximum - bytes.len() { return Err("local socket frame exceeds byte bound".into()); }
        bytes.extend_from_slice(&chunk[..count]);
        if end.is_some() { return Ok(bytes); }
        reader.consume(count);
    }
}

pub fn request(path: &Path, value: &Request, maximum: usize, timeout: Duration) -> Result<serde_json::Value> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() > maximum { return Err("control request exceeds byte bound".into()); }
    bytes.push(b'\n');
    exchange(path, &bytes, maximum, timeout)
}

pub(crate) fn exchange(path: &Path, frame: &[u8], maximum: usize, timeout: Duration) -> Result<serde_json::Value> {
    let mut stream = UnixStream::connect(path).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    stream.write_all(frame).map_err(|e| e.to_string())?;
    let reply = read_frame(&stream, maximum, timeout)?;
    serde_json::from_slice(&reply).map_err(|e| format!("invalid local socket response: {e}"))
}
