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
    pub fn validate(&self) -> crate::Result<()> {
        if self.file.as_os_str().is_empty() || self.queue_capacity == 0 {
            return Err("invalid alert file or queue".into());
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
            Kind::Reconciliation | Kind::CooldownCleared | Kind::FeeScheduleExpired => {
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
    let file = open_append(&config.file).map_err(|e| format!("alert file: {e}"))?;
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
        file,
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
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

struct Writer {
    config: Config,
    file: std::fs::File,
    stats: Stats,
}
impl Writer {
    fn run(&mut self, rx: mpsc::Receiver<Message>) {
        while let Ok(Message::Alert(alert)) = rx.recv() {
            let Ok(mut line) = serde_json::to_vec(&*alert) else {
                self.stats.write_errors += 1;
                continue;
            };
            line.push(b'\n');
            // One write per line on an O_APPEND file: lines never interleave.
            match self
                .file
                .write_all(&line)
                .and_then(|()| self.file.sync_data())
            {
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
    pub fn observe(&mut self, alerts: &Alerts, state: &mm_core::engine::State) {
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
                Some(state.sequence),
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
                    Some(state.sequence),
                    initial,
                );
            }
            self.recovery = recovery;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path) -> Config {
        Config {
            file: dir.join("alerts.jsonl"),
            command: None,
            command_timeout_ms: 2_000,
            queue_capacity: 16,
        }
    }
    fn lines(path: &Path) -> Vec<Alert> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn each_alert_is_one_redacted_json_line() {
        let t = tempfile::tempdir().unwrap();
        let config = config(t.path());
        let (alerts, guard) = start(&config, "binance", "BTCUSDC").unwrap();
        alerts.emit(Kind::Halt, "public_ingress_overload", Some(7));
        alerts.fault("private ingress overload: evidence lost");
        alerts.fault("signature=abcdef0123456789abcdef rejected");
        let stats = guard.finish(Duration::from_secs(5)).unwrap();
        assert_eq!((stats.written, stats.write_errors), (3, 0));
        let got = lines(&config.file);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].kind, Kind::Halt);
        assert_eq!(got[0].wal_seq, Some(7));
        assert_eq!(
            (got[0].venue.as_str(), got[0].symbol.as_str()),
            ("binance", "BTCUSDC")
        );
        assert_eq!(got[1].kind, Kind::Overload);
        assert_eq!(got[2].kind, Kind::Fault);
        assert!(
            !got[2].reason.contains("abcdef0123456789"),
            "{}",
            got[2].reason
        );
        assert_eq!(got.iter().map(|a| a.seq).collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[test]
    fn the_command_gets_the_line_on_stdin_without_a_shell_or_the_environment() {
        let t = tempfile::tempdir().unwrap();
        let mut config = config(t.path());
        let copy = t.path().join("copy.jsonl");
        // tee writes stdin to its argument: argv, no shell.
        config.command = Some(vec!["/usr/bin/tee".into(), copy.to_str().unwrap().into()]);
        let (alerts, guard) = start(&config, "binance", "BTCUSDC").unwrap();
        alerts.emit(Kind::WalBudget, "wal_budget", None);
        let stats = guard.finish(Duration::from_secs(5)).unwrap();
        assert_eq!((stats.commands, stats.command_failures), (1, 0));
        assert_eq!(lines(&copy), lines(&config.file));
        // Only PATH reaches the command.
        let env = t.path().join("env.txt");
        run_command(
            &[
                "/bin/sh".into(),
                "-c".into(),
                format!("env > {}", env.display()),
            ],
            b"",
            Duration::from_secs(5),
        )
        .unwrap();
        let env = std::fs::read_to_string(env).unwrap();
        let names: Vec<&str> = env.lines().filter_map(|l| l.split('=').next()).collect();
        assert!(
            names
                .iter()
                .all(|n| ["PATH", "PWD", "SHLVL", "_", "OLDPWD"].contains(n)),
            "{names:?}"
        );
    }

    /// A slow, failing or missing command never blocks the emitter, the
    /// file line is still written, and the timeout bounds the wait.
    #[test]
    fn a_slow_or_failing_command_does_not_hold_up_the_service() {
        let t = tempfile::tempdir().unwrap();
        let mut config = config(t.path());
        config.command = Some(vec!["/bin/sleep".into(), "30".into()]);
        config.command_timeout_ms = 200;
        let (alerts, guard) = start(&config, "binance", "BTCUSDC").unwrap();
        let started = Instant::now();
        for _ in 0..3 {
            alerts.emit(Kind::Halt, "operator", None);
        }
        assert!(started.elapsed() < Duration::from_millis(50));
        let stats = guard.finish(Duration::from_secs(5)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(
            (stats.written, stats.commands, stats.command_failures),
            (3, 3, 3)
        );
        for argv in [
            vec!["/usr/bin/false".to_string()],
            vec!["/nonexistent/alert-command".to_string()],
        ] {
            assert!(run_command(&argv, b"x", Duration::from_secs(5)).is_err());
        }
        assert_eq!(lines(&config.file).len(), 3);
    }

    #[test]
    fn a_full_queue_drops_and_counts() {
        let t = tempfile::tempdir().unwrap();
        let mut config = config(t.path());
        config.command = Some(vec!["/bin/sleep".into(), "30".into()]);
        config.command_timeout_ms = 300;
        config.queue_capacity = 1;
        let (alerts, guard) = start(&config, "binance", "BTCUSDC").unwrap();
        for _ in 0..10 {
            alerts.emit(Kind::Halt, "operator", None);
        }
        assert!(alerts.dropped() > 0);
        drop(guard);
    }

    #[test]
    fn commands_and_bounds_are_validated() {
        let t = tempfile::tempdir().unwrap();
        let mut c = config(t.path());
        c.validate().unwrap();
        c.command = Some(vec![]);
        assert!(c.validate().is_err());
        c.command = Some(vec!["notify-send".into()]);
        assert!(c.validate().is_err(), "relative program");
        c.command = Some(vec!["/usr/bin/logger".into(), String::new()]);
        assert!(c.validate().is_err());
        c.command = Some(vec!["/usr/bin/logger".into(), "-t".into(), "mm".into()]);
        c.validate().unwrap();
        c.command_timeout_ms = 0;
        assert!(c.validate().is_err());
        c.command_timeout_ms = MAXIMUM_COMMAND_TIMEOUT_MS + 1;
        assert!(c.validate().is_err());
        // Unwritable file: refused at start.
        let mut c = config(t.path());
        c.file = t.path().join("missing").join("alerts.jsonl");
        assert!(start(&c, "binance", "BTCUSDC").is_err());
    }

    #[test]
    fn the_watch_alerts_new_halts_and_failed_reconciliations() {
        let t = tempfile::tempdir().unwrap();
        let config = config(t.path());
        let (alerts, guard) = start(&config, "binance", "BTCUSDC").unwrap();
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let core = serde_json::from_value(fixture["core"].clone()).unwrap();
        let mut state = mm_core::engine::State::new(core).unwrap();
        let mut watch = Watch::default();
        state.halted.insert("reconciliation_required".into());
        watch.observe(&alerts, &state);
        // Same sequence: nothing new is looked at.
        watch.observe(&alerts, &state);
        state.sequence += 1;
        state.halted.insert(mm_core::engine::WAL_BUDGET_HALT.into());
        state
            .halted
            .insert(crate::daemon::PUBLIC_OVERLOAD_HALT.into());
        watch.observe(&alerts, &state);
        state.sequence += 1;
        state.recovery = Some(mm_core::recovery::Report {
            snapshot_hash: "a".repeat(64),
            completed_ns: 9,
            issues: vec!["missing_order".into()],
        });
        watch.observe(&alerts, &state);
        guard.finish(Duration::from_secs(5)).unwrap();
        let got = lines(&config.file);
        let kinds: Vec<_> = got.iter().map(|a| (a.kind, a.initial)).collect();
        assert_eq!(
            kinds,
            vec![
                (Kind::Halt, true),
                (Kind::Overload, false),
                (Kind::WalBudget, false),
                (Kind::Reconciliation, false),
            ]
        );
        assert!(got[3].reason.contains("missing_order"));
    }
}
