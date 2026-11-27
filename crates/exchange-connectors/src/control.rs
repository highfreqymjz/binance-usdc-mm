//! Local owner-only control ingress. Typed evidence/decisions still pass the
//! same core transaction, risk and WAL checks as all other inputs.
use crate::Result;
use mm_core::engine::{Engine, Event};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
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
    Status,
    Event(Box<Event>),
}
pub struct Server {
    listener: UnixListener,
    path: PathBuf,
    maximum_bytes: usize,
}
impl Server {
    pub fn bind(path: &Path, maximum_bytes: usize) -> Result<Self> {
        if maximum_bytes == 0 {
            return Err("zero control byte bound".into());
        }
        // Existing sockets are never unlinked: they may belong to an active owner.
        let listener = UnixListener::bind(path).map_err(|e| e.to_string())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok(Self {
            listener,
            path: path.to_owned(),
            maximum_bytes,
        })
    }
    pub fn poll(&self, engine: &mut Engine, now_ns: u64, before_mutation: impl FnOnce()) -> Result<()> {
        let (mut stream, _) = match self.listener.accept() {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_millis(10)))
            .map_err(|e| e.to_string())?;
        let response = (|| -> Result<serde_json::Value> {
            let mut bytes = Vec::new();
            // One newline-terminated request per connection; bound time and bytes.
            let started = std::time::Instant::now();
            let mut b = [0u8; 1];
            while bytes.len() <= self.maximum_bytes {
                if started.elapsed() > Duration::from_millis(100) {
                    return Err("control total input deadline exceeded".into());
                }
                match stream.read(&mut b) {
                    Ok(0) => break,
                    Ok(_) => {
                        if b[0] == b'\n' {
                            break;
                        }
                        bytes.push(b[0]);
                    }
                    Err(_) => return Err("control input incomplete or timed out".into()),
                }
            }
            if bytes.len() > self.maximum_bytes {
                return Err("control input exceeds byte bound".into());
            }
            let request: Request =
                serde_json::from_slice(&bytes).map_err(|_| "invalid control request")?;
            match request {
                Request::Status => {}
                Request::Event(event) => {
                    if !matches!(&*event, Event::Trip { .. } | Event::TripReduce { .. }) {
                        return Err("production control permits status and trip requests only".into());
                    }
                    before_mutation();
                    engine.apply(*event)?;
                }
            }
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
        let _ = stream.write_all(&bytes);
        Ok(())
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
pub fn request(path: &Path, value: &Request, maximum_bytes: usize) -> Result<serde_json::Value> {
    let mut stream = UnixStream::connect(path).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() > maximum_bytes {
        return Err("control request exceeds byte bound".into());
    }
    bytes.push(b'\n');
    stream.write_all(&bytes).map_err(|e| e.to_string())?;
    let mut reply = Vec::new();
    let mut reader = std::io::BufReader::new(stream);
    use std::io::BufRead;
    std::io::Read::take(&mut reader, maximum_bytes as u64 + 1)
        .read_until(b'\n', &mut reply)
        .map_err(|e| e.to_string())?;
    if reply.len() > maximum_bytes {
        return Err("control response exceeds byte bound".into());
    }
    serde_json::from_slice(&reply).map_err(|_| "invalid control response".into())
}
