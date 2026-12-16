//! Independent read-only status ingress.
//!
//! `StatusServer` binds a Unix Socket (`<instance>/status.sock`, mode `0o600`)
//! and answers `GetStatus` requests with the latest published core status
//! snapshot. It never touches `Engine`, never accepts control commands
//! (`Frame`/`Event`/`OrderEvidence`/`Trip`), and cannot send an order.
//!
//! The snapshot is published by the service main loop into a shared
//! `Shared` slot as an `Arc`; this server and the `status.json` writer only
//! take the most recent immutable copy. The event thread holds the slot's
//! lock only to swap a pointer: encoding and file writes run on their own
//! threads, never on the single writer. If no snapshot has been published yet, it reports
//! `snapshot_not_ready` instead of fabricating a healthy state.
//!
//! Socket path convention: `<instance_dir>/status.sock`.

use crate::Result;
use mm_core::{
    Result as CoreResult,
    status::Status,
};
use serde::Serialize;
use std::{
    io::{Read, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
/// The slot the service main loop publishes into.
pub type Shared = Arc<Mutex<Option<Arc<PublishedSnapshot>>>>;
/// One publishable core status snapshot, immutable once written.
#[derive(Debug, Clone)]
pub struct PublishedSnapshot {
    pub published_ns: u64,
    published_at: Instant,
    status: CoreResult<Status>,
    runtime: RuntimeStatus,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RuntimeStatus {
    pub invocation_id: Option<String>,
    pub emergency_only: bool,
    pub watchdog_check: Option<(u64,bool)>,
    pub request_waits: Vec<serde_json::Value>,
    pub ingress_records: u64,
    pub retained_wal_bytes: u64,
    pub shed_records: u64,
    pub runlog_dropped_records: u64,
    pub runlog_truncated_diagnostics: u64,
    pub runlog_persistence_errors: u64,
    pub last_ingress_lag_ns: Option<u64>,
    pub maximum_ingress_lag_ns: u64,
    pub decisions: u64,
    pub decisions_chosen: u64,
    pub decisions_unknown: u64,
    pub blocked_reviews: u64,
    pub decision_refusals: u64,
    pub trading_sends: crate::rest::TradingSendCounts,
    /// Why there is no ordinary command connection (ws-fapi), if there is
    /// none: ordinary commands are not admitted, protection runs on REST.
    pub command_connection_unavailable: Option<String>,
    pub economic_candidates: u64,
    /// Public events dropped as redeliveries by native sequence, per stream.
    pub public_redeliveries: std::collections::BTreeMap<mm_core::input::PublicStream, crate::market::Redeliveries>,
    /// Quote coverage, gap attribution, latency segments, resources and
    /// booked economics of the current window and of the run (#408).
    /// Rebuilt at most once per the log publication interval.
    pub operating: Arc<crate::operating_metrics::OperatingStatus>,
}

/// A read-only status server. `snapshot` is the shared publish unit owned by
/// the service main loop; this server never writes it.
pub struct StatusServer {
    listener: UnixListener,
    path: PathBuf,
    snapshot: Shared,
    timeout: Duration,
    poll_interval: Duration,
}
impl StatusServer {
    /// Bind `path` (unlinking any stale file first), set `0o600` permissions,
    /// and make the socket nonblocking.
    pub fn bind(path: &Path, snapshot: Shared, timeout: Duration, poll_interval: Duration) -> Result<Self> {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        let listener = UnixListener::bind(path).map_err(|e| format!("status socket bind: {e}"))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("status socket permissions: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("status socket nonblock: {e}"))?;
        Ok(Self {
            listener,
            path: path.to_owned(),
            snapshot,
            timeout,
            poll_interval,
        })
    }
    /// Accept one connection, read a single newline-terminated request,
    /// respond with the latest snapshot (or `snapshot_not_ready`), then close.
    /// Returns `true` when a request was served, `false` when no connection
    /// was waiting.
    pub fn poll_once(&self) -> Result<bool> {
        let (mut stream, _) = match self.listener.accept() {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(e.to_string()),
        };
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|e| e.to_string())?;
        let mut bytes = [0; STATUS_REQUEST.len()];
        stream.read_exact(&mut bytes).map_err(|e| format!("status input: {e}"))?;
        if &bytes != STATUS_REQUEST {
            return Err("invalid status request".into());
        }
        let response = self.handle();
        let mut out = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
        out.push(b'\n');
        let _ = stream.write_all(&out);
        Ok(true)
    }
    /// Only `GetStatus` is permitted. There is no control command type.
    fn handle(&self) -> serde_json::Value {
        // Only the pointer is copied under the lock.
        let snapshot = self.snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        match snapshot {
            Some(s) => {
                let stale_ms = u64::try_from(s.published_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX);
                let mut status = match &s.status {
                    Ok(status) => status.clone(),
                    Err(reason) => return unavailable(s.published_ns, reason),
                };
                status.stale_ms = Some(stale_ms);
                serde_json::json!({
                    "ok": true,
                    "published_ns": s.published_ns,
                    "stale_ms": stale_ms,
                    "status": status,
                    "runtime": s.runtime,
                })
            }
            None => serde_json::json!({
                "ok": false,
                "error": "snapshot_not_ready",
                "stale": true,
            }),
        }
    }
}
impl Drop for StatusServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
/// The client and server share the only legal wire frame.
const STATUS_REQUEST: &[u8] = b"{\"kind\":\"get_status\"}\n";
pub fn read(socket: &Path, maximum: usize, timeout: Duration) -> Result<serde_json::Value> {
    let mut envelope = crate::control::exchange(socket, STATUS_REQUEST, maximum, timeout)?;
    match envelope["ok"].as_bool() {
        Some(true) if envelope["status"].is_object() => Ok(envelope["status"].take()),
        Some(false) => {
            let reason = envelope["error"].as_str().ok_or("missing status error")?;
            let stale = envelope["stale"].as_bool().ok_or("missing status freshness")?;
            Err(format!("status not available (stale={stale}): {reason}"))
        }
        _ => Err("invalid status response envelope".into()),
    }
}

fn unavailable(now_ns: u64, reason: &str) -> serde_json::Value {
    serde_json::json!({"ok": false, "stale": true, "published_ns": now_ns, "error": reason})
}

/// Replace the prior snapshot even on failure. No last-known or synthetic ledger.
pub(crate) fn publish(snapshot: &Shared, now_ns: u64, runtime: RuntimeStatus, status: CoreResult<Status>) {
    let published = Arc::new(PublishedSnapshot {
        published_ns: now_ns,
        published_at: Instant::now(),
        status,
        runtime,
    });
    let _previous = snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace(published);
}
/// Spawn the thread that writes `status.json` from the latest published
/// snapshot, at most once per the log publication interval and only when a newer one was
/// published. The pretty JSON encoding (about 200 KB) and the temporary
/// file and rename ran on the event thread before; here a failure or a slow
/// disk delays only this diagnostic file. The file holds the core status as
/// before (`stale_ms` absent) and the published `runtime`.
pub(crate) fn spawn_file_writer(
    snapshot: Shared,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    interval: Duration,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().name("status-file".into()).spawn(move || {
        crate::model_lifecycle::lower_priority();
        let mut written: Option<u64> = None;
        while !stop.load(Ordering::Relaxed) {
            let latest = snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            if let Some(latest) = latest
                && written != Some(latest.published_ns)
            {
                let _unit = crate::model_lifecycle::background::Unit::begin(
                    crate::model_lifecycle::background::Kind::StatusFile,
                );
                match write_status_file(&path, &latest) {
                    Ok(()) => written = Some(latest.published_ns),
                    Err(reason) => eprintln!("status file publication failed: {reason}"),
                }
            }
            thread::sleep(interval);
        }
    })
}
/// `status.json` through a temporary file and a rename, so a reader never
/// sees half of it. Diagnostic only. The core status fields as before, and
/// the service's own counters and operating measurements under `runtime`.
fn write_status_file(path: &Path, latest: &PublishedSnapshot) -> Result<()> {
    let mut document = match &latest.status {
        Ok(status) => serde_json::to_value(status).map_err(|e| e.to_string())?,
        Err(reason) => unavailable(latest.published_ns, reason),
    };
    let fields = document.as_object_mut().ok_or("invalid status document")?;
    fields.insert("runtime".into(), serde_json::to_value(&latest.runtime).map_err(|e| e.to_string())?);
    let bytes = serde_json::to_vec_pretty(&document).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.new");
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}
/// Spawn a background thread that repeatedly calls `poll_once` on the server,
/// so the service main loop never blocks on a status reader.
pub fn spawn_worker(
    server: StatusServer,
    stop: Arc<AtomicBool>,
) -> std::io::Result<thread::JoinHandle<std::result::Result<(), String>>> {
    thread::Builder::new().name("status-server".into()).spawn(
        move || -> std::result::Result<(), String> {
            crate::model_lifecycle::placement::leave_event_core();
            while !stop.load(Ordering::Relaxed) {
                if let Err(reason) = server.poll_once() {
                    eprintln!("status socket: {reason}");
                }
                thread::sleep(server.poll_interval);
            }
            Ok(())
        },
    )
}
