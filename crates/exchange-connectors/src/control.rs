//! Local owner-only control ingress. Typed evidence/decisions still pass the
//! same core transaction, risk and WAL checks as all other inputs.
use crate::{Result, session::Session};
use mm_core::{
    engine::{Engine, Event},
    input::Frame,
};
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
    Frame(Box<Frame>),
    Event(Box<Event>),
    OrderEvidence {
        command_id: u64,
        raw: String,
        query_started_ns: u64,
    },
    /// Switch the running model to the release in `path` (its sha256 must
    /// match): kernel refilter and atomic activation (`Session::replace_model`).
    ReplaceModel {
        path: PathBuf,
        sha256: String,
    },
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
    pub fn poll(&self, engine: &mut Engine, session: &mut Session, now_ns: u64, before_mutation: impl FnOnce()) -> Result<()> {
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
            // Production control is operational, never a source of fabricated
            // market/account health, budget counters, reconciliation or plans.
            if !match &request {
                Request::Status | Request::ReplaceModel { .. } => true,
                Request::Event(event) => {
                    matches!(&**event, Event::Trip { .. } | Event::TripReduce { .. })
                }
                _ => false,
            } {
                return Err(
                    "production control permits status, trip and model replacement only".into(),
                );
            }
            if !matches!(request, Request::Status) {
                before_mutation();
            }
            apply(request, engine, session, now_ns)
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
pub fn apply(
    request: Request,
    engine: &mut Engine,
    session: &mut Session,
    now_ns: u64,
) -> Result<serde_json::Value> {
    match request {
        Request::Status => {}
        Request::ReplaceModel { path, sha256 } => {
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if bytes.len() as u64 > crate::daemon::MAXIMUM_RELEASE_FILE_BYTES
                || crate::hash(&bytes) != sha256
            {
                return Err("model release file too large or sha256 mismatch".into());
            }
            let release: mm_core::contracts::ModelRelease =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            session.replace_model(engine, release, now_ns)?;
        }
        Request::Frame(frame) => {
            let id = engine
                .state()
                .commands
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("command id overflow")?;
            engine.process(*frame, id)?;
        }
        Request::Event(event) => {
            // Admission, transport confirmations and initialization are owned by
            // the service, never supplied by a control client.
            if !matches!(
                &*event,
                Event::InstallContinuous { .. }
                    | Event::ObservedPrior { .. }
                    | Event::ReplaceObservedModel { .. }
                    | Event::Health(_)
                    | Event::Reconciliation(_)
                    | Event::RequestCounters { .. }
                    | Event::Prepare { .. }
                    | Event::Trip { .. }
                    | Event::TripReduce { .. }
                    | Event::ClearTrip { .. }
                    | Event::ContractChanged { .. }
                    | Event::RequestPolicyChanged { .. }
            ) {
                return Err("control event is not an evidence/model/plan input".into());
            }
            engine.apply(*event)?;
        }
        Request::OrderEvidence {
            command_id,
            raw,
            query_started_ns,
        } => session.confirm_order(engine, command_id, raw.as_bytes(), query_started_ns, now_ns)?,
    }
    let now = now_ns.max(engine.state().clock_ns);
    serde_json::to_value(mm_core::status::snapshot(engine.state(), now)?).map_err(|e| e.to_string())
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
