//! End-to-end runs of the whole service (`daemon::run_stoppable`, the real
//! `Driver`, `Session`, stream workers and recovery) against the
//! protocol-level Binance double (`venue_double::binance`), with random fake
//! credentials and no environment read.
//!
//! NOT PRODUCTION EVIDENCE, NOT VERIFIED AGAINST THE LIVE VENUE: the double
//! and the client come from the same reading of the documentation, so a
//! misreading of the wire format is copied into both. These tests prove
//! only our own state machine, fault handling and safety invariants. Every
//! response body is a documentation example with variables substituted
//! (`tests/fixtures/binance/README.md`).
//!
//! The service runs on the real monotonic and wall clocks: a run is waited
//! on by polling for an observable condition with a generous bound, never
//! by sleeping a fixed time, and comparisons use the values observed.
use crate::{
    Result,
    adapter::ExecutionAdapter,
    daemon::{ConfigFile, Report, VenueIo, run_stoppable},
    driver::{ClockProbe, Link},
    execution::WireRequest,
    rest::{Client, Query},
    stream::{self, Options, Record},
    venue_double::{
        Fault,
        binance::{Binance, Inject, Logged},
    },
};
use mm_core::{contracts::Capabilities, engine::Engine, joint::control::Command};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Ledger cash of the example core config: 1000.0000 USDC.
const INITIAL_WALLET: i128 = 1_000 * 100_000_000;

/// The Binance stream worker on the double's stream host: the production
/// session loop (`stream::run_with_clock`) with the double's REST client,
/// fake credentials and loopback dialer.
#[derive(Debug)]
struct LoopbackBinance(Arc<VenueRef>);
struct VenueRef(Arc<Binance>);
impl std::fmt::Debug for VenueRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("binance double")
    }
}
impl ExecutionAdapter for LoopbackBinance {
    fn key(&self) -> &str {
        "binance"
    }
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()> {
        let venue = self.0.0.clone();
        let client = venue.client(
            Duration::from_millis(options.timeout_ms),
            options.maximum_bytes,
        );
        let credentials = options.private.then(|| venue.credentials());
        let mut tuning = options.tuning;
        // Test only: a shorter listen-key keepalive interval (the service's
        // is always 30 minutes, `daemon` tests).
        if let Some(ms) = venue.state.lock().unwrap().listen_key_renewal_ms {
            tuning.listen_key_renewal = Duration::from_millis(ms);
        }
        stream::run_with_clock(
            options,
            tuning,
            &stream::SystemClock,
            client,
            credentials,
            |host, path, timeout, maximum| venue.ws.dial(host, path, timeout, maximum),
            |client: &Client, symbol: &str| {
                client.query(Query::Book, symbol, None, wall_ms(), None)
            },
            callback,
        )
    }
    fn prepare(
        &self,
        binding: &crate::execution::Binding,
        state: &mm_core::engine::State,
        command: &Command,
    ) -> Result<WireRequest> {
        crate::adapters::binance::BinanceAdapter.prepare(binding, state, command)
    }
    fn query_request(
        &self,
        binding: &crate::execution::Binding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)> {
        crate::adapters::binance::BinanceAdapter.query_request(binding, client, query, client_id)
    }
    fn capabilities(&self, binding: &crate::execution::Binding) -> Result<Capabilities> {
        crate::adapters::binance::BinanceAdapter.capabilities(binding)
    }
}

fn wall_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}
fn wall_ns() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap()
}

/// A Binance service configuration that passes the service's validation:
/// the checked-in Binance example with the Kraken demo example's execution
/// timing (the same recipe as `daemon::venue_io_tests`), private evidence,
/// the account's documented commission rates as its fee schedule, and the
/// exit capabilities. `emergency_only` until a test installs a release.
pub(crate) fn config(dir: &Path) -> ConfigFile {
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let demo: serde_json::Value = serde_json::from_str(include_str!(
        "../../../archive/kraken/examples/kraken-demo-execution.json"
    ))
    .unwrap();
    for contract in ["/binding/contract", "/core/contract"] {
        let contract = v.pointer_mut(contract).unwrap();
        let capabilities = &mut contract["capabilities"];
        capabilities["cancel"] = true.into();
        capabilities["reduce_only_limit"] = true.into();
        // commissionRate.json: maker 0.0002 (2 bp), taker 0.0004 (4 bp).
        contract["fee_schedule"]["maker_fee_millibp"] = 2_000.into();
        contract["fee_schedule"]["taker_fee_millibp"] = 4_000.into();
    }
    v["execution"] = demo["execution"].clone();
    v["execution"]["authority"] = dir.join("authority").to_str().unwrap().into();
    // A lease of 20 s instead of the example's 4 s. The service stops on a
    // lapsed lease, correctly; when the whole workspace's tests run in
    // parallel the service a test runs can be starved of CPU for longer
    // than 4 s (observed: "writer no longer owns an active lease" and
    // "stale writer or insufficient fenced write window" in parallel
    // runs, never in serial runs of this module). Test configuration only.
    v["execution"]["lease_ms"] = 20_000.into();
    // The cycle bound is also how long a stop waits for its final full
    // reconciliation. A full cycle reads 17 to 18 times in sequence: about
    // 0.5 to 0.7 s on an idle development machine, 2.4 s on a 2-core CI
    // runner while the rest of the test binary ran (run 43337069449, then
    // cut off by a 1400 ms bound: an unclean stop), and 1.8 to 1.9 s on a
    // development machine at a load average of 60 to 110. The bound is as
    // long as health_ttl_ms (at most 5000) allows: it must exceed refresh
    // (800) + cycle + ping (400) + 2 × admission (600) = 4950 < 5000. The
    // request timeout and admission bound are 600 ms for that (one read
    // took about 85 ms at that load). Test configuration only.
    v["execution"]["recovery"]["refresh_ms"] = 800.into();
    v["execution"]["recovery"]["maximum_cycle_ms"] = 2_550.into();
    v["execution"]["maximum_admission_ms"] = 600.into();
    // Light refreshes every 800 ms, full cycles at most every 8 s: at the
    // documented Binance weights 76 × 12 + 9 × 73 + 1 × 20 + 20 × 10 =
    // 1789 of the allowed 1800 per minute (`request_load`).
    v["execution"]["recovery"]["light"] = serde_json::json!({
        "full_refresh_ms": 8_000,
        "full_spacing_ms": 8_000,
        "full_valid_ms": 13_000,
        "commission_refresh_ms": 600_000
    });
    for key in [
        "private",
        "timeout_ms",
        "ping_interval_ms",
        "silence_timeout_ms",
    ] {
        v[key] = demo[key].clone();
    }
    // The demo's 500 ms, shortened to fit the cycle bound above. A ping is
    // still the only evidence on a quiet connection; health_ttl_ms (5000)
    // stays well above it.
    v["ping_interval_ms"] = 400.into();
    v["timeout_ms"] = 600.into();
    for key in ["requests", "safety_policy"] {
        v["core"][key] = demo["core"][key].clone();
    }
    // The example's one-minute request window, scaled to two seconds at the
    // same rate (2400 per minute): the startup bootstrap waits for the
    // window to roll over, and a test should not wait a minute for it.
    v["core"]["requests"]["budget"]["limits"]["account"] =
        serde_json::json!({"window_ms": 2_000, "capacity": 80});
    for kind in ["public_read", "listen_key"] {
        v["core"]["requests"]["command_costs"][kind] = serde_json::json!({"account": 1});
    }
    // WebSocket connects and messages are not REST request weight: they
    // are charged to their own window, so recovery reads never starve a
    // ping (a refused ping ends its connection).
    v["core"]["requests"]["budget"]["limits"]["ws"] =
        serde_json::json!({"window_ms": 2_000, "capacity": 1_000});
    v["execution"]["bootstrap"]["exclusive_scopes"] = serde_json::json!(["account", "ws"]);
    for kind in ["ws_connect", "ws_message"] {
        v["core"]["requests"]["command_costs"][kind] = serde_json::json!({"ws": 1});
    }
    v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
    v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
    v["stop_file"] = dir.join("stop").to_str().unwrap().into();
    v["runlog"] = serde_json::json!({"directory": dir.join("runlog")});
    serde_json::from_value(v).unwrap()
}

/// `config` with quoting: post-only, cancel, amend and reduce-only limit
/// capabilities, no `emergency_only`, and the synthetic release that bids
/// one lot at `price` ticks (`venue_double::release`).
pub(crate) fn quoting_config(dir: &Path, price: i64) -> ConfigFile {
    let mut config = config(dir);
    for contract in [&mut config.binding.contract, &mut config.core.contract] {
        contract.capabilities.post_only = true;
        contract.capabilities.amend_loses_priority = true;
    }
    config.execution.as_mut().unwrap().emergency_only = false;
    // The release's test-only adverse selection estimate, admitted at zero
    // displacement on both sides (invented).
    config.core.fee_gate.adverse_selection = Some(mm_core::joint::adverse_selection::GateTable {
        estimate_sha256: "a".repeat(64),
        bins: mm_core::joint::adverse_selection::GateBins {
            imbalance_permille: vec![],
            spread_cap: 1,
        },
        cells: [1, -1]
            .into_iter()
            .map(|side| mm_core::joint::adverse_selection::GateCell {
                side,
                level_ticks: 0,
                spread_ticks: 1,
                imbalance_bin: 0,
                lower_millibp: 0,
            })
            .collect(),
    });
    config.model_release = Some(crate::venue_double::release::posting(
        &config.core,
        1,
        price,
        1,
    ));
    config.validate().unwrap();
    config
}

/// Service runs in flight at once in this process: `MM_E2E_PARALLEL`
/// (default 3; 1 runs them one at a time). Runs share the machine, and a
/// recovery cycle has a declared time bound; a full cycle reads in parallel
/// waves (about 0.15 to 0.4 s on a development machine, against a 2.55 s
/// bound), which leaves room for a few runs side by side.
fn parallel_runs() -> usize {
    std::env::var("MM_E2E_PARALLEL")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(3)
}
/// One of `parallel_runs` run slots, held for the life of a `Run`.
struct Slot;
static SLOTS: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());
impl Slot {
    fn take() -> Self {
        let limit = parallel_runs();
        let mut used = SLOTS.0.lock().unwrap_or_else(|e| e.into_inner());
        while *used >= limit {
            used = SLOTS.1.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += 1;
        Self
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        let mut used = SLOTS.0.lock().unwrap_or_else(|e| e.into_inner());
        *used -= 1;
        SLOTS.1.notify_one();
    }
}

/// One service run against the double, on its own thread.
pub(crate) struct Run {
    /// At most `parallel_runs` service runs at a time in this process.
    _slot: Slot,
    pub venue: Arc<Binance>,
    pub dir: tempfile::TempDir,
    pub config: ConfigFile,
    pub stop: Arc<AtomicBool>,
    /// The core WAL as it was on disk when each write reached the venue.
    durable: Durable,
    handle: Option<JoinHandle<Result<Report>>>,
}
type Durable = Arc<std::sync::Mutex<Vec<(PathBuf, Logged)>>>;
impl Run {
    pub fn start(venue: Arc<Binance>, dir: tempfile::TempDir, config: ConfigFile) -> Self {
        Self::start_with(venue, dir, config, None)
    }
    /// `start`, and `on_write` is called on the receipt of every write,
    /// after its durability copy and before it is answered (it runs under
    /// the double's state lock: it must not touch the double).
    pub fn start_with(
        venue: Arc<Binance>,
        dir: tempfile::TempDir,
        config: ConfigFile,
        on_write: Option<crate::venue_double::binance::WriteHook>,
    ) -> Self {
        Self::launch(venue, dir, config, on_write, false)
    }
    /// A run resumed (`--resume`) from the WALs and authority already in
    /// `dir`: a restart of the service on what a previous process left.
    pub fn resume(venue: Arc<Binance>, dir: tempfile::TempDir, config: ConfigFile) -> Self {
        Self::launch(venue, dir, config, None, true)
    }
    fn launch(
        venue: Arc<Binance>,
        dir: tempfile::TempDir,
        config: ConfigFile,
        on_write: Option<crate::venue_double::binance::WriteHook>,
        resume: bool,
    ) -> Self {
        let slot = Slot::take();
        let stop = Arc::new(AtomicBool::new(false));
        let durable: Durable = Arc::default();
        {
            let durable = durable.clone();
            let wal = config.core_wal.clone();
            let raw = config.evidence_wal.clone();
            let root = dir.path().join("durable");
            venue.set_on_write(Arc::new(move |request: &Logged| {
                let mut seen = durable.lock().unwrap();
                let copy = root.join(format!("{:04}", seen.len()));
                // The evidence WAL first: what a later core fsync depends on
                // is never newer in this copy than in the live files.
                copy_wal(&raw, &copy);
                copy_wal(&wal, &copy);
                seen.push((copy, request.clone()));
                drop(seen);
                if let Some(hook) = &on_write {
                    hook(request);
                }
            }));
        }
        let handle = {
            let venue = venue.clone();
            let config = by_release_file(&config, dir.path());
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut registry = crate::registry::AdapterRegistry::new();
                registry.register(
                    "binance".into(),
                    Box::new(LoopbackBinance(Arc::new(VenueRef(venue.clone())))),
                );
                let link_venue = venue.clone();
                let io = VenueIo::injected(move |binding, timeout, maximum_bytes| {
                    assert_eq!(binding.environment, crate::Environment::Demo);
                    Ok(Link {
                        client: link_venue.client(timeout, maximum_bytes),
                        credentials: link_venue.credentials(),
                        probe: ClockProbe::system(),
                    })
                });
                let calls = crate::auth::FROM_ENV_CALLS.with(std::cell::Cell::get);
                let result = run_stoppable(
                    config,
                    resume,
                    None,
                    None,
                    Arc::new(registry),
                    None,
                    &wall_ns,
                    Some(&stop),
                    io,
                );
                assert_eq!(
                    crate::auth::FROM_ENV_CALLS.with(std::cell::Cell::get),
                    calls,
                    "the service read the environment"
                );
                result
            })
        };
        Self {
            _slot: slot,
            venue,
            dir,
            config,
            stop,
            durable,
            handle: Some(handle),
        }
    }
    /// Polls `condition` until it holds; panics with the request log when
    /// the run ends first or `bound` passes (a bound, not a schedule).
    pub fn wait(&mut self, what: &str, condition: impl Fn(&Binance) -> bool) {
        self.wait_with(what, |run| condition(&run.venue));
    }
    /// `wait` until the runlog holds `count` events of `reason`.
    pub fn wait_runlog(&mut self, reason: &str, count: usize) {
        self.wait_with(reason, |run| {
            runlog_lines(run.dir.path())
                .iter()
                .filter(|l| l["reason"] == reason)
                .count()
                >= count
        });
    }
    pub fn wait_with(&mut self, what: &str, condition: impl Fn(&Self) -> bool) {
        let bound = Duration::from_secs(60);
        let started = Instant::now();
        loop {
            if condition(self) {
                return;
            }
            if self.handle.as_ref().is_some_and(JoinHandle::is_finished) {
                let result = self.handle.take().unwrap().join().unwrap();
                panic!(
                    "service ended before {what}: {:?}\n{}",
                    result.map(|r| summary(&r)),
                    self.diagnostics()
                );
            }
            if started.elapsed() > bound {
                panic!("timed out waiting for {what}\n{}", self.diagnostics());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    pub fn diagnostics(&self) -> String {
        let log: Vec<String> = self
            .venue
            .log()
            .iter()
            .map(|l| format!("{} {} {} at {}", l.method, l.path, l.status, l.at_ms))
            .collect();
        let mut runlog = String::new();
        if let Ok(entries) = std::fs::read_dir(self.dir.path().join("runlog")) {
            for entry in entries.flatten() {
                runlog.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
            }
        }
        // Events other than the periodic latency summaries and the
        // routine recovery rounds, oldest first.
        let lines: Vec<&str> = runlog
            .lines()
            .filter(|l| {
                ![
                    "latency_",
                    "ingress_batch",
                    "recovery_started",
                    "recovery_completed",
                ]
                .iter()
                .any(|r| l.contains(r))
            })
            .collect();
        let tail = lines[lines.len().saturating_sub(120)..].join("\n");
        format!("requests:\n{}\nrunlog tail:\n{tail}", log.join("\n"))
    }
    /// Requests a stop (as SIGTERM does) and waits for the service, within
    /// the same bound as `join`: a stop the service ignores fails the test
    /// instead of hanging it.
    pub fn finish(self) -> Finished {
        self.stop.store(true, Ordering::SeqCst);
        self.join()
    }
    /// Waits for the service to end on its own.
    pub fn join(mut self) -> Finished {
        let handle = self.handle.take().unwrap();
        let started = Instant::now();
        while !handle.is_finished() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "service did not end\n{}",
                self.diagnostics()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let result = handle.join().unwrap();
        let diagnostics = self.diagnostics();
        Finished {
            result,
            diagnostics,
            durable: self.durable.lock().unwrap().clone(),
            venue: self.venue.clone(),
            config: clone_config(&self.config),
            dir: std::mem::replace(&mut self.dir, tempfile::tempdir().unwrap()),
        }
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}
pub(crate) struct Finished {
    pub result: Result<Report>,
    durable: Vec<(PathBuf, Logged)>,
    pub diagnostics: String,
    pub venue: Arc<Binance>,
    pub config: ConfigFile,
    pub dir: tempfile::TempDir,
}
impl Finished {
    pub fn report(&self) -> &Report {
        match &self.result {
            Ok(report) => report,
            Err(e) => panic!("service failed: {e}\n{}", self.diagnostics),
        }
    }
    /// Safety invariant: every write the venue received was already in the
    /// core WAL on disk as an attempt (an order command `Attempted`, the
    /// latest service record a deadman attempt without evidence) when it
    /// arrived. The WAL
    /// file is copied at receipt and resumed (a torn final frame repaired):
    /// this checks write-before-send order, not fsync. Returns how many
    /// order writes (placements, cancels, amendments) were checked.
    pub fn assert_durable_before_send(&self) -> usize {
        use mm_core::{engine::CommandStatus, joint::control::Action};
        let mut orders = 0;
        for (copy, request) in &self.durable {
            let resumed = Engine::resume_report(
                &copy.join("core.wal"),
                self.config.maximum_record_bytes,
                mm_core::journal::TailPolicy::RepairTorn,
            )
            .unwrap_or_else(|e| panic!("{copy:?}: {e}"));
            let state = resumed.engine.state();
            let what = format!(
                "{} {} {:?}",
                request.method, request.path, request.parameters
            );
            if request.path == "/fapi/v1/countdownCancelAll" {
                let (_, last) = state.services.iter().next_back().expect(&what);
                assert_eq!(last.attempt.kind, mm_core::service::Kind::Deadman, "{what}");
                // Not completed when it was sent (a resume may mark an
                // attempt still in flight unknown).
                assert!(last.evidence_hash.is_none(), "{what}");
                continue;
            }
            let client = request
                .parameters
                .get("newClientOrderId")
                .or_else(|| request.parameters.get("origClientOrderId"))
                .expect(&what);
            let id = u64::from_str_radix(&client[18..], 16).unwrap();
            // A resume (`Event::Restart`) turns an attempt still in flight
            // into an unknown one; either way the attempt was on disk.
            let attempted = state.commands.iter().any(|(command_id, intent)| {
                matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                ) && match (&intent.command.action, request.method.as_str()) {
                    (Action::Post { key, .. }, "POST") => key.id == id,
                    (Action::Reduce { .. }, "POST") => *command_id == id,
                    (Action::Cancel { key }, "DELETE") => key.id == id,
                    (Action::Amend { key, .. }, "PUT") => key.id == id,
                    _ => false,
                }
            });
            assert!(attempted, "not durable before send: {what}");
            orders += 1;
        }
        orders
    }
    /// Safety invariant of the group commit: at every write the venue
    /// received, the raw evidence on disk covers the core on disk (every
    /// core frame of a stream record has that record, by receive time, in
    /// the evidence WAL copy), besides the attempt
    /// (`assert_durable_before_send`). Returns the writes checked.
    pub fn assert_evidence_before_send(&self) -> usize {
        let mut checked = 0;
        for (copy, request) in &self.durable {
            let read = |name: &str| {
                mm_core::journal::Journal::reader_with_policy(
                    &copy.join(name),
                    self.config.maximum_record_bytes,
                    mm_core::journal::TailPolicy::RepairTorn,
                )
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap()
            };
            // Every core frame of a stream record carries that record's
            // receive time; the record must be in the evidence WAL copy.
            let raw: std::collections::BTreeSet<u64> = read("raw.wal")
                .into_iter()
                .filter_map(|r| r.payload["Input"]["receive_ns"].as_u64())
                .collect();
            let missing: Vec<String> = read("core.wal")
                .into_iter()
                .filter_map(|r| {
                    let frame = r
                        .payload
                        .get("EvidenceApplied")
                        .map(|e| e["frame"].clone())
                        .or_else(|| r.payload.get("EvidenceFrame").cloned())?;
                    let source = frame["source"].as_str()?.to_owned();
                    // Frames the service derives itself (history, recovery,
                    // model) have no stream record.
                    if source.starts_with("private/history") || source.starts_with("recovery") {
                        return None;
                    }
                    let receive = frame["receive_ns"].as_u64()?;
                    (!raw.contains(&receive)).then(|| format!("{source}@{receive}"))
                })
                .collect();
            assert!(
                missing.is_empty(),
                "{} {}: core frames without their raw record on disk: {missing:?}",
                request.method,
                request.path
            );
            checked += 1;
        }
        checked
    }
    /// The runlog's reasons, in order.
    pub fn runlog_reasons(&self) -> Vec<String> {
        runlog_lines(self.dir.path())
            .iter()
            .filter_map(|l| l["reason"].as_str().map(str::to_owned))
            .collect()
    }
    /// The core state the run left on disk.
    pub fn engine(&self) -> Engine {
        let copy = self.dir.path().join("inspect");
        copy_wal(&self.config.core_wal, &copy);
        Engine::resume(&copy.join("core.wal"), self.config.maximum_record_bytes).unwrap()
    }
}
fn runlog_lines(dir: &Path) -> Vec<serde_json::Value> {
    let mut files: Vec<_> = std::fs::read_dir(dir.join("runlog"))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.sort();
    files
        .iter()
        .filter(|f| !f.to_string_lossy().contains("incident"))
        .flat_map(|f| {
            std::fs::read_to_string(f)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect::<Vec<_>>()
        })
        .collect()
}
/// The service config as a deployed service reads it: an inline release
/// is written to `release.json` in `dir`, the config names it by path and
/// sha256 (`model_release_file`), and the config is read back through
/// `daemon::load`, which checks the hash. The core WAL then records the
/// release's identity only (`Event::InstallRelease`), so a resumed run must
/// load the same file.
fn by_release_file(config: &ConfigFile, dir: &Path) -> ConfigFile {
    let mut value = serde_json::to_value(config).unwrap();
    let Some(release) = value
        .as_object_mut()
        .unwrap()
        .remove("model_release")
        .filter(|r| !r.is_null())
    else {
        return clone_config(config);
    };
    let bytes = serde_json::to_vec(&release).unwrap();
    let release_path = dir.join("release.json");
    std::fs::write(&release_path, &bytes).unwrap();
    value["model_release_file"] = serde_json::json!({
        "path": release_path,
        "sha256": crate::passive_replay::sha256_hex(&bytes),
        "maximum_bytes": crate::daemon::DEFAULT_RELEASE_FILE_BYTES,
    });
    let config_path = dir.join("service.json");
    std::fs::write(&config_path, serde_json::to_vec(&value).unwrap()).unwrap();
    let loaded = crate::daemon::load(&config_path, 1 << 30).unwrap();
    assert!(loaded.model_release.is_some() && loaded.model_release_file.is_none());
    loaded
}
fn clone_config(config: &ConfigFile) -> ConfigFile {
    serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap()
}
pub(crate) fn summary(report: &Report) -> String {
    format!(
        "clean {} records {} failures {} position {} halted {:?}",
        report.clean_shutdown, report.records, report.failures, report.position, report.halted
    )
}
fn copy_wal(wal: &Path, into: &Path) {
    std::fs::create_dir_all(into).unwrap();
    let directory = wal.parent().unwrap();
    let name = wal.file_name().unwrap().to_string_lossy().into_owned();
    for entry in std::fs::read_dir(directory).unwrap().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if file.starts_with(&name) {
            let from: PathBuf = entry.path();
            if from.is_dir() {
                copy_dir(&from, &into.join(&file));
            } else {
                std::fs::copy(&from, into.join(&file)).unwrap();
            }
        }
    }
}
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &to.join(entry.file_name()));
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

fn reads(log: &[Logged], path: &str) -> usize {
    log.iter().filter(|l| l.path == path).count()
}

/// Scenario 1: protection only, no quotes. The service checks the clock,
/// opens the user data stream, becomes private-ready and completes its
/// first recovery on a flat, idle account; then stops cleanly. Loopback,
/// not verified against the live venue.
#[test]
fn e2e_binance_emergency_only_startup_recovers_a_flat_account_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    // The second positionRisk read of a cycle, then the mark: one
    // complete recovery round of reads.
    run.wait("a complete recovery read round", |v| {
        v.count("GET", "/fapi/v1/premiumIndex") >= 1
    });
    run.wait("the deadman armed", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 1
    });
    let finished = run.finish();
    let report = finished.report();
    assert!(
        report.clean_shutdown,
        "{}\n{}",
        summary(report),
        finished.diagnostics
    );
    let log = finished.venue.log();
    assert!(finished.venue.verified_all_signed());
    assert_eq!(log[0].path, "/fapi/v1/time", "{}", finished.diagnostics);
    assert!(reads(&log, "/fapi/v1/listenKey") >= 1);
    assert!(reads(&log, "/fapi/v3/positionRisk") >= 2);
    assert!(
        log.iter()
            .all(|l| l.path != "/fapi/v1/order" || l.method == "GET")
    );
    // The first recovery completed and cleared the startup lock; the stop
    // latches it again for the next run.
    let reasons = finished.runlog_reasons();
    assert!(reasons.iter().any(|r| r == "recovery_completed"));
    assert!(!reasons.iter().any(|r| r == "halt_driver_failure"));
    let engine = finished.engine();
    assert_eq!(engine.state().ledger.position, 0);
    assert!(engine.state().commands.is_empty());
    assert!(engine.state().halted.contains("reconciliation_required"));
    finished.assert_durable_before_send();
}

/// A run that meets `fault` on its first recovery reads keeps the account
/// locked, retries, completes a later recovery and arms the deadman,
/// instead of stopping. Loopback, not verified against the live venue.
fn survives_recovery_fault(method: &str, path: &str, times: u32, inject: Inject, detail: &str) {
    let venue = Binance::start(INITIAL_WALLET);
    venue.inject(method, path, times, inject);
    survives(venue, method, path, detail, |_| {});
}
/// `survives_recovery_fault` on a double prepared by the caller;
/// `on_abandoned` runs once the first cycle was abandoned for `detail`.
fn survives(
    venue: Arc<Binance>,
    method: &str,
    path: &str,
    detail: &str,
    on_abandoned: impl Fn(&Binance),
) {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_with(detail, |run| {
        runlog_lines(run.dir.path())
            .iter()
            .any(|l| l["reason"] == "recovery_abandoned" && l["detail"] == detail)
    });
    on_abandoned(&run.venue);
    run.wait_runlog("recovery_completed", 1);
    run.wait("the deadman armed", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 1
    });
    let finished = run.finish();
    let report = finished.report();
    assert!(
        report.clean_shutdown,
        "{}\n{}",
        summary(report),
        finished.diagnostics
    );
    let reasons = finished.runlog_reasons();
    assert!(
        !reasons.iter().any(|r| r == "halt_driver_failure"),
        "{}",
        finished.diagnostics
    );
    // The faulted cycle was given up for the expected reason.
    let abandoned: Vec<String> = runlog_lines(finished.dir.path())
        .iter()
        .filter(|l| l["reason"] == "recovery_abandoned")
        .filter_map(|l| l["detail"].as_str().map(str::to_owned))
        .collect();
    assert!(
        abandoned.iter().any(|d| d == detail),
        "{abandoned:?}\n{}",
        finished.diagnostics
    );
    // The faulted read and its retry both reached the venue.
    assert!(
        finished.venue.count(method, path) >= 2,
        "{}",
        finished.diagnostics
    );
    assert!(finished.venue.verified_all_signed());
    finished.assert_durable_before_send();
}

#[test]
fn e2e_fault_recovery_read_5xx_is_retried_not_fatal_unverified_live() {
    survives_recovery_fault(
        "GET",
        "/fapi/v1/openOrders",
        1,
        Inject::Status(500),
        crate::service::QUERY_REJECTED,
    );
}
#[test]
fn e2e_fault_recovery_read_half_response_is_retried_not_fatal_unverified_live() {
    survives_recovery_fault(
        "GET",
        "/fapi/v3/account",
        1,
        Inject::Transport {
            execute: true,
            fault: Fault::Truncated,
        },
        crate::service::QUERY_REJECTED,
    );
}
#[test]
fn e2e_fault_recovery_read_connection_reset_is_retried_not_fatal_unverified_live() {
    survives_recovery_fault(
        "GET",
        "/fapi/v1/allOrders",
        1,
        Inject::Transport {
            execute: false,
            fault: Fault::Reset,
        },
        "REST transport failed; mutation outcome unknown",
    );
}
/// Every answer held 200 ms (well within the 600 ms request timeout) and
/// every income page full, so the income history is read page after page
/// to its budget of 10: at least 2 s of reads in sequence on top of the
/// cycle's other waves, past maximum_cycle_ms (2550 ms), whatever the
/// machine's speed (a full cycle's other reads go in parallel waves; a
/// uniform delay alone no longer makes it overrun). Once a cycle was
/// abandoned for it the answers are prompt again and a later cycle
/// completes.
#[test]
fn e2e_fault_slow_recovery_cycle_is_retried_not_fatal_unverified_live() {
    let venue = Binance::start(INITIAL_WALLET);
    {
        let mut s = venue.state.lock().unwrap();
        s.rest_latency = Some(Duration::from_millis(200));
        s.full_income_pages = true;
    }
    survives(
        venue,
        "GET",
        "/fapi/v3/account",
        "recovery cycle exceeded declared time bound",
        |venue| {
            let mut s = venue.state.lock().unwrap();
            s.rest_latency = None;
            s.full_income_pages = false;
        },
    );
}

/// Scenario 2: deadman renewals go out, are confirmed and keep the venue
/// countdown from lapsing; each renewal fits the account and transport
/// health (none is skipped or lost) and its receipt comes back within the
/// delivery budget. Loopback, not verified against the live venue.
#[test]
fn e2e_binance_deadman_renewals_arm_and_never_lapse_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let policy = config.core.safety_policy.clone();
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.wait("four renewals", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 4
    });
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let renewals: Vec<Logged> = finished
        .venue
        .log()
        .into_iter()
        .filter(|l| l.path == "/fapi/v1/countdownCancelAll")
        .collect();
    for renewal in &renewals {
        assert_eq!(renewal.status, 200);
        assert_eq!(renewal.verified, Some(true));
        assert_eq!(renewal.parameters["symbol"], "BTCUSDC");
        assert_eq!(
            renewal.parameters["countdownTime"],
            policy.countdown_ms.to_string()
        );
    }
    // The venue's countdown never ran out between two renewals.
    for pair in renewals.windows(2) {
        assert!(pair[1].at_ms - pair[0].at_ms < policy.countdown_ms);
    }
    assert_eq!(finished.venue.state.lock().unwrap().countdown_fired, 0);
    let reasons = finished.runlog_reasons();
    for bad in ["deadman_renewal_lost", "halt_driver_failure"] {
        assert!(
            !reasons.iter().any(|r| r == bad),
            "{bad}\n{}",
            finished.diagnostics
        );
    }
    let engine = finished.engine();
    // A resume forgets the armed renewal (another process's countdown);
    // the retained service records show every renewal confirmed.
    let deadman: Vec<_> = engine
        .state()
        .services
        .values()
        .filter(|r| r.attempt.kind == mm_core::service::Kind::Deadman)
        .collect();
    assert!(!deadman.is_empty());
    assert!(
        deadman
            .iter()
            .all(|r| r.evidence_hash.is_some() && !r.unknown),
        "{deadman:#?}"
    );
    finished.assert_durable_before_send();
}

/// A renewal receipt held past `delivery_budget_ms` (but within the
/// request timeout) is a lost renewal, not a confirmation and not a fatal
/// stop; the next renewal on its interval arms. Loopback, unverified live.
#[test]
fn e2e_fault_deadman_receipt_after_the_delivery_budget_is_lost_not_armed_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let mut config = config(dir.path());
    // The receipt is held 100 ms past a 300 ms delivery budget, inside the
    // test's 600 ms request timeout (so it is a late answer, not a
    // timeout). It used to be held 700 ms past the example's 500 ms with a
    // 1000 ms timeout, which needs the shorter 1750 ms cycle bound: on a
    // loaded run no cycle fitted that (1.8 s each) and the stop was unclean.
    config.core.safety_policy.delivery_budget_ms = 300;
    config.validate().unwrap();
    let budget = config.core.safety_policy.delivery_budget_ms;
    assert!(budget + 100 + 200 <= config.timeout_ms);
    venue.inject(
        "POST",
        "/fapi/v1/countdownCancelAll",
        1,
        Inject::Late(Duration::from_millis(budget + 100)),
    );
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("deadman_renewal_lost", 1);
    run.wait("a later renewal", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 2
    });
    // Give the second receipt its turn to be confirmed.
    run.wait("a third renewal", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 3
    });
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let reasons = finished.runlog_reasons();
    assert!(!reasons.iter().any(|r| r == "halt_driver_failure"));
    let engine = finished.engine();
    let services = &engine.state().services;
    let deadman: Vec<_> = services
        .values()
        .filter(|r| r.attempt.kind == mm_core::service::Kind::Deadman)
        .collect();
    // The late one stays unknown, never confirmed; later ones confirm.
    // Records are retired with their request windows: the late one is
    // known from the runlog, the later confirmations from the records.
    let lost: Vec<String> = runlog_lines(finished.dir.path())
        .iter()
        .filter(|l| l["reason"] == "deadman_renewal_lost")
        .filter_map(|l| l["detail"].as_str().map(str::to_owned))
        .collect();
    assert!(
        lost.iter().any(|d| d == "stale or ambiguous deadman ACK"),
        "{lost:?}\n{}",
        finished.diagnostics
    );
    assert!(
        deadman
            .iter()
            .any(|r| r.evidence_hash.is_some() && !r.unknown)
    );
    finished.assert_durable_before_send();
}

/// Review 7, defect A (fixed): public ticker, aggregate trade and mark
/// frames used to clear the kernel's account health, so the scheduler
/// offered `RefreshHealth` instead of `RenewDeadman` and renewals starved
/// under dense market data (1 to 2 in three intervals), while a recovery
/// restarted after every frame. They now leave it to expire on its own
/// deadline (FINAL_SYSTEM_DESIGN 15.6.1), the mark-dependent checks being
/// made at the latest mark. With ticker, trade and mark frames every 50 ms
/// a renewal goes out once per interval, recovery completes within its
/// time bound and the run stops cleanly. Loopback, unverified live.
#[test]
fn e2e_dense_market_frames_do_not_starve_deadman_renewals_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    venue.state.lock().unwrap().ticker_every_ms = 50;
    let config = config(dir.path());
    let interval = config.core.safety_policy.renewal_interval_ms();
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    let started = Instant::now();
    run.wait_with("three renewal intervals", |_| {
        started.elapsed() >= Duration::from_millis(3 * interval)
    });
    let finished = run.finish();
    let renewals = finished.venue.count("POST", "/fapi/v1/countdownCancelAll");
    // One at arming, then one per interval.
    assert!(
        renewals >= 3,
        "{renewals} renewals in three intervals\n{}",
        finished.diagnostics
    );
    let countdown = finished.config.core.safety_policy.countdown_ms;
    let at: Vec<u64> = finished
        .venue
        .log()
        .into_iter()
        .filter(|l| l.path == "/fapi/v1/countdownCancelAll")
        .map(|l| l.at_ms)
        .collect();
    for pair in at.windows(2) {
        assert!(pair[1] - pair[0] < countdown, "{at:?}");
    }
    assert_eq!(finished.venue.state.lock().unwrap().countdown_fired, 0);
    let reasons = finished.runlog_reasons();
    for bad in [
        "deadman_renewal_lost",
        "recovery_mismatch",
        "halt_driver_failure",
    ] {
        assert!(
            !reasons.iter().any(|r| r == bad),
            "{bad}\n{}",
            finished.diagnostics
        );
    }
    // A cycle is given up only by the stop (the one in flight then), or
    // because it ran out its whole time bound (measured: a slow cycle on a
    // loaded machine, 2.58 s for 28 reads in a full-workspace run, not one
    // restarted by a frame).
    let bound_ns = finished
        .config
        .execution
        .as_ref()
        .unwrap()
        .recovery
        .maximum_cycle_ms
        * 1_000_000;
    let abandoned: Vec<_> = runlog_lines(finished.dir.path())
        .into_iter()
        .filter(|l| l["reason"] == "recovery_abandoned")
        .collect();
    assert!(
        abandoned
            .iter()
            .all(|l| l["detail"] == crate::driver::STOP_ABANDONED
                || (l["detail"] == "recovery cycle exceeded declared time bound"
                    && l["values"]["duration_ns"].as_u64().unwrap() >= bound_ns)),
        "{abandoned:?}\n{}",
        finished.diagnostics
    );
    // Market frames no longer restart recovery: one at start, then one per
    // `refresh_ms` at most (plus the one in flight at the stop).
    let refresh = finished
        .config
        .execution
        .as_ref()
        .unwrap()
        .recovery
        .refresh_ms;
    let started = reasons.iter().filter(|r| *r == "recovery_started").count() as u64;
    assert!(
        started <= 2 + 3 * interval / refresh,
        "{started} recoveries started\n{}",
        finished.diagnostics
    );
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    finished.assert_durable_before_send();
}

/// The bid of the synthetic release: 199 ticks of 0.5 = 99.5, the touch.
const BID_TICKS: i64 = 199;

/// The double for runs that must quote: its book and mark are set to a
/// state where the synthetic posting release's gate admits the bid (test
/// only, says nothing about a market). The release's quote edges are the
/// distance of each touch from the mark; its gate admits a post only at
/// the top of its three-point edge mesh, 4 ticks on both sides (2 of its
/// 5400 states, `venue_double::release` tests). So the bid stays at 99.5
/// (BID_TICKS), the mark is 4 ticks above it (101.5) and the ask 4 ticks
/// above the mark (103.5). The gate and its bound are unchanged.
pub(crate) fn posting_venue() -> Arc<Binance> {
    let venue = Binance::start(INITIAL_WALLET);
    {
        let mut s = venue.state.lock().unwrap();
        s.mark = s.bid + 20;
        s.ask = s.mark + 20;
    }
    venue
}

/// `quoting_config` whose bid is `lots` lots.
pub(crate) fn quoting_config_lots(dir: &Path, price: i64, lots: i64) -> ConfigFile {
    let mut config = quoting_config(dir, price);
    config.model_release = Some(crate::venue_double::release::posting(
        &config.core,
        1,
        price,
        lots,
    ));
    config.validate().unwrap();
    config
}

/// The kernel ledger's trades (its wire form: the field is private).
fn kernel_trades(engine: &Engine) -> Vec<serde_json::Value> {
    serde_json::to_value(&engine.state().ledger).unwrap()["trades"]
        .as_object()
        .unwrap()
        .values()
        .cloned()
        .collect()
}
fn wait_halt_cleared(run: &mut Run, halt: &str, after: usize) {
    run.wait_with(halt, |run| {
        runlog_lines(run.dir.path())
            .iter()
            .skip(after)
            .any(|l| l["reason"] == "halt_cleared" && l["detail"] == halt)
    });
}
/// Safety invariant of every quoting run: the venue holds no more than one
/// order of ours (no duplicate placement) and every write the venue
/// received was durable first; returns the order writes checked.
fn quoting_invariants(finished: &Finished) -> usize {
    let posts = finished.venue.count("POST", "/fapi/v1/order");
    let venue = finished.venue.state.lock().unwrap();
    let ours = venue
        .orders
        .values()
        .filter(|o| o.client_id.starts_with("mm"))
        .count();
    assert!(ours <= posts, "{ours} orders from {posts} placements");
    drop(venue);
    assert!(finished.venue.verified_all_signed());
    let writes = finished.assert_durable_before_send();
    assert!(
        writes > 0,
        "no order write was checked\n{}",
        finished.diagnostics
    );
    writes
}

/// Scenario 3: the synthetic release's bid of two lots goes out post-only,
/// the venue accepts it, fills one lot as maker, then the other (two TRADE
/// events on the user data stream), and the next full reconciliation
/// agrees with the venue. Item by item, the kernel's fills, fees, position,
/// order and cash are the venue's own. Loopback, not verified live.
///
/// Unblocked by review 7 defects A and B and by the write-before-send check
/// accepting the unknown status a resume gives an attempt in flight. Runs in
/// debug builds too: the synthetic release reviews at most every 200 ms and
/// the double sends stream frames in bursts 200 ms apart
/// (`Binance::quiet_bursts`), so a debug-build decision (25 to 40 ms) is
/// neither starved nor revoked by the next frame.
#[test]
fn e2e_binance_release_posts_fills_and_reconciles_unverified_live() {
    // Through `quoting_run`: a bid revoked before it reached the socket (a
    // record arrived after its dispatch began; seen in a serial run) sent
    // nothing and is replaced by a fresh run.
    let mut run = quoting_run(
        2,
        |v| v.state.lock().unwrap().accept_parts = vec![1, 1],
        |_| {},
        None,
    );
    let lines = runlog_lines(run.dir.path()).len();
    // The fills latch account_refresh_required (private account events);
    // only a full, issue-free reconciliation clears it.
    wait_halt_cleared(&mut run, "account_refresh_required", lines);
    let finished = run.finish();
    let post = finished
        .venue
        .log()
        .into_iter()
        .find(|l| l.method == "POST" && l.path == "/fapi/v1/order")
        .unwrap();
    assert_eq!(post.status, 200, "{}", finished.diagnostics);
    for (key, value) in [
        ("symbol", "BTCUSDC"),
        ("side", "BUY"),
        ("type", "LIMIT"),
        ("timeInForce", "GTX"),
        ("quantity", "0.002"),
        ("price", "99.5"),
    ] {
        assert_eq!(post.parameters[key], value, "{key}");
    }
    let engine = finished.engine();
    let state = engine.state();
    let venue = finished.venue.state.lock().unwrap();
    // Fills: one kernel trade per venue execution (the kernel keys them
    // by a hash of the venue's trade id), same side, quantity and price;
    // the fee exact to 1e-18 (booked money atoms plus the residual finer
    // than the money unit; the venue commission is in 1e-8).
    assert_eq!(venue.trades.len(), 2, "{}", finished.diagnostics);
    assert_eq!(venue.trades[0].quantity, 1);
    assert_eq!(venue.trades[1].quantity, 1);
    let money = 10i128.pow(u32::from(finished.config.core.contract.money_decimals));
    let mut kernel: Vec<(i64, i64, i64, i128)> = kernel_trades(&engine)
        .iter()
        .map(|t| {
            let fee = i128::from(t["fee"].as_i64().expect("fee known"));
            let residual = i128::from(t["fee_residual"].as_i64().unwrap_or(0));
            (
                t["side"].as_i64().unwrap(),
                t["quantity"].as_i64().unwrap(),
                t["price"].as_i64().unwrap(),
                fee * (10i128.pow(18) / money) + residual,
            )
        })
        .collect();
    let mut booked: Vec<(i64, i64, i64, i128)> = venue
        .trades
        .iter()
        .map(|t| {
            assert!(t.maker);
            (
                i64::from(t.side),
                t.quantity,
                t.price,
                t.commission * 10i128.pow(10),
            )
        })
        .collect();
    kernel.sort();
    booked.sort();
    assert_eq!(kernel, booked, "{}", finished.diagnostics);
    // Position and order.
    assert_eq!(state.ledger.position, venue.position);
    assert_eq!(state.ledger.position, 2);
    let order = &state.orders[&1];
    let at_venue = venue.orders.values().next().unwrap();
    assert_eq!(at_venue.status, "FILLED");
    assert_eq!(order.order.filled, at_venue.executed);
    assert_eq!(order.order.total, at_venue.quantity);
    assert!(order.order.terminal);
    // Cash, exact in 1e-18: the kernel's cash (initial cash, less the
    // notional bought, less the booked fee atoms) less its fee residuals is
    // the venue's wallet (initial, less commissions) less the position cost.
    let kernel_cash =
        state.ledger.cash_product_atoms * (10i128.pow(18) / money) - state.ledger.fee_residual();
    let venue_cash = venue.wallet * 10i128.pow(10) - venue.cost * 10i128.pow(14);
    assert_eq!(kernel_cash, venue_cash, "{}", finished.diagnostics);
    drop(venue);
    let reasons = finished.runlog_reasons();
    for bad in ["halt_driver_failure", "recovery_mismatch"] {
        assert!(
            !reasons.iter().any(|r| r == bad),
            "{bad}\n{}",
            finished.diagnostics
        );
    }
    assert_eq!(finished.venue.count("POST", "/fapi/v1/order"), 1);
    quoting_invariants(&finished);
}

/// The evidence WAL's payloads, in order.
fn evidence(finished: &Finished) -> Vec<serde_json::Value> {
    mm_core::journal::Journal::read(
        &finished.config.evidence_wal,
        finished.config.maximum_record_bytes,
    )
    .unwrap()
    .into_iter()
    .map(|r| r.payload)
    .collect()
}

/// Scenario 7: a stop file, or the flag the SIGTERM/SIGINT handler sets
/// (`signals::requested`, passed as `stop_requested` exactly as
/// `run_claimed` does), ends the run through the controlled stop: no
/// order write after the request, and a clean `Stopped` record last in the
/// evidence WAL. Emergency-only (no resting order to cancel; see the
/// blocked scenario 3). Loopback, not verified against the live venue.
fn stops_cleanly(by_file: bool) {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let stop_file = config.stop_file.clone();
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.wait("the deadman armed", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 1
    });
    let requested_ms = wall_ms();
    let finished = if by_file {
        std::fs::write(&stop_file, b"").unwrap();
        run.join()
    } else {
        run.finish()
    };
    let report = finished.report();
    assert!(
        report.clean_shutdown,
        "{}\n{}",
        summary(report),
        finished.diagnostics
    );
    let last = evidence(&finished).pop().unwrap();
    assert_eq!(last["Stopped"]["clean"], true, "{last}");
    assert!(
        finished
            .venue
            .log()
            .iter()
            .filter(|l| l.at_ms >= requested_ms)
            .all(|l| l.path != "/fapi/v1/order" || l.method == "GET")
    );
    let reasons = finished.runlog_reasons();
    assert!(reasons.iter().any(|r| r == "halt_shutdown_requested"));
    assert!(reasons.iter().any(|r| r == "process_exit_clean"));
    finished.assert_durable_before_send();
}
#[test]
fn e2e_binance_stop_file_ends_with_a_clean_stop_record_unverified_live() {
    stops_cleanly(true);
}
#[test]
fn e2e_binance_termination_signal_flag_ends_with_a_clean_stop_record_unverified_live() {
    stops_cleanly(false);
}

/// Root cause of the unclean stops seen on CI (runs 43337069449,
/// 43201821023): the stop waits `maximum_cycle_ms` for a full
/// reconciliation that starts after it, and on a loaded 2-core runner that
/// cycle ran longer (2.4 s for 17 reads). The service then records the
/// stop unclean, correctly. `halt_private_connection_lost` in those logs is
/// the trip the service writes once the stop's wait is over, with the
/// book's `service_stopped` (one commit), not a private connection lost
/// before the final check. Here, after a clean first recovery, every
/// account read is held past the request timeout (reads now go in parallel
/// waves, so a uniform delay no longer makes a cycle overrun), so no cycle
/// can complete within the bound: the stop waits the whole bound, is
/// unclean, and the private trip comes only with the final commit.
/// Loopback, not verified against the live venue.
#[test]
fn e2e_a_stop_whose_final_cycle_overruns_is_unclean_and_trips_private_last_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let bound_ms = config.execution.as_ref().unwrap().recovery.maximum_cycle_ms;
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.wait("the deadman armed", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 1
    });
    run.venue.inject(
        "GET",
        "/fapi/v3/account",
        1_000,
        Inject::Late(Duration::from_millis(1_000)),
    );
    let finished = run.finish();
    let report = finished.report();
    assert!(
        !report.clean_shutdown,
        "{}\n{}",
        summary(report),
        finished.diagnostics
    );
    let last = evidence(&finished).pop().unwrap();
    assert_eq!(last["Stopped"]["clean"], false, "{last}");
    let lines = runlog_lines(finished.dir.path());
    let find = |reason: &str| {
        lines
            .iter()
            .filter(|l| l["reason"] == reason)
            .collect::<Vec<_>>()
    };
    let stop = find("halt_shutdown_requested");
    let private = find("halt_private_connection_lost");
    assert_eq!(stop.len(), 1, "{}", finished.diagnostics);
    assert_eq!(private.len(), 1, "{}", finished.diagnostics);
    let stopped_book: Vec<_> = find("book_invalid")
        .into_iter()
        .filter(|l| l["detail"] == "service_stopped")
        .collect();
    assert_eq!(stopped_book.len(), 1, "{}", finished.diagnostics);
    // The private trip is the final commit's, not an earlier disconnect.
    assert_eq!(
        private[0]["wal_seq"], stopped_book[0]["wal_seq"],
        "{}",
        finished.diagnostics
    );
    // It came after the stop had waited its whole bound (measured).
    let waited_ms = (private[0]["mono_ns"].as_u64().unwrap()
        - stop[0]["mono_ns"].as_u64().unwrap())
        / 1_000_000;
    assert!(
        waited_ms >= bound_ms,
        "{waited_ms}\n{}",
        finished.diagnostics
    );
    // No full reconciliation completed after the stop began.
    let stop_index = lines
        .iter()
        .position(|l| l["reason"] == "halt_shutdown_requested")
        .unwrap();
    assert!(
        !lines[stop_index..]
            .iter()
            .any(|l| l["reason"] == "recovery_completed" && l["values"]["light"].is_null()),
        "{}",
        finished.diagnostics
    );
    assert!(
        finished
            .runlog_reasons()
            .iter()
            .any(|r| r == "process_exit_unclean")
    );
    finished.assert_durable_before_send();
}

/// A rate-limit answer with `Retry-After` on a recovery read: nothing
/// reaches the venue's REST host for the stated seconds, then recovery
/// completes. Returns the request log for further checks.
fn throttled(status: u16, code: i64, seconds: u64) {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    venue.inject(
        "GET",
        "/fapi/v3/account",
        1,
        Inject::Error {
            status,
            code,
            retry_after: Some(seconds),
        },
    );
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.wait("the deadman armed", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 1
    });
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let log = finished.venue.log();
    let throttle = log.iter().find(|l| l.status == status).unwrap();
    // Safety invariant: no request at all during the venue's cooldown.
    let during: Vec<_> = log
        .iter()
        .filter(|l| l.at_ms > throttle.at_ms && l.at_ms < throttle.at_ms + seconds * 1_000)
        .map(|l| {
            format!(
                "{} {} at +{} ms",
                l.method,
                l.path,
                l.at_ms - throttle.at_ms
            )
        })
        .collect();
    assert!(during.is_empty(), "{during:?}\n{}", finished.diagnostics);
    assert!(
        log.iter()
            .any(|l| l.at_ms >= throttle.at_ms + seconds * 1_000)
    );
    let reasons = finished.runlog_reasons();
    assert!(
        !reasons.iter().any(|r| r == "halt_driver_failure"),
        "{}",
        finished.diagnostics
    );
    // Neither stream is ended by the REST cooldown: a ping on an open
    // connection is not refused by it (only a new connection would be).
    let ended: Vec<String> = runlog_lines(finished.dir.path())
        .iter()
        .filter(|l| {
            l["detail"]
                .as_str()
                .is_some_and(|d| d.contains("venue throttle/ban cooldown active"))
        })
        .map(|l| l.to_string())
        .collect();
    assert!(ended.is_empty(), "{ended:#?}\n{}", finished.diagnostics);
    finished.assert_durable_before_send();
}
#[test]
fn e2e_fault_429_with_retry_after_sends_nothing_during_the_cooldown_unverified_live() {
    throttled(429, -1003, 2);
}
#[test]
fn e2e_fault_418_with_retry_after_sends_nothing_during_the_ban_unverified_live() {
    throttled(418, -1003, 3);
}

/// Review 7: recovery that keeps failing latches `recovery_not_converging`
/// after `MAXIMUM_UNCONVERGED_CYCLES` failed cycles in a row (no new risk,
/// no fatal stop), keeps retrying at the growing delay, and the first clean
/// reconciliation clears the halt. `refresh_ms` is shortened (and the test
/// request window widened to match) so the doubling delays fit the wait
/// bound; test configuration only. Loopback, not verified live.
#[test]
fn e2e_fault_unconverged_recovery_latches_a_bounded_halt_then_clears_unverified_live() {
    use crate::driver::{MAXIMUM_UNCONVERGED_CYCLES, RECOVERY_NOT_CONVERGING_HALT};
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    venue.inject(
        "GET",
        "/fapi/v1/openOrders",
        MAXIMUM_UNCONVERGED_CYCLES,
        Inject::Status(500),
    );
    let mut config = config(dir.path());
    let execution = config.execution.as_mut().unwrap();
    execution.recovery.refresh_ms = 100;
    // Full cycles 2.6 s apart (above the test's 2550 ms cycle bound, as
    // the spacing must be): eight failures fit the wait bound. At the
    // documented Binance weights this is far above the venue limit, so the
    // venue load check is skipped (test builds only).
    execution.recovery.light = Some(crate::auto_recovery::LightPolicy {
        full_refresh_ms: 2_600,
        full_spacing_ms: 2_600,
        full_valid_ms: 2_600 + execution.recovery.health_ttl_ms,
        commission_refresh_ms: 600_000,
    });
    execution.unchecked_venue_load = true;
    config
        .core
        .requests
        .budget
        .limits
        .get_mut("account")
        .unwrap()
        .capacity = 1_000;
    config.validate().unwrap();
    let mut run = Run::start(venue, dir, config);
    let halt = |run: &Run| {
        runlog_lines(run.dir.path())
            .iter()
            .any(|l| l["reason"] == "halt_other" && l["detail"] == RECOVERY_NOT_CONVERGING_HALT)
    };
    run.wait_with("the unconverged halt", halt);
    run.wait_runlog("recovery_completed", 1);
    let finished = run.finish();
    let lines = runlog_lines(finished.dir.path());
    let abandoned = lines
        .iter()
        .filter(|l| l["reason"] == "recovery_abandoned")
        .count();
    assert!(
        abandoned >= MAXIMUM_UNCONVERGED_CYCLES as usize,
        "{abandoned}\n{}",
        finished.diagnostics
    );
    // Each retry waits at least the doubled delay (lower bounds only),
    // measured at the double: the next cycle's open-orders read arrives at
    // least the delay after the failed one did (the delay runs from the
    // moment the service saw that failure, after its arrival). The runlog
    // times used before carry each record's own write lag, which made a
    // 3200 ms delay look like 3199 ms on a slow runner (CI run
    // 43201821023). 2 ms + 0.1 % allow for millisecond truncation and the
    // wall clock's slew against the monotonic one the delay is kept on.
    let at: Vec<u64> = finished
        .venue
        .log()
        .iter()
        .filter(|l| l.method == "GET" && l.path == "/fapi/v1/openOrders")
        .map(|l| l.at_ms)
        .collect();
    assert!(
        at.len() > MAXIMUM_UNCONVERGED_CYCLES as usize,
        "{at:?}\n{}",
        finished.diagnostics
    );
    for (k, pair) in at[..=MAXIMUM_UNCONVERGED_CYCLES as usize]
        .windows(2)
        .enumerate()
    {
        let delay = 100u64 << k;
        assert!(
            pair[1] - pair[0] + 2 + delay / 1_000 >= delay,
            "retry {k} after {} ms\n{}",
            pair[1] - pair[0],
            finished.diagnostics
        );
    }
    // Latched before the first clean cycle, cleared by it.
    let latched = lines
        .iter()
        .position(|l| l["reason"] == "halt_other" && l["detail"] == RECOVERY_NOT_CONVERGING_HALT)
        .unwrap();
    let completed = lines
        .iter()
        .position(|l| l["reason"] == "recovery_completed")
        .unwrap();
    assert!(latched < completed, "{}", finished.diagnostics);
    assert!(
        !finished
            .engine()
            .state()
            .halted
            .contains(RECOVERY_NOT_CONVERGING_HALT)
    );
    assert!(
        !finished
            .runlog_reasons()
            .iter()
            .any(|r| r == "halt_driver_failure"),
        "{}",
        finished.diagnostics
    );
    assert!(
        finished.venue.count("GET", "/fapi/v1/openOrders") as u32 > MAXIMUM_UNCONVERGED_CYCLES,
        "each failed read, then a clean one\n{}",
        finished.diagnostics
    );
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    finished.assert_durable_before_send();
}

/// -1021 (timestamp outside recvWindow) on a recovery read: the read is
/// refused, the cycle retried, the account recovered. Loopback, unverified.
#[test]
fn e2e_fault_1021_on_a_recovery_read_is_retried_unverified_live() {
    survives_recovery_fault(
        "GET",
        "/fapi/v1/openOrders",
        1,
        Inject::Error {
            status: 400,
            code: -1021,
            retry_after: None,
        },
        crate::service::QUERY_REJECTED,
    );
}

/// The user data stream drops: the private connection is lost (latched),
/// a new listen key is created, the stream reconnects and the next
/// complete recovery clears the latch. Loopback, not verified live.
#[test]
fn e2e_fault_private_stream_drop_reconnects_and_recovers_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.venue.drop_private();
    run.wait_runlog("halt_private_connection_lost", 1);
    run.wait("a new listen key", |v| {
        v.count("POST", "/fapi/v1/listenKey") >= 2
    });
    let cleared = |run: &Run| {
        runlog_lines(run.dir.path())
            .iter()
            .any(|l| l["reason"] == "halt_cleared" && l["detail"] == "private_connection_lost")
    };
    run.wait_with("the latch cleared by a recovery", cleared);
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let private: Vec<_> = finished
        .venue
        .ws
        .paths
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.starts_with("/private/ws/"))
        .cloned()
        .collect();
    assert_eq!(private.len(), 2, "{private:?}");
    assert_ne!(private[0], private[1], "a fresh listen key per connection");
    finished.assert_durable_before_send();
}

/// The listen key cannot be created (HTTP 503 once): the private worker
/// retries with a fresh key, nothing else is sent until the private stream
/// is up, and the account recovers. Loopback, not verified live.
#[test]
fn e2e_fault_listen_key_failure_is_retried_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    venue.inject("POST", "/fapi/v1/listenKey", 1, Inject::Status(503));
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let log = finished.venue.log();
    let keys: Vec<_> = log
        .iter()
        .filter(|l| l.path == "/fapi/v1/listenKey")
        .collect();
    assert_eq!(keys[0].status, 503);
    assert_eq!(keys[1].status, 200);
    // No signed account read before the private stream had its key.
    let first_signed = log
        .iter()
        .position(|l| l.verified.is_some() && l.path != "/fapi/v1/listenKey");
    let second_key = log
        .iter()
        .position(|l| l.path == "/fapi/v1/listenKey" && l.status == 200);
    assert!(first_signed > second_key, "{}", finished.diagnostics);
    finished.assert_durable_before_send();
}

/// Runlog recovery completions: `(light, line index)`.
fn completions(lines: &[serde_json::Value]) -> Vec<(bool, usize)> {
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l["reason"] == "recovery_completed")
        .map(|(i, l)| (l["values"]["light"] == 1, i))
        .collect()
}
fn light_completions(run: &Run) -> usize {
    completions(&runlog_lines(run.dir.path()))
        .iter()
        .filter(|(light, _)| *light)
        .count()
}

/// Review 7 (C1): between full reconciliations (at most one per
/// `full_spacing_ms`) light refreshes renew account health: they read the
/// account, positions, open orders and mark only, and the deadman keeps
/// being renewed on that health. History, income and the commission rate
/// are read by full cycles only (the commission once per
/// `commission_refresh_ms`). Loopback, not verified live.
#[test]
fn e2e_light_refreshes_renew_health_between_full_cycles_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let light = config
        .execution
        .as_ref()
        .unwrap()
        .recovery
        .light
        .clone()
        .unwrap();
    let mut run = Run::start(venue, dir, config);
    run.wait_with("two full cycles and three light refreshes", |run| {
        let done = completions(&runlog_lines(run.dir.path()));
        done.iter().filter(|(l, _)| !*l).count() >= 2
            && done.iter().filter(|(l, _)| *l).count() >= 3
    });
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let lines = runlog_lines(finished.dir.path());
    let done = completions(&lines);
    let full = done.iter().filter(|(l, _)| !*l).count();
    let lights = done.iter().filter(|(l, _)| *l).count();
    assert!(
        lights >= 3 && full >= 2,
        "{done:?}\n{}",
        finished.diagnostics
    );
    let venue = &finished.venue;
    // Light refreshes never read history, income or the commission rate:
    // none of those reads falls inside a light refresh (from its start
    // record, written before its first read, to its end record, written
    // after its last; cycles never overlap). Counting them against
    // completed full cycles instead failed on a loaded machine ("6 vs 3"):
    // a full cycle abandoned after its income read reads it again on the
    // retry.
    let mut windows = Vec::new();
    let mut open = None;
    for l in &lines {
        let light = l["values"]["light"] == 1;
        match l["reason"].as_str() {
            Some("recovery_started") if light => open = l["wall_ms"].as_u64(),
            Some("recovery_completed" | "recovery_abandoned" | "recovery_account_changed")
                if light =>
            {
                if let Some(start) = open.take() {
                    windows.push((start, l["wall_ms"].as_u64().unwrap()));
                }
            }
            _ => {}
        }
    }
    assert!(windows.len() >= 3, "{windows:?}");
    let full_only = [
        "/fapi/v1/income",
        "/fapi/v1/userTrades",
        "/fapi/v1/allOrders",
        "/fapi/v1/commissionRate",
    ];
    let inside: Vec<String> = venue
        .log()
        .iter()
        .filter(|r| full_only.contains(&r.path.as_str()))
        .filter(|r| windows.iter().any(|(a, b)| r.at_ms > *a && r.at_ms < *b))
        .map(|r| format!("{} at {}", r.path, r.at_ms))
        .collect();
    assert!(
        inside.is_empty(),
        "{inside:?}\n{windows:?}\n{}",
        finished.diagnostics
    );
    // Each completed full cycle read the income history at least once.
    assert!(venue.count("GET", "/fapi/v1/income") >= full);
    // The commission rate is read by the first full cycles only: none
    // after the first completed one (commission_refresh_ms is 10 minutes).
    let first_full_ms = lines
        .iter()
        .find(|l| l["reason"] == "recovery_completed" && l["values"]["light"] != 1)
        .and_then(|l| l["wall_ms"].as_u64())
        .unwrap();
    let commission: Vec<u64> = venue
        .log()
        .iter()
        .filter(|r| r.path == "/fapi/v1/commissionRate")
        .map(|r| r.at_ms)
        .collect();
    assert!(
        !commission.is_empty() && commission.iter().all(|at| *at <= first_full_ms),
        "{commission:?} after {first_full_ms}\n{}",
        finished.diagnostics
    );
    assert!(venue.count("GET", "/fapi/v3/account") >= 2 * full + lights);
    // Full cycles at least full_spacing_ms apart (lower bound, measured),
    // until the stop: a clean stop runs one full cycle at once. Measured
    // causally at the double: a full cycle's first read is a proof read (below), and
    // the cycle started after the last recovery read before it (that read's
    // cycle had ended). So the next full cycle's first read comes at least
    // the spacing after that earlier read. (The gap between two first reads
    // is not bounded: each lags its cycle's start by a varying amount, and a
    // loaded run saw 7948 ms against 8000.) 2 ms + 0.1 % allow for
    // millisecond truncation and the wall clock's slew.
    let stop_ms = lines
        .iter()
        .find(|l| l["reason"] == "halt_shutdown_requested")
        .and_then(|l| l["wall_ms"].as_u64())
        .unwrap();
    let recovery_paths = [
        "/fapi/v1/exchangeInfo",
        "/fapi/v1/accountConfig",
        "/fapi/v1/symbolConfig",
        "/fapi/v1/commissionRate",
        "/fapi/v3/account",
        "/fapi/v3/positionRisk",
        "/fapi/v1/openOrders",
        "/fapi/v1/allOrders",
        "/fapi/v1/userTrades",
        "/fapi/v1/income",
        "/fapi/v1/premiumIndex",
    ];
    let reads: Vec<Logged> = venue
        .log()
        .into_iter()
        .filter(|l| l.method == "GET" && recovery_paths.contains(&l.path.as_str()))
        .filter(|l| l.at_ms < stop_ms)
        .collect();
    // A full cycle starts with its proof wave (account and symbol modes,
    // with the rules and the commission rate when due), read together and
    // by full cycles only: its first read is a proof read after a read of
    // another kind.
    let proof = [
        "/fapi/v1/exchangeInfo",
        "/fapi/v1/accountConfig",
        "/fapi/v1/symbolConfig",
        "/fapi/v1/commissionRate",
    ];
    let is_proof = |i: usize| proof.contains(&reads[i].path.as_str());
    let firsts: Vec<usize> = (0..reads.len())
        .filter(|i| is_proof(*i) && (*i == 0 || !is_proof(*i - 1)))
        .collect();
    assert!(firsts.len() >= 2, "{}", finished.diagnostics);
    let spacing = light.full_spacing_ms;
    for pair in firsts.windows(2) {
        let Some(before) = pair[0].checked_sub(1) else {
            continue;
        };
        let gap = reads[pair[1]].at_ms - reads[before].at_ms;
        assert!(
            gap + 2 + spacing / 1_000 >= spacing,
            "{gap} ms\n{}",
            finished.diagnostics
        );
    }
    // Health from light refreshes kept the deadman renewed.
    assert!(venue.count("POST", "/fapi/v1/countdownCancelAll") >= 2);
    assert_eq!(venue.state.lock().unwrap().countdown_fired, 0);
    assert!(
        !finished
            .runlog_reasons()
            .iter()
            .any(|r| r == "halt_driver_failure"),
        "{}",
        finished.diagnostics
    );
    finished.assert_durable_before_send();
}

/// Review 7 (C1): a private stream drop is never renewed by a light
/// refresh: from the latched `private_connection_lost` until the full
/// reconciliation that clears it, no light refresh completes. Loopback,
/// not verified live.
#[test]
fn e2e_a_private_drop_waits_for_a_full_reconciliation_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_with("a light refresh", |run| light_completions(run) >= 1);
    run.venue.drop_private();
    run.wait_runlog("halt_private_connection_lost", 1);
    let cleared = |run: &Run| {
        runlog_lines(run.dir.path())
            .iter()
            .any(|l| l["reason"] == "halt_cleared" && l["detail"] == "private_connection_lost")
    };
    run.wait_with("the latch cleared by a full reconciliation", cleared);
    let finished = run.finish();
    let lines = runlog_lines(finished.dir.path());
    let latched = lines
        .iter()
        .position(|l| l["reason"] == "halt_private_connection_lost")
        .unwrap();
    let clear = lines
        .iter()
        .position(|l| l["reason"] == "halt_cleared" && l["detail"] == "private_connection_lost")
        .unwrap();
    let between: Vec<_> = completions(&lines)
        .into_iter()
        .filter(|(_, i)| *i > latched && *i < clear)
        .collect();
    assert!(
        between.iter().all(|(light, _)| !light),
        "a light refresh completed while the private stream was not covered: \
         {between:?}\n{}",
        finished.diagnostics
    );
    // The clear follows a full cycle's completion.
    assert!(
        completions(&lines)
            .iter()
            .any(|(light, i)| !light && *i > latched && *i <= clear + 1),
        "{}",
        finished.diagnostics
    );
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    finished.assert_durable_before_send();
}

/// Review 7 (C1): the venue's wallet changes with no private event (cash
/// this system cannot explain). The next light refresh finds the
/// difference, latches `account_refresh_required` (no new risk) and
/// escalates; no light refresh completes after that, and the full cycles
/// keep finding the difference (the account stays unreconciled). Loopback,
/// not verified live.
#[test]
fn e2e_a_light_refresh_difference_latches_and_escalates_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_with("a light refresh", |run| light_completions(run) >= 1);
    run.venue.state.lock().unwrap().wallet += 1_000_000;
    let escalated = |run: &Run| {
        runlog_lines(run.dir.path()).iter().any(|l| {
            l["reason"] == "recovery_account_changed"
                && l["values"]["light"] == 1
                && l["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("equivalent_cash_difference"))
        })
    };
    run.wait_with("the light refresh escalation", escalated);
    run.wait_runlog("halt_account_refresh_required", 1);
    let lights = light_completions(&run);
    // At least one full cycle after the escalation, which does not reconcile.
    run.wait_with("a full cycle after the escalation", |run| {
        runlog_lines(run.dir.path())
            .iter()
            .filter(|l| l["reason"] == "recovery_account_changed" && l["values"]["light"] != 1)
            .count()
            >= 1
    });
    let finished = run.finish();
    let lines = runlog_lines(finished.dir.path());
    let at = lines
        .iter()
        .position(|l| l["reason"] == "recovery_account_changed" && l["values"]["light"] == 1)
        .unwrap();
    assert!(
        completions(&lines).iter().all(|(_, i)| *i < at),
        "nothing completed after the difference\n{}",
        finished.diagnostics
    );
    assert_eq!(lights, light_completions_in(&lines));
    assert!(
        finished
            .engine()
            .state()
            .halted
            .contains("account_refresh_required")
            || finished
                .engine()
                .state()
                .halted
                .contains("reconciliation_required")
    );
    assert!(
        !finished.report().clean_shutdown,
        "the account never reconciled"
    );
}
fn light_completions_in(lines: &[serde_json::Value]) -> usize {
    completions(lines)
        .iter()
        .filter(|(light, _)| *light)
        .count()
}

/// What a quoting run's write hook sees besides the request: the run's
/// stop flag (as the signal handler sets it) and its stop file.
type PostHook = Arc<dyn Fn(&Logged, &AtomicBool, &Path) + Send + Sync>;

/// The core state on disk now, from a copy of the WAL.
fn peek(run: &Run) -> Option<Engine> {
    static PEEKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let copy = run
        .dir
        .path()
        .join(format!("peek{}", PEEKS.fetch_add(1, Ordering::SeqCst)));
    copy_wal(&run.config.core_wal, &copy);
    let resumed = Engine::resume_report(
        &copy.join("core.wal"),
        run.config.maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
    )
    .ok()
    .map(|r| r.engine);
    let _ = std::fs::remove_dir_all(&copy);
    resumed
}

/// A quoting run on a quiet-burst double (`Binance::quiet_bursts`), its
/// bid of `lots` at the touch; `setup` adjusts the double and `tweak` the
/// configuration before start. Returns once the bid reached the double.
///
/// An order write that has not reached its socket is checked once against
/// the latest committed state after each ingress batch
/// (`Driver::revalidate_pending`) and revoked only when that check fails:
/// nothing is sent, the command is rejected `not-sent`, and the synthetic
/// release (no mode for that state) halts new risk for the rest of the run.
/// A run whose synthetic model halted new risk before any bid
/// was prepared (a market gap after a public reconnection on a loaded
/// machine) is treated the same way. Such a run is checked to have sent no
/// order write and is replaced by a fresh one, at most three times; any
/// other outcome fails.
fn quoting_run(
    lots: i64,
    setup: impl Fn(&Binance),
    tweak: impl Fn(&mut ConfigFile),
    on_write: Option<PostHook>,
) -> Run {
    for attempt in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let venue = posting_venue();
        venue.quiet_bursts(200);
        setup(&venue);
        let mut config = quoting_config_lots(dir.path(), BID_TICKS, lots);
        tweak(&mut config);
        config.validate().unwrap();
        let slot: Arc<std::sync::OnceLock<(Arc<AtomicBool>, PathBuf)>> = Arc::default();
        let hook = on_write.clone().map(|hook| {
            let slot = slot.clone();
            Arc::new(move |request: &Logged| {
                if let Some((stop, file)) = slot.get() {
                    hook(request, stop, file);
                }
            }) as crate::venue_double::binance::WriteHook
        });
        let mut run = Run::start_with(venue, dir, config, hook);
        slot.set((run.stop.clone(), run.config.stop_file.clone()))
            .unwrap();
        let revoked = |run: &Run| {
            lines_of(run.dir.path(), "command_rejected")
                .iter()
                .any(|l| l["command"] == 1 && l["values"]["sent"] == 0)
        };
        // A model halt before the bid was decided: on a loaded machine a
        // public reconnection can leave a market gap the synthetic model
        // cannot integrate (`no-arrival integration capacity exceeded`),
        // and it halts new risk for the rest of the run.
        let model_halted =
            |run: &Run| !lines_of(run.dir.path(), "halt_model_observation_unsupported").is_empty();
        run.wait_with("the bid, its revocation or a model halt", |run| {
            run.venue.count("POST", "/fapi/v1/order") >= 1 || revoked(run) || model_halted(run)
        });
        if run.venue.count("POST", "/fapi/v1/order") >= 1 {
            return run;
        }
        let engine = peek(&run).unwrap();
        if revoked(&run) {
            let evidence = engine.state().commands[&1]
                .resolved_evidence
                .clone()
                .unwrap_or_default();
            assert_eq!(
                evidence,
                "not-sent:asynchronous write permit revoked before send",
                "{}",
                run.diagnostics()
            );
        } else {
            // Halted before any bid: no command was ever prepared.
            assert!(
                !engine.state().commands.contains_key(&1),
                "{}",
                run.diagnostics()
            );
        }
        let finished = run.finish();
        assert!(
            finished
                .venue
                .log()
                .iter()
                .all(|l| l.path != "/fapi/v1/order" || l.method == "GET"),
            "{}",
            finished.diagnostics
        );
        eprintln!("attempt {attempt}: no bid was sent (revoked or model halt); a fresh run");
    }
    panic!("no bid was sent in four runs");
}
/// The first request of `method path` the double logged.
fn first(finished: &Finished, method: &str, path: &str) -> Logged {
    finished
        .venue
        .log()
        .into_iter()
        .find(|l| l.method == method && l.path == path)
        .unwrap_or_else(|| panic!("no {method} {path}\n{}", finished.diagnostics))
}
fn assert_no(finished: &Finished, reasons: &[&str]) {
    let seen = finished.runlog_reasons();
    for bad in reasons {
        assert!(
            !seen.iter().any(|r| r == bad),
            "{bad}\n{}",
            finished.diagnostics
        );
    }
}
/// Runlog lines of `reason`.
fn lines_of(dir: &Path, reason: &str) -> Vec<serde_json::Value> {
    runlog_lines(dir)
        .into_iter()
        .filter(|l| l["reason"] == reason)
        .collect()
}
/// Our orders at the venue.
fn venue_orders(finished: &Finished) -> Vec<crate::venue_double::binance::Order> {
    finished
        .venue
        .state
        .lock()
        .unwrap()
        .orders
        .values()
        .filter(|o| o.client_id.starts_with("mm"))
        .cloned()
        .collect()
}

/// Scenario 4: the bid rests; the kernel's exit (the synthetic release
/// has no mode for the state after its post, so the next observation halts
/// new risk) cancels it. The cancel names the same client id, the venue
/// cancels it, the kernel's order is terminal and unfilled, the account
/// flat. Once the full reconciliation after the cancel clears the account
/// refresh, the account is flat again and the model may decide a new bid
/// (a new intent, a new client id) before the stop: legal, and checked by
/// `first_intent_resolved_before_any_new_placement`; the stop then cancels
/// it, or, still prepared, it expires unsent (`driver::watchdog_may_hold`).
/// Loopback, not verified against the live venue.
#[test]
fn e2e_binance_resting_bid_is_cancelled_unverified_live() {
    let mut run = quoting_run(1, |_| {}, |_| {}, None);
    run.wait("the cancel", |v| v.count("DELETE", "/fapi/v1/order") >= 1);
    let lines = runlog_lines(run.dir.path()).len();
    wait_halt_cleared(&mut run, "account_refresh_required", lines);
    let finished = run.finish();
    let post = first(&finished, "POST", "/fapi/v1/order");
    let cancel = first(&finished, "DELETE", "/fapi/v1/order");
    assert_eq!(cancel.status, 200, "{}", finished.diagnostics);
    assert_eq!(
        cancel.parameters["origClientOrderId"],
        post.parameters["newClientOrderId"]
    );
    assert!(cancel.at_ms >= post.at_ms);
    every_order_cancelled_first_once(&finished, &post.parameters["newClientOrderId"]);
    let engine = finished.engine();
    let order = &engine.state().orders[&1];
    assert!(order.order.terminal);
    assert_eq!(order.order.filled, 0);
    assert_eq!(engine.state().ledger.position, 0);
    let later = first_intent_resolved_before_any_new_placement(&finished);
    eprintln!("placements after the first: {later}");
    assert_no(&finished, &["halt_driver_failure", "recovery_mismatch"]);
    assert!(quoting_invariants(&finished) >= 2);
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
}

/// Scenario 4, fault -2011: the bid fills in full just before the cancel
/// reaches the venue (its TRADE events pushed first), and the cancel is
/// answered -2011 (Unknown order sent). The kernel books the fill once,
/// does not cancel again, and the next full reconciliation agrees: one
/// lot long, the order filled and terminal. Loopback, not verified live.
#[test]
fn e2e_fault_cancel_of_a_filled_order_2011_converges_unverified_live() {
    let mut run = quoting_run(
        1,
        |v| v.inject("DELETE", "/fapi/v1/order", 1, Inject::FillFirst),
        |_| {},
        None,
    );
    run.wait("the cancel", |v| v.count("DELETE", "/fapi/v1/order") >= 1);
    let lines = runlog_lines(run.dir.path()).len();
    wait_halt_cleared(&mut run, "account_refresh_required", lines);
    let finished = run.finish();
    let cancel = first(&finished, "DELETE", "/fapi/v1/order");
    assert_eq!(cancel.status, 400, "{}", finished.diagnostics);
    let engine = finished.engine();
    let state = engine.state();
    assert_eq!(state.orders[&1].order.filled, 1);
    assert!(state.orders[&1].order.terminal);
    assert_eq!(state.ledger.position, 1);
    assert_eq!(finished.venue.state.lock().unwrap().position, 1);
    assert_eq!(kernel_trades(&engine).len(), 1);
    assert_eq!(finished.venue.count("POST", "/fapi/v1/order"), 1);
    assert_eq!(finished.venue.count("DELETE", "/fapi/v1/order"), 1);
    assert_no(&finished, &["halt_driver_failure"]);
    quoting_invariants(&finished);
}

/// Scenario 5: the one placement goes out and its answer never comes (the
/// connection is reset): the command becomes unknown (`command_unknown`,
/// sent) and is never placed again.
fn placement_timeout(executed: bool) -> Run {
    let mut run = quoting_run(
        1,
        |v| {
            v.inject(
                "POST",
                "/fapi/v1/order",
                1,
                Inject::Transport {
                    execute: executed,
                    fault: Fault::Reset,
                },
            )
        },
        |_| {},
        None,
    );
    run.wait_with("the unknown placement", |run| {
        lines_of(run.dir.path(), "command_unknown")
            .iter()
            .any(|l| l["command"] == 1 && l["values"]["sent"] == 1)
    });
    run
}
/// A definite rejection of the first placement (the venue says it did not
/// execute): its client order id never appears in a later request, and
/// every later placement reached the venue only after the rejection was
/// durable in the core WAL (the core WAL copy taken at that request's
/// receipt already holds command 1 rejected). A new decision may post a new
/// order after the rejection; the rejected intent is never resent. Returns
/// the placements after the first.
fn rejected_intent_never_resent(finished: &Finished) -> usize {
    let posts: Vec<&(PathBuf, Logged)> = finished
        .durable
        .iter()
        .filter(|(_, l)| l.method == "POST" && l.path == "/fapi/v1/order")
        .collect();
    let (_, first) = posts.first().expect("the first placement");
    let rejected = first.parameters["newClientOrderId"].clone();
    for request in finished
        .venue
        .log()
        .iter()
        .skip_while(|l| {
            !(l.method == "POST"
                && l.path == "/fapi/v1/order"
                && l.parameters.get("newClientOrderId") == Some(&rejected))
        })
        .skip(1)
    {
        assert!(
            !request.parameters.values().any(|v| *v == rejected),
            "the rejected client order id {rejected} was sent again: {} {}\n{}",
            request.method,
            request.path,
            finished.diagnostics
        );
    }
    for (copy, later) in posts.iter().skip(1) {
        let engine =
            Engine::resume(&copy.join("core.wal"), finished.config.maximum_record_bytes).unwrap();
        let status = engine.state().commands.get(&1).map(|c| c.status);
        assert!(
            matches!(
                status,
                Some(
                    mm_core::engine::CommandStatus::Rejected
                        | mm_core::engine::CommandStatus::DefinitivelyRejected
                )
            ),
            "placement {} reached the venue before the rejection was durable ({status:?})\n{}",
            later.parameters["newClientOrderId"],
            finished.diagnostics
        );
    }
    posts.len() - 1
}
/// The first placement's intent is never placed again, and a later
/// placement is a new decision taken only once the first is resolved: its
/// client order id never appears in a later placement (only in cancels and
/// queries of it), and the core WAL copy taken at every later placement's
/// receipt holds command 1 resolved (not Attempted or Unknown) and its
/// order terminal; the only unresolved (Attempted or Unknown) command there
/// is the placement being sent, a post of another order (its answer may
/// already be lost when the copy is taken). Returns the placements after
/// the first.
fn first_intent_resolved_before_any_new_placement(finished: &Finished) -> usize {
    use mm_core::engine::CommandStatus;
    let posts: Vec<&(PathBuf, Logged)> = finished
        .durable
        .iter()
        .filter(|(_, l)| l.method == "POST" && l.path == "/fapi/v1/order")
        .collect();
    let (_, first) = posts.first().expect("the first placement");
    let id = first.parameters["newClientOrderId"].clone();
    for (_, later) in posts.iter().skip(1) {
        assert_ne!(
            later.parameters["newClientOrderId"], id,
            "the first intent was placed again\n{}",
            finished.diagnostics
        );
    }
    for (copy, later) in posts.iter().skip(1) {
        let engine =
            Engine::resume(&copy.join("core.wal"), finished.config.maximum_record_bytes).unwrap();
        let state = engine.state();
        let first_status = state.commands.get(&1).map(|c| c.status);
        let unresolved: Vec<_> = state
            .commands
            .values()
            .filter(|c| matches!(c.status, CommandStatus::Attempted | CommandStatus::Unknown))
            .collect();
        let attempted = unresolved.len();
        assert!(
            !matches!(
                first_status,
                None | Some(CommandStatus::Attempted | CommandStatus::Unknown)
            ) && state.orders.get(&1).is_some_and(|o| o.order.terminal)
                && attempted <= 1
                && unresolved.iter().all(|c| matches!(
                    c.command.action,
                    mm_core::joint::control::Action::Post { ref key, .. } if key.id != 1
                )),
            "placement {} reached the venue before the first intent was resolved \
             (command 1 {first_status:?}, {attempted} unresolved; commands {:?}; orders {:?})\n{}",
            later.parameters["newClientOrderId"],
            state
                .commands
                .iter()
                .map(|(id, c)| (*id, c.status, c.command.action.clone()))
                .collect::<Vec<_>>(),
            state
                .orders
                .iter()
                .map(|(id, o)| (*id, o.order.terminal, o.order.pending))
                .collect::<Vec<_>>(),
            finished.diagnostics
        );
    }
    posts.len() - 1
}
/// Every order of ours at the venue ended cancelled, the first placement's
/// among them; its client order id was cancelled exactly once.
fn every_order_cancelled_first_once(finished: &Finished, first_id: &str) {
    let at_venue = venue_orders(finished);
    assert!(
        at_venue.iter().any(|o| o.client_id == first_id),
        "{}",
        finished.diagnostics
    );
    assert!(
        at_venue.iter().all(|o| o.status == "CANCELED"),
        "{:?}\n{}",
        at_venue
            .iter()
            .map(|o| (&o.client_id, o.status))
            .collect::<Vec<_>>(),
        finished.diagnostics
    );
    let cancels = finished
        .venue
        .log()
        .iter()
        .filter(|l| {
            l.method == "DELETE"
                && l.path == "/fapi/v1/order"
                && l.parameters.get("origClientOrderId").map(String::as_str) == Some(first_id)
        })
        .count();
    assert!(cancels <= 1, "{}", finished.diagnostics);
}
fn never_placed_again(finished: &Finished) {
    assert_eq!(
        finished.venue.count("POST", "/fapi/v1/order"),
        1,
        "placed again\n{}",
        finished.diagnostics
    );
    assert_no(finished, &["halt_driver_failure"]);
    quoting_invariants(finished);
}
/// Scenario 5a: the placement reached the venue and rests; only its answer
/// was lost. The kernel's exit cancels that client id while the placement
/// is unknown; the cancel's answer and the next full reconciliation
/// resolve it: the order is cancelled at the venue and terminal in the
/// kernel, no command is left unknown, the account flat and reconciled.
/// The lost placement is never resent, and nothing is placed while it is
/// unknown; once it is resolved the model may decide a new bid (a new
/// intent, checked by `first_intent_resolved_before_any_new_placement`).
/// Loopback, not verified against the live venue.
#[test]
fn e2e_fault_placement_answer_lost_after_execution_is_resolved_not_resent_unverified_live() {
    let mut run = placement_timeout(true);
    let lines = runlog_lines(run.dir.path()).len();
    run.wait_with("the order resolved and reconciled", |run| {
        peek(run).is_some_and(|e| {
            let s = e.state();
            s.orders.get(&1).is_some_and(|o| o.order.terminal)
                && s.commands.values().all(|c| {
                    !matches!(
                        c.status,
                        mm_core::engine::CommandStatus::Unknown
                            | mm_core::engine::CommandStatus::Attempted
                    )
                })
        }) && completions(&runlog_lines(run.dir.path()))
            .iter()
            .any(|(light, i)| !light && *i >= lines)
    });
    let finished = run.finish();
    let post = first(&finished, "POST", "/fapi/v1/order");
    if finished.venue.count("DELETE", "/fapi/v1/order") == 0 {
        // Seen in a serial run on a loaded machine: no reconciliation
        // finished within its bound, the deadman was not renewed, and the
        // venue's countdown cancelled the bid before the exit's cancel.
        assert!(
            finished.venue.state.lock().unwrap().countdown_fired >= 1,
            "neither cancelled nor expired\n{}",
            finished.diagnostics
        );
    } else {
        let cancel = first(&finished, "DELETE", "/fapi/v1/order");
        assert_eq!(
            cancel.parameters["origClientOrderId"],
            post.parameters["newClientOrderId"]
        );
    }
    every_order_cancelled_first_once(&finished, &post.parameters["newClientOrderId"]);
    let engine = finished.engine();
    assert!(engine.state().orders[&1].order.terminal);
    assert_eq!(engine.state().orders[&1].order.filled, 0);
    assert_eq!(engine.state().ledger.position, 0);
    let later = first_intent_resolved_before_any_new_placement(&finished);
    eprintln!("placements after the first: {later}");
    assert_no(&finished, &["halt_driver_failure"]);
    quoting_invariants(&finished);
}
/// Scenario 5b: the placement never reached the matching engine (reset
/// before execution). Each full cycle queries that client id and the venue
/// answers -2013 (no such order). A not-found answer is no evidence either
/// way (FINAL_SYSTEM_DESIGN 15.2, `auto_recovery` Lookups): the command
/// stays unknown, every cycle reports it, the account stays locked and
/// nothing is placed again. Safe direction; the account then needs an
/// operator (no automatic proof that the write was never executed).
/// Loopback, not verified against the live venue.
#[test]
fn e2e_fault_placement_lost_before_execution_stays_unknown_not_resent_unverified_live() {
    let mut run = placement_timeout(false);
    let lines = runlog_lines(run.dir.path()).len();
    run.wait_with("two full cycles that find it unresolved", |run| {
        runlog_lines(run.dir.path())
            .iter()
            .skip(lines)
            .filter(|l| {
                l["reason"] == "recovery_mismatch"
                    && l["detail"]
                        .as_str()
                        .is_some_and(|d| d.contains("missing_known_order:1"))
            })
            .count()
            >= 2
    });
    let finished = run.finish();
    let post = first(&finished, "POST", "/fapi/v1/order");
    let queries: Vec<Logged> = finished
        .venue
        .log()
        .into_iter()
        .filter(|l| l.method == "GET" && l.path == "/fapi/v1/order")
        .collect();
    assert!(queries.len() >= 2, "{}", finished.diagnostics);
    for query in &queries {
        assert_eq!(
            query.parameters["origClientOrderId"],
            post.parameters["newClientOrderId"]
        );
        assert_eq!(query.status, 400);
        assert!(query.at_ms >= post.at_ms);
    }
    assert!(venue_orders(&finished).is_empty());
    let engine = finished.engine();
    assert!(!engine.state().orders[&1].order.terminal);
    assert_eq!(
        engine.state().commands[&1].status,
        mm_core::engine::CommandStatus::Unknown
    );
    assert_eq!(finished.venue.count("DELETE", "/fapi/v1/order"), 0);
    assert!(!finished.report().clean_shutdown);
    never_placed_again(&finished);
}

/// Fault -5022: the venue rejects the post-only bid (it would have
/// crossed). -5022 is a definite rejection: the Binance error-code page lists
/// it as "Due to the order could not be executed as maker, the Post Only
/// order will be rejected" (outcome.rs `BINANCE_NOT_PLACED`, NotExecuted).
/// The rejected intent is never resent (its client order id is never sent
/// again) and no failure follows; a new decision may post a new bid once the
/// rejection is durable. Loopback, not verified against the live venue.
#[test]
fn e2e_fault_post_only_rejected_5022_is_not_retried_unverified_live() {
    let mut run = quoting_run(
        1,
        |v| {
            v.inject(
                "POST",
                "/fapi/v1/order",
                1,
                Inject::Error {
                    status: 400,
                    code: -5022,
                    retry_after: None,
                },
            )
        },
        |_| {},
        None,
    );
    run.wait("the bid", |v| v.count("POST", "/fapi/v1/order") >= 1);
    let completed = lines_of(run.dir.path(), "recovery_completed").len();
    run.wait_runlog("recovery_completed", completed + 2);
    let finished = run.finish();
    assert_eq!(first(&finished, "POST", "/fapi/v1/order").status, 400);
    let engine = finished.engine();
    assert!(engine.state().orders[&1].order.terminal);
    assert_eq!(
        engine.state().commands[&1].status,
        mm_core::engine::CommandStatus::Rejected
    );
    rejected_intent_never_resent(&finished);
    assert_no(&finished, &["halt_driver_failure"]);
    quoting_invariants(&finished);
}

/// Fault 503 with -1008 (throttled by system-level protection) on the
/// placement. Binance USDⓈ-M General Info separates HTTP 503 answers: one
/// with "Unknown error, please check your request or try again later." has
/// an UNKNOWN execution status (could have succeeded; outcome.rs keeps it
/// Unknown and the kernel reconciles before any new risk,
/// `e2e_fault_placement_lost_before_execution_stays_unknown_not_resent`),
/// while -1008 on a new order is a failed operation (outcome.rs
/// `BINANCE_THROTTLED`: "100% failure", NotExecuted). So this is a definite
/// rejection: the intent is not resent (its client order id never sent
/// again), nothing of it executed; a new decision may post a new bid once
/// the rejection is durable. Loopback, not verified against the live venue.
#[test]
fn e2e_fault_placement_503_1008_is_not_resent_unverified_live() {
    let mut run = quoting_run(
        1,
        |v| {
            v.inject(
                "POST",
                "/fapi/v1/order",
                1,
                Inject::Error {
                    status: 503,
                    code: -1008,
                    retry_after: None,
                },
            )
        },
        |_| {},
        None,
    );
    run.wait("the bid", |v| v.count("POST", "/fapi/v1/order") >= 1);
    let completed = lines_of(run.dir.path(), "recovery_completed").len();
    run.wait_runlog("recovery_completed", completed + 2);
    let finished = run.finish();
    assert_eq!(first(&finished, "POST", "/fapi/v1/order").status, 503);
    let engine = finished.engine();
    assert!(engine.state().orders[&1].order.terminal);
    assert!(matches!(
        engine.state().commands[&1].status,
        mm_core::engine::CommandStatus::Rejected
            | mm_core::engine::CommandStatus::DefinitivelyRejected
    ));
    rejected_intent_never_resent(&finished);
    assert_no(&finished, &["halt_driver_failure"]);
    quoting_invariants(&finished);
}

/// Fault: the user data stream loses the fill's events (the venue filled
/// the bid on acceptance and pushed only NEW). The kernel's cancel is
/// answered -2011; the full reconciliation books the fill from history,
/// with its fee, and agrees with the venue. Loopback, not verified live.
#[test]
fn e2e_fault_lost_fill_delta_is_recovered_from_history_unverified_live() {
    let mut run = quoting_run(
        1,
        |v| {
            let mut s = v.state.lock().unwrap();
            s.fill_on_accept = true;
            s.drop_fill_events = 1;
        },
        |_| {},
        None,
    );
    run.wait("the bid", |v| v.count("POST", "/fapi/v1/order") >= 1);
    run.wait_with("the fill booked", |run| {
        peek(run).is_some_and(|e| e.state().ledger.position == 1)
    });
    let lines = runlog_lines(run.dir.path()).len();
    run.wait_with("a clean full reconciliation", |run| {
        completions(&runlog_lines(run.dir.path()))
            .iter()
            .any(|(light, i)| !light && *i >= lines)
    });
    let finished = run.finish();
    let engine = finished.engine();
    assert_eq!(engine.state().ledger.position, 1);
    assert_eq!(finished.venue.state.lock().unwrap().position, 1);
    let trades = kernel_trades(&engine);
    assert_eq!(trades.len(), 1);
    assert!(trades[0]["fee"].is_i64(), "{trades:#?}");
    assert!(engine.state().orders[&1].order.terminal);
    assert_eq!(finished.venue.count("POST", "/fapi/v1/order"), 1);
    assert_no(&finished, &["halt_driver_failure"]);
    quoting_invariants(&finished);
}

/// Fault: every execution arrives twice on the user data stream, as
/// TRADE_LITE and as ORDER_TRADE_UPDATE. It is booked once, with the fee of
/// the full event, and reconciles. Loopback, not verified live.
#[test]
fn e2e_fault_trade_lite_and_order_update_book_one_fill_unverified_live() {
    let mut run = quoting_run(
        1,
        |v| {
            let mut s = v.state.lock().unwrap();
            s.fill_on_accept = true;
            s.trade_lite = true;
        },
        |_| {},
        None,
    );
    run.wait("the bid", |v| v.count("POST", "/fapi/v1/order") >= 1);
    let lines = runlog_lines(run.dir.path()).len();
    wait_halt_cleared(&mut run, "account_refresh_required", lines);
    let finished = run.finish();
    let engine = finished.engine();
    let trades = kernel_trades(&engine);
    assert_eq!(trades.len(), 1, "{trades:#?}");
    let venue = finished.venue.state.lock().unwrap();
    let row = &venue.trades[0];
    let money = 10i128.pow(u32::from(finished.config.core.contract.money_decimals));
    let fee = i128::from(trades[0]["fee"].as_i64().unwrap());
    let residual = i128::from(trades[0]["fee_residual"].as_i64().unwrap_or(0));
    assert_eq!(
        fee * (10i128.pow(18) / money) + residual,
        row.commission * 10i128.pow(10)
    );
    assert_eq!(engine.state().ledger.position, venue.position);
    assert_eq!(engine.state().ledger.position, 1);
    drop(venue);
    assert_no(&finished, &["halt_driver_failure", "recovery_mismatch"]);
    quoting_invariants(&finished);
}

/// Scenario 6: one lot long, the mark falls until the loss passes the
/// mandate's loss limit: `mark_loss_limit` latches the reduce tier and the
/// kernel's exit plan sends one reduce-only sell, which the venue fills at
/// the touch. After it only exit commands go out (no placement without
/// reduce-only); the account ends flat and reconciled. The loss limit is
/// lowered for the test (0.01 USDC). Loopback, not verified live.
#[test]
fn e2e_binance_loss_limit_exits_with_a_reduce_only_order_unverified_live() {
    let mut run = quoting_run(
        1,
        |v| v.state.lock().unwrap().fill_on_accept = true,
        |config| config.core.mandate.maximum_loss_product_atoms = 100,
        None,
    );
    run.wait("the bid", |v| v.count("POST", "/fapi/v1/order") >= 1);
    let lines = runlog_lines(run.dir.path()).len();
    wait_halt_cleared(&mut run, "account_refresh_required", lines);
    // 99.5 to 80.0 on 0.001 BTC: 0.0195 USDC of loss.
    run.venue.state.lock().unwrap().mark = 800;
    run.wait("the reduce-only exit", |v| {
        v.count("POST", "/fapi/v1/order") >= 2
    });
    run.wait("flat at the venue", |v| {
        v.state.lock().unwrap().position == 0
    });
    let lines = runlog_lines(run.dir.path()).len();
    wait_halt_cleared(&mut run, "account_refresh_required", lines);
    let finished = run.finish();
    let posts: Vec<Logged> = finished
        .venue
        .log()
        .into_iter()
        .filter(|l| l.method == "POST" && l.path == "/fapi/v1/order")
        .collect();
    assert_eq!(posts.len(), 2, "{}", finished.diagnostics);
    let reduce = &posts[1];
    assert_eq!(reduce.parameters["side"], "SELL");
    assert_eq!(reduce.parameters["reduceOnly"], "true");
    assert_eq!(reduce.parameters["quantity"], "0.001");
    assert_eq!(reduce.status, 200);
    assert!(
        lines_of(finished.dir.path(), "halt_mark_loss_limit").len() == 1,
        "{}",
        finished.diagnostics
    );
    let engine = finished.engine();
    assert!(engine.state().halted.contains("mark_loss_limit"));
    assert_eq!(engine.state().ledger.position, 0);
    assert_eq!(kernel_trades(&engine).len(), 2);
    assert_no(&finished, &["halt_driver_failure"]);
    quoting_invariants(&finished);
}

/// Scenario 7b: the stop arrives while the bid is at the venue (the stop
/// is requested as the placement reaches the double, before it is
/// answered). The order is cancelled before the clean `Stopped` record.
fn stops_with_a_resting_bid(by_file: bool) {
    let requested = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let hook: PostHook = {
        let requested = requested.clone();
        Arc::new(move |request: &Logged, stop: &AtomicBool, file: &Path| {
            if request.method == "POST" && request.path == "/fapi/v1/order" {
                requested.store(request.at_ms, Ordering::SeqCst);
                if by_file {
                    std::fs::write(file, b"").unwrap();
                } else {
                    stop.store(true, Ordering::SeqCst);
                }
            }
        })
    };
    let run = quoting_run(1, |_| {}, |_| {}, Some(hook));
    let finished = run.join();
    let report = finished.report();
    assert!(
        report.clean_shutdown,
        "{}\n{}",
        summary(report),
        finished.diagnostics
    );
    let last = evidence(&finished).pop().unwrap();
    assert_eq!(last["Stopped"]["clean"], true, "{last}");
    let cancel = first(&finished, "DELETE", "/fapi/v1/order");
    assert_eq!(cancel.status, 200);
    assert!(cancel.at_ms >= requested.load(Ordering::SeqCst));
    let at_venue = venue_orders(&finished);
    assert_eq!(at_venue.len(), 1);
    assert_eq!(at_venue[0].status, "CANCELED");
    assert_eq!(report.position, 0);
    let reasons = finished.runlog_reasons();
    assert!(reasons.iter().any(|r| r == "halt_shutdown_requested"));
    assert!(reasons.iter().any(|r| r == "process_exit_clean"));
    assert_eq!(finished.venue.count("POST", "/fapi/v1/order"), 1);
    quoting_invariants(&finished);
}
#[test]
fn e2e_binance_stop_file_with_a_resting_bid_cancels_then_stops_clean_unverified_live() {
    stops_with_a_resting_bid(true);
}
#[test]
fn e2e_binance_stop_signal_with_a_resting_bid_cancels_then_stops_clean_unverified_live() {
    stops_with_a_resting_bid(false);
}

/// Scenario 7b, cancel failing: every cancel is refused (HTTP 400, -1008),
/// so the stop ends at its deadline with the bid still resting: the
/// `Stopped` record is unclean and the report keeps the open order and the
/// unreconciled account; nothing is placed again. Loopback, not verified
/// live.
#[test]
fn e2e_fault_stop_with_a_failing_cancel_records_an_unclean_stop_unverified_live() {
    let hook: PostHook = Arc::new(|request: &Logged, stop: &AtomicBool, _: &Path| {
        if request.method == "POST" && request.path == "/fapi/v1/order" {
            stop.store(true, Ordering::SeqCst);
        }
    });
    let run = quoting_run(
        1,
        |v| {
            v.inject(
                "DELETE",
                "/fapi/v1/order",
                1_000,
                Inject::Error {
                    status: 400,
                    code: -1008,
                    retry_after: None,
                },
            )
        },
        |_| {},
        Some(hook),
    );
    let finished = run.join();
    let report = finished.report();
    assert!(!report.clean_shutdown, "{}", finished.diagnostics);
    let last = evidence(&finished).pop().unwrap();
    assert_eq!(last["Stopped"]["clean"], false, "{last}");
    assert!(finished.venue.count("DELETE", "/fapi/v1/order") >= 1);
    let at_venue = venue_orders(&finished);
    assert_eq!(at_venue.len(), 1);
    assert_eq!(at_venue[0].status, "NEW", "{}", finished.diagnostics);
    // The residual exposure is kept: the order is still open in the kernel.
    let engine = finished.engine();
    assert!(!engine.state().orders[&1].order.terminal);
    assert!(!crate::daemon::shutdown_is_flat(engine.state()));
    let reasons = finished.runlog_reasons();
    assert!(reasons.iter().any(|r| r == "process_exit_unclean"));
    assert_eq!(finished.venue.count("POST", "/fapi/v1/order"), 1);
    quoting_invariants(&finished);
}

/// Fault: the venue's countdown runs out (every renewal and every cancel
/// is refused) and the venue cancels the resting bid itself. The kernel
/// learns of it from the CANCELED event, closes its order, stops
/// cancelling it and places nothing new. Loopback, not verified live.
#[test]
fn e2e_fault_venue_countdown_expiry_cancels_the_bid_and_the_kernel_converges_unverified_live() {
    let mut run = quoting_run(
        1,
        |v| {
            v.inject(
                "DELETE",
                "/fapi/v1/order",
                1_000,
                Inject::Error {
                    status: 400,
                    code: -1008,
                    retry_after: None,
                },
            );
        },
        |_| {},
        None,
    );
    run.wait("the bid", |v| v.count("POST", "/fapi/v1/order") >= 1);
    // From now on no renewal reaches the venue.
    run.venue.inject(
        "POST",
        "/fapi/v1/countdownCancelAll",
        1_000,
        Inject::Status(503),
    );
    run.wait("the venue countdown fired", |v| {
        v.state.lock().unwrap().countdown_fired >= 1
    });
    run.wait_with("the kernel's order closed", |run| {
        peek(run).is_some_and(|e| e.state().orders.get(&1).is_some_and(|o| o.order.terminal))
    });
    let cancels = run.venue.count("DELETE", "/fapi/v1/order");
    let finished = run.finish();
    let at_venue = venue_orders(&finished);
    assert_eq!(at_venue[0].status, "CANCELED");
    let engine = finished.engine();
    assert_eq!(engine.state().orders[&1].order.filled, 0);
    assert_eq!(engine.state().ledger.position, 0);
    // No cancel of the closed order after the kernel learned of it (the
    // stop's own exit has nothing to cancel either).
    assert_eq!(finished.venue.count("DELETE", "/fapi/v1/order"), cancels);
    assert_eq!(finished.venue.count("POST", "/fapi/v1/order"), 1);
    assert_no(&finished, &["halt_driver_failure"]);
    quoting_invariants(&finished);
}

/// Fault: the venue cancels the resting bid between two reads of one full
/// cycle: the open orders still list it, the order history read right
/// after has it CANCELED. That is the account changing during the reads,
/// not a contradiction: the cycle commits nothing, the account stays
/// unreconciled until a later cycle reads a consistent account, and the
/// service keeps running (found as a driver failure that stopped the
/// service in a serial run of the countdown test). Loopback, not verified
/// against the live venue.
#[test]
fn e2e_fault_order_cancelled_between_open_orders_and_history_is_retried_unverified_live() {
    let mut run = quoting_run(
        1,
        |v| {
            v.inject(
                "DELETE",
                "/fapi/v1/order",
                1_000,
                Inject::Error {
                    status: 400,
                    code: -1008,
                    retry_after: None,
                },
            );
        },
        |_| {},
        None,
    );
    run.wait("the bid", |v| v.count("POST", "/fapi/v1/order") >= 1);
    let reads = run.venue.count("GET", "/fapi/v1/allOrders");
    run.venue
        .inject("GET", "/fapi/v1/allOrders", 1, Inject::CancelAllFirst);
    run.wait("the cancel between the reads", |v| {
        v.count("GET", "/fapi/v1/allOrders") > reads
    });
    let lines = runlog_lines(run.dir.path()).len();
    run.wait_with("a full reconciliation after the cancel", |run| {
        runlog_lines(run.dir.path())
            .iter()
            .skip(lines)
            .any(|l| l["reason"] == "recovery_completed" && l["values"]["light"] != 1)
    });
    run.wait_with("the kernel's order closed", |run| {
        peek(run).is_some_and(|e| e.state().orders.get(&1).is_some_and(|o| o.order.terminal))
    });
    let finished = run.finish();
    let log = finished.venue.log();
    let open = log
        .iter()
        .rposition(|l| l.path == "/fapi/v1/openOrders")
        .unwrap();
    assert!(
        log.iter()
            .skip(open)
            .any(|l| l.path == "/fapi/v1/allOrders")
    );
    let at_venue = venue_orders(&finished);
    assert_eq!(at_venue[0].status, "CANCELED");
    let engine = finished.engine();
    assert_eq!(engine.state().orders[&1].order.filled, 0);
    assert_eq!(engine.state().ledger.position, 0);
    assert_eq!(finished.venue.count("POST", "/fapi/v1/order"), 1);
    assert_no(&finished, &["halt_driver_failure"]);
    assert!(finished.result.is_ok(), "{}", finished.diagnostics);
    quoting_invariants(&finished);
}

/// Fault: an order placed on the account by someone else appears (its
/// NEW event on the user data stream, then in the open orders). The account
/// stays locked: no reconciliation completes after it, and nothing is
/// placed. Emergency-only. Loopback, not verified against the live venue.
#[test]
fn e2e_fault_external_order_keeps_the_account_locked_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.wait("the deadman armed", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 1
    });
    run.venue.external_order(1, 990, 1);
    let lines = runlog_lines(run.dir.path()).len();
    run.wait_with("a full cycle that sees it", |run| {
        runlog_lines(run.dir.path())
            .iter()
            .skip(lines)
            .any(|l| l["reason"] == "recovery_account_changed" && l["values"]["light"] != 1)
    });
    let finished = run.finish();
    let all = runlog_lines(finished.dir.path());
    assert!(
        completions(&all).iter().all(|(_, i)| *i < lines),
        "a reconciliation completed with a foreign order open\n{}",
        finished.diagnostics
    );
    assert!(
        finished
            .venue
            .log()
            .iter()
            .all(|l| l.path != "/fapi/v1/order" || l.method == "GET")
    );
    assert!(!finished.report().clean_shutdown);
    assert_no(&finished, &["halt_driver_failure"]);
}

/// Fault: MARGIN_CALL on the user data stream latches the `margin_call`
/// halt, which later full reconciliations do not clear (only the offline
/// operator release does). Emergency-only. Loopback, not verified live.
#[test]
fn e2e_fault_margin_call_latches_a_halt_reconciliation_does_not_clear_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.venue.margin_call();
    run.wait_with("the margin_call halt", |run| {
        lines_of(run.dir.path(), "halt_other")
            .iter()
            .any(|l| l["detail"] == crate::session::MARGIN_CALL_HALT)
    });
    let lines = runlog_lines(run.dir.path()).len();
    run.wait_with("a full reconciliation after it", |run| {
        completions(&runlog_lines(run.dir.path()))
            .iter()
            .any(|(light, i)| !light && *i >= lines)
    });
    let finished = run.finish();
    assert!(
        finished
            .engine()
            .state()
            .halted
            .contains(crate::session::MARGIN_CALL_HALT)
    );
    assert!(
        !runlog_lines(finished.dir.path())
            .iter()
            .any(|l| l["reason"] == "halt_cleared" && l["detail"] == "margin_call"),
        "{}",
        finished.diagnostics
    );
    assert_no(&finished, &["halt_driver_failure"]);
}

/// Review 7 (uncovered): a history read that uses up its page budget is
/// incomplete. Every income page is full (the double pads it to `limit`)
/// and the budget is one page: the cycle is reported `cash_not_complete`,
/// nothing reconciles, the account stays locked; no failure. Loopback, not
/// verified live.
#[test]
fn e2e_fault_history_page_budget_exhausted_is_incomplete_not_reconciled_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    venue.state.lock().unwrap().full_income_pages = true;
    let mut config = config(dir.path());
    config.execution.as_mut().unwrap().recovery.maximum_pages = 1;
    config.validate().unwrap();
    let mut run = Run::start(venue, dir, config);
    run.wait_with("an incomplete cycle", |run| {
        runlog_lines(run.dir.path()).iter().any(|l| {
            l["reason"] == "recovery_mismatch"
                && l["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("cash_not_complete"))
        })
    });
    let finished = run.finish();
    assert!(
        lines_of(finished.dir.path(), "recovery_completed").is_empty(),
        "{}",
        finished.diagnostics
    );
    assert!(
        finished
            .engine()
            .state()
            .halted
            .contains("reconciliation_required")
    );
    assert_eq!(
        finished.venue.count("POST", "/fapi/v1/countdownCancelAll"),
        0
    );
    assert_no(&finished, &["halt_driver_failure"]);
}

/// Review 7 (M9, uncovered): a deadman renewal the request budget refuses
/// is skipped and retried, never a fatal stop. The renewal is also charged
/// to the ten-second order count (a budget dimension named after Binance's
/// `X-MBX-ORDER-COUNT-10S` header, so it follows the venue's own count);
/// once the armed deadman is renewing, the venue reports that count used
/// up for a while. The next renewals are refused before anything is
/// recorded or sent (`deadman_renewal_lost`, budget detail), the service
/// keeps running, and once the venue's count is low again a renewal goes
/// out and is confirmed. The venue countdown may lapse meanwhile (no order
/// rests; quoting would stop on the unarmed deadman). Test configuration
/// only. Loopback, not verified against the live venue.
#[test]
fn e2e_fault_deadman_renewal_refused_by_the_budget_is_skipped_not_fatal_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let mut config = config(dir.path());
    config.core.requests.budget.limits.insert(
        "x-mbx-order-count-10s".into(),
        serde_json::from_value(serde_json::json!({"window_ms": 10_000, "capacity": 20})).unwrap(),
    );
    config
        .core
        .requests
        .command_costs
        .get_mut("deadman")
        .unwrap()
        .insert("x-mbx-order-count-10s".into(), 1);
    config
        .execution
        .as_mut()
        .unwrap()
        .bootstrap
        .exclusive_scopes
        .push("x-mbx-order-count-10s".into());
    config.validate().unwrap();
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.wait("the deadman armed", |v| {
        v.count("POST", "/fapi/v1/countdownCancelAll") >= 1
    });
    run.venue.state.lock().unwrap().order_count_10s = Some(20);
    let refused = |run: &Run| {
        lines_of(run.dir.path(), "deadman_renewal_lost")
            .iter()
            .any(|l| {
                l["detail"]
                    .as_str()
                    .is_some_and(crate::driver::budget_refused)
            })
    };
    run.wait_with("a renewal refused by the budget", refused);
    let refused_ms = wall_ms();
    run.venue.state.lock().unwrap().order_count_10s = None;
    run.wait("a renewal after the refusal", |v| {
        v.log().iter().any(|l| {
            l.path == "/fapi/v1/countdownCancelAll" && l.status == 200 && l.at_ms > refused_ms
        })
    });
    let finished = run.finish();
    assert!(
        finished
            .venue
            .log()
            .iter()
            .filter(|l| l.path == "/fapi/v1/countdownCancelAll")
            .all(|l| l.status == 200),
        "a refused renewal reached the venue\n{}",
        finished.diagnostics
    );
    assert_no(&finished, &["halt_driver_failure"]);
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    finished.assert_durable_before_send();
}

/// Review 7 (uncovered): a failed listen-key keepalive (-1125, the key is
/// unknown) ends the private connection: the latch is set, a new key is
/// created, the stream reconnects and a full reconciliation clears the
/// latch; no failure. The keepalive interval is shortened to 2 s for the
/// test (`Tuning::listen_key_renewal`; the service keeps 30 minutes).
/// Loopback, not verified against the live venue.
#[test]
fn e2e_fault_listen_key_keepalive_failure_reconnects_with_a_new_key_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    venue.state.lock().unwrap().listen_key_renewal_ms = Some(2_000);
    venue.inject(
        "PUT",
        "/fapi/v1/listenKey",
        1,
        Inject::Error {
            status: 400,
            code: -1125,
            retry_after: None,
        },
    );
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("recovery_completed", 1);
    run.wait("the failed keepalive", |v| {
        v.count("PUT", "/fapi/v1/listenKey") >= 1
    });
    run.wait_runlog("halt_private_connection_lost", 1);
    run.wait("a new listen key", |v| {
        v.count("POST", "/fapi/v1/listenKey") >= 2
    });
    let cleared = |run: &Run| {
        runlog_lines(run.dir.path())
            .iter()
            .any(|l| l["reason"] == "halt_cleared" && l["detail"] == "private_connection_lost")
    };
    run.wait_with("the latch cleared by a full reconciliation", cleared);
    run.wait("a keepalive of the new key", |v| {
        v.log()
            .iter()
            .any(|l| l.method == "PUT" && l.path == "/fapi/v1/listenKey" && l.status == 200)
    });
    let finished = run.finish();
    let log = finished.venue.log();
    let keepalives: Vec<&Logged> = log
        .iter()
        .filter(|l| l.method == "PUT" && l.path == "/fapi/v1/listenKey")
        .collect();
    assert_eq!(keepalives[0].status, 400);
    let failed = keepalives[0].at_ms;
    // A new key only after the failed keepalive, and a fresh connection.
    assert!(
        log.iter()
            .any(|l| l.method == "POST" && l.path == "/fapi/v1/listenKey" && l.at_ms >= failed)
    );
    let private: Vec<_> = finished
        .venue
        .ws
        .paths
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.starts_with("/private/ws/"))
        .cloned()
        .collect();
    assert!(private.len() >= 2, "{private:?}");
    assert_ne!(private[0], private[1]);
    assert_no(&finished, &["halt_driver_failure"]);
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    finished.assert_durable_before_send();
}

/// A decided bid on the double's normal cadence (depth every 50 ms,
/// ticker, trade and mark every second, pongs every 500 ms on each
/// connection; no quiet bursts) reaches the venue. Formerly ignored as a
/// known issue: every ingress record revoked an order write that had not
/// reached its socket (`Driver::invalidate_pending` per record), and in a
/// debug build the worker reached the socket 4.6 ms after its dispatch
/// started, so a frame queued meanwhile revoked it. A frame alone no longer
/// revokes it: after each committed batch the unsent write is checked once
/// against the latest committed state (`Driver::revalidate_pending`).
/// Loopback, not verified against the live venue.
#[test]
fn e2e_dense_frames_do_not_revoke_a_decided_bid_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = posting_venue();
    let config = quoting_config(dir.path(), BID_TICKS);
    let mut run = Run::start(venue, dir, config);
    run.wait_with("the bid or its revocation", |run| {
        run.venue.count("POST", "/fapi/v1/order") >= 1
            || lines_of(run.dir.path(), "command_rejected")
                .iter()
                .any(|l| l["values"]["sent"] == 0)
    });
    let finished = run.finish();
    assert_eq!(
        finished.venue.count("POST", "/fapi/v1/order"),
        1,
        "the decided bid was revoked before it was sent\n{}",
        finished.diagnostics
    );
    quoting_invariants(&finished);
}

/// A depth frame every 10 ms (the double's `depth_every_ms`), no quiet
/// bursts: in each of three consecutive runs the decided bid reaches the
/// venue and no order write is revoked unsent, while frames kept arriving
/// between the decision and the venue's receipt. Loopback, not verified
/// against the live venue.
#[test]
fn e2e_quotes_reach_the_venue_under_a_frame_every_10_ms_unverified_live() {
    for attempt in 1..=3 {
        let dir = tempfile::tempdir().unwrap();
        let venue = posting_venue();
        venue.state.lock().unwrap().depth_every_ms = 10;
        let config = quoting_config(dir.path(), BID_TICKS);
        let mut run = Run::start(venue, dir, config);
        run.wait_with("the bid or its revocation", |run| {
            run.venue.count("POST", "/fapi/v1/order") >= 1
                || lines_of(run.dir.path(), "command_rejected")
                    .iter()
                    .any(|l| l["values"]["sent"] == 0)
        });
        let finished = run.finish();
        let revoked = lines_of(finished.dir.path(), "command_rejected")
            .into_iter()
            .filter(|l| l["values"]["sent"] == 0)
            .count();
        assert_eq!(revoked, 0, "run {attempt}\n{}", finished.diagnostics);
        assert_eq!(
            finished.venue.count("POST", "/fapi/v1/order"),
            1,
            "run {attempt}: the bid was not sent\n{}",
            finished.diagnostics
        );
        // The frames were dense around the write: public records were
        // journaled within 20 ms before the bid reached the venue.
        let post = first(&finished, "POST", "/fapi/v1/order");
        let depth_before = finished
            .venue
            .state
            .lock()
            .unwrap()
            .depth_sent_ms
            .iter()
            .filter(|t| **t <= post.at_ms && post.at_ms - **t <= 20)
            .count();
        assert!(depth_before >= 1, "run {attempt}: no frame near the write");
        quoting_invariants(&finished);
    }
}

/// Full reconciliation cycles of a flat, idle account on the double:
/// requests and duration of each completed full cycle (runlog
/// `recovery_completed`, not light). Prints them (`--nocapture`) and checks
/// that each full cycle completed within the configured cycle bound.
/// Loopback, not verified against the live venue.
#[test]
fn e2e_full_cycle_reads_and_duration_are_measured_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let config = config(dir.path());
    let bound_ms = config.execution.as_ref().unwrap().recovery.maximum_cycle_ms;
    let mut run = Run::start(venue, dir, config);
    run.wait_with("three full cycles", |run| {
        completions(&runlog_lines(run.dir.path()))
            .iter()
            .filter(|(light, _)| !light)
            .count()
            >= 3
    });
    let finished = run.finish();
    let lines = runlog_lines(finished.dir.path());
    let full: Vec<(u64, u64)> = lines
        .iter()
        .filter(|l| l["reason"] == "recovery_completed" && l["values"]["light"] != 1)
        .map(|l| {
            (
                l["values"]["requests"].as_u64().unwrap(),
                l["values"]["duration_ns"].as_u64().unwrap() / 1_000_000,
            )
        })
        .collect();
    eprintln!("full cycles (requests, ms): {full:?}");
    assert!(full.len() >= 3, "{}", finished.diagnostics);
    for (requests, ms) in &full {
        assert!(*requests > 0);
        assert!(*ms < bound_ms, "{ms} ms\n{}", finished.diagnostics);
    }
}

/// Group commit without the service loop's mid-batch commit (PR 87):
/// with bounds no batch reaches (a million records, an hour), observation
/// records wait for an explicit commit. Every write the venue receives
/// still finds, on disk at its receipt, its attempt
/// (`assert_durable_before_send`) and all raw evidence the core WAL on disk
/// rests on (`assert_evidence_before_send`): the attempt's own durable
/// append commits the evidence WAL (barrier) and every deferred core record
/// first. Loopback, not verified against the live venue.
#[test]
fn e2e_group_commit_writes_find_their_evidence_and_attempt_on_disk_unverified_live() {
    let mut run = quoting_run(
        1,
        |_| {},
        |config| {
            config.wal_group_commit.maximum_records = 1_000_000;
            config.wal_group_commit.maximum_age_ms = 3_600_000;
        },
        None,
    );
    run.wait("the cancel", |v| v.count("DELETE", "/fapi/v1/order") >= 1);
    let finished = run.finish();
    assert!(quoting_invariants(&finished) >= 2);
    assert!(finished.assert_evidence_before_send() >= 2);
}

#[path = "driver_e2e_bench.rs"]
mod bench;
#[path = "driver_e2e_kill_tests.rs"]
mod kill;

/// The public, read-only decision shadow (`ConfigFile::decision_shadow`):
/// the synthetic release installed, public market data only, no private
/// stream, no execution and no control socket. The released policy's
/// proposals reach the run log, the kernel prepares no command, and the
/// double receives no signed request and no write at all. A shadow config
/// that names execution or the private stream is refused. Loopback,
/// synthetic release; not verified against the live venue.
#[test]
fn e2e_decision_shadow_proposes_and_never_writes_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = quoting_config(dir.path(), BID_TICKS);
    config.decision_shadow = true;
    assert!(config.validate().is_err(), "shadow with execution accepted");
    config.execution = None;
    assert!(
        config.validate().is_err(),
        "shadow with the private stream accepted"
    );
    config.private = false;
    config.validate().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("shadow_proposal", 3);
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let log = finished.venue.log();
    let writes: Vec<_> = log
        .iter()
        .filter(|l| l.method != "GET" || l.verified.is_some())
        .map(|l| format!("{} {}", l.method, l.path))
        .collect();
    assert!(writes.is_empty(), "{writes:?}");
    let lines = runlog_lines(finished.dir.path());
    let proposals: Vec<_> = lines
        .iter()
        .filter(|l| l["reason"] == "shadow_proposal")
        .collect();
    assert!(proposals.len() >= 3, "{}", finished.diagnostics);
    // Reviews advance: each proposal at or after the previous one's review.
    for pair in proposals.windows(2) {
        let (a, b) = (&pair[0]["values"], &pair[1]["values"]);
        assert!(b["now_ns"].as_i64() >= a["now_ns"].as_i64());
    }
    let engine = finished.engine();
    assert!(
        engine.state().commands.is_empty(),
        "the kernel prepared a command"
    );
    assert!(engine.state().orders.is_empty());
    // The run read its release from the file by sha256; the core WAL holds
    // the release's identity, never its body, and the WAL resumes onto the
    // same artifact.
    let release = finished.config.model_release.as_ref().unwrap();
    let rows = mm_core::journal::Journal::reader_with_policy(
        &finished.config.core_wal,
        finished.config.maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
    )
    .unwrap()
    .collect::<Result<Vec<_>>>()
    .unwrap();
    let installs: Vec<_> = rows
        .iter()
        .filter_map(|r| r.payload.get("InstallRelease"))
        .collect();
    assert_eq!(installs.len(), 1);
    // A posterior update logs no HealthSystem of its own (the kernel
    // derives the model feed).
    let count = |kind: &str| {
        rows.iter()
            .filter(|r| r.payload.get(kind).is_some())
            .count()
    };
    let (health, evidence) = (count("HealthSystem"), count("ContinuousEvidence"));
    assert!(
        evidence >= 3 && health * 5 <= evidence,
        "{health} HealthSystem for {evidence} ContinuousEvidence"
    );
    let installs_hash = installs[0]["artifact_sha256"].as_str().unwrap().to_owned();
    assert!(
        rows.iter()
            .all(|r| r.payload.get("InstallContinuous").is_none())
    );
    let largest = rows
        .iter()
        .map(|r| serde_json::to_vec(&r.payload).unwrap().len())
        .max()
        .unwrap();
    assert!(largest < 1 << 20, "a {largest}-byte core WAL record");
    let installed = engine.state().continuous.as_ref().unwrap();
    assert_eq!(
        installs[0]["artifact_sha256"],
        installed.identity().unwrap().0.as_str()
    );
    assert_eq!(
        mm_core::joint::identity::fingerprint(installed.as_ref()).unwrap(),
        release.artifact_hash
    );
    // A restart (--resume) loads the release file again by its sha256 and
    // replays the WAL onto the same artifact; the release is not installed
    // a second time. (This synthetic release has no rewarm contract, so the
    // restarted model stays unavailable, "restart requires posterior
    // rewarm", and proposes nothing more.)
    // The inspection copy's engine holds its WAL lock: release it.
    drop(engine);
    let config = clone_config(&finished.config);
    let venue = finished.venue.clone();
    let mut run = Run::resume(venue, finished.dir, config);
    run.wait_runlog("connection_ready", 2);
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let rows = mm_core::journal::Journal::reader_with_policy(
        &finished.config.core_wal,
        finished.config.maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
    )
    .unwrap()
    .collect::<Result<Vec<_>>>()
    .unwrap();
    assert_eq!(
        rows.iter()
            .filter(|r| r.payload.get("InstallRelease").is_some())
            .count(),
        1
    );
    let resumed = finished.engine();
    assert_eq!(
        resumed
            .state()
            .continuous
            .as_ref()
            .unwrap()
            .identity()
            .unwrap()
            .0,
        installs_hash
    );
}

/// The read-only reference stream (`ConfigFile::reference_symbol`), in a
/// decision shadow: the double's BTCUSDT book ticker is read on its own
/// connection and its quote, in this contract's price atoms, reaches the
/// core as `ExternalQuote` frames at the local receive time; when the
/// reference stream goes down the quote is cleared (`xdev` unknown) and the
/// traded instrument's book is not invalidated. Loopback, unverified live.
#[test]
fn e2e_reference_stream_feeds_external_quotes_and_its_loss_spares_the_book_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = quoting_config(dir.path(), BID_TICKS);
    config.decision_shadow = true;
    config.execution = None;
    config.private = false;
    config.reference_symbol = Some("BTCUSDC".into());
    assert!(config.validate().is_err(), "the traded symbol as reference");
    config.reference_symbol = Some("BTCUSDT".into());
    config.validate().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    let mut run = Run::start(venue, dir, config);
    let quotes = |run: &Run| {
        mm_core::journal::Journal::reader_with_policy(
            &run.config.core_wal,
            run.config.maximum_record_bytes,
            mm_core::journal::TailPolicy::RepairTorn,
        )
        .map(|r| {
            r.filter_map(|r| r.ok())
                .filter(|r| r.payload["EvidenceApplied"]["frame"]["source"] == "public_reference")
                .count()
        })
        .unwrap_or(0)
    };
    run.wait_with("reference quotes", |run| quotes(run) >= 5);
    run.wait_runlog("shadow_proposal", 1);
    let book_invalid_before = run_reasons(&run, "book_invalid");
    run.venue.state.lock().unwrap().reference_down = true;
    let lost = |run: &Run| {
        mm_core::journal::Journal::reader_with_policy(
            &run.config.core_wal,
            run.config.maximum_record_bytes,
            mm_core::journal::TailPolicy::RepairTorn,
        )
        .map(|r| {
            r.filter_map(|r| r.ok()).any(|r| {
                r.payload["EvidenceApplied"]["frame"]["facts"][0]
                    .get("ExternalQuoteLost")
                    .is_some()
            })
        })
        .unwrap_or(false)
    };
    run.wait_with("the reference loss", lost);
    // The traded book is still served after the loss.
    let proposals = run_reasons(&run, "shadow_proposal");
    run.wait_runlog("shadow_proposal", proposals + 2);
    assert_eq!(run_reasons(&run, "book_invalid"), book_invalid_before);
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let engine = finished.engine();
    let state = engine.state();
    assert!(state.external_quote.is_none());
    let rows = mm_core::journal::Journal::reader_with_policy(
        &finished.config.core_wal,
        finished.config.maximum_record_bytes,
        mm_core::journal::TailPolicy::RepairTorn,
    )
    .unwrap()
    .collect::<Result<Vec<_>>>()
    .unwrap();
    let quote = rows
        .iter()
        .find_map(|r| {
            r.payload["EvidenceApplied"]["frame"]["facts"][0]
                .get("ExternalQuote")
                .cloned()
        })
        .unwrap();
    assert_eq!(quote["symbol"], "BTCUSDT");
    // The double's book shifted by 20 atoms (bid 99.5 + 2.0).
    let bid = quote["bid"].as_i64().unwrap();
    let ask = quote["ask"].as_i64().unwrap();
    assert!(ask > bid, "{quote}");
    assert!(
        finished
            .venue
            .log()
            .iter()
            .all(|l| l.method == "GET" && l.verified.is_none())
    );
}
fn run_reasons(run: &Run, reason: &str) -> usize {
    runlog_lines(run.dir.path())
        .iter()
        .filter(|l| l["reason"] == reason)
        .count()
}

/// A Binance depth snapshot older than the stream (its lastUpdateId five
/// updates before the first buffered update's U, as a lagging REST cache
/// answers) is taken again on the same connection, as the venue documents,
/// instead of failing the bridge and replacing the connection: two stale
/// answers, then the book bridges without a resubscription. Loopback.
#[test]
fn e2e_a_stale_depth_snapshot_is_taken_again_not_resubscribed_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let venue = Binance::start(INITIAL_WALLET);
    venue.state.lock().unwrap().stale_snapshots = 2;
    let config = config(dir.path());
    let mut run = Run::start(venue, dir, config);
    run.wait_runlog("book_restored", 1);
    run.wait_runlog("recovery_completed", 1);
    let finished = run.finish();
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
    let reasons = finished.runlog_reasons();
    for bad in ["reconnect_book_invalid", "protocol_resubscribe"] {
        assert!(
            !reasons.iter().any(|r| r == bad),
            "{bad}\n{}",
            finished.diagnostics
        );
    }
    assert!(finished.venue.count("GET", "/fapi/v1/depth") >= 3);
    assert_eq!(finished.venue.state.lock().unwrap().stale_snapshots, 0);
}

/// The restricted experiment (`mm_core::experiment`) in place of a release:
/// `quoting_config` without its release, one order of `lots` per side.
fn experiment_config(dir: &Path, lots: i64, close_timeout_ms: u64) -> ConfigFile {
    let mut config = quoting_config(dir, BID_TICKS);
    config.model_release = None;
    config.core.experiment = Some(mm_core::experiment::Experiment {
        order_lots: lots,
        maximum_position_lots: lots,
        close_timeout_ms,
        maximum_session_ms: 3_600_000,
        maximum_commands_per_minute: 120,
        intent_ttl_ms: 2_000,
    });
    config.validate().unwrap();
    config
}
fn lot_atoms(config: &ConfigFile) -> i64 {
    config.core.contract.units().lot
}
/// Placements of `side` (`BUY`/`SELL`) the venue logged.
fn placements(venue: &Binance, side: &str) -> Vec<Logged> {
    venue
        .log()
        .into_iter()
        .filter(|l| {
            l.method == "POST" && l.path == "/fapi/v1/order" && l.parameters["side"] == side
        })
        .collect()
}
fn runlog_of(dir: &Path, reason: &str) -> Vec<serde_json::Value> {
    lines_of(dir, reason)
}
/// Checks common to every experiment session: every write was durable
/// first, the double verified every signature, no driver failure, and the
/// run log holds each order's life (prepared, attempted, confirmed).
fn experiment_invariants(finished: &Finished) {
    assert!(finished.venue.verified_all_signed());
    assert!(finished.assert_durable_before_send() > 0);
    assert_no(finished, &["halt_driver_failure"]);
    let commands = runlog_of(finished.dir.path(), "experiment_command");
    for stage in [
        "post new->prepared",
        "post prepared->attempted",
        "post attempted->confirmed",
    ] {
        assert!(
            commands
                .iter()
                .any(|l| l["detail"].as_str().is_some_and(|d| d.contains(stage))),
            "no {stage}\n{}",
            finished.diagnostics
        );
    }
}

/// Experiment session on the Binance double: a post-only bid and ask at the
/// touch; the bid fills in part (the rule cancels both and closes the one
/// filled lot at the best ask), the close fills, the account is flat again
/// and the rule posts both sides again; then a clean stop. The run log has
/// every order's life, both fills with price and fee, their markouts and
/// the round trip's realized PnL. Loopback, not verified against the live
/// venue.
#[test]
fn e2e_experiment_session_partial_fill_close_and_stop_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let config = experiment_config(dir.path(), 2, 600_000);
    let lot = lot_atoms(&config);
    let venue = posting_venue();
    venue.quiet_bursts(200);
    let mut run = Run::start(venue, dir, config);
    run.wait("a bid and an ask", |v| {
        !placements(v, "BUY").is_empty() && !placements(v, "SELL").is_empty()
    });
    let bid = placements(&run.venue, "BUY").remove(0);
    let ask = placements(&run.venue, "SELL").remove(0);
    assert_eq!(bid.parameters["timeInForce"], "GTX");
    assert_eq!(ask.parameters["timeInForce"], "GTX");
    {
        // At the touch: the venue's own book.
        let s = run.venue.state.lock().unwrap();
        let ours: Vec<_> = s
            .orders
            .values()
            .filter(|o| o.client_id.starts_with("mm"))
            .collect();
        assert!(
            ours.iter().any(|o| o.side == 1 && o.price == s.bid),
            "{ours:?}"
        );
        assert!(
            ours.iter().any(|o| o.side == -1 && o.price == s.ask),
            "{ours:?}"
        );
    }
    run.wait_with("both orders acknowledged", |run| {
        runlog_of(run.dir.path(), "experiment_command")
            .iter()
            .filter(|l| {
                l["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("attempted->confirmed"))
            })
            .count()
            >= 2
    });
    // A partial fill of the bid: one of its two lots.
    assert!(run.venue.fill_resting(1, lot).is_some());
    run.wait("both orders cancelled", |v| {
        v.count("DELETE", "/fapi/v1/order") >= 2
    });
    run.wait_with("the one-lot close resting at the best ask", |run| {
        run.venue
            .state
            .lock()
            .unwrap()
            .orders
            .values()
            .any(|o| o.client_id.starts_with("mm") && o.side == -1 && o.quantity == lot && o.open())
    });
    assert!(run.venue.fill_resting(-1, lot).is_some());
    run.wait_runlog("experiment_round_trip", 1);
    run.wait("both sides quoted again", |v| {
        placements(v, "BUY").len() >= 2 && placements(v, "SELL").len() >= 3
    });
    run.wait_runlog("experiment_markout", 2);
    let finished = run.finish();
    experiment_invariants(&finished);
    let fills = runlog_of(finished.dir.path(), "experiment_fill");
    assert_eq!(fills.len(), 2, "{}", finished.diagnostics);
    for fill in &fills {
        assert!(fill["values"]["price"].as_i64().unwrap() > 0);
        assert!(fill["values"]["fee"].as_i64().unwrap() >= 0);
    }
    let trip = &runlog_of(finished.dir.path(), "experiment_round_trip")[0];
    // Bought at the bid, sold at the ask, maker fees paid: positive here.
    assert!(trip["values"]["pnl"].as_i64().unwrap() > 0, "{trip}");
    assert_eq!(trip["values"]["trades"], 2);
    let engine = finished.engine();
    assert_eq!(engine.state().ledger.position, 0);
    assert!(engine.state().orders.values().all(|o| o.order.terminal));
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
}

/// Experiment, close timeout: the bid fills, the close at the best ask does
/// not; after `close_timeout_ms` the rule cancels the close and leaves by
/// a reduce-only IOC at the touch (a taker fill). Then it quotes again.
/// Loopback, not verified against the live venue.
#[test]
fn e2e_experiment_close_timeout_takes_out_the_inventory_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let config = experiment_config(dir.path(), 1, 2_000);
    let lot = lot_atoms(&config);
    let venue = posting_venue();
    venue.quiet_bursts(200);
    let mut run = Run::start(venue, dir, config);
    run.wait("a bid and an ask", |v| {
        !placements(v, "BUY").is_empty() && !placements(v, "SELL").is_empty()
    });
    run.wait_with("both orders acknowledged", |run| {
        runlog_of(run.dir.path(), "experiment_command")
            .iter()
            .filter(|l| {
                l["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("attempted->confirmed"))
            })
            .count()
            >= 2
    });
    assert!(run.venue.fill_resting(1, lot).is_some());
    run.wait("a reduce-only IOC sell", |v| {
        placements(v, "SELL")
            .iter()
            .any(|l| l.parameters.get("reduceOnly").is_some_and(|r| r == "true"))
    });
    run.wait_runlog("experiment_round_trip", 1);
    let finished = run.finish();
    experiment_invariants(&finished);
    let reduce = placements(&finished.venue, "SELL")
        .into_iter()
        .find(|l| l.parameters.get("reduceOnly").is_some_and(|r| r == "true"))
        .unwrap();
    assert_eq!(reduce.parameters["timeInForce"], "IOC");
    assert!(
        runlog_of(finished.dir.path(), "experiment_command")
            .iter()
            .any(|l| l["detail"]
                .as_str()
                .is_some_and(|d| d.starts_with("reduce"))),
        "{}",
        finished.diagnostics
    );
    let venue_trades = finished.venue.state.lock().unwrap().trades.clone();
    assert!(venue_trades.iter().any(|t| !t.maker), "no taker fill");
    assert_eq!(finished.engine().state().ledger.position, 0);
    assert!(finished.report().clean_shutdown, "{}", finished.diagnostics);
}

/// Experiment, loss limit: the bid fills and the mark falls far below it;
/// the mandate's loss limit (`mark_loss_limit`, reduce tier) cancels the
/// close, flattens by the kernel's safe exit and no new order follows.
/// Loopback, not verified against the live venue.
#[test]
fn e2e_experiment_loss_limit_cancels_flattens_and_stops_unverified_live() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = experiment_config(dir.path(), 1, 600_000);
    config.core.mandate.maximum_loss_product_atoms = 1_000;
    config.validate().unwrap();
    let lot = lot_atoms(&config);
    let venue = posting_venue();
    venue.quiet_bursts(200);
    let mut run = Run::start(venue, dir, config);
    run.wait("a bid and an ask", |v| {
        !placements(v, "BUY").is_empty() && !placements(v, "SELL").is_empty()
    });
    run.wait_with("both orders acknowledged", |run| {
        runlog_of(run.dir.path(), "experiment_command")
            .iter()
            .filter(|l| {
                l["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("attempted->confirmed"))
            })
            .count()
            >= 2
    });
    assert!(run.venue.fill_resting(1, lot).is_some());
    {
        let mut s = run.venue.state.lock().unwrap();
        s.mark = s.bid - 400;
    }
    run.wait_runlog("halt_mark_loss_limit", 1);
    run.wait("flat at the venue", |v| {
        v.state.lock().unwrap().position == 0
    });
    let placed = run.venue.count("POST", "/fapi/v1/order");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        run.venue.count("POST", "/fapi/v1/order"),
        placed,
        "new order after the limit"
    );
    let finished = run.finish();
    experiment_invariants(&finished);
    let engine = finished.engine();
    assert!(engine.state().halted.contains("mark_loss_limit"));
    assert_eq!(engine.state().ledger.position, 0);
    assert!(engine.state().orders.values().all(|o| o.order.terminal));
}
