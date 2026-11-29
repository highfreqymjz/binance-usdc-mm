//! Local alert sink. Off by default.
//!
//! Every halt, evidence fault, ingress overload, WAL budget event,
//! reconciliation failure, unfinished emergency exit and service error becomes
//! one JSON line appended to the configured file, and is optionally piped (on
//! stdin) to a configured local command. The command is an argv array run
//! without a shell, with an empty environment except `PATH`, under a timeout.
//! There is no built-in network destination.
//!
//! Nothing here reaches the trading path: emitters only `try_send` into a
//! bounded queue (full => counted drop); file I/O and the command run on a
//! separate thread whose failures are counted, never returned.
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Alerts are appended here, one JSON object per line.
    pub file: PathBuf,
    /// Optional local command, as argv (absolute program path first). Each
    /// alert line is written to its stdin. Not run through a shell.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// A command still running after this is killed and counted as failed.
    #[serde(default = "d_timeout")]
    pub command_timeout_ms: u64,
    /// Alerts waiting for the writer; beyond it they are dropped and counted.
    #[serde(default = "d_queue")]
    pub queue_capacity: usize,
    /// Byte limit per file. The sink retains the active file and one previous file.
    #[serde(default = "d_file_bytes")]
    pub maximum_file_bytes: u64,
}
fn d_file_bytes() -> u64 {
    32 << 20
}
fn d_timeout() -> u64 {
    5_000
}
fn d_queue() -> usize {
    1_024
}
/// Longest command timeout: the writer runs one command at a time.
pub const MAXIMUM_COMMAND_TIMEOUT_MS: u64 = 60_000;
impl Config {
    pub(crate) fn previous_file(&self) -> PathBuf {
        let mut file = self.file.as_os_str().to_os_string();
        file.push(".previous");
        file.into()
    }

    pub fn validate(&self) -> crate::Result<()> {
        if self.file.file_name().is_none() || self.queue_capacity == 0 || self.maximum_file_bytes < 1024 {
            return Err("invalid alert file, queue or file byte limit".into());
        }
        if self.command_timeout_ms == 0 || self.command_timeout_ms > MAXIMUM_COMMAND_TIMEOUT_MS {
            return Err(format!(
                "alert command_timeout_ms must be within 1..={MAXIMUM_COMMAND_TIMEOUT_MS}"
            ));
        }
        if let Some(argv) = &self.command {
            let Some(program) = argv.first() else {
                return Err("alert command needs a program".into());
            };
            if !Path::new(program).is_absolute() {
                return Err("alert command program must be an absolute path".into());
            }
            if argv.iter().any(|a| a.is_empty() || a.contains('\0')) {
                return Err("alert command arguments must be non-empty, without NUL".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A core halt (Trip) latched.
    Halt,
    /// An evidence fault.
    Fault,
    /// Public or private ingress overload.
    Overload,
    /// Core or evidence WAL at its budget watermark or reserve.
    WalBudget,
    /// A reconciliation report with issues.
    Reconciliation,
    /// The emergency exit before a fatal stop did not finish.
    StopExit,
    /// The service stopped with an error.
    ServiceError,
    /// Configured runlog incident diagnostics are incomplete.
    IncidentDiagnostics,
    /// A resume found that the previous run did not stop cleanly.
    UncleanRestart,
    /// The monotonic and wall clocks diverged (host sleep, suspension):
    /// every feed was dropped and resubscribed.
    ClockJump,
    /// An operator released a persisted rate-limit cooldown offline.
    CooldownCleared,
    /// The bound fee schedule expired while the service ran: new quotes are
    /// held and resting ones withdrawn until a restart.
    FeeScheduleExpired,
}

/// Alert severity: how urgently the operator must act.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Service cannot safely add risk; operator must respond immediately.
    Critical,
    /// Protection or model is degraded; operator should respond soon.
    High,
    /// Degraded but not immediately dangerous; operator should plan a fix.
    Warning,
    /// Informational; no operator action required.
    Info,
}
impl Severity {
    /// Default severity for a `Kind`, when the caller does not override it.
    pub fn default_for(kind: Kind) -> Self {
        match kind {
            Kind::Halt | Kind::StopExit | Kind::UncleanRestart | Kind::ServiceError => {
                Self::Critical
            }
            Kind::Fault | Kind::Overload | Kind::WalBudget | Kind::ClockJump => Self::High,
            Kind::Reconciliation | Kind::CooldownCleared | Kind::FeeScheduleExpired
            | Kind::IncidentDiagnostics => {
                Self::Warning
            }
        }
    }
}

/// One alert line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub seq: u64,
    pub wall_ms: u64,
    pub kind: Kind,
    /// Alert severity: how urgently the operator must act.
    pub severity: Severity,
    /// Halt reason, fault text or error, redacted.
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal_seq: Option<u64>,
    /// Present on halts already latched when the service started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub initial: bool,
    pub venue: String,
    pub symbol: String,
    pub pid: u32,
}

struct Shared {
    seq: AtomicU64,
    dropped: AtomicU64,
    venue: String,
    symbol: String,
}
enum Message {
    Alert(Box<Alert>),
    Close,
}

/// Cheap cloneable emitter. A disabled sink ignores everything.
#[derive(Clone, Default)]
pub struct Alerts {
    inner: Option<(SyncSender<Message>, Arc<Shared>)>,
}
fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
impl Alerts {
    pub fn disabled() -> Self {
        Self::default()
    }
    pub fn enabled(&self) -> bool {
        self.inner.is_some()
    }
    pub fn dropped(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |(_, s)| s.dropped.load(Ordering::Relaxed))
    }
    /// Never blocks and never fails; a full queue counts a drop.
    pub fn emit(&self, kind: Kind, reason: &str, wal_seq: Option<u64>) {
        self.send(kind, Severity::default_for(kind), reason, wal_seq, false);
    }
    fn send(
        &self,
        kind: Kind,
        severity: Severity,
        reason: &str,
        wal_seq: Option<u64>,
        initial: bool,
    ) {
        let Some((tx, shared)) = &self.inner else {
            return;
        };
        let alert = Alert {
            seq: shared.seq.fetch_add(1, Ordering::Relaxed),
            wall_ms: wall_ms(),
            kind,
            severity,
            reason: crate::runlog::redact(reason),
            wal_seq,
            initial,
            venue: shared.venue.clone(),
            symbol: shared.symbol.clone(),
            pid: std::process::id(),
        };
        if tx.try_send(Message::Alert(Box::new(alert))).is_err() {
            shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// An evidence fault; overload and WAL reserve faults get their own kind.
    pub fn fault(&self, reason: &str) {
        let kind = if reason.contains("overload") {
            Kind::Overload
        } else if reason.contains(crate::daemon::PUBLIC_WAL_RESERVE) {
            Kind::WalBudget
        } else {
            Kind::Fault
        };
        self.emit(kind, reason, None);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub written: u64,
    pub write_errors: u64,
    pub commands: u64,
    pub command_failures: u64,
}
/// Owns the writer thread. `finish` waits a bounded time for queued alerts.
pub struct Guard {
    tx: SyncSender<Message>,
    done: mpsc::Receiver<Stats>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Guard {
    /// Closes the sink after queued alerts; a stuck command or disk cannot
    /// hold up process exit beyond `wait` (the writer is then detached).
    pub fn finish(mut self, wait: Duration) -> Option<Stats> {
        let deadline = Instant::now() + wait;
        loop {
            match self.tx.try_send(Message::Close) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => break,
                Err(TrySendError::Full(_)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Full(_)) => return None,
            }
        }
        let stats = self
            .done
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok();
        if stats.is_some()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
        stats
    }
}

/// Opens the alert file and starts the writer. An alert file configured but
/// not writable at start is a configuration error: the caller refuses to
/// start rather than run without the alerts it was asked for.
pub fn start(config: &Config, venue: &str, symbol: &str) -> crate::Result<(Alerts, Guard)> {
    config.validate()?;
    open_append(&config.file)
        .and_then(|file| file.sync_all())
        .and_then(|()| sync_parent(&config.file))
        .map_err(|e| format!("alert file: {e}"))?;
    let (tx, rx) = mpsc::sync_channel(config.queue_capacity);
    let shared = Arc::new(Shared {
        seq: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
        venue: venue.to_owned(),
        symbol: symbol.to_owned(),
    });
    let (done_tx, done) = mpsc::sync_channel(1);
    let mut writer = Writer {
        config: config.clone(),
        stats: Stats::default(),
    };
    let thread = std::thread::Builder::new()
        .name("alerts".into())
        .spawn(move || {
            writer.run(rx);
            let _ = done_tx.send(writer.stats.clone());
        })
        .map_err(|e| e.to_string())?;
    Ok((
        Alerts {
            inner: Some((tx.clone(), shared)),
        },
        Guard {
            tx,
            done,
            thread: Some(thread),
        },
    ))
}

fn open_append(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(std::io::Error::other("alert path must be a regular file with one link"));
    }
    Ok(file)
}

fn sync_parent(path: &Path) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    std::fs::File::open(parent.unwrap_or_else(|| Path::new(".")))?.sync_all()
}

struct Writer {
    config: Config,
    stats: Stats,
}
impl Writer {
    fn append(&self, line: &[u8]) -> std::io::Result<()> {
        let active = &self.config.file;
        let limit = self.config.maximum_file_bytes;
        let line_bytes = line.len() as u64;
        if line_bytes > limit {
            return Err(std::io::Error::other("alert exceeds the file byte limit"));
        }
        let mut file = open_append(active)?;
        let rotate = file.metadata()?.len() > limit - line_bytes;
        if rotate {
            file.sync_all()?;
            drop(file);
            std::fs::rename(active, self.config.previous_file())?;
            file = open_append(active)?;
        }
        file.write_all(line)?;
        file.sync_data()?;
        if rotate {
            sync_parent(active)?;
        }
        Ok(())
    }

    fn run(&mut self, rx: mpsc::Receiver<Message>) {
        while let Ok(Message::Alert(alert)) = rx.recv() {
            let Ok(mut line) = serde_json::to_vec(&*alert) else {
                self.stats.write_errors += 1;
                continue;
            };
            line.push(b'\n');
            match self.append(&line) {
                Ok(()) => self.stats.written += 1,
                Err(_) => self.stats.write_errors += 1,
            }
            if let Some(argv) = &self.config.command {
                self.stats.commands += 1;
                let timeout = Duration::from_millis(self.config.command_timeout_ms);
                if run_command(argv, &line, timeout).is_err() {
                    self.stats.command_failures += 1;
                }
            }
        }
    }
}

/// Runs `argv` without a shell, with only `PATH` in its environment (the
/// service's environment may hold API credentials), `input` on stdin and no
/// output kept. Killed after `timeout`.
pub fn run_command(argv: &[String], input: &[u8], timeout: Duration) -> crate::Result<()> {
    use std::process::{Command, Stdio};
    let program = argv.first().ok_or("empty alert command")?;
    let mut child = Command::new(program)
        .args(&argv[1..])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("alert command: {e}"))?;
    // A line is far below a pipe buffer: this write cannot wait on the child.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("alert command exited with {status}")),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("alert command timed out".into());
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("alert command: {e}"));
            }
        }
    }
}

/// Diffs committed engine state into alerts: newly latched halts (with the
/// WAL budget and overload halts as their own kinds) and reconciliation
/// reports with issues.
#[derive(Default)]
pub struct Watch {
    started: bool,
    sequence: u64,
    halted: std::collections::BTreeSet<String>,
    recovery: Option<(u64, usize)>,
    /// Halts left by a clean stop: not alerted when found at startup.
    expected: std::collections::BTreeSet<String>,
}
impl Watch {
    /// `halt`, latched at startup, is the expected remainder of a clean stop
    /// (cleared later by reconciliation): no initial alert for it.
    pub fn expect_initial(&mut self, halt: &str) {
        self.expected.insert(halt.to_owned());
    }
    pub fn observe(&mut self, alerts: &Alerts, engine: &mm_core::engine::Engine) {
        let state = engine.state();
        if !alerts.enabled() || (self.started && state.sequence == self.sequence) {
            return;
        }
        let initial = !self.started;
        self.started = true;
        self.sequence = state.sequence;
        for halt in state.halted.difference(&self.halted) {
            if initial && self.expected.contains(halt) {
                continue;
            }
            let kind = if halt == mm_core::engine::WAL_BUDGET_HALT {
                Kind::WalBudget
            } else if halt == crate::daemon::PUBLIC_OVERLOAD_HALT {
                Kind::Overload
            } else {
                Kind::Halt
            };
            alerts.send(
                kind,
                Severity::default_for(kind),
                halt,
                Some(engine.wal_sequence()),
                initial,
            );
        }
        self.halted = state.halted.clone();
        let recovery = state
            .recovery
            .as_ref()
            .map(|r| (r.completed_ns, r.issues.len()));
        if recovery != self.recovery {
            if let Some(r) = &state.recovery
                && !r.issues.is_empty()
            {
                alerts.send(
                    Kind::Reconciliation,
                    Severity::default_for(Kind::Reconciliation),
                    &format!("{} issues: {}", r.issues.len(), r.issues.join(", ")),
                    Some(engine.wal_sequence()),
                    initial,
                );
            }
            self.recovery = recovery;
        }
    }
}
