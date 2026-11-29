//! The independent control Learner tails the committed Core WAL and consumes
//! the public Learner's market law and own-order evidence. It calibrates the
//! execution law, updates constraint prices on completed windows and publishes
//! the model and local operating contract for the Trader.
mod fill_learning;

use super::*;
use crate::daemon::ConfigFile;
use mm_core::{
    control::{
        interval::Interval,
        kernel,
        fill::FillCell,
        market::Touch,
        model::{
            CommandEffectCell, CommandEffectKey, CommandFillOutcome, CommandFillShape,
            CommandGeometry, CommandOperation, CommandQuote,
            ExecutionEvidence, ExecutionLaw,
            ExecutionQualification, MarketFeature, MarketLaw, MarketQualification,
            MarketMemoryInitialization, MemoryInitializationBound, MemoryResidualMethod,
            MarketSupport, Model, TIMED_POST_MINIMUM_AGE_NS, Watermark,
        },
        reward::{CAPITAL_SECONDS, OperatingConstraints, REQUESTS, RESOURCE_DIMENSIONS},
        snapshot::{ControlSnapshot, OperatingEligibility, SNAPSHOT_SCHEMA_VERSION},
    },
    joint::controller::fingerprint,
    risk::OperatingAuthorization,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    sync::Arc,
    time::Duration,
};

const CHECKPOINT: &str = "control-learner-v3.json.gz";
const PUBLICATION_FILE: &str = "control-publication.json";
const STATUS_FILE: &str = "control-learner.json";
const RETENTION: &str = "retention-v3.json";
pub(crate) const MAX_CONTROL_BYTES: u64 = 1 << 20;
pub(crate) const MAX_PUBLICATION_BYTES: u64 = 256 << 20;
const MAX_BUNDLE_BYTES: u64 = MAX_PUBLICATION_BYTES + MAX_CONTROL_BYTES;

// ---------------------------------------------------------------- control files

pub(super) fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    read_bounded(path, MAX_CONTROL_BYTES)
}

fn read_bounded<T: serde::de::DeserializeOwned>(path: &Path, maximum_bytes: u64) -> Result<Option<T>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > maximum_bytes {
        return Err(format!("{}: not a bounded regular file", path.display()));
    }
    let mut input = file.take(maximum_bytes.saturating_add(1));
    let value = serde_json::from_reader(std::io::BufReader::with_capacity(1 << 16, &mut input))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if input.limit() == 0 {
        return Err(format!("{}: exceeds byte bound", path.display()));
    }
    Ok(Some(value))
}

/// Atomic, fsynced JSON publication bounded by `maximum_bytes`.
pub(crate) fn publish_control(path: &Path, data: &impl Serialize, maximum_bytes: u64) -> Result<()> {
    let tmp = path.with_extension("json.partial");
    let file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .create(true)
        .mode(0o640)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut writer = std::io::BufWriter::with_capacity(1 << 16, file);
    serde_json::to_writer(
        super::evidence_checkpoint::LimitedWriter::new(&mut writer, maximum_bytes),
        data,
    )
    .map_err(|e| e.to_string())?;
    writer
        .flush()
        .and_then(|_| writer.get_ref().sync_all())
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    sync_directory(path.parent().ok_or("publication directory missing")?)
}

fn publish(path: &Path, data: &impl Serialize) -> Result<()> {
    publish_control(path, data, MAX_CONTROL_BYTES)
}

/// A committed account cut witnessing the settled, zero-inventory terminal state.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlatTerminalEvidence {
    authorization_sha256: String,
    through: Watermark,
    /// Conditional boundary for flat inventory with all orders and cash settled.
    terminal: mm_core::control::inventory::InventoryTerminal,
}

impl FlatTerminalEvidence {
    fn check_boundary(&self, snapshot: &ControlSnapshot) -> Result<()> {
        if self.authorization_sha256 != snapshot.authorization_sha256 {
            return Err("flat terminal evidence belongs to another authorization".into());
        }
        let states = &snapshot.continuation.inventory_boundary.terminal;
        let index = states.binary_search_by_key(&0, |state| state.lots)
            .map_err(|_| "inventory boundary omits the settled flat terminal state")?;
        if states[index] != self.terminal {
            return Err("inventory boundary contradicts the settled flat terminal value".into());
        }
        Ok(())
    }
}

/// One atomic publication of the model and its operating evidence.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub model: Model,
    pub model_sha256: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub flat_terminal: Option<FlatTerminalEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub snapshot: Option<ControlSnapshot>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub snapshot_sha256: Option<String>,
}

#[derive(PartialEq, Eq)]
struct PublicationFile {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl PublicationFile {
    fn read(path: &Path, maximum_bytes: u64) -> Result<Option<Self>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        if !meta.is_file() || meta.len() > maximum_bytes {
            return Err(format!("{}: not a bounded regular file", path.display()));
        }
        Ok(Some(Self {
            device: meta.dev(),
            inode: meta.ino(),
            bytes: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }))
    }
}

#[derive(Default)]
pub(super) struct PublicationReader {
    file: Option<PublicationFile>,
    publication: Option<Arc<Publication>>,
}

impl PublicationReader {
    pub(super) fn read(&mut self, directory: &Path) -> Result<Option<Arc<Publication>>> {
        let path = directory.join(PUBLICATION_FILE);
        let current = PublicationFile::read(&path, MAX_BUNDLE_BYTES)?;
        if self.file == current {
            return Ok(self.publication.clone());
        }
        let publication = read_publication(&path)?.map(Arc::new);
        if PublicationFile::read(&path, MAX_BUNDLE_BYTES)? != current {
            return Err("learner publication changed while being read".into());
        }
        self.file = current;
        self.publication = publication.clone();
        Ok(publication)
    }
}

fn read_publication(path: &Path) -> Result<Option<Publication>> {
    let Some(published) = read_bounded::<Publication>(path, MAX_BUNDLE_BYTES)? else {
        return Ok(None);
    };
    published.model.validate()?;
    if published.model.sha256()? != published.model_sha256 {
        return Err("published model identity differs from its content".into());
    }
    if let Some(flat) = &published.flat_terminal {
        flat.through.validate()?;
        if mm_core::journal::parse_hex(&flat.authorization_sha256).is_none()
            || !published.model.evidence_covered_by(&flat.through)
            || flat.terminal.lots != 0 || flat.terminal.disposal != mm_core::control::reward::ValueVector::zero()
        {
            return Err("invalid settled flat terminal evidence".into());
        }
    }
    if let Some(snapshot) = &published.snapshot {
        snapshot.validate()?;
        if let Some(flat) = &published.flat_terminal {
            flat.check_boundary(snapshot)?;
        }
        if snapshot.model_sha256 != published.model_sha256 {
            return Err("published snapshot belongs to another model".into());
        }
    }
    if published.snapshot.as_ref().map(ControlSnapshot::sha256).transpose()? != published.snapshot_sha256 {
        return Err("published snapshot identity differs from its content".into());
    }
    Ok(Some(published))
}

// ---------------------------------------------------------------- retention

type Bookmark = (u64, [u8; 32], mm_core::journal::ReadPosition);
const RETENTION_LOCK: &str = "wal-retention.lock";

pub(super) fn acknowledge(
    directory: &Path,
    contract: &str,
    bookmark: Option<Bookmark>,
    floor: Option<u64>,
) -> Result<()> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o640)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(RETENTION_LOCK))
        .map_err(|error| format!("learner retention lock: {error}"))?;
    lock.lock()
        .map_err(|error| format!("learner retention lock: {error}"))?;
    publish(&directory.join(RETENTION), &(contract, bookmark, floor))
}

#[cfg(test)]
#[test]
fn read_only_retention_lock_blocks_each_learner_acknowledgement() -> Result<()> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    let root = std::env::temp_dir().join(format!(
        "mm-learner-retention-{}-{}", std::process::id(), nonce.as_nanos()
    ));
    fs::create_dir(&root).map_err(|error| error.to_string())?;
    let result = (|| -> Result<()> {
        for name in ["public", "control"] {
            let directory = root.join(name);
            fs::create_dir(&directory).map_err(|error| error.to_string())?;
            acknowledge(&directory, name, None, None)?;
            let held = fs::File::open(directory.join(RETENTION_LOCK))
                .map_err(|error| error.to_string())?;
            held.try_lock().map_err(|error| error.to_string())?;
            let competing = fs::File::open(directory.join(RETENTION_LOCK))
                .map_err(|error| error.to_string())?;
            assert!(competing.try_lock().is_err());
            let (started, ready) = std::sync::mpsc::channel();
            let (finished, received) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                started.send(()).unwrap();
                let result = acknowledge(&directory, name, None, Some(7));
                finished.send(()).unwrap();
                result
            });
            ready.recv().map_err(|error| error.to_string())?;
            let blocked = received.recv_timeout(Duration::from_millis(50));
            drop(held);
            writer.join().map_err(|_| "learner acknowledgement panicked")??;
            assert!(matches!(blocked, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
            competing.try_lock().map_err(|error| error.to_string())?;
            let acknowledged = read::<(String, Option<Bookmark>, Option<u64>)>(
                &root.join(name).join(RETENTION),
            )?.ok_or("learner acknowledgement missing")?;
            assert_eq!(acknowledged, (name.into(), None, Some(7)));
        }
        Ok(())
    })();
    let cleaned = fs::remove_dir_all(root).map_err(|error| error.to_string());
    result.and(cleaned)
}

#[derive(Default)]
pub(crate) struct RetentionWatermarks {
    pub public_learner: Option<u64>,
    pub control_learner: Option<u64>,
}
impl RetentionWatermarks {
    pub(crate) fn limit(&self) -> u64 {
        [self.public_learner, self.control_learner]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(u64::MAX)
    }
}

/// Hold the acknowledged consumer watermarks stable through segment retention.
pub(crate) fn try_lock_retention(config: &ConfigFile) -> Result<Vec<fs::File>> {
    let public = config.public_learning.as_ref().map(|policy| &policy.directory);
    let control = config.model_lifecycle.as_ref().map(|policy| &policy.learner_directory);
    [public, control]
        .into_iter()
        .flatten()
        .map(|directory| {
            let lock = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(directory.join(RETENTION_LOCK))
                .map_err(|error| format!("learner retention lock: {error}"))?;
            lock.try_lock()
                .map_err(|error| format!("learner retention lock: {error}"))?;
            Ok(lock)
        })
        .collect()
}

pub(crate) fn retention_watermarks(config: &ConfigFile) -> Result<RetentionWatermarks> {
    let mut watermarks = RetentionWatermarks::default();
    if let Some(public) = &config.public_learning {
        watermarks.public_learner = Some(0);
        if let Some((contract, Some((sequence, hash, pos)), floor)) =
            read::<(String, Option<Bookmark>, Option<u64>)>(&public.directory.join(RETENTION))?
        {
            if contract != super::public_learner::identity(public, &config.binding)? {
                return Err("different public learner retention contract".into());
            }
            mm_core::journal::Journal::verify_read_position(
                &config.core_wal,
                config.maximum_record_bytes,
                pos,
                (sequence, hash),
            )?;
            watermarks.public_learner =
                Some(floor.map_or(0, |floor| sequence.min(floor).saturating_sub(1)));
        }
    }
    let Some(policy) = &config.model_lifecycle else {
        return Ok(watermarks);
    };
    watermarks.control_learner = Some(0);
    if let Some((contract, Some((sequence, hash, pos)), _)) =
        read::<(String, Option<Bookmark>, Option<u64>)>(&policy.learner_directory.join(RETENTION))?
    {
        if contract != identity(policy, &config.binding)? {
            return Err("different control learner retention contract".into());
        }
        mm_core::journal::Journal::verify_read_position(
            &config.core_wal,
            config.maximum_record_bytes,
            pos,
            (sequence, hash),
        )?;
        watermarks.control_learner = Some(sequence.saturating_sub(1));
    }
    Ok(watermarks)
}

pub(super) fn identity(policy: &Policy, binding: &Binding) -> Result<String> {
    fingerprint(&("control-learner-v32", policy, binding))
}

pub(super) fn replay_request_readiness(state: &State) -> [bool; 2] {
    [state.requests.budget.ready, state.config.requests.budget.ready]
}

pub(super) fn restore_replay_request_readiness(state: &mut State, [live, configured]: [bool; 2]) {
    state.requests.budget.ready = live;
    Arc::make_mut(&mut state.config).requests.budget.ready = configured;
}

// ---------------------------------------------------------------- market statistics

/// Incremental public observations needed by the local execution kernel.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarketStatistics {
    law_sha256: Option<String>,
    last_ticker: Option<mm_core::facts::Ticker>,
    touch_shifts: [u64; 2],
    touch_shift_up: [u64; 2],
    touch_exposure_seconds: f64,
}

impl MarketStatistics {
    fn observe(&mut self, law_sha256: &str, before: &State, after: &State, event: &Event) {
        if self.law_sha256.as_deref() != Some(law_sha256) {
            *self = Self { law_sha256: Some(law_sha256.to_owned()), ..Self::default() };
        }
        let covered = |state: &State| {
            state.book.invalid.is_none()
                && !state.public_sources.values().any(|source| source.identified_gap())
        };
        if !covered(before) || !covered(after) || after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
        {
            self.last_ticker = None;
            return;
        }
        let Event::EvidenceApplied { frame, .. } = event else {
            return;
        };
        if frame.source.starts_with("private/") || frame.source.ends_with("/transport") {
            return;
        }
        for fact in &frame.facts {
            let mm_core::input::Fact::Ticker(ticker) = fact else {
                continue;
            };
            if let Some(last) = &self.last_ticker
                && ticker.receive_ns > last.receive_ns
            {
                self.touch_exposure_seconds += (ticker.receive_ns - last.receive_ns) as f64 / 1e9;
                if ticker.bid != last.bid {
                    self.touch_shifts[0] += 1;
                    self.touch_shift_up[0] += u64::from(ticker.bid > last.bid);
                }
                if ticker.ask != last.ask {
                    self.touch_shifts[1] += 1;
                    self.touch_shift_up[1] += u64::from(ticker.ask < last.ask);
                }
            }
            self.last_ticker = Some(ticker.clone());
        }
    }
}

// The existing command-effect family spends 2.5% across its cells,
// outcomes and two tails. Use the same nominal budget per touch regime.
const COVERAGE_MISSES: f64 = 0.025;

fn touch_log_threshold(count: u64) -> f64 {
    let n = count as f64;
    // Four touch estimands, two tails each, and telescoping count weights
    // 1 / ((n + 1)(n + 2)). The weights sum to one over all looks.
    (8.0 / COVERAGE_MISSES).ln() + (n + 1.0).ln() + (n + 2.0).ln()
}

fn touch_rate(count: u64, exposure_seconds: f64) -> Result<Interval> {
    let n = count as f64;
    let limit = touch_log_threshold(count);
    let deviation = (2.0 * n * limit).sqrt();
    // Invert the counting-process exponential bound. The Poisson
    // divergence is at least (n - a)^2 / (2 max(n, a)), for compensator a.
    Interval::new(
        ((n - deviation) / exposure_seconds).next_down().max(0.0),
        ((n + deviation + 2.0 * limit) / exposure_seconds).next_up(),
    )
}

fn touch_direction(up: u64, total: u64) -> Result<Interval> {
    if up > total {
        return Err("touch improvements exceed observed shifts".into());
    }
    if total == 0 {
        return Interval::new(0.0, 1.0);
    }
    let n = total as f64;
    let point = up as f64 / n;
    let margin = (touch_log_threshold(total) / (2.0 * n)).sqrt();
    Interval::new(
        (point - margin).next_down().max(0.0),
        (point + margin).next_up().min(1.0),
    )
}

// ---------------------------------------------------------------- execution statistics

#[derive(Clone, Serialize, Deserialize)]
struct OrderTrack {
    resting_ns: Option<u64>,
    total_atoms: i64,
}

const MAX_FILL_OUTCOMES: usize = 20_000;
const MAX_COMMAND_EXECUTIONS: usize = 32;

fn retain_execution_sample(samples: &mut VecDeque<f64>, sample: f64) {
    while samples.len() >= MAX_FILL_OUTCOMES {
        samples.pop_front();
    }
    samples.push_back(sample);
}

fn execution_quantiles(samples: &VecDeque<f64>) -> Option<Interval> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<_> = samples.iter().copied().collect();
    sorted.sort_by(f64::total_cmp);
    let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
    Some(Interval { lower: at(0.1), upper: at(0.9) })
}

#[derive(Default, Serialize, Deserialize)]
struct CommandEffectObservations {
    rejected: u64,
    /// One timing observation per command, including later exchange-time evidence.
    accepted_by_command: BTreeMap<u64, Option<[u64; 2]>>,
    terminated_by_command: BTreeMap<u64, Option<[u64; 2]>>,
}

impl CommandEffectObservations {
    fn consume(&mut self, status: &str, record: &serde_json::Value) {
        if status == "Rejected" {
            self.rejected = self.rejected.saturating_add(1);
            return;
        }
        let samples = match record["receipt"]["outcome"].as_str() {
            Some("accepted") => &mut self.accepted_by_command,
            Some("amend_cancelled") => &mut self.terminated_by_command,
            _ => return,
        };
        let Some(command_id) = record["command_id"].as_u64() else { return };
        let bound = record["effect_delay_ns"][0].as_u64()
            .zip(record["effect_delay_ns"][1].as_u64())
            .filter(|&(lower, upper)| lower <= upper);
        let sample = samples.entry(command_id).or_default();
        if let Some((lower, upper)) = bound {
            *sample = Some([lower, upper]);
        }
        while samples.len() > MAX_FILL_OUTCOMES {
            samples.pop_first();
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionStatistics {
    tracks: BTreeMap<u64, OrderTrack>,
    /// Command id → order id for attempted posts awaiting their acknowledgement.
    attempts: BTreeMap<u64, (u64, u64)>,
    amendments_terminated: u64,
    unresolved_attempts: u64,
    timed_post_confirmations: VecDeque<f64>,
    timed_cancel_confirmations: VecDeque<f64>,
    timed_amend_confirmations: VecDeque<f64>,
    confirmations_without_acquisition_time: u64,
    /// Post, Cancel, Amend. Sample enclosures describe individual outcomes.
    command_races: [CommandEffectObservations; 3],
    fills: u64,
    partial_fills: u64,
    cancels: u64,
    rejections: u64,
    attempts_total: u64,
    exposure_seconds: f64,
    tracked_orders: u64,
    markouts: [MarkoutStatistics; mm_core::learning::MARKOUT_HORIZONS_S.len()],
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkoutStatistics {
    mature: u64,
    unavailable: u64,
    signed_price_delta_atoms: i128,
}

impl ExecutionStatistics {
    fn consume(&mut self, record: &serde_json::Value) {
        let kind = record["kind"].as_str().unwrap_or("");
        let clock_ns = record["clock_ns"].as_u64().unwrap_or(0);
        match kind {
            "command" | "command_effect_time" => {
                let status = record["status"].as_str().unwrap_or("");
                let timing_revision = kind == "command_effect_time";
                if (status == "Confirmed" || (!timing_revision && status == "Rejected"))
                    && record["attempted_ns"].as_u64().is_some()
                {
                    let action = &record["resolved_command"]["action"];
                    if let Some(operation) = ["Post", "Cancel", "Amend"].iter()
                        .position(|name| action.get(*name).is_some())
                    {
                        self.command_races[operation].consume(status, record);
                    }
                }
                if timing_revision {
                    return;
                }
                let id = record["command_id"].as_u64().unwrap_or(0);
                if status == "Confirmed" && let Some(attempted) = record["attempted_ns"].as_u64() {
                    let action = &record["resolved_command"]["action"];
                    let amended_to_terminal = action.get("Amend").is_some()
                        && record["receipt"]["outcome"].as_str() == Some("amend_cancelled");
                    if amended_to_terminal {
                        self.amendments_terminated = self.amendments_terminated.saturating_add(1);
                    }
                    let samples = if action.get("Post").is_some() {
                        Some(&mut self.timed_post_confirmations)
                    } else if action.get("Cancel").is_some() {
                        Some(&mut self.timed_cancel_confirmations)
                    } else if action.get("Amend").is_some() && !amended_to_terminal {
                        Some(&mut self.timed_amend_confirmations)
                    } else {
                        None
                    };
                    if let Some(samples) = samples {
                        match record["confirmation_receive_ns"].as_u64()
                            .and_then(|received| received.checked_sub(attempted))
                        {
                            Some(elapsed) => retain_execution_sample(samples, elapsed as f64 / 1e9),
                            None => self.confirmations_without_acquisition_time =
                                self.confirmations_without_acquisition_time.saturating_add(1),
                        }
                    }
                }
                if status == "Unknown" {
                    self.unresolved_attempts = self.unresolved_attempts.saturating_add(1);
                }
                if let Some(command) = record.get("command").filter(|c| !c.is_null()) {
                    if let Some(post) = command.get("action").and_then(|a| a.get("Post")) {
                        let order_id = post["key"]["id"].as_u64().unwrap_or(0);
                        self.attempts.insert(id, (order_id, 0));
                    }
                }
                match status {
                    "Attempted" => {
                        if let Some(entry) = self.attempts.get_mut(&id) {
                            entry.1 = record["attempted_ns"].as_u64().unwrap_or(clock_ns);
                            self.attempts_total += 1;
                        }
                    }
                    "Confirmed" => {
                        if let Some((order_id, attempted_ns)) = self.attempts.remove(&id)
                            && attempted_ns > 0
                            && clock_ns >= attempted_ns
                        {
                            if let Some(track) = self.tracks.get_mut(&order_id) {
                                track.resting_ns.get_or_insert(clock_ns);
                            }
                        }
                    }
                    "Rejected" | "Abandoned" => {
                        if self.attempts.remove(&id).is_some() && status == "Rejected" {
                            self.rejections += 1;
                        }
                    }
                    _ => {}
                }
            }
            "order" => {
                let id = record["order_id"].as_u64().unwrap_or(0);
                let terminal = record["terminal"].as_bool().unwrap_or(false);
                let total = record["total"].as_i64().unwrap_or(0);
                let filled = record["filled"].as_i64().unwrap_or(0);
                if record["reduce_only"].as_bool() != Some(false) {
                    return;
                }
                if !terminal {
                    self.tracks.entry(id).or_insert(OrderTrack {
                        resting_ns: None,
                        total_atoms: total,
                    }).total_atoms = total;
                } else if let Some(track) = self.tracks.remove(&id) {
                    if let Some(resting) = track.resting_ns
                        && clock_ns >= resting
                    {
                        self.exposure_seconds += (clock_ns - resting) as f64 / 1e9;
                        self.tracked_orders = self.tracked_orders.saturating_add(1);
                    }
                    if filled < total {
                        self.cancels = self.cancels.saturating_add(1);
                    }
                }
            }
            "fill" if record["reduce_only"].as_bool() == Some(false) => {
                let id = record["order_id"].as_u64().unwrap_or(0);
                let quantity = record["quantity"].as_i64().unwrap_or(0);
                self.fills = self.fills.saturating_add(1);
                if let Some(track) = self.tracks.get(&id)
                    && quantity < track.total_atoms
                {
                    self.partial_fills = self.partial_fills.saturating_add(1);
                }
            }
            "markout" | "markout_unavailable" => {
                let Some(index) = mm_core::learning::MARKOUT_HORIZONS_S
                    .iter()
                    .position(|horizon| record["horizon_s"].as_u64() == Some(*horizon))
                else {
                    return;
                };
                let statistics = &mut self.markouts[index];
                if let (Some(mark), Some(fill), Some(side)) = (
                    record["mark_price_atoms"].as_i64(),
                    record["fill_price"].as_i64(),
                    record["side"].as_i64(),
                ) {
                    statistics.mature = statistics.mature.saturating_add(1);
                    let delta = (i128::from(mark) - i128::from(fill)) * i128::from(side.signum());
                    statistics.signed_price_delta_atoms =
                        statistics.signed_price_delta_atoms.saturating_add(delta);
                } else {
                    statistics.unavailable = statistics.unavailable.saturating_add(1);
                }
            }
            _ => {}
        }
    }
    fn law(
        &self, market: &MarketStatistics, market_sha256: &str, through: Watermark,
        qualification: Option<ExecutionQualification>,
        fill_cells: Vec<FillCell>,
    ) -> Result<ExecutionLaw> {
        let service_fraction = Interval { lower: 0.0, upper: 1.0 };
        let exposure = market.touch_exposure_seconds;
        if market.law_sha256.as_deref() != Some(market_sha256)
            || !exposure.is_finite() || exposure <= 0.0
        {
            return Err("touch statistics lack covered exposure for the market law".into());
        }
        Ok(ExecutionLaw {
            service_fraction,
            fill_cells,
            touch_shift_rates: [
                touch_rate(market.touch_shifts[0], exposure)?,
                touch_rate(market.touch_shifts[1], exposure)?,
            ],
            touch_shift_up_fraction: [
                touch_direction(market.touch_shift_up[0], market.touch_shifts[0])?,
                touch_direction(market.touch_shift_up[1], market.touch_shifts[1])?,
            ],
            qualification,
            evidence: ExecutionEvidence {
                attempts: self.attempts_total,
                fills: self.fills,
                partial_fills: self.partial_fills,
                cancels: self.cancels,
                rejections: self.rejections,
                exposure_seconds: self.exposure_seconds,
                touch_shifts: market.touch_shifts,
                touch_shift_up: market.touch_shift_up,
                touch_exposure_seconds: exposure,
                tracked_orders: self.tracked_orders,
                through,
            },
        })
    }
}

// ---------------------------------------------------------------- operating windows

#[derive(Default, Serialize, Deserialize)]
struct InventoryExitStatistics {
    open: Option<InventoryEpisode>,
    completed: u64,
    censored: u64,
    total_seconds: f64,
    censored_seconds: f64,
    total_trading_pnl_atoms: i128,
    pnl_observations: u64,
}

#[derive(Serialize, Deserialize)]
struct InventoryEpisode {
    started_ns: u64,
    start_cash: Option<i128>,
}

impl InventoryExitStatistics {
    fn observe(&mut self, before: &State, after: &State, event: &Event) {
        let prior = before.ledger.position;
        let current = after.ledger.position;
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.clock_ns < before.clock_ns
            || (current != 0 && prior != 0 && current.signum() != prior.signum())
        {
            if let Some(episode) = self.open.take() {
                self.censored = self.censored.saturating_add(1);
                self.censored_seconds += before.clock_ns.saturating_sub(episode.started_ns) as f64 / 1e9;
            }
            return;
        }
        if prior == 0 && current != 0 {
            self.open = Some(InventoryEpisode {
                started_ns: after.clock_ns,
                start_cash: if before.ledger.missing_fees() == 0 {
                    before.ledger.trading_cash(before.config.contract.money_decimals).ok()
                } else {
                    None
                },
            });
        } else if current == 0 && let Some(episode) = self.open.take() {
            self.completed = self.completed.saturating_add(1);
            self.total_seconds += after.clock_ns.saturating_sub(episode.started_ns) as f64 / 1e9;
            if after.ledger.missing_fees() == 0
                && let Some(start) = episode.start_cash
                && let Ok(end) = after.ledger.trading_cash(after.config.contract.money_decimals)
                && let Some(pnl) = end.checked_sub(start)
                && let Some(total) = self.total_trading_pnl_atoms.checked_add(pnl)
            {
                self.total_trading_pnl_atoms = total;
                self.pnl_observations = self.pnl_observations.saturating_add(1);
            }
        }
    }
}

/// Observed settlement of the obligations carried through the operating end.
#[derive(Serialize, Deserialize)]
struct TerminalDisposalObservation {
    operating_end_ns: u64,
    opening_cut_ns: u64,
    opening_position_atoms: i64,
    /// Absent on left-censored recovery. Preserve cumulative fills and the
    /// pending action together so an amendment is one order across generations.
    #[serde(deserialize_with = "Option::deserialize")]
    opening_portfolio: Option<TerminalPortfolio>,
    opening_mark_receive_ns: Option<u64>,
    opening_wealth_18: Option<i128>,
    /// Durable attempts from the operating end through closing reconciliation.
    #[serde(deserialize_with = "Option::deserialize")]
    disposal_request_attempts: Option<u64>,
    interrupted: bool,
    execution_settled_ns: Option<u64>,
    fees_reconciled_ns: Option<u64>,
    closing_trading_cash_18: Option<i128>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalPortfolio {
    active_orders: BTreeMap<u64, mm_core::engine::ManagedOrder>,
    pending_commands: Vec<mm_core::engine::Intent>,
    unsettled_reports: BTreeMap<u64, mm_core::engine::TerminalReport>,
}

/// Keep the bounded status file independent of the size of the checkpointed portfolio.
#[derive(Serialize)]
struct TerminalDisposalStatus {
    operating_end_ns: u64,
    opening_cut_ns: u64,
    opening_position_atoms: i64,
    opening_active_orders: Option<usize>,
    opening_pending_commands: Option<usize>,
    opening_unsettled_reports: Option<usize>,
    interrupted: bool,
    disposal_request_attempts: Option<u64>,
    execution_settled_ns: Option<u64>,
    fees_reconciled_ns: Option<u64>,
    observed_cut: Option<TerminalDisposalCut>,
}

/// The actual residual portfolio at a committed evaluation cut. Marked wealth
/// remains conditional on the observed Mark and complete fee bookkeeping.
#[derive(Serialize)]
struct TerminalDisposalCut {
    through: Watermark,
    evaluated_ns: u64,
    remaining_position_atoms: i64,
    position_confirmed: bool,
    active_orders: usize,
    pending_commands: usize,
    unsettled_reports: usize,
    missing_fees: usize,
    mark_receive_ns: Option<u64>,
    marked_trading_wealth_18: Option<i128>,
    marked_change_from_opening_18: Option<i128>,
    next_reduce_depth: Result<Option<mm_core::engine::TerminalDisposalDepth>>,
    session_settled: bool,
}

impl TerminalDisposalObservation {
    fn status(&self, cut: Option<&(u64, [u8; 32], Arc<State>)>) -> TerminalDisposalStatus {
        let portfolio = self.opening_portfolio.as_ref();
        TerminalDisposalStatus {
            operating_end_ns: self.operating_end_ns,
            opening_cut_ns: self.opening_cut_ns,
            opening_position_atoms: self.opening_position_atoms,
            opening_active_orders: portfolio.map(|p| p.active_orders.len()),
            opening_pending_commands: portfolio.map(|p| p.pending_commands.len()),
            opening_unsettled_reports: portfolio.map(|p| p.unsettled_reports.len()),
            interrupted: self.interrupted,
            disposal_request_attempts: self.disposal_request_attempts,
            execution_settled_ns: self.execution_settled_ns,
            fees_reconciled_ns: self.fees_reconciled_ns,
            observed_cut: cut.and_then(|(sequence, hash, state)| {
                if state.config.mandate.expires_ns != Some(self.operating_end_ns)
                    || state.clock_ns < self.operating_end_ns
                {
                    return None;
                }
                let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms
                    .checked_mul(1_000_000);
                let mark = state.official_mark.as_ref().filter(|mark| {
                    state.clock_ns.checked_sub(mark.receive_ns).zip(maximum_age_ns)
                        .is_some_and(|(age, maximum)| age <= maximum)
                });
                let wealth = mark.filter(|_| state.position_confirmed && state.ledger.missing_fees() == 0)
                    .and_then(|mark| state.ledger.exact_trading_wealth(
                        mark.price_atoms, state.config.contract.money_decimals,
                    ).ok());
                let opening_qualified = !self.interrupted
                    && self.opening_cut_ns < self.operating_end_ns
                    && self.opening_mark_receive_ns.and_then(|received|
                        self.operating_end_ns.checked_sub(received)).zip(maximum_age_ns)
                        .is_some_and(|(age, maximum)| age <= maximum);
                Some(TerminalDisposalCut {
                    through: Watermark { sequence: *sequence, chain_sha256: mm_core::journal::hex(hash) },
                    evaluated_ns: state.clock_ns,
                    remaining_position_atoms: state.ledger.position,
                    position_confirmed: state.position_confirmed,
                    active_orders: state.active_orders().count(),
                    pending_commands: state.pending_commands().count(),
                    unsettled_reports: state.unsettled_terminal_reports().count(),
                    missing_fees: state.ledger.missing_fees(),
                    mark_receive_ns: mark.map(|mark| mark.receive_ns),
                    marked_trading_wealth_18: wealth,
                    marked_change_from_opening_18: opening_qualified.then(|| {
                        wealth?.checked_sub(self.opening_wealth_18?)
                    }).flatten(),
                    next_reduce_depth: maximum_age_ns
                        .ok_or_else(|| "terminal depth maximum market age overflow".to_owned())
                        .and_then(|maximum| state.terminal_disposal_depth(maximum)),
                    session_settled: state.session_settled() && state.position_confirmed,
                })
            }),
        }
    }

    /// Reconciled, capital-neutral cash change from the pre-end marked cut
    /// through flat settlement, in 10^-18 settlement currency. The cut and the Mark
    /// must both be recent enough to describe the terminal opening state.
    fn realized_change(&self, state: &State, maximum_age_ns: u64) -> Option<i128> {
        if self.interrupted || self.opening_cut_ns >= self.operating_end_ns
            || self.operating_end_ns.checked_sub(self.opening_mark_receive_ns?)? > maximum_age_ns
        {
            return None;
        }
        let settled = self.execution_settled_ns?;
        let reconciled = self.fees_reconciled_ns?;
        if settled < self.operating_end_ns || reconciled < settled {
            return None;
        }
        let closing_cash = self.committed_closing_cash(state, reconciled)?;
        if self.closing_trading_cash_18 != Some(closing_cash) {
            return None;
        }
        closing_cash.checked_sub(self.opening_wealth_18?)
    }

    fn committed_closing_cash(&self, state: &State, completed_ns: u64) -> Option<i128> {
        let closing = state.operating_ledger.closing.as_ref()?;
        if state.config.mandate.expires_ns != Some(self.operating_end_ns)
            || closing.completed_ns != completed_ns
            || closing.completed_ns < self.operating_end_ns
            || closing.wal_anchor.is_none()
        {
            return None;
        }
        Some(closing.trading_cash_18)
    }

    fn observe(observation: &mut Option<Self>, before: &State, after: &State, event: &Event) {
        let Some(end) = after.config.mandate.expires_ns else {
            return;
        };
        let discontinuity = after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. });
        if after.clock_ns < end {
            if discontinuity && let Some(record) = observation.as_mut()
                && record.operating_end_ns == end && record.fees_reconciled_ns.is_none()
            {
                record.interrupted = true;
            }
            return;
        }
        if observation.as_ref().is_none_or(|record| record.operating_end_ns != end) {
            // When resuming beyond T, the opening cut is left-censored.
            let opening = (before.clock_ns < end
                && before.config.mandate.expires_ns == Some(end)
                && !discontinuity)
                .then_some(before);
            let cut = opening.unwrap_or(after);
            let mark = opening.and_then(|state| state.official_mark.as_ref())
                .filter(|mark| mark.receive_ns <= cut.clock_ns);
            let decimals = cut.config.contract.money_decimals;
            *observation = Some(Self {
                operating_end_ns: end,
                opening_cut_ns: cut.clock_ns,
                opening_position_atoms: cut.ledger.position,
                opening_portfolio: opening.map(|state| TerminalPortfolio {
                    active_orders: state.active_orders().map(|(&id, order)| (id, order.clone())).collect(),
                    pending_commands: state.pending_commands().map(|(_, intent)| intent.clone()).collect(),
                    unsettled_reports: state.unsettled_terminal_reports()
                        .map(|(id, report)| (id, report.clone())).collect(),
                }),
                opening_mark_receive_ns: mark.map(|mark| mark.receive_ns),
                opening_wealth_18: mark
                    .filter(|_| cut.position_confirmed && cut.ledger.missing_fees() == 0)
                    .and_then(|mark| cut.ledger.exact_trading_wealth(mark.price_atoms, decimals).ok()),
                disposal_request_attempts: opening.map(|_| 0),
                interrupted: opening.is_none(),
                execution_settled_ns: None,
                fees_reconciled_ns: None,
                closing_trading_cash_18: None,
            });
        }
        let Some(record) = observation.as_mut() else {
            return;
        };
        if record.fees_reconciled_ns.is_some() {
            return;
        }
        record.interrupted |= discontinuity;
        if record.interrupted {
            record.disposal_request_attempts = None;
        } else if matches!(event, Event::Attempt { .. }) {
            record.disposal_request_attempts = record.disposal_request_attempts
                .and_then(|count| count.checked_add(1));
        }
        if discontinuity || !after.session_settled() || !after.position_confirmed {
            // A late execution can reopen the portfolio after an earlier flat cut.
            // Only the settled interval reaching the closing reconciliation counts.
            record.execution_settled_ns = None;
            return;
        }
        record.execution_settled_ns.get_or_insert(after.clock_ns);
        if let Event::Reconciliation(snapshot) = event
            && let Some(cash) = record.committed_closing_cash(after, snapshot.completed_ns)
        {
            record.closing_trading_cash_18 = Some(cash);
            record.fees_reconciled_ns = Some(snapshot.completed_ns);
        }
    }
}

/// Realized rates on frozen evidence windows (final design §14.1).
#[derive(Default, Serialize, Deserialize)]
struct OperatingWindows {
    window_start_ns: Option<u64>,
    start_wealth: Option<i128>,
    start_trades: usize,
    attempted_requests: u64,
    maker_notional_atoms: i128,
    quadratic_variation: f64,
    last_mark: Option<i64>,
    capital_seconds: f64,
    last_clock_ns: Option<u64>,
    completed: Vec<CompletedWindow>,
    missed_in_a_row: u32,
    /// Decayed second moment of the risk, request, and capital violations.
    signal_variance: [f64; 3],
    /// Windows in a row each constraint was violated while its multiplier
    /// sat at its cap.
    saturated_violations: [u32; 3],
}

const CONSTRAINTS: [&str; 3] = ["running_risk_rate", "request_rate", "capital_occupancy"];

#[derive(Clone, Serialize, Deserialize)]
struct CompletedWindow {
    start_ns: u64,
    end_ns: u64,
    fills: u64,
    maker_rate: f64,
    profit_rate: f64,
    risk_rate: f64,
    request_rate: f64,
    capital_mean: f64,
    sufficient: bool,
    /// The normalising signal scale √(v + ε) and the saturation of each
    /// multiplier after this window, in `CONSTRAINTS` order.
    signal_scale: [f64; 3],
    saturated: [bool; 3],
}

impl OperatingWindows {
    fn observe(
        &mut self,
        before: &State,
        after: &State,
        event: &Event,
        authorization: &OperatingAuthorization,
        money_scale: f64,
        constraints: &mut OperatingConstraints,
    ) -> Result<()> {
        let Some(mark) = after.official_mark.as_ref() else {
            return Ok(());
        };
        let decimals = after.config.contract.money_decimals;
        let wealth = after.ledger.trading_wealth(mark.price_atoms, decimals)?;
        let now_ns = after.clock_ns;
        if let Some(last) = self.last_clock_ns
            && now_ns > last
        {
            let dt = (now_ns - last) as f64 / 1e9;
            let position = before.ledger.position.checked_abs().ok_or("operating inventory overflow")?;
            let margin = after
                .config
                .contract
                .required_margin(after.config.contract.notional(mark.price_atoms, position)?)?
                as f64
                / money_scale;
            self.capital_seconds += margin * dt;
            if let Some(last_mark) = self.last_mark {
                let d = (mark.price_atoms - last_mark) as f64;
                let exposure = before.ledger.position as f64 * after.config.contract.notional_multiplier()? as f64 / money_scale;
                self.quadratic_variation += (exposure * d).powi(2);
            }
        }
        self.last_clock_ns = Some(now_ns);
        self.last_mark = Some(mark.price_atoms);
        if matches!(event, Event::Attempt { .. }) {
            self.attempted_requests = self.attempted_requests.saturating_add(1);
        }
        let mut counted = std::collections::BTreeSet::new();
        let mut count_maker = |id| -> Result<()> {
            if !counted.insert(id)
                || before.ledger.recorded_trade(id).is_some_and(|trade| trade.maker == Some(true))
            {
                return Ok(());
            }
            if let Some(trade) = after.ledger.recorded_trade(id)
                && trade.maker == Some(true)
            {
                let notional = after.config.contract.notional(trade.price, trade.quantity)?;
                self.maker_notional_atoms = self.maker_notional_atoms.checked_add(notional)
                    .ok_or("operating maker notional overflow")?;
            }
            Ok(())
        };
        match event {
            Event::EvidenceApplied { frame, .. } => {
                for fact in &frame.facts {
                    if let mm_core::input::Fact::Fill { trade, .. } = fact {
                        count_maker(trade.id)?;
                    }
                }
            }
            Event::Fill { trade, .. } => count_maker(trade.id)?,
            _ => {}
        }
        let Some(start) = self.window_start_ns else {
            self.window_start_ns = Some(now_ns);
            self.start_wealth = Some(wealth);
            self.start_trades = after.ledger.trade_count();
            self.attempted_requests = 0;
            self.maker_notional_atoms = 0;
            self.quadratic_variation = 0.0;
            self.capital_seconds = 0.0;
            return Ok(());
        };
        let window_ns = (authorization.evidence_window_seconds * 1e9) as u64;
        if now_ns < start.saturating_add(window_ns) {
            return Ok(());
        }
        let seconds = (now_ns - start) as f64 / 1e9;
        let fills = after.ledger.trade_count().saturating_sub(self.start_trades) as u64;
        let profit_rate = (wealth - self.start_wealth.unwrap_or(wealth)) as f64 / money_scale / seconds;
        let maker_rate = self.maker_notional_atoms as f64 / money_scale / seconds;
        let risk_rate = self.quadratic_variation / seconds;
        let request_rate = self.attempted_requests as f64 / seconds;
        let capital_mean = self.capital_seconds / seconds;
        let sufficient = fills >= authorization.minimum_window_fills;
        let mut signal_scale = [0.0f64; 3];
        let mut saturated = [false; 3];
        if sufficient {
            // Violations e (positive: the constraint is violated).
            let violations = [
                risk_rate - authorization.running_risk_rate_limit,
                request_rate - authorization.request_rate_limit,
                capital_mean - authorization.capital_limit,
            ];
            let steps = [
                authorization.risk_multiplier_step,
                authorization.request_multiplier_step,
                authorization.capital_multiplier_step,
            ];
            let caps = [
                authorization.risk_multiplier_cap,
                authorization.request_multiplier_cap,
                authorization.capital_multiplier_cap,
            ];
            let previous = self.completed.iter().rfind(|window| window.sufficient);
            let weight = previous.map_or(1.0, |window| {
                let elapsed_seconds = now_ns.saturating_sub(window.end_ns) as f64 / 1e9;
                -(-elapsed_seconds / authorization.evidence_window_seconds).exp_m1()
            });
            for (second_moment, violation) in self.signal_variance.iter_mut().zip(violations) {
                *second_moment = (1.0 - weight) * *second_moment + weight * violation.powi(2);
            }
            let mut values = [
                constraints.running_risk,
                constraints.resources[REQUESTS],
                constraints.resources[CAPITAL_SECONDS],
            ];
            for k in 0..3 {
                let scale = (self.signal_variance[k] + authorization.signal_noise_floor).sqrt();
                signal_scale[k] = scale;
                let step = (steps[k] * violations[k] / scale)
                    .clamp(-authorization.maximum_multiplier_step, authorization.maximum_multiplier_step);
                values[k] = (values[k] + step).clamp(0.0, caps[k]);
                saturated[k] = values[k] >= caps[k];
                if saturated[k] && violations[k] > 0.0 {
                    self.saturated_violations[k] = self.saturated_violations[k].saturating_add(1);
                } else {
                    self.saturated_violations[k] = 0;
                }
            }
            constraints.running_risk = values[0];
            constraints.resources[REQUESTS] = values[1];
            constraints.resources[CAPITAL_SECONDS] = values[2];
            if profit_rate < authorization.minimum_profit_rate {
                self.missed_in_a_row = self.missed_in_a_row.saturating_add(1);
            } else {
                self.missed_in_a_row = 0;
            }
        }
        self.completed.push(CompletedWindow {
            start_ns: start,
            end_ns: now_ns,
            fills,
            maker_rate,
            profit_rate,
            risk_rate,
            request_rate,
            capital_mean,
            sufficient,
            signal_scale,
            saturated,
        });
        if self.completed.len() > 256 {
            self.completed.remove(0);
        }
        self.window_start_ns = Some(now_ns);
        self.start_wealth = Some(wealth);
        self.start_trades = after.ledger.trade_count();
        self.attempted_requests = 0;
        self.maker_notional_atoms = 0;
        self.quadratic_variation = 0.0;
        self.capital_seconds = 0.0;
        Ok(())
    }
    fn budget_valid(&self, authorization: &OperatingAuthorization) -> bool {
        self.completed.iter().any(|w| w.sufficient)
            && self.missed_in_a_row < authorization.maximum_missed_windows
            && self.persistently_violated(authorization).next().is_none()
    }

    fn persistently_violated(
        &self,
        authorization: &OperatingAuthorization,
    ) -> impl Iterator<Item = &'static str> {
        let limit = authorization.maximum_missed_windows;
        CONSTRAINTS.into_iter().zip(self.saturated_violations)
            .filter_map(move |(name, windows)| (windows >= limit).then_some(name))
    }
}

// ---------------------------------------------------------------- learner state

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum AttemptPublicEvent {
    Trade(mm_core::facts::PublicTrade),
    Touch { bid_improved: Option<bool>, ask_improved: Option<bool> },
    CoincidentTradeAndTouch,
    ReviewDeadline,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptPublicSample {
    command_id: u64,
    operation: u8,
    attempted_ns: u64,
    review_deadline_ns: u64,
    regime: u64,
    delay_ns: u64,
    public_event: AttemptPublicEvent,
    event_delay_bounds_ns: Option<(u64, u64)>,
    #[serde(deserialize_with = "Option::deserialize")]
    review_mark: Option<mm_core::facts::OfficialMark>,
    matched_result: Option<AttemptPublicResult>,
    first_execution: Option<AttemptExecution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    following_executions: Vec<AttemptExecution>,
    intervening_cut: bool,
    origin: AttemptOrigin,
    event_through: Watermark,
    retained_through: Watermark,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptOrigin {
    through: Watermark,
    action: mm_core::joint::control::Action,
    previous_order: Option<AttemptOrder>,
    concurrent_orders_sha256: [u8; 32],
    certificate: Option<mm_core::engine::DecisionCertificate>,
    #[serde(deserialize_with = "Option::deserialize")]
    command_fill_forecast: Option<mm_core::control::fill::FillMoments>,
    market_parameters_sha256: Option<String>,
    ticker: mm_core::facts::Ticker,
    #[serde(deserialize_with = "Option::deserialize")]
    mark_atoms: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
    external_touch: Option<Touch>,
}

impl AttemptOrigin {
    fn command_geometry(&self, units: &mm_core::rules::Units) -> Option<CommandGeometry> {
        use mm_core::joint::control::Action;
        let touch = self.external_touch.as_ref()?;
        units.validate().ok()?;
        let existing = || {
            let old = self.previous_order.as_ref()?;
            if old.price_atoms % units.tick != 0 || old.total_atoms % units.lot != 0
                || old.filled_atoms < 0 || old.filled_atoms % units.lot != 0
            {
                return None;
            }
            let filled_lots = old.filled_atoms / units.lot;
            let remaining_lots = (old.total_atoms / units.lot).checked_sub(filled_lots)?;
            let quote = CommandQuote::from_ticks(
                i8::try_from(old.side).ok()?, old.price_atoms / units.tick, remaining_lots, touch,
            ).ok()?;
            Some((quote, filled_lots))
        };
        let (previous, requested) = match self.action {
            Action::Post { side, price, lots, .. } => (
                None, Some(CommandQuote::from_ticks(side, price, lots, touch).ok()?),
            ),
            Action::Cancel { .. } => (Some(existing()?.0), None),
            Action::Amend { price, total_lots, .. } => {
                let (old, filled_lots) = existing()?;
                let remaining = total_lots.checked_sub(filled_lots)?;
                (Some(old), Some(CommandQuote::from_ticks(old.side, price, remaining, touch).ok()?))
            }
            Action::Reduce { .. } => return None,
        };
        Some(CommandGeometry { spread_ticks: touch.spread_ticks(), previous, requested })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptOrder {
    side: i64,
    price_atoms: i64,
    total_atoms: i64,
    filled_atoms: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingPublicAttempt {
    operation: u8,
    attempted_ns: u64,
    deadline_ns: u64,
    origin: AttemptOrigin,
    intervening_cut: bool,
    first_execution: Option<AttemptExecution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    following_executions: Vec<AttemptExecution>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptExecution {
    order: mm_core::joint::control::OrderKey,
    trade: mm_core::ledger::Trade,
    received_ns: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    execution_time_bounds_ns: Option<(u64, u64)>,
    through: Watermark,
    inventory_before_atoms: i64,
    inventory_after_atoms: i64,
    remaining_atoms: i64,
    successor_price_atoms: i64,
    successor_terminal: bool,
    successor_pending: mm_core::orders::Pending,
    #[serde(deserialize_with = "Option::deserialize")]
    settled_result: Option<mm_core::engine::ReceiptOutcome>,
    mark_before_atoms: Option<i64>,
    mark_after_atoms: Option<i64>,
    net_edge_18: Option<i128>,
    isolated_cut: bool,
}

impl AttemptExecution {
    fn occurred_during(&self, attempted_ns: u64, deadline_ns: u64) -> bool {
        self.execution_time_bounds_ns.is_some_and(|(lower, upper)| {
            attempted_ns <= lower && lower <= upper && upper < deadline_ns
        })
    }

    fn observe(
        command_id: u64, pending: &PendingPublicAttempt, before: &State, after: &State, event: &Event,
        through: Watermark,
    ) -> Option<Vec<Self>> {
        use mm_core::{engine::CommandStatus, input::Fact, joint::control::Action, orders::Pending};
        let Event::EvidenceApplied { frame, .. } = event else { return None };
        if !matches!(frame.source.as_str(), "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE")
            || !(pending.attempted_ns..pending.deadline_ns).contains(&frame.receive_ns)
        {
            return None;
        }
        let key = match &pending.origin.action {
            Action::Post { key, .. } | Action::Amend { key, .. } | Action::Cancel { key } => key,
            Action::Reduce { .. } => return None,
        };
        let old = before.orders.get(&key.id)?;
        let new = after.orders.get(&key.id)?;
        let amended_generation = matches!(&pending.origin.action, Action::Amend { new_generation, .. }
            if *new_generation == old.generation && *new_generation > key.generation);
        if (old.generation != key.generation && !amended_generation) || old.reduce_only || new.reduce_only {
            return None;
        }
        let booked = frame.facts.iter().filter_map(|fact| {
            let Fact::Fill { order_id, generation, trade } = fact else { return None };
            (before.ledger.recorded_trade(trade.id).is_none())
                .then(|| after.ledger.recorded_trade(trade.id).map(|trade| (*order_id, *generation, trade)))?
        });
        if new.generation != old.generation {
            return None;
        }
        let capacity = MAX_COMMAND_EXECUTIONS.checked_sub(
            pending.following_executions.len() + usize::from(pending.first_execution.is_some()),
        )?;
        let mut trades = Vec::new();
        let mut seen = BTreeSet::new();
        let mut filled = 0i64;
        let mut position = before.ledger.position;
        for (order_id, generation, trade) in booked {
            if order_id != key.id || generation != Some(old.generation)
                || trade.side != old.order.side || trade.quantity <= 0 || trade.maker == Some(false)
                || !new.order.trades_in(trade.id, trade.id).any(|(_, quantity)| quantity == trade.quantity)
            {
                return None;
            }
            if seen.insert(trade.id) {
                if trades.len() == capacity {
                    return None;
                }
                filled = filled.checked_add(trade.quantity)?;
                position = position.checked_add(trade.side.checked_mul(trade.quantity)?)?;
                trades.push(trade);
            }
        }
        if trades.is_empty()
            || new.order.filled.checked_sub(old.order.filled)? != filled
            || after.ledger.position != position
        {
            return None;
        }
        let maximum_age = before.model.as_ref()?.support.maximum_market_age_ns;
        let execution_time_bounds_ns = |exchange_ms| {
            if before.authority_faults.contains_key("/fapi/v1/time") {
                return None;
            }
            before.authority_sources.get("/fapi/v1/time")?
                .exchange_transaction_time_range(exchange_ms, frame.receive_ns)
        };
        let mark = |state: &State| {
            let mark = state.official_mark.as_ref()?;
            let age = frame.receive_ns.checked_sub(mark.receive_ns)?;
            (age <= maximum_age).then_some(mark.price_atoms)
        };
        let settled_result = after.commands.get(&command_id).and_then(|intent| {
            let receipt = intent.receipt.as_ref()?;
            let result_in_frame =
                mm_core::learning::command_result_receive_ns(event, command_id) == Some(frame.receive_ns)
                    && receipt.total == new.order.total
                    && receipt.filled == new.order.filled
                    && receipt.terminal == new.order.terminal;
            let previously_accepted_quote = (matches!(&pending.origin.action, Action::Post { .. }) || amended_generation)
                && receipt.outcome == mm_core::engine::ReceiptOutcome::Accepted
                && !receipt.terminal
                && receipt.total == old.order.total
                && old.order.total == new.order.total
                && receipt.filled <= old.order.filled
                && !old.order.terminal
                && old.order.pending == Pending::None
                && before.commands.get(&command_id).is_some_and(|prior| {
                    prior.status == CommandStatus::Confirmed && prior.receipt.as_ref() == Some(receipt)
                });
            (matches!(intent.status, CommandStatus::Confirmed | CommandStatus::Rejected)
                && (result_in_frame || previously_accepted_quote)
                && new.order.pending == Pending::None
                && receipt.command_id == command_id
                && after.terminal_reports.get(&key.id).is_none_or(|report| {
                    report.order.id == key.id && report.order.generation == new.generation
                        && report.total == new.order.total
                        && report.filled == new.order.filled && new.order.terminal
                }))
                .then_some(receipt.outcome)
        });
        let isolated_cut = !market_inputs_except_trade_changed(before, after)
            && before.last_public_trade == after.last_public_trade
            && before.ledger.trade_count().checked_add(trades.len()) == Some(after.ledger.trade_count())
            && before.ledger.cash_event_count() == after.ledger.cash_event_count()
            && before.orders.iter().filter(|(id, _)| **id != key.id)
                .eq(after.orders.iter().filter(|(id, _)| **id != key.id));
        let count = trades.len();
        let mut position = before.ledger.position;
        let mut remaining = new.order.total.checked_sub(old.order.filled)?;
        trades.into_iter().enumerate().map(|(index, trade)| {
            let inventory_before_atoms = position;
            position = position.checked_add(trade.side.checked_mul(trade.quantity)?)?;
            remaining = remaining.checked_sub(trade.quantity)?;
            let mut execution = Self {
                order: mm_core::joint::control::OrderKey { id: key.id, generation: old.generation },
                trade: trade.clone(), received_ns: frame.receive_ns,
                execution_time_bounds_ns: trade.execution_ms.and_then(execution_time_bounds_ns),
                through: through.clone(),
                inventory_before_atoms, inventory_after_atoms: position, remaining_atoms: remaining,
                successor_price_atoms: new.price,
                successor_terminal: index + 1 == count && new.order.terminal,
                successor_pending: new.order.pending,
                settled_result,
                mark_before_atoms: mark(before), mark_after_atoms: mark(after),
                net_edge_18: None, isolated_cut,
            };
            execution.net_edge_18 = execution.net_edge(after);
            Some(execution)
        }).collect()
    }

    fn enrich(&mut self, state: &State) -> bool {
        if let Some(trade) = state.ledger.recorded_trade(self.trade.id)
            && self.trade != *trade
        {
            self.trade = trade.clone();
            self.net_edge_18 = self.net_edge(state);
            return true;
        }
        false
    }

    fn net_edge(&self, state: &State) -> Option<i128> {
        if self.trade.maker != Some(true) || self.trade.execution_ms.is_none() {
            return None;
        }
        let contract = &state.config.contract;
        let scale = 10_i128.checked_pow(u32::from(18_u8.checked_sub(contract.money_decimals)?))?;
        let mark = self.mark_after_atoms?;
        self.mark_before_atoms?;
        let movement = i128::from(mark).checked_sub(i128::from(self.trade.price))?;
        let fill_value = movement.checked_mul(i128::from(self.trade.quantity))?
            .checked_mul(i128::from(self.trade.side))?
            .checked_mul(contract.notional_multiplier().ok()?)?;
        fill_value.checked_sub(self.trade.fee?)?.checked_mul(scale)?.checked_sub(self.trade.fee_residual)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct AttemptPublicResult {
    receive_delay_ns: u64,
    commit_delay_ns: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    effect_delay_ns: Option<[u64; 2]>,
    clean: bool,
    outcome: mm_core::engine::ReceiptOutcome,
    through: Watermark,
}

impl AttemptPublicSample {
    fn confirmed_ordering(&self) -> Option<mm_core::engine::ReceiptOutcome> {
        let review_duration_ns = self.review_deadline_ns.checked_sub(self.attempted_ns)?;
        let result = self.matched_result.as_ref()?;
        if !result.clean
            || result.receive_delay_ns >= review_duration_ns
            || result.through.sequence <= self.origin.through.sequence
            || result.through.sequence >= self.event_through.sequence
            || result.through.sequence > self.retained_through.sequence
        {
            return None;
        }
        let (lower, upper) = self.event_delay_bounds_ns?;
        (lower <= upper && upper <= review_duration_ns && result.receive_delay_ns < lower)
            .then_some(result.outcome)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptPublicEvidence {
    pending: BTreeMap<u64, PendingPublicAttempt>,
    results_before_event: BTreeMap<u64, AttemptPublicResult>,
    awaiting_result: BTreeMap<u64, (u64, u64, AttemptPublicSample)>,
    samples: VecDeque<AttemptPublicSample>,
    censored: u64,
    locally_not_sent: u64,
    regime: u64,
}

#[derive(Clone, Copy)]
struct AttemptEvidenceWindow<'a> {
    now_ns: u64,
    age_ns: u64,
    through_sequence: u64,
    units: &'a mm_core::rules::Units,
    minimum_effect_samples: u64,
}

impl AttemptPublicSample {
    fn review_mark_change_atoms(&self, maximum_age_ns: u64) -> Option<i64> {
        let mark = self.review_mark.as_ref()?;
        let endpoint_ns = self.attempted_ns.checked_add(self.delay_ns)?;
        let age_ns = endpoint_ns.checked_sub(mark.receive_ns)?;
        if endpoint_ns > self.review_deadline_ns || age_ns > maximum_age_ns {
            return None;
        }
        mark.price_atoms.checked_sub(self.origin.mark_atoms?)
    }

    fn observed_fill_mark(&self, lots: i64, units: &mm_core::rules::Units, maximum_age_ns: u64) -> Option<f64> {
        if lots == 0 {
            return Some(0.0);
        }
        if units.tick <= 0 { return None; }
        Some(lots as f64 * self.review_mark_change_atoms(maximum_age_ns)? as f64 / units.tick as f64)
    }

    fn enrich_executions(&mut self, state: &State) -> bool {
        let mut changed = false;
        for execution in self.first_execution.iter_mut().chain(&mut self.following_executions) {
            changed |= execution.enrich(state);
        }
        changed
    }

    fn settled_fill(
        &self, key: CommandEffectKey, units: &mm_core::rules::Units,
        contract: &mm_core::contracts::Contract, fees: &mm_core::contracts::FeeSchedule,
        maximum_mark_age_ns: u64,
    ) -> Option<CommandFillShape> {
        use mm_core::engine::ReceiptOutcome;
        use mm_core::joint::control::Action;
        units.validate().ok()?;
        let fill = self.first_execution.as_ref()?;
        let result = self.matched_result.as_ref()?;
        let touch = self.origin.external_touch.as_ref()?;
        let (cut_lower, cut_upper) = self.event_delay_bounds_ns?;
        if cut_lower > cut_upper || cut_upper > self.review_deadline_ns.checked_sub(self.attempted_ns)? {
            return None;
        }
        let cutoff = self.attempted_ns.checked_add(cut_lower.min(self.delay_ns))?;
        let origin_mark = self.origin.mark_atoms?;
        let last = self.following_executions.last().unwrap_or(fill);
        let amended_generation = matches!(&self.origin.action, Action::Amend { key, new_generation, .. }
            if last.order.id == key.id && last.order.generation == *new_generation && *new_generation > key.generation);
        let mixed_generations = amended_generation && fill.order != last.order;
        let earlier_quote_result = result.clean && (key.operation == CommandOperation::Post || amended_generation)
            && result.outcome == ReceiptOutcome::Accepted
            && result.through.sequence < last.through.sequence;
        let (old_deadline_ns, fill_start_ns) = if amended_generation {
            let [lower, upper] = result.effect_delay_ns?;
            if lower > upper || upper > result.receive_delay_ns {
                return None;
            }
            (self.attempted_ns.checked_add(lower)?, self.attempted_ns.checked_add(upper)?)
        } else {
            (cutoff, self.attempted_ns)
        };
        let same_frame_result = !result.clean && last.through == result.through
            && last.settled_result == Some(result.outcome);
        if self.intervening_cut || !(earlier_quote_result || (same_frame_result && !amended_generation))
            || result.commit_delay_ns >= cut_lower
            || touch.mark_ticks != origin_mark.checked_div(units.tick)?
            || !fees.usable_at(self.attempted_ns / 1_000_000)
        {
            return None;
        }
        let quote = if amended_generation { key.geometry.requested } else {
            key.geometry.previous.or(key.geometry.requested)
        }?;
        let price = match self.origin.action {
            Action::Post { price, .. } if result.outcome == ReceiptOutcome::Accepted =>
                price.checked_mul(units.tick)?,
            Action::Amend { price, .. } if amended_generation && result.outcome == ReceiptOutcome::Accepted =>
                price.checked_mul(units.tick)?,
            Action::Cancel { .. } | Action::Amend { .. }
                if result.outcome != ReceiptOutcome::Accepted
                    || matches!(self.origin.action, Action::Cancel { .. }) =>
                self.origin.previous_order.as_ref()?.price_atoms,
            _ => return None,
        };
        let scale = 10_i128.checked_pow(u32::from(18_u8.checked_sub(contract.money_decimals)?))?;
        let denominator = mm_core::contracts::FEE_RATE_DENOMINATOR;
        let quantum = 10_i128.checked_pow(u32::from(18_u8.checked_sub(fees.rounding_scale)?))?;
        let max_fee_error = quantum.checked_mul(denominator)? as u128;
        let mut lots = 0i64;
        let mut previous: Option<&AttemptExecution> = None;
        let mut prior_generation_lots = None;
        for execution in std::iter::once(fill).chain(&self.following_executions) {
            let trade = &execution.trade;
            let on_old_generation = mixed_generations && execution.order == fill.order;
            let (execution_quote, execution_price, start, end) = if on_old_generation {
                let origin = self.origin.previous_order.as_ref()?;
                let Action::Amend { key: old_key, .. } = &self.origin.action else { return None };
                if &execution.order != old_key || execution.through.sequence >= result.through.sequence
                    || execution.successor_terminal
                    || !matches!(execution.successor_pending, mm_core::orders::Pending::Amend { .. })
                    || execution.settled_result.is_some()
                {
                    return None;
                }
                (key.geometry.previous?, origin.price_atoms, self.attempted_ns, old_deadline_ns)
            } else {
                let result_matches = execution.settled_result == Some(result.outcome)
                    || same_frame_result && execution.settled_result.is_none()
                        && execution.through.sequence < result.through.sequence;
                if execution.order != last.order || !result_matches
                    || (earlier_quote_result && execution.through.sequence <= result.through.sequence)
                {
                    return None;
                }
                (quote, price, fill_start_ns, cutoff)
            };
            if !execution.isolated_cut || execution.net_edge_18.is_none()
                || execution.through.sequence >= self.event_through.sequence
                || execution.received_ns >= cutoff || !execution.occurred_during(start, end)
                || execution.mark_before_atoms.is_none()
                || execution.mark_before_atoms != execution.mark_after_atoms
                || !fees.usable_at(execution.received_ns / 1_000_000)
                || trade.price != execution_price || trade.side != i64::from(execution_quote.side)
                || trade.quantity <= 0 || trade.quantity % units.lot != 0
                || previous.is_some_and(|prior| {
                    prior.successor_terminal || prior.through.sequence > execution.through.sequence
                        || (on_old_generation && prior.order != execution.order)
                        || (prior.through.sequence == execution.through.sequence
                            && (prior.through != execution.through || prior.received_ns != execution.received_ns))
                        || prior.inventory_after_atoms != execution.inventory_before_atoms
                })
            {
                return None;
            }
            lots = lots.checked_add(trade.quantity / units.lot)?;
            if on_old_generation {
                prior_generation_lots = Some(lots);
            }
            let residual = execution_quote.remaining_lots.checked_sub(lots)?;
            if residual < 0 || execution.remaining_atoms != residual.checked_mul(units.lot)?
                || (!execution.successor_terminal && (residual == 0
                    || (!on_old_generation && execution.successor_price_atoms != execution_price)))
            {
                return None;
            }
            let fee = trade.fee?.checked_mul(scale)?.checked_add(trade.fee_residual)?;
            let notional = contract.notional(execution_price, trade.quantity).ok()?.checked_mul(scale)?;
            let fee_error = fee.checked_mul(denominator)?
                .checked_sub(notional.checked_mul(i128::from(fees.maker_fee_millibp))?)?;
            if fee_error.unsigned_abs() > max_fee_error {
                return None;
            }
            previous = Some(execution);
        }
        let terminal = previous?.successor_terminal;
        if !terminal && key.operation == CommandOperation::Cancel && result.outcome == ReceiptOutcome::Accepted {
            return None;
        }
        // Self-financing wealth at the review cut depends on final inventory,
        // execution prices and fees. Intermediate Mark updates telescope into
        // that endpoint repricing, so each isolated fill may have its own Mark.
        let mark_direction = self.review_mark_change_atoms(maximum_mark_age_ns)?.signum() as i8;
        Some(CommandFillShape { lots, terminal, amended_generation, prior_generation_lots, mark_direction })
    }

    fn stratum(&self, units: &mm_core::rules::Units) -> Option<CommandEffectKey> {
        use kernel::EventTag;
        let checked_ns = self.origin.certificate.as_ref()?.checked_ns;
        let send_delay = self.attempted_ns.checked_sub(checked_ns)?;
        let horizon = self.review_deadline_ns.checked_sub(checked_ns)?;
        let delay = self.delay_ns.checked_add(send_delay)?;
        if delay > horizon {
            return None;
        }
        let operation = [CommandOperation::Post, CommandOperation::Cancel, CommandOperation::Amend]
            .get(usize::from(self.operation)).copied()?;
        let geometry = self.origin.command_geometry(units)?;
        let concurrent_orders_sha256 = self.origin.concurrent_orders_sha256;
        let event = match &self.public_event {
            AttemptPublicEvent::Trade(trade) => {
                if trade.quantity <= 0 || trade.quantity % units.lot != 0 {
                    return None;
                }
                EventTag::AggregateTrade { aggressor: trade.side }
            }
            AttemptPublicEvent::Touch { bid_improved: Some(up), ask_improved: None } =>
                EventTag::TouchShift { side: 1, up: *up },
            AttemptPublicEvent::Touch { bid_improved: None, ask_improved: Some(up) } =>
                EventTag::TouchShift { side: -1, up: *up },
            AttemptPublicEvent::ReviewDeadline => EventTag::Horizon,
            _ => return None,
        };
        let (start_ns, end_ns) = if event == EventTag::Horizon {
            (horizon, horizon)
        } else {
            let edges = kernel::ARRIVAL_BOUNDARIES_NS;
            let index = edges.partition_point(|&edge| edge <= delay);
            (index.checked_sub(1).map_or(0, |index| edges[index]),
                edges.get(index).copied().unwrap_or(horizon).min(horizon))
        };
        (end_ns > 0 && (event == EventTag::Horizon || start_ns < end_ns))
            .then_some(CommandEffectKey {
                operation, geometry, concurrent_orders_sha256,
                event, start_ns, end_ns,
            })
    }

    /// First committed decision input after the attempt. A late result says
    /// nothing about physical execution before the public cut.
    fn outcome_index(&self, operation: CommandOperation) -> usize {
        use mm_core::engine::ReceiptOutcome;
        if self.intervening_cut {
            return 4;
        }
        let Some(result) = self.matched_result.as_ref() else {
            return 3;
        };
        if result.through.sequence > self.event_through.sequence {
            return 3;
        }
        let Some(outcome) = self.confirmed_ordering() else {
            // A result was committed before the cut, but its outcome cannot
            // be assigned to the physical event ordering with current evidence.
            return 4;
        };
        match outcome {
            ReceiptOutcome::Accepted if operation == CommandOperation::Post
                && result.effect_delay_ns.zip(self.event_delay_bounds_ns)
                    .is_some_and(|([lower, upper], (cut_lower, _))| lower <= upper
                        && cut_lower.saturating_sub(upper) >= TIMED_POST_MINIMUM_AGE_NS)
                => 5,
            ReceiptOutcome::Accepted => 0,
            ReceiptOutcome::Rejected => 1,
            ReceiptOutcome::AmendCancelled if operation == CommandOperation::Amend => 2,
            ReceiptOutcome::AmendCancelled => 4,
        }
    }
}

/// Fixed-cut marginal intervals, intersected with the probability simplex.
fn effect_bounds(
    samples: &[(&AttemptPublicSample, Option<CommandFillShape>)],
    operation: CommandOperation,
    end_ns: u64,
    cells: usize,
    maximum_fill_lots: i64,
    shapes: &[CommandFillShape],
) -> Result<Vec<Interval>> {
    let n = samples.len() as f64;
    // Include every possible training-selected subset absorbed by unresolved.
    let maximum = maximum_fill_lots as f64;
    let fill_categories = 3.0 * if operation == CommandOperation::Amend {
        maximum * (maximum + 1.0)
    } else {
        2.0 * maximum
    };
    let log_selections = if shapes.is_empty() {
        0.0
    } else {
        fill_categories * std::f64::consts::LN_2
    };
    let log_categories = (6.0 + fill_categories).ln();
    let larger = log_categories.max(log_selections);
    let log_comparisons = larger + (log_categories.min(log_selections) - larger).exp().ln_1p();
    let margin = (((4.0 * cells as f64 / COVERAGE_MISSES).ln() + log_comparisons) / (2.0 * n)).sqrt();
    let mut counts = vec![0_u64; 6 + shapes.len()];
    for &(sample, shape) in samples {
        let index = match shape {
            Some(shape) => shapes.binary_search(&shape).map_or(4, |index| 6 + index),
            None if sample.first_execution.is_some() => 4,
            None => sample.outcome_index(operation),
        };
        counts[index] += 1;
    }
    let marginal: Vec<_> = counts.into_iter().enumerate().map(|(index, count)| {
        if (index == 2 && operation != CommandOperation::Amend)
            || (index == 5 && (operation != CommandOperation::Post || end_ns < TIMED_POST_MINIMUM_AGE_NS))
        {
            return Interval::point(0.0);
        }
        let frequency = count as f64 / n;
        Interval {
            lower: (frequency - margin).next_down().max(0.0),
            upper: (frequency + margin).next_up().min(1.0),
        }
    }).collect();
    let lower_total = Interval::sum(marginal.iter().map(|bound| Interval::point(bound.lower)))?;
    let upper_total = Interval::sum(marginal.iter().map(|bound| Interval::point(bound.upper)))?;
    marginal.into_iter().map(|bound| {
        let other_lower = lower_total.sub(Interval::point(bound.lower))?.lower;
        let other_upper = upper_total.sub(Interval::point(bound.upper))?.upper;
        let implied = Interval::point(1.0).sub(Interval::new(other_lower, other_upper)?)?;
        bound.clamp(implied.lower, implied.upper)
    }).collect()
}

impl AttemptPublicEvidence {
    fn qualify(
        &self, window: AttemptEvidenceWindow<'_>, market: &MarketLaw, support: &MarketSupport,
        expires_ns: u64, contract: &mm_core::contracts::Contract,
    ) -> Option<ExecutionQualification> {
        let mut groups = BTreeMap::<CommandEffectKey, Vec<&AttemptPublicSample>>::new();
        for sample in &self.samples {
            if sample.regime != self.regime
                || sample.review_deadline_ns > window.now_ns
                || sample.retained_through.sequence > window.through_sequence
                || sample.origin.through.sequence <= market.trained_through.sequence
                || sample.attempted_ns < market.time_origin_ns
                || sample.origin.market_parameters_sha256.as_deref() != Some(market.parameters_sha256.as_str())
                || window.now_ns.checked_sub(sample.attempted_ns).is_none_or(|age| age >= window.age_ns)
            {
                continue;
            }
            if let Some(stratum) = sample.stratum(window.units) {
                let touch = sample.origin.external_touch.as_ref()?;
                if !(support.minimum_mark_ticks..=support.maximum_mark_ticks).contains(&touch.mark_ticks)
                    || !(support.minimum_spread_ticks..=support.maximum_spread_ticks).contains(&stratum.geometry.spread_ticks)
                    || stratum.geometry.previous.into_iter().chain(stratum.geometry.requested)
                        .any(|quote| quote.remaining_lots > support.maximum_order_lots)
                {
                    continue;
                }
                groups.entry(stratum).or_default().push(sample);
            }
        }
        let mut attempts: Vec<_> = groups.values().flatten()
            .map(|sample| sample.origin.through.sequence).collect();
        if attempts.is_empty() {
            return None;
        }
        let midpoint = attempts.len() / 2;
        let split = *attempts.select_nth_unstable(midpoint).1;
        let minimum = window.minimum_effect_samples.max(1);
        let mut trained_through: Option<Watermark> = None;
        let mut first_scored_attempt: Option<Watermark> = None;
        let mut scored_through: Option<Watermark> = None;
        let mut qualified_at_ns = 0;
        let mut valid_until_ns = expires_ns;
        let mut command_effects = Vec::new();
        let cells = groups.len();
        for (stratum, samples) in groups {
            let fees = contract.fee_schedule.as_ref();
            let label = |sample: &AttemptPublicSample| sample.settled_fill(stratum, window.units, contract, fees?, support.maximum_market_age_ns);
            let mut train = Vec::new();
            let mut score = Vec::new();
            for sample in samples {
                if sample.retained_through.sequence < split {
                    train.push((sample, label(sample)));
                } else if sample.origin.through.sequence >= split {
                    score.push((sample, label(sample)));
                }
            }
            if (train.len() as u64) < minimum || (score.len() as u64) < minimum {
                continue;
            }
            let mut shapes: Vec<_> = train.iter().filter_map(|&(_, shape)| shape).collect();
            shapes.sort_unstable();
            shapes.dedup();
            let maximum_fill_lots = stratum.geometry.previous.iter().chain(&stratum.geometry.requested)
                .try_fold(0i64, |lots, quote| lots.checked_add(quote.remaining_lots))?;
            let prediction = effect_bounds(&train, stratum.operation, stratum.end_ns, cells, maximum_fill_lots, &shapes).ok()?;
            let observed = effect_bounds(&score, stratum.operation, stratum.end_ns, cells, maximum_fill_lots, &shapes).ok()?;
            if prediction.iter().zip(observed).any(|(predicted, actual)| {
                predicted.upper < actual.lower || actual.upper < predicted.lower
            }) {
                continue;
            }
            let settled_fills = shapes.into_iter().zip(prediction[6..].iter().copied())
                .map(|(shape, probability)| {
                    let fees = fees?;
                    Some(CommandFillOutcome {
                        shape, probability, maker_fee_millibp: fees.maker_fee_millibp,
                        fee_rounding_scale: fees.rounding_scale,
                    })
                }).collect::<Option<Vec<_>>>()?;
            command_effects.push(CommandEffectCell {
                key: stratum, probabilities: prediction[..6].try_into().ok()?, settled_fills,
            });
            for (sample, _) in &train {
                if trained_through.as_ref().is_none_or(|cut| cut.sequence < sample.retained_through.sequence) {
                    trained_through = Some(sample.retained_through.clone());
                }
            }
            for (sample, _) in &score {
                if first_scored_attempt.as_ref().is_none_or(|cut| cut.sequence > sample.origin.through.sequence) {
                    first_scored_attempt = Some(sample.origin.through.clone());
                }
                if scored_through.as_ref().is_none_or(|cut| cut.sequence < sample.retained_through.sequence) {
                    scored_through = Some(sample.retained_through.clone());
                }
            }
            for (sample, _) in train.iter().chain(&score) {
                qualified_at_ns = qualified_at_ns.max(sample.review_deadline_ns);
                valid_until_ns = valid_until_ns.min(sample.attempted_ns.saturating_add(window.age_ns));
            }
        }
        if command_effects.is_empty() || qualified_at_ns >= valid_until_ns || window.now_ns >= valid_until_ns {
            return None;
        }
        Some(ExecutionQualification {
            qualified_at_ns, valid_until_ns,
            market_parameters_sha256: market.parameters_sha256.clone(),
            trained_through: trained_through?,
            first_scored_attempt: first_scored_attempt?,
            scored_through: scored_through?,
            command_effects,
        })
    }

    fn ordering_counts(&self, window: Option<AttemptEvidenceWindow<'_>>) -> ([[[u64; 4]; 3]; 4], Option<[bool; 3]>) {
        use mm_core::engine::ReceiptOutcome;
        let mut counts = [[[0; 4]; 3]; 4];
        let mut confirmed_trade_counts = BTreeMap::<(usize, CommandGeometry), u64>::new();
        for sample in &self.samples {
            let geometry = if let Some(window) = window {
                let now = window.now_ns;
                if sample.regime != self.regime || sample.review_deadline_ns > now
                    || sample.retained_through.sequence > window.through_sequence
                    || sample.event_through.sequence <= sample.origin.through.sequence
                    || sample.event_through.sequence > sample.retained_through.sequence
                    || now.checked_sub(sample.attempted_ns).is_none_or(|elapsed| elapsed >= window.age_ns)
                    || sample.matched_result.as_ref().is_some_and(|result| {
                        sample.attempted_ns.checked_add(result.receive_delay_ns)
                            .is_none_or(|received| received > now)
                    })
                {
                    continue;
                }
                let Some(geometry) = sample.origin.command_geometry(window.units) else { continue };
                Some(geometry)
            } else {
                None
            };
            let outcome = match sample.confirmed_ordering() {
                Some(ReceiptOutcome::Accepted) => 0,
                Some(ReceiptOutcome::Rejected) => 1,
                Some(ReceiptOutcome::AmendCancelled) => 2,
                None => 3,
            };
            let event = match &sample.public_event {
                AttemptPublicEvent::Trade(_) => 0,
                AttemptPublicEvent::Touch { .. } => 1,
                AttemptPublicEvent::CoincidentTradeAndTouch => 2,
                AttemptPublicEvent::ReviewDeadline => 3,
            };
            let operation = usize::from(sample.operation);
            if let Some(operation_counts) = counts[event].get_mut(operation) {
                operation_counts[outcome] += 1;
                if event == 0 && outcome != 3 && let Some(geometry) = geometry {
                    *confirmed_trade_counts.entry((operation, geometry)).or_default() += 1;
                }
            }
        }
        let minimum_met = window.map(|window| {
            let mut met = [false; 3];
            for ((operation, _), count) in confirmed_trade_counts {
                met[operation] |= count >= window.minimum_effect_samples;
            }
            met
        });
        (counts, minimum_met)
    }

    fn observe(&mut self, sequence: u64, hash: [u8; 32], before: &State, event: &Event, after: &State) {
        use mm_core::{engine::CommandStatus, input::{Fact, PublicStream}, joint::control::Action};
        if let Event::Receipt(receipt) = event
            && receipt.outcome == mm_core::engine::ReceiptOutcome::Rejected
            && receipt.evidence.starts_with("not-sent:")
        {
            let pending = self.pending.remove(&receipt.command_id).is_some();
            let paired = self.awaiting_result.remove(&receipt.command_id).is_some();
            self.results_before_event.remove(&receipt.command_id);
            let retained = self.samples.len();
            self.samples.retain(|sample| sample.command_id != receipt.command_id);
            if pending || paired || retained != self.samples.len() {
                self.locally_not_sent = self.locally_not_sent.saturating_add(1);
            }
        }
        let gap = |state: &State| {
            state.public_sources.values().any(|source| source.identified_gap())
                || [PublicStream::AggregateTrade, PublicStream::BookTicker].into_iter()
                    .any(|stream| !state.public_sources.contains_key(stream.source()))
                || state.last_public_trade.is_none()
                || state.last_ticker.is_none()
        };
        let discontinuity = matches!(event, Event::Restart | Event::ClockDiscontinuity { .. });
        let watermark = || Watermark { sequence, chain_sha256: mm_core::journal::hex(&hash) };
        if discontinuity || gap(after) {
            if discontinuity || !gap(before) {
                self.regime = self.regime.saturating_add(1);
            }
            self.censored = self.censored.saturating_add(self.pending.len() as u64);
            self.pending.clear();
            self.results_before_event.clear();
            for (_, (_, _, mut sample)) in std::mem::take(&mut self.awaiting_result) {
                sample.retained_through = watermark();
                retain_attempt_public_sample(&mut self.samples, sample);
            }
            return;
        }
        let samples = &mut self.samples;
        let observed = match event {
            Event::ReceiptObserved { receipt, .. } => Some(receipt.command_id),
            _ => None,
        };
        let facts = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => frame.facts.as_slice(),
            _ => &[],
        };
        let framed = facts.iter().filter_map(|fact| match fact {
            Fact::Receipt(receipt) | Fact::OrderTerminal { receipt: Some(receipt), .. } =>
                Some(receipt.command_id),
            _ => None,
        });
        for id in observed.into_iter().chain(framed) {
            let Some(old) = before.commands.get(&id) else { continue };
            let Some(current) = after.commands.get(&id) else { continue };
            if old.status != CommandStatus::Confirmed || current.status != CommandStatus::Confirmed
                || old.receipt.as_ref().and_then(|receipt| receipt.effective_ms).is_some()
            {
                continue;
            }
            let Some(receipt) = current.receipt.as_ref().filter(|receipt| receipt.effective_ms.is_some()) else {
                continue;
            };
            let Some(received) = mm_core::learning::command_result_receive_ns(event, id) else {
                continue;
            };
            if let Some(sample) = samples.iter_mut().rev().find(|sample| sample.command_id == id)
                && sample.regime == self.regime
                && let Some(result) = sample.matched_result.as_mut()
                && result.outcome == receipt.outcome
                && let Some([lower, upper]) = mm_core::learning::command_effect_delay_ns(
                    after, receipt, sample.attempted_ns, received,
                )
                && upper <= result.receive_delay_ns
            {
                result.effect_delay_ns = Some([lower, upper]);
                sample.retained_through = watermark();
            }
        }
        let private_execution_update = matches!(event, Event::EvidenceApplied { frame, .. }
            if frame.facts.iter().any(|fact| matches!(fact, Fact::Fill { .. })))
            && before.ledger != after.ledger;
        if private_execution_update {
            for sample in samples.iter_mut() {
                if sample.enrich_executions(after) {
                    sample.retained_through = watermark();
                }
            }
        }
        self.awaiting_result.retain(|&command_id, entry| {
            let (attempted, deadline, sample) = entry;
            if private_execution_update
                && sample.enrich_executions(after)
            {
                sample.retained_through = watermark();
            }
            if let Some(intent) = after.commands.get(&command_id)
                && matches!(intent.status, CommandStatus::Confirmed | CommandStatus::Rejected)
                && let Some(receipt) = intent.receipt.as_ref()
                && let Some(received) = mm_core::learning::command_result_receive_ns(event, command_id)
                && received < *deadline
                && let Some(receive_delay_ns) = received.checked_sub(*attempted)
            {
                sample.matched_result = Some(AttemptPublicResult {
                    receive_delay_ns,
                    commit_delay_ns: after.clock_ns.max(received) - *attempted,
                    effect_delay_ns: mm_core::learning::command_effect_delay_ns(
                        after, receipt, *attempted, received,
                    ),
                    clean: false,
                    outcome: receipt.outcome,
                    through: watermark(),
                });
            } else if after.clock_ns < *deadline {
                return true;
            }
            sample.retained_through = watermark();
            retain_attempt_public_sample(samples, sample.clone());
            false
        });
        if let Event::Attempt { command_id, now_ns, .. } = event
            && let Some(intent) = after.commands.get(command_id)
            && intent.status == CommandStatus::Attempted
        {
            let decision_ns = intent.decision_certificate.as_ref().map_or(*now_ns, |certificate| certificate.checked_ns);
            let Some(ticker) = before.last_ticker.as_ref().filter(|ticker| ticker.receive_ns <= decision_ns) else {
                self.censored = self.censored.saturating_add(1);
                return;
            };
            let (operation, previous_order) = match &intent.command.action {
                Action::Post { .. } => (0, None),
                Action::Cancel { key } | Action::Amend { key, .. } => {
                    let Some(order) = before.orders.get(&key.id).filter(|order| order.generation == key.generation) else {
                        self.censored = self.censored.saturating_add(1);
                        return;
                    };
                    let (operation, price_atoms) = match &intent.command.action {
                        Action::Cancel { .. } => (1, order.price),
                        _ => {
                            // Prepare reserves the larger of the old and requested prices.
                            let Some(price) = intent.previous_price else {
                                self.censored = self.censored.saturating_add(1);
                                return;
                            };
                            (2, price)
                        }
                    };
                    (operation, Some(AttemptOrder {
                        side: order.order.side,
                        price_atoms,
                        total_atoms: order.order.total,
                        filled_atoms: order.order.filled,
                    }))
                }
                _ => return,
            };
            let external_touch = before.external_touch().ok();
            let concurrent_orders_sha256 = (|| {
                let target = match &intent.command.action {
                    Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => key,
                    _ => return None,
                };
                let touch = external_touch.as_ref()?;
                let units = before.config.contract.units();
                units.validate().ok()?;
                let quotes = before.active_orders().filter(|(id, _)| **id != target.id)
                    .map(|(_, order)| {
                        let remaining = order.order.remaining_bound();
                        if order.reduce_only || order.order.pending != mm_core::orders::Pending::None
                            || order.price % units.tick != 0 || remaining % units.lot != 0
                        {
                            return None;
                        }
                        CommandQuote::from_ticks(
                            i8::try_from(order.order.side).ok()?, order.price / units.tick,
                            remaining / units.lot, touch,
                        ).ok()
                    }).collect::<Option<Vec<_>>>()?;
                Some(CommandQuote::concurrent_order_geometry(quotes))
            })();
            let Some(concurrent_orders_sha256) = concurrent_orders_sha256 else {
                self.censored = self.censored.saturating_add(1);
                return;
            };
            if self.pending.len() >= MAX_FILL_OUTCOMES {
                self.censored = self.censored.saturating_add(1);
                return;
            }
            let command_fill_forecast = (|| {
                let record = before.last_decision.as_ref()?;
                let certificate = intent.decision_certificate.as_ref()?;
                if record.certificate.as_ref() != Some(certificate) {
                    return None;
                }
                record.decision.chosen()?.command_fill_forecast
            })();
            self.pending.insert(*command_id, PendingPublicAttempt {
                operation,
                attempted_ns: *now_ns,
                deadline_ns: intent.expires_ns,
                first_execution: None,
                following_executions: Vec::new(),
                intervening_cut: before.last_public_trade.as_ref().is_none_or(|trade| trade.receive_ns > decision_ns)
                    || before.book.receive_ns > decision_ns
                    || before.official_mark.as_ref().is_some_and(|mark| mark.receive_ns > decision_ns)
                    || before.last_reference_ticker.as_ref().is_some_and(|ticker| ticker.receive_ns > decision_ns)
                    || before.health.as_ref().is_some_and(|health| health.observed_ns > decision_ns),
                origin: AttemptOrigin {
                    through: watermark(),
                    action: intent.command.action.clone(),
                    previous_order,
                    concurrent_orders_sha256,
                    certificate: intent.decision_certificate.clone(),
                    command_fill_forecast,
                    market_parameters_sha256: before.model.as_ref().map(|model| model.market.parameters_sha256.clone()),
                    ticker: ticker.clone(),
                    mark_atoms: before.official_mark.as_ref().map(|mark| mark.price_atoms),
                    external_touch,
                },
            });
            return;
        }
        if self.pending.is_empty() {
            return;
        }
        let trade = after.last_public_trade.as_ref().filter(|trade| {
            before.last_public_trade.as_ref() != Some(*trade)
        });
        let physical_range = |stream: PublicStream, received: u64, native_id: Option<u64>| {
            let Event::EvidenceApplied { frame, .. } = event else {
                return None;
            };
            if frame.source != stream.source()
                || frame.receive_ns != received
                || before.authority_faults.contains_key("/fapi/v1/time")
            {
                return None;
            }
            let proof = before.authority_sources.get("/fapi/v1/time")?;
            frame.facts.iter().find_map(|fact| match fact {
                Fact::PublicObservation(observation)
                    if observation.stream == stream
                        && !observation.historical
                        && native_id.is_none_or(|id| observation.native_sequence == Some(id)) =>
                {
                    let sampled_ns = observation.sampled_receive_ns?;
                    (sampled_ns <= received).then_some(())?;
                    proof.exchange_transaction_time_range(observation.transaction_ms?, sampled_ns)
                }
                _ => None,
            })
        };
        let physical_trade_range = trade
            .filter(|trade| trade.trade_ids.is_some_and(|(first, last)| first == last))
            .and_then(|trade| physical_range(PublicStream::AggregateTrade, trade.receive_ns, Some(trade.trade_id)));
        let touch = before.last_ticker.as_ref().zip(after.last_ticker.as_ref())
            .filter(|(previous, current)| {
                current.receive_ns > previous.receive_ns
                    && (current.bid != previous.bid || current.ask != previous.ask)
            })
            .map(|(previous, current)| {
                (current.receive_ns, AttemptPublicEvent::Touch {
                    bid_improved: (current.bid != previous.bid).then_some(current.bid > previous.bid),
                    ask_improved: (current.ask != previous.ask).then_some(current.ask < previous.ask),
                })
            });
        let arrival = match (trade, touch) {
            (Some(trade), Some((received, _))) if received == trade.receive_ns => {
                Some((received, AttemptPublicEvent::CoincidentTradeAndTouch, None))
            }
            (Some(trade), Some((received, event))) if received < trade.receive_ns => {
                Some((received, event, physical_range(PublicStream::BookTicker, received, None)))
            }
            (Some(trade), _) => Some((
                trade.receive_ns,
                AttemptPublicEvent::Trade(trade.clone()),
                physical_trade_range,
            )),
            (None, Some((received, event))) => {
                Some((received, event, physical_range(PublicStream::BookTicker, received, None)))
            }
            (None, None) => None,
        };
        let clock = arrival.as_ref().map_or(after.clock_ns, |(received, _, _)| after.clock_ns.max(*received));
        let (samples, censored) = (&mut self.samples, &mut self.censored);
        let regime = self.regime;
        let awaiting_result = &mut self.awaiting_result;
        let results_before_event = &mut self.results_before_event;
        self.pending.retain(|&command_id, pending| {
            let PendingPublicAttempt { operation, attempted_ns: attempted, deadline_ns: deadline, .. } = *pending;
            let had_execution = pending.first_execution.is_some();
            let had_result = results_before_event.contains_key(&command_id);
            let mut recorded_execution = false;
            if private_execution_update {
                for execution in pending.first_execution.iter_mut().chain(&mut pending.following_executions) {
                    execution.enrich(after);
                }
                if clock < deadline && !pending.intervening_cut {
                    let eligible = match results_before_event.get(&command_id) {
                        None => before.commands.get(&command_id)
                            .is_some_and(|intent| intent.status == CommandStatus::Attempted),
                        Some(result) => result.outcome == mm_core::engine::ReceiptOutcome::Accepted
                            && (matches!(&pending.origin.action, Action::Post { .. })
                                || (result.clean && matches!(&pending.origin.action, Action::Amend { .. }))),
                    };
                    if eligible && let Some(executions) = AttemptExecution::observe(
                        command_id, pending, before, after, event, watermark(),
                    )
                    {
                        recorded_execution = true;
                        let mut executions = executions.into_iter();
                        if !had_execution {
                            pending.first_execution = executions.next();
                        }
                        pending.following_executions.extend(executions);
                    }
                }
            }
            let mut recorded_result = false;
            let mut observed_amend_switch = false;
            if let Some(intent) = after.commands.get(&command_id)
                && matches!(intent.status, CommandStatus::Confirmed | CommandStatus::Rejected)
                && let Some(receipt) = intent.receipt.as_ref()
                && let Some(received) = mm_core::learning::command_result_receive_ns(event, command_id)
                && clock < deadline
                && let Some(receive_delay_ns) = received.checked_sub(attempted)
                && let Some(commit_delay_ns) = clock.max(received).checked_sub(attempted)
            {
                recorded_result = true;
                let prior_amend_fill = had_execution && matches!(pending.origin.action, Action::Amend { .. })
                    && receipt.outcome == mm_core::engine::ReceiptOutcome::Accepted;
                let clean = clean_command_cut(before, after, &pending.origin, receipt, prior_amend_fill);
                observed_amend_switch = prior_amend_fill && clean;
                let outcome = if receipt.outcome == mm_core::engine::ReceiptOutcome::Rejected
                    && receipt.terminal && matches!(pending.origin.action, Action::Amend { .. })
                {
                    mm_core::engine::ReceiptOutcome::AmendCancelled
                } else {
                    receipt.outcome
                };
                let effect_delay_ns = mm_core::learning::command_effect_delay_ns(
                    after, receipt, attempted, received,
                );
                let result = results_before_event.entry(command_id).or_insert_with(|| AttemptPublicResult {
                    receive_delay_ns, commit_delay_ns, clean, outcome, through: watermark(),
                    effect_delay_ns,
                });
                if result.outcome == outcome && let Some([lower, upper]) = effect_delay_ns
                    && upper <= result.receive_delay_ns
                {
                    result.effect_delay_ns = Some([lower, upper]);
                }
            }
            if !recorded_execution && !observed_amend_switch && (had_execution || had_result)
                && (before.orders != after.orders
                    || before.ledger.position != after.ledger.position
                    || before.ledger.trade_count() != after.ledger.trade_count()
                    || before.ledger.cash_event_count() != after.ledger.cash_event_count())
            {
                pending.intervening_cut = true;
            }
            if clock >= deadline {
                let delay_ns = deadline - attempted;
                // The record that advances the clock past the deadline is
                // outside the sample's timed review.
                let review_mark = before.official_mark.as_ref()
                    .filter(|mark| mark.receive_ns <= deadline)
                    .cloned();
                retain_attempt_public_sample(samples, AttemptPublicSample {
                    command_id,
                    operation,
                    attempted_ns: attempted,
                    review_deadline_ns: deadline,
                    regime,
                    delay_ns,
                    public_event: AttemptPublicEvent::ReviewDeadline,
                    event_delay_bounds_ns: Some((delay_ns, delay_ns)),
                    review_mark,
                    matched_result: results_before_event.remove(&command_id),
                    first_execution: pending.first_execution.take(),
                    following_executions: std::mem::take(&mut pending.following_executions),
                    intervening_cut: pending.intervening_cut,
                    origin: pending.origin.clone(),
                    event_through: watermark(),
                    retained_through: watermark(),
                });
                return false;
            }
            let Some((public_event, physical_range, delay_ns)) = arrival.as_ref().and_then(|(_, event, range)| {
                clock.checked_sub(attempted).map(|delay_ns| (event, *range, delay_ns))
            }) else {
                if !recorded_execution && !recorded_result && !results_before_event.contains_key(&command_id) {
                    pending.intervening_cut |= before.orders != after.orders
                        || reference_inputs_changed(before, after)
                        || before.commands.get(&command_id).map(|intent| intent.status)
                            != after.commands.get(&command_id).map(|intent| intent.status);
                }
                return true;
            };
            let Some(intent) = before.commands.get(&command_id) else {
                results_before_event.remove(&command_id);
                *censored = censored.saturating_add(1);
                return false;
            };
            let sample = AttemptPublicSample {
                command_id,
                operation,
                attempted_ns: attempted,
                review_deadline_ns: deadline,
                regime,
                delay_ns,
                public_event: public_event.clone(),
                event_delay_bounds_ns: physical_range.and_then(|(lower, upper)| {
                    Some((lower.checked_sub(attempted)?, upper.checked_sub(attempted)?))
                }),
                review_mark: after.official_mark.as_ref()
                    .filter(|mark| mark.receive_ns <= clock)
                    .cloned(),
                matched_result: results_before_event.remove(&command_id),
                first_execution: pending.first_execution.take(),
                following_executions: std::mem::take(&mut pending.following_executions),
                intervening_cut: pending.intervening_cut,
                origin: pending.origin.clone(),
                event_through: watermark(),
                retained_through: watermark(),
            };
            if sample.matched_result.is_none()
                && matches!(intent.status, CommandStatus::Attempted | CommandStatus::Unknown)
                && awaiting_result.len() < MAX_FILL_OUTCOMES
            {
                awaiting_result.insert(command_id, (attempted, deadline, sample));
            } else {
                retain_attempt_public_sample(samples, sample);
            }
            false
        });
    }
}

fn reference_inputs_changed(before: &State, after: &State) -> bool {
    before.last_public_trade != after.last_public_trade
        || reference_inputs_except_trade_changed(before, after)
}

fn reference_inputs_except_trade_changed(before: &State, after: &State) -> bool {
    before.ledger != after.ledger || market_inputs_except_trade_changed(before, after)
}

fn market_inputs_except_trade_changed(before: &State, after: &State) -> bool {
    let mark = |value: &Option<mm_core::facts::OfficialMark>| {
        value.as_ref().map(|mark| (mark.price_atoms, mark.receive_ns))
    };
    let ticker = |value: &Option<mm_core::facts::Ticker>| value.as_ref().map(|t| {
        (t.bid, t.ask, t.bid_quantity, t.ask_quantity, t.receive_ns)
    });
    ticker(&before.last_ticker) != ticker(&after.last_ticker)
        || ticker(&before.last_reference_ticker) != ticker(&after.last_reference_ticker)
        || mark(&before.official_mark) != mark(&after.official_mark)
        || mark(&before.reference_price) != mark(&after.reference_price)
        || before.funding_forecast != after.funding_forecast
        || (before.book.epoch, before.book.sequence, before.book.receive_ns)
            != (after.book.epoch, after.book.sequence, after.book.receive_ns)
        || before.book.invalid != after.book.invalid
        || before.health.as_ref().map(|health| (health.facts_version, health.observed_ns))
            != after.health.as_ref().map(|health| (health.facts_version, health.observed_ns))
        || before.system_health != after.system_health
        || before.halted != after.halted
        || before.model_unavailable != after.model_unavailable
        || before.model_fault != after.model_fault
}

fn clean_command_cut(
    before: &State, after: &State, origin: &AttemptOrigin, receipt: &mm_core::engine::Receipt,
    prior_amend_fill: bool,
) -> bool {
    use mm_core::{engine::ReceiptOutcome, joint::control::Action};
    // A combined execution and result requires its own calibrated private mark.
    if reference_inputs_changed(before, after) {
        return false;
    }
    let (key, generation, filled) = match &origin.action {
        Action::Post { key, .. } => (key, key.generation, 0),
        Action::Cancel { key } => (key, key.generation, origin.previous_order.as_ref().map_or(-1, |o| o.filled_atoms)),
        Action::Amend { key, new_generation, .. } => (
            key,
            if receipt.outcome == ReceiptOutcome::Accepted { *new_generation } else { key.generation },
            origin.previous_order.as_ref().map_or(-1, |o| o.filled_atoms),
        ),
        Action::Reduce { .. } => return false,
    };
    let filled = if prior_amend_fill {
        let Some(previous) = before.orders.get(&key.id).filter(|order| order.generation == key.generation) else {
            return false;
        };
        previous.order.filled
    } else {
        filled
    };
    if before.orders.iter().filter(|(id, _)| **id != key.id)
        .ne(after.orders.iter().filter(|(id, _)| **id != key.id))
    {
        return false;
    }
    let Some(order) = after.orders.get(&key.id) else { return false; };
    if order.generation != generation
        || order.order.filled != filled
        || receipt.filled != filled
        || order.order.pending != mm_core::orders::Pending::None
        || after.terminal_reports.get(&key.id).is_some_and(|report| {
            report.order.generation == generation
                && (report.total != order.order.total || report.filled != order.order.filled)
        })
    {
        return false;
    }
    match (&origin.action, receipt.outcome) {
        (Action::Post { .. }, ReceiptOutcome::Accepted) | (Action::Amend { .. }, ReceiptOutcome::Accepted) =>
            !receipt.terminal && !order.order.terminal,
        (Action::Cancel { .. }, ReceiptOutcome::Accepted) | (Action::Amend { .. }, ReceiptOutcome::AmendCancelled) =>
            receipt.terminal && order.order.terminal,
        (Action::Post { .. }, ReceiptOutcome::Rejected) => order.order.terminal,
        (Action::Cancel { .. }, ReceiptOutcome::Rejected) => !order.order.terminal,
        (Action::Amend { .. }, ReceiptOutcome::Rejected) => order.order.terminal == receipt.terminal,
        _ => false,
    }
}

fn retain_attempt_public_sample(samples: &mut VecDeque<AttemptPublicSample>, sample: AttemptPublicSample) {
    if samples.len() >= MAX_FILL_OUTCOMES {
        samples.pop_front();
    }
    samples.push_back(sample);
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishedIdentity {
    model_sha256: String,
    snapshot_sha256: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LearnerState {
    position: Option<(u64, [u8; 32], Arc<State>)>,
    #[serde(deserialize_with = "Option::deserialize")]
    requests_ready: Option<[bool; 2]>,
    #[serde(deserialize_with = "Option::deserialize")]
    wal_position: Option<mm_core::journal::ReadPosition>,
    statistics: MarketStatistics,
    execution: ExecutionStatistics,
    pending_markouts: Vec<mm_core::learning::PendingMarkout>,
    fill_learning: fill_learning::FillLearning,
    attempt_public_evidence: AttemptPublicEvidence,
    windows: OperatingWindows,
    inventory_exits: InventoryExitStatistics,
    #[serde(deserialize_with = "Option::deserialize")]
    terminal_disposal: Option<TerminalDisposalObservation>,
    constraints: Option<OperatingConstraints>,
    published: Option<PublishedIdentity>,
    #[serde(deserialize_with = "Option::deserialize")]
    last_refusal: Option<String>,
}

impl LearnerState {
    fn restore(directory: &Path, contract: &str) -> Result<Self> {
        let mut current: Self = evidence_checkpoint::read_state(directory, CHECKPOINT, contract)?.unwrap_or_default();
        if let Some((_, _, state)) = &mut current.position {
            let readiness = current.requests_ready.ok_or(
                "control learner checkpoint lacks the request budget readiness of its state",
            )?;
            restore_replay_request_readiness(Arc::make_mut(state), readiness);
        }
        Ok(current)
    }
    fn save(&mut self, directory: &Path, contract: &str) -> Result<()> {
        self.requests_ready = self.position.as_ref().map(|(_, _, state)| replay_request_readiness(state));
        evidence_checkpoint::publish_state(directory, CHECKPOINT, contract, self)?;
        let bookmark = self
            .position
            .as_ref()
            .and_then(|(sequence, hash, _)| Some((*sequence, *hash, self.wal_position?)));
        acknowledge(directory, contract, bookmark, None)
    }
    /// Read the committed journal from the last position through `cut`,
    /// feeding every record to the statistics.
    fn advance(
        &mut self,
        config: &ConfigFile,
        cut: &CoreWatermark,
        law_sha256: Option<&str>,
        authorization: Option<&OperatingAuthorization>,
        money_scale: f64,
    ) -> Result<()> {
        let hash = mm_core::journal::parse_hex(&cut.chain_hash).ok_or("invalid learner WAL hash")?;
        let position = self.position.take();
        let mut wal_position = self.wal_position.take();
        let execution = &mut self.execution;
        let pending_markouts = &mut self.pending_markouts;
        let statistics = &mut self.statistics;
        let windows = &mut self.windows;
        let attempt_public_evidence = &mut self.attempt_public_evidence;
        let fill_learning = &mut self.fill_learning;
        let inventory_exits = &mut self.inventory_exits;
        let terminal_disposal = &mut self.terminal_disposal;
        let constraints = &mut self.constraints;
        let mut failure = None;
        let mut visit = |sequence: u64, hash: [u8; 32], _pos, before: &State, event: &Event, after: &State| -> Result<()> {
            let records = mm_core::learning::execution_increments(
                before, event, after, pending_markouts,
            );
            if records.iter().any(|record| record["kind"] == "learning_gap") {
                return Err(format!("execution learning gap at Core record {sequence}"));
            }
            for record in &records {
                execution.consume(record);
            }
            attempt_public_evidence.observe(sequence, hash, before, event, after);
            fill_learning.observe(sequence, hash, before, event, after);
            inventory_exits.observe(before, after, event);
            TerminalDisposalObservation::observe(terminal_disposal, before, after, event);
            if let Some(law_sha256) = law_sha256 {
                statistics.observe(law_sha256, before, after, event);
            }
            if let Some(authorization) = authorization {
                let m = constraints.get_or_insert_with(|| OperatingConstraints {
                    running_risk: authorization.initial_risk_multiplier,
                    resources: vec![0.0; RESOURCE_DIMENSIONS.len()],
                });
                if let Err(reason) = windows.observe(before, after, event, authorization, money_scale, m) {
                    failure.get_or_insert(reason);
                }
            }
            Ok(())
        };
        let state = if let Some((sequence, previous, state)) = position {
            if sequence > cut.sequence {
                self.position = Some((sequence, previous, state));
                self.wal_position = wal_position;
                return Err("learner has already passed the published cut".into());
            }
            let (state, actual) = Engine::inspect_history_after_bookmarks(
                &config.core_wal,
                config.maximum_record_bytes,
                Arc::unwrap_or_clone(state),
                (sequence, previous),
                cut.sequence,
                &mut wal_position,
                &super::LEARNER_DECODED_EVENTS,
                |_| true,
                &mut visit,
            )?;
            if actual != hash {
                return Err("learner WAL chain diverged".into());
            }
            Arc::new(state)
        } else {
            Arc::new(Engine::inspect_history_through_bookmarks(
                &config.core_wal,
                config.maximum_record_bytes,
                cut.sequence,
                Some(hash),
                &mut wal_position,
                Some(&super::LEARNER_DECODED_EVENTS),
                |_| true,
                &mut visit,
            )?)
        };
        if let Some(reason) = failure {
            self.last_refusal = Some(reason);
        }
        config.binding.check_state(&state)?;
        self.wal_position = wal_position;
        self.position = Some((cut.sequence, hash, state));
        Ok(())
    }

}

// ---------------------------------------------------------------- model and snapshot

fn market_law(
    candidate: &super::public_learner::MarketCandidate,
    imbalance_levels: usize,
) -> MarketLaw {
    let qualification = candidate.prospective.as_ref().map(|p| MarketQualification {
        records: p.records,
        events: p.events,
        exposure_seconds: p.exposure_seconds,
        rescaled_mean: p.rescaled_mean,
        rescaled_samples: p.rescaled_samples,
        count_calibration: p.count_calibration.clone(),
        candidate_log_likelihood: p.candidate_log_likelihood,
        reference_log_likelihood: p.reference_log_likelihood,
        without_btcusdt_log_likelihood: p.without_btcusdt_log_likelihood,
        scored_through: Watermark {
            sequence: p.scored_through.sequence,
            chain_sha256: p.scored_through.chain_hash.clone(),
        },
    });
    MarketLaw {
        time_origin_ns: candidate.time_origin_ns,
        instrument: candidate.instrument.clone(),
        parameters: candidate.parameters.clone(),
        parameters_sha256: candidate.parameters_sha256.clone(),
        features: vec![
            MarketFeature::Intercept, MarketFeature::DepthImbalance { levels: imbalance_levels },
            MarketFeature::ReferenceImbalance,
        ],
        trained_through: Watermark {
            sequence: candidate.trained_through.sequence,
            chain_sha256: candidate.trained_through.chain_hash.clone(),
        },
        qualification,
        memory_initialization: None,
        memory_initialization_bound: None,
    }
}

fn stationary_memory_bound(
    law: &MarketLaw,
    through: &Watermark,
    confidence: f64,
    formed_ns: u64,
) -> Result<MemoryInitializationBound> {
    if !(confidence.is_finite() && confidence > 0.0 && confidence < 1.0) {
        return Err("invalid stationary memory residual confidence".into());
    }
    let branching = law.parameters.integrated()?;
    let (rho, witness) = mm_core::joint::numeric::stability_certificate(
        &branching, 0.0, 10_000,
    )?;
    let baseline_scale = law.parameters.channels.iter().zip(&witness)
        .map(|(channel, weight)| (channel.cap / weight).next_up())
        .fold(0.0f64, f64::max);
    let witness_mass = witness.iter().try_fold(0.0f64, |sum, weight| {
        let total = (sum + weight).next_up();
        total.is_finite().then_some(total).ok_or("stationary Hawkes witness mass overflow")
    })?;
    let subcritical_gap = (1.0 - rho).next_down();
    if !baseline_scale.is_finite() || subcritical_gap <= 0.0 {
        return Err("stationary Hawkes residual is not finitely bounded".into());
    }
    let stationary_rate = ((baseline_scale * witness_mass).next_up() / subcritical_gap).next_up();
    let failure_probability = (1.0 - confidence).next_down();
    let coordinate_count = law.parameters.beta.len() as f64;
    // Each event adds beta * g(mark) to h, so integrating the decayed
    // contribution beta * exp(-beta * age) gives at most one event-rate unit.
    let upper_by_decay = law.parameters.beta.iter().map(|_| {
        let upper = ((stationary_rate * coordinate_count).next_up() / failure_probability).next_up();
        if !upper.is_finite() || upper < 0.0 {
            return Err("stationary Hawkes residual bound overflow".into());
        }
        Ok(upper)
    }).collect::<Result<Vec<_>>>()?;
    let through = through.clone();
    let evidence_sha256 = fingerprint(&(
        "memory-residual-bound-v3",
        MemoryResidualMethod::StationarySubcriticalHawkesMarkov,
        &law.parameters_sha256,
        &through,
        formed_ns,
        formed_ns,
        confidence,
        &upper_by_decay,
    ))?;
    Ok(MemoryInitializationBound {
        evidence_sha256,
        assumption_parameters_sha256: law.parameters_sha256.clone(),
        through,
        formed_from_ns: formed_ns,
        formed_through_ns: formed_ns,
        upper_by_decay,
        confidence,
        method: MemoryResidualMethod::StationarySubcriticalHawkesMarkov,
    })
}

fn reconstruct_market_memory(
    config: &ConfigFile,
    law: &MarketLaw,
    through: &Watermark,
) -> Result<MarketMemoryInitialization> {
    let chain_hash = mm_core::journal::parse_hex(&through.chain_sha256)
        .ok_or("invalid market memory reconstruction watermark")?;
    let lot = config.binding.contract.units().lot;
    if lot <= 0 {
        return Err("invalid contract lot for market memory reconstruction".into());
    }
    let mut memory = mm_core::joint::hawkes::Memory::empty(&law.parameters, 0.0)?;
    let mut trades = 0u64;
    let mut last_trade_receive_ns = None;
    let mut last_recovery_ns = None;
    let mut position = None;
    let state = Engine::inspect_history_through_bookmarks(
        &config.core_wal,
        config.maximum_record_bytes,
        through.sequence,
        Some(chain_hash),
        &mut position,
        None,
        |event| matches!(event, Event::MarketRecovered { .. } | Event::PublicHistoryOrigin { .. } | Event::EvidenceApplied { .. }),
        |_, _, _, before, event, after| {
            if let Event::MarketRecovered { now_ns } | Event::PublicHistoryOrigin { now_ns } = event {
                if *now_ns < law.time_origin_ns {
                    return Ok(());
                }
                memory = mm_core::joint::hawkes::Memory::empty(
                    &law.parameters,
                    law.model_time(*now_ns)?,
                )?;
                trades = 0;
                last_trade_receive_ns = None;
                last_recovery_ns = Some(*now_ns);
                return Ok(());
            }
            let Event::EvidenceApplied { frame, .. } = event else {
                return Ok(());
            };
            let Some(trade) = frame.joint_aggregate_trade()? else {
                return Ok(());
            };
            if before.last_public_trade.as_ref().is_some_and(|previous| {
                previous.trade_id == trade.trade_id
            }) || after.last_public_trade.as_ref().is_none_or(|accepted| {
                accepted.trade_id != trade.trade_id
            }) {
                return Ok(());
            }
            if trade.receive_ns < law.time_origin_ns {
                return Ok(());
            }
            if trade.quantity <= 0 || trade.quantity % lot != 0 {
                return Err("historical public trade is outside the lot lattice".into());
            }
            memory.advance(&law.parameters, law.model_time(trade.receive_ns)?)?;
            let channel = law.channel_for_aggressor(trade.side)?;
            memory.excite(
                &law.parameters,
                channel,
                &mm_core::joint::hawkes::Mark {
                    quantity: trade.quantity / lot,
                    offset: 0,
                },
            )?;
            trades = trades.checked_add(1).ok_or("market memory trade count overflow")?;
            last_trade_receive_ns = Some(trade.receive_ns);
            Ok(())
        },
    )?;
    if state.model.is_some() && state.model_unavailable.is_some() {
        return Err("causal history unavailable: market observation has not recovered".into());
    }
    let formed_ns = state.clock_ns.max(law.time_origin_ns);
    memory.advance(&law.parameters, law.model_time(formed_ns)?)?;
    let evidence_sha256 = fingerprint(&(
        "market-memory-core-wal-replay-v2",
        through,
        law.time_origin_ns,
        &law.parameters_sha256,
        formed_ns,
        last_recovery_ns,
        &memory.h,
        trades,
        last_trade_receive_ns,
    ))?;
    Ok(MarketMemoryInitialization {
        evidence_sha256,
        through: through.clone(),
        formed_ns,
        last_recovery_ns,
        memory_h: memory.h,
        trades,
        last_trade_receive_ns,
    })
}

#[derive(Serialize)]
struct RenewalResidualObservation {
    computed_at_ns: u64,
    wal_sequence: u64,
    model_sha256: String,
    valuation_cut_sha256: String,
    /// A frozen-cut diagnostic has no whole-horizon publication qualification.
    scope: &'static str,
    result: Result<mm_core::control::inventory::InventoryRenewalResidual>,
}

#[derive(Serialize)]
struct Status<'a> {
    contract: &'a str,
    wal_sequence: Option<u64>,
    law_sha256: Option<&'a str>,
    execution_fills: u64,
    pending_markouts: usize,
    markouts: &'a [MarkoutStatistics],
    execution_latency_samples: usize,
    cancel_confirmation_samples: usize,
    amend_confirmation_samples: usize,
    post_confirmation_quantiles_seconds: Option<Interval>,
    cancel_confirmation_quantiles_seconds: Option<Interval>,
    amend_confirmation_quantiles_seconds: Option<Interval>,
    confirmations_without_acquisition_time: u64,
    command_effect_counts: [[u64; 5]; 3],
    attempt_public_samples: usize,
    attempt_first_execution_samples: usize,
    attempt_first_execution_mature: usize,
    attempt_first_execution_clock_qualified: usize,
    attempt_first_execution_settled: usize,
    attempt_command_forecasts: usize,
    attempt_command_forecasts_with_exact_label: usize,
    /// Mean squared error at forecast midpoints on the exactly labelled subset.
    /// Components: any fill, lots, squared lots, and lots times Mark move.
    attempt_command_forecast_exact_label_mse: Option<[f64; 4]>,
    attempt_public_censored: u64,
    attempt_public_locally_not_sent: u64,
    // Post, Cancel, Amend. Columns: applied before event, rejected,
    // old generation terminated before event, ordering unknown.
    attempt_public_ordering_counts: [[u64; 4]; 3],
    attempt_touch_ordering_counts: [[u64; 4]; 3],
    attempt_coincident_ordering_counts: [[u64; 4]; 3],
    attempt_review_ordering_counts: [[u64; 4]; 3],
    recent_attempt_public_ordering_counts: Option<[[u64; 4]; 3]>,
    recent_attempt_touch_ordering_counts: Option<[[u64; 4]; 3]>,
    recent_attempt_coincident_ordering_counts: Option<[[u64; 4]; 3]>,
    recent_attempt_review_ordering_counts: Option<[[u64; 4]; 3]>,
    minimum_effect_sample_count_met: Option<[bool; 3]>,
    amendments_terminated: u64,
    unresolved_attempts: u64,
    windows_completed: usize,
    constraints: Option<&'a OperatingConstraints>,
    operating_constraints_persistently_violated: Vec<&'static str>,
    joint_fill_labels: u64,
    joint_fill_censored: u64,
    interrupted_fill_exposures: u64,
    pending_fill_labels: usize,
    fill_diagnostic_exposures_evicted: u64,
    fill_labels_untracked_at_capacity: u64,
    fill_forecast_errors: &'a fill_learning::ForecastErrors,
    published_fill_cells: usize,
    funding_history: Option<&'a mm_core::facts::FundingHistory>,
    inventory_exits: &'a InventoryExitStatistics,
    inventory_renewal_residual: Option<&'a RenewalResidualObservation>,
    terminal_disposal: Option<TerminalDisposalStatus>,
    terminal_disposal_realized_change_18: Option<i128>,
    published_model: Option<&'a str>,
    published_snapshot: Option<&'a str>,
    last_refusal: Option<&'a str>,
}

/// The control Learner. Returns when a failure ends this worker.
pub fn serve(config: &ConfigFile) -> Result<()> {
    config.validate()?;
    let policy = config.model_lifecycle.as_ref().ok_or("missing model lifecycle policy")?;
    let public = config.public_learning.as_ref().ok_or("control learner requires the public learner")?;
    let directory = &policy.learner_directory;
    fs::create_dir_all(directory).map_err(|e| format!("{}: {e}", directory.display()))?;
    let _lock = super::public_learner::lock_checkpoint(directory)?;
    lower_priority();
    let contract = identity(policy, &config.binding)?;
    let contract_sha256 = fingerprint(&config.binding.contract)?;
    let authorization_sha256 = fingerprint(&config.core.mandate)?;
    let mut current = LearnerState::restore(directory, &contract)?;
    let units = *config.binding.contract.units();
    let money_scale = 10_f64.powi(i32::from(config.binding.contract.money_decimals));
    let progress = |learner: &LearnerState| {
        let sequence = learner.position.as_ref().map_or(0, |(sequence, _, _)| *sequence);
        (sequence, learner.wal_position)
    };
    let mut saved_progress = progress(&current);
    let mut previous_progress = saved_progress;
    let checkpoint_records = config.core_wal_checkpoint.every_records;
    let checkpoint_bytes = match config.core_wal_checkpoint.every_bytes {
        0 => config.core_wal_reserves().0.max(config.maximum_record_bytes as u64),
        bytes => bytes,
    };
    let mut last_publication = read_publication(&directory.join(PUBLICATION_FILE))?.map(Arc::new);
    let mut model: Option<(Model, String)> = None;
    let mut execution_evaluated_cut = None;
    let mut renewal_residual: Option<RenewalResidualObservation> = None;
    loop {
        let authorization = config.core.mandate.operating.as_ref();
        // The committed public law.
        let committed = super::public_learner::Committed::read(public).ok();
        let candidate = committed.as_ref().and_then(|c| c.incumbent());
        if let Some(cut) = CoreWatermark::read(config)? {
            if let Some((sequence, hash, _)) = &current.position
                && (*sequence > cut.sequence
                    || (*sequence == cut.sequence && mm_core::journal::hex(hash) != cut.chain_hash))
            {
                return Err("control Learner checkpoint disagrees with the committed Core cut".into());
            }
            if current.position.as_ref().is_none_or(|p| p.0 < cut.sequence) {
                let law_sha256 = candidate.map(|candidate| candidate.parameters_sha256.as_str())
                    .or_else(|| model.as_ref().map(|(m, _)| m.market.parameters_sha256.as_str()));
                // A failed visit must never publish or checkpoint partial statistics.
                current.advance(config, &cut, law_sha256, authorization, money_scale)?;
            }
        }
        let mut revised_market = None;
        let expires_ns = config.core.mandate.expires_ns;
        if let Some(candidate) = candidate {
            let needs_model = model.as_ref().is_none_or(|(m, _)| {
                m.market.parameters_sha256 != candidate.parameters_sha256
                    || m.market.time_origin_ns != candidate.time_origin_ns
                    || m.market.trained_through.sequence != candidate.trained_through.sequence
                    || m.market.trained_through.chain_sha256 != candidate.trained_through.chain_hash
                    || m.market.qualification.as_ref().map(|proof| {
                        (proof.scored_through.sequence, proof.scored_through.chain_sha256.as_str())
                    }) != candidate.prospective.as_ref().map(|proof| {
                        (proof.scored_through.sequence, proof.scored_through.chain_hash.as_str())
                    })
                    || current.position.as_ref().is_some_and(|(sequence, _, state)| {
                        if let Some(installed) = &state.model {
                            state.model_unavailable.is_none()
                                && m.market.shares_memory_basis(&installed.market)
                                && state.model_since_ns.is_some_and(|formed_ns| {
                                    m.market.memory_initialization_bound.as_ref().is_none_or(|bound| {
                                        !(bound.formed_from_ns..=bound.formed_through_ns).contains(&formed_ns)
                                    })
                                })
                        } else {
                            m.built_through.sequence != *sequence
                                || m.market.memory_initialization.as_ref().is_some_and(|initialization| {
                                    initialization.through.sequence != *sequence
                                })
                                || m.market.memory_initialization_bound.as_ref().is_some_and(|bound| {
                                    m.market.memory_initialization.is_none() && bound.through.sequence != *sequence
                                })
                        }
                    })
            });
            if needs_model {
                let built = (|| -> Result<MarketLaw> {
                    expires_ns.ok_or("mandate lacks the authorization end T")?;
                    let (seq, hash, state) = current.position.as_ref()
                        .ok_or("market candidate lacks a verified Core cut")?;
                    let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                    let mut market = market_law(candidate, public.imbalance_levels);
                    let residual_from_ns = if let Some(installed) = &state.model {
                        if market.shares_memory_basis(&installed.market) {
                            let formed_ns = state.model_since_ns
                                .filter(|_| state.model_unavailable.is_none() && state.model_fault.is_none())
                                .ok_or("compatible market memory has no covered formation cut")?;
                            market.memory_initialization_bound = installed.market.memory_initialization_bound
                                .as_ref().filter(|bound| {
                                    (bound.formed_from_ns..=bound.formed_through_ns).contains(&formed_ns)
                                }).cloned();
                            market.memory_initialization_bound.is_none().then_some(formed_ns)
                        } else {
                            // This publication requests retirement. Its installation cut is still in the future.
                            None
                        }
                    } else {
                        market.memory_initialization = match reconstruct_market_memory(config, &market, &through) {
                            Ok(initialization) => Some(initialization),
                            Err(reason) if reason.starts_with("causal history unavailable:") => {
                                current.last_refusal = Some(format!("memory history: {reason}"));
                                None
                            }
                            Err(reason) => return Err(reason),
                        };
                        Some(market.memory_initialization.as_ref().map_or(
                            state.clock_ns.max(candidate.time_origin_ns),
                            |initialization| initialization.last_recovery_ns.unwrap_or(candidate.time_origin_ns),
                        ))
                    };
                    if let Some(formed_ns) = residual_from_ns {
                        market.memory_initialization_bound = Some(stationary_memory_bound(
                            &market,
                            &through,
                            public.memory_residual_confidence,
                            formed_ns,
                        )?);
                    }
                    Ok(market)
                })();
                match built {
                    Ok(market) => revised_market = Some(market),
                    Err(reason) => current.last_refusal = Some(format!("model: {reason}")),
                }
            }
        }
        let previous_model = model.as_ref().map(|(model, _)| model);
        let market = revised_market.as_ref().or_else(|| previous_model.map(|model| &model.market));
        if let Some(market) = market
            && let Some(expires_ns) = expires_ns
            && let Some((seq, hash, state)) = &current.position
            && (revised_market.is_some() || execution_evaluated_cut != Some((*seq, *hash)))
        {
            let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
            let window = config.core.mandate.identification.as_ref()
                .map(|scope| (scope.evidence_window_ns, scope.minimum_effect_samples))
                .or_else(|| authorization.map(|scope| {
                    ((scope.evidence_window_seconds * 1e9) as u64, scope.minimum_window_fills)
                }))
                .map(|(age_ns, minimum_effect_samples)| AttemptEvidenceWindow {
                    now_ns: state.clock_ns, age_ns, through_sequence: *seq,
                    units: &units, minimum_effect_samples,
                });
            let qualification = window.and_then(|window| {
                current.attempt_public_evidence.qualify(
                    window, market, &public.support, expires_ns, &state.config.contract,
                )
            });
            let minimum_fills = config.core.mandate.identification.as_ref()
                .map(|scope| scope.minimum_fills)
                .or_else(|| authorization.map(|scope| scope.minimum_window_fills));
            let fill_cells = minimum_fills.map_or_else(Vec::new, |minimum_fills| {
                current.fill_learning.qualify(
                    state.clock_ns, minimum_fills, &public.support,
                    &market.parameters_sha256, expires_ns,
                )
            });
            match current.execution.law(&current.statistics, &market.parameters_sha256, through.clone(), qualification, fill_cells) {
                Ok(mut execution) => {
                    // Changes to the publication cut alone carry no new
                    // execution evidence and must not churn model identity.
                    let unchanged = revised_market.is_none() && previous_model.is_some_and(|previous| {
                        execution.evidence.through = previous.execution.evidence.through.clone();
                        execution == previous.execution
                    });
                    if unchanged {
                        execution_evaluated_cut = Some((*seq, *hash));
                    } else {
                        execution.evidence.through = through.clone();
                        let rebuilt = Model::new(contract_sha256.clone(), market.clone(), execution, public.support.clone(), expires_ns, through);
                        match rebuilt.validate() {
                            Ok(()) => {
                                let sha = rebuilt.sha256()?;
                                model = Some((rebuilt, sha));
                                execution_evaluated_cut = Some((*seq, *hash));
                            }
                            Err(reason) => current.last_refusal = Some(format!("model refresh: {reason}")),
                        }
                    }
                }
                Err(reason) => current.last_refusal = Some(format!("execution law: {reason}")),
            }
        }
        if let Some((m, sha)) = &model {
            let previous = last_publication.as_deref();
            let last_snapshot = previous.and_then(|publication| publication.snapshot.as_ref());
            let prior_flat = previous.and_then(|publication| publication.flat_terminal.as_ref());
            let flat_terminal = authorization.zip(current.position.as_ref()).and_then(|(_, (seq, hash, state))| {
                let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                if state.clock_ns >= m.expires_ns || !state.confirmed_flat_disposal(state.clock_ns)
                    || !m.evidence_covered_by(&through) {
                    return None;
                }
                // A reused witness must cover the current model evidence as
                // required by the publication reader, even after model refresh.
                if let Some(flat) = prior_flat.filter(|flat| flat.authorization_sha256 == authorization_sha256
                    && through.covers(&flat.through) && m.evidence_covered_by(&flat.through)) {
                    return Some(flat.clone());
                }
                Some(FlatTerminalEvidence {
                    authorization_sha256: authorization_sha256.clone(), through,
                    terminal: mm_core::control::inventory::InventoryTerminal {
                        lots: 0, disposal: mm_core::control::reward::ValueVector::zero(),
                    },
                })
            });
            let mut snapshot = last_snapshot.cloned();
            // Boundary construction precedes policy publication and uses the
            // current authoritative account and market cut independently.
            let continuation = current.position.as_ref().map(|(_, _, state)| {
                state.local_continuation_from_facts(m, state.clock_ns).map(Arc::new)
            }).transpose();
            let continuation = match continuation {
                Ok(Some(fresh)) => {
                    // Fresh construction proves the natural funded lattice is
                    // still exactly flat. Reuse the prior component only while
                    // its own parameters, mandate, horizon and time apply.
                    let reusable = last_snapshot.filter(|previous| {
                        let prior = &previous.continuation;
                        previous.authorization_sha256 == authorization_sha256
                            && matches!(&prior.approximation, mm_core::control::snapshot::ContinuationApproximation::ExactSettledFlat)
                            && prior.market_parameters_sha256 == fresh.market_parameters_sha256
                            && prior.operating_end_ns == fresh.operating_end_ns
                            && prior.valid_from_ns <= fresh.valid_from_ns
                            && prior.valid_until_ns > fresh.valid_from_ns
                            && prior.valid_until_ns <= fresh.valid_until_ns
                            && prior.inventory_boundary.funding == fresh.inventory_boundary.funding
                            && prior.validate().is_ok()
                    });
                    Some(reusable.map_or(fresh, |previous| Arc::clone(&previous.continuation)))
                }
                Ok(None) => None,
                Err(reason) => {
                    current.last_refusal = Some(reason);
                    None
                }
            };
            let operating = authorization.zip(current.position.as_ref())
                .zip(continuation.as_ref())
                .map(|((authorization, cut), continuation)| (authorization, cut, continuation));
            if let Some((authorization, (seq, hash, state), continuation)) = operating
            {
                let now_ns = state.clock_ns;
                let evidence_through = Watermark {
                    sequence: *seq,
                    chain_sha256: mm_core::journal::hex(hash),
                };
                if let Some(constraints) = current.constraints.clone() {
                    let operating_risk_status = state.operating_risk_status(now_ns);
                    let statistical_until =
                        ControlSnapshot::statistical_valid_until(m, continuation, now_ns);
                    let eligibility = OperatingEligibility {
                        statistical_scope_valid: statistical_until.is_some(),
                        operating_budget_valid: current.windows.budget_valid(authorization),
                        model_risk_valid: operating_risk_status.refusal().is_none(),
                        operating_risk_status,
                        constraint_infeasible: false,
                    };
                    let evidence_until_ns = statistical_until
                        .unwrap_or_else(|| m.expires_ns.min(continuation.valid_until_ns))
                        .min(continuation.operating_end_ns);
                    let refresh_ns = ((authorization.review_seconds * 1e9).ceil() as u64).max(1);
                    let valid_until_ns = evidence_until_ns.min(now_ns.saturating_add(refresh_ns.saturating_mul(2)));
                    let refresh = last_snapshot.is_none_or(|previous| {
                        previous.model_sha256 != *sha
                            || previous.authorization_sha256 != authorization_sha256
                            || state.last_decision.as_ref().is_some_and(|record| {
                                record.decision.requests_learner_refresh()
                                    && record.sequence > previous.evidence_through.sequence
                            })
                            || (now_ns > previous.published_at_ns
                                && (previous.eligibility != eligibility
                                    || previous.constraints != constraints
                                    || &previous.continuation != continuation
                                    || previous.valid_until_ns > evidence_until_ns
                                    || now_ns >= previous.published_at_ns.saturating_add(refresh_ns)))
                    });
                    if last_snapshot.is_some_and(|previous| {
                        previous.model_sha256 != *sha
                            || previous.eligibility != eligibility
                            || previous.constraints != constraints
                            || &previous.continuation != continuation
                            || previous.authorization_sha256 != authorization_sha256
                            || previous.published_at_ns > now_ns
                            || previous.valid_until_ns <= now_ns
                            || previous.valid_until_ns > evidence_until_ns
                    }) {
                        snapshot = None;
                    }
                    let solve_slot = if refresh && m.evidence_covered_by(&evidence_through) {
                        super::try_background_work(&config.core_wal)?
                    } else {
                        None
                    };
                    let inventory_values = if let Some(_slot) = solve_slot {
                        match state.solve_inventory_reference(
                            now_ns, m, continuation, &constraints, authorization.review_seconds,
                            valid_until_ns, super::resource_pressure::check_solver_memory,
                        ).and_then(|(values, actions, working_assessment, residual)| {
                            continuation.validate_inventory_reference(&values)?;
                            Ok((values, actions, working_assessment, residual))
                        }) {
                            Ok(values) => Some(values),
                            Err(reason) => {
                                snapshot = None;
                                current.last_refusal = Some(format!("inventory continuation: {reason}"));
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let solved_at_cut = inventory_values.is_some();
                    if let Some((inventory_values, inventory_decisions, working_assessment, residual)) = inventory_values {
                        renewal_residual = Some(RenewalResidualObservation {
                            computed_at_ns: now_ns,
                            wal_sequence: evidence_through.sequence,
                            model_sha256: sha.clone(),
                            valuation_cut_sha256: state.working_transition_cut()?,
                            scope: "frozen_market_cut_full_review_steps",
                            result: residual,
                        });
                        snapshot = Some(ControlSnapshot {
                            sha256_cache: Default::default(),
                            schema_version: SNAPSHOT_SCHEMA_VERSION,
                            model_sha256: sha.clone(),
                            authorization_sha256: authorization_sha256.clone(),
                            valuation_cut_sha256: state.working_transition_cut()?,
                            published_at_ns: now_ns,
                            valid_until_ns,
                            expires_ns: m.expires_ns,
                            evidence_through: evidence_through.clone(),
                            review_seconds: authorization.review_seconds,
                            continuation: Arc::clone(continuation),
                            inventory_values: inventory_values.into(),
                            inventory_decisions: inventory_decisions.into(),
                            working_assessment,
                            constraints,
                            eligibility,
                        });
                    }
                    if !solved_at_cut && let Some(candidate) = snapshot.as_ref() {
                        let coverage = state.check_inventory_funding(m, candidate, now_ns).and_then(|()| {
                            let lattice = state.inventory_lattice(
                                now_ns, m.support.maximum_inventory_lots, continuation.maximum_gross_lots,
                            )?;
                            candidate.inventory_values.require_lattice_coverage(&lattice)
                        });
                        if let Err(reason) = coverage {
                            snapshot = None;
                            current.last_refusal = Some(format!("inventory lattice: {reason}"));
                        }
                    }
                    if snapshot.is_some() {
                        current.last_refusal = eligibility.refusal().map(str::to_owned);
                    } else if !m.evidence_covered_by(&evidence_through) {
                        current.last_refusal = Some("Unknown: the local operating evidence cut does not cover the model evidence".into());
                    }
                } else {
                    snapshot = None;
                    current.last_refusal = Some("Unknown: operating constraint prices have no committed evidence".into());
                }
            } else {
                snapshot = None;
                if authorization.is_some() {
                    let reason = if current.position.is_none() {
                        "Unknown: no committed account cut for inventory continuation"
                    } else {
                        "Unknown: no qualified inventory continuation at the committed account cut"
                    };
                    if current.position.is_none() || current.last_refusal.is_none() {
                        current.last_refusal = Some(reason.into());
                    }
                }
            }
            if previous.is_none_or(|publication| publication.model_sha256 != *sha)
                || snapshot.as_ref() != last_snapshot || flat_terminal.as_ref() != prior_flat {
                if let Some(snapshot) = &snapshot {
                    snapshot.validate()?;
                    if let Some(flat) = &flat_terminal {
                        flat.check_boundary(snapshot)?;
                    }
                }
                let publication = Publication {
                    model: m.clone(),
                    model_sha256: sha.clone(),
                    flat_terminal,
                    snapshot_sha256: snapshot.as_ref().map(ControlSnapshot::sha256).transpose()?,
                    snapshot,
                };
                publish_control(&directory.join(PUBLICATION_FILE), &publication, MAX_BUNDLE_BYTES)?;
                last_publication = Some(Arc::new(publication));
            }
            current.published = last_publication.as_ref().map(|publication| PublishedIdentity {
                model_sha256: publication.model_sha256.clone(),
                snapshot_sha256: publication.snapshot_sha256.clone(),
            });
        }
        let current_progress = progress(&current);
        let (sequence, position) = current_progress;
        let (saved_sequence, saved_position) = saved_progress;
        let wal_budget_reached = (checkpoint_records > 0
            && sequence.saturating_sub(saved_sequence) >= checkpoint_records)
            || position.zip(saved_position).is_some_and(|(position, saved)| {
                position.checkpoint_due_after(saved, checkpoint_bytes)
            });
        let settled = current_progress == previous_progress;
        let required_save = saved_sequence == 0 || wal_budget_reached;
        if current_progress != saved_progress && (required_save || settled) {
            let slot = if required_save { None } else { super::try_background_work(&config.core_wal)? };
            if required_save || slot.is_some() {
                current.save(directory, &contract)?;
                saved_progress = current_progress;
            }
        }
        previous_progress = current_progress;
        let scope = config.core.mandate.identification.as_ref();
        let ([trade_effects, touch_effects, coincident_effects, review_effects], _) =
            current.attempt_public_evidence.ordering_counts(None);
        let (recent, minimum_effect_sample_count_met) = scope.zip(current.position.as_ref())
            .map_or((None, None), |(scope, (sequence, _, state))| {
                let (counts, minimum_met) = current.attempt_public_evidence.ordering_counts(Some(AttemptEvidenceWindow {
                    now_ns: state.clock_ns, age_ns: scope.evidence_window_ns, through_sequence: *sequence,
                    units: &units, minimum_effect_samples: scope.minimum_effect_samples,
                }));
                (Some(counts), minimum_met)
            });
        let recent_effects = recent.map(|[trade, ..]| trade);
        let mut command_forecasts = 0;
        let mut command_forecasts_with_exact_label = 0;
        let mut command_forecast_squared_error = [0.0; 4];
        let maximum_mark_age_ns = model.as_ref().map(|(model, _)| model.support.maximum_market_age_ns);
        for sample in &current.attempt_public_evidence.samples {
            let Some(forecast) = sample.origin.command_fill_forecast else { continue };
            command_forecasts += 1;
            let Some(key) = sample.stratum(&units) else { continue };
            let contract = &config.core.contract;
            let Some(maximum_mark_age_ns) = maximum_mark_age_ns else { continue };
            let exact_lots = contract.fee_schedule.as_ref()
                .and_then(|fees| sample.settled_fill(key, &units, contract, fees, maximum_mark_age_ns))
                .map(|shape| shape.lots)
                .or_else(|| {
                    (sample.first_execution.is_none()
                        && matches!(sample.outcome_index(key.operation), 0..=2 | 5))
                        .then_some(0)
                });
            let Some(lots) = exact_lots else { continue };
            let Some(joint) = forecast.lot_mark_ticks else { continue };
            let Some(observed_joint) = sample.observed_fill_mark(lots, &units, maximum_mark_age_ns) else { continue };
            command_forecasts_with_exact_label += 1;
            for ((error, predicted), observed) in command_forecast_squared_error.iter_mut()
                .zip([forecast.probability, forecast.lots, forecast.lots_squared, joint])
                .zip([f64::from(u8::from(lots > 0)), lots as f64, (lots as f64).powi(2), observed_joint])
            {
                let midpoint = predicted.lower * 0.5 + predicted.upper * 0.5;
                *error += (midpoint - observed).powi(2);
            }
        }
        publish(
            &directory.join(STATUS_FILE),
            &Status {
                contract: &contract,
                wal_sequence: current.position.as_ref().map(|p| p.0),
                law_sha256: current.statistics.law_sha256.as_deref(),
                execution_fills: current.execution.fills,
                pending_markouts: current.pending_markouts.len(),
                markouts: &current.execution.markouts,
                execution_latency_samples: current.execution.timed_post_confirmations.len(),
                cancel_confirmation_samples: current.execution.timed_cancel_confirmations.len(),
                amend_confirmation_samples: current.execution.timed_amend_confirmations.len(),
                post_confirmation_quantiles_seconds: execution_quantiles(&current.execution.timed_post_confirmations),
                cancel_confirmation_quantiles_seconds: execution_quantiles(&current.execution.timed_cancel_confirmations),
                amend_confirmation_quantiles_seconds: execution_quantiles(&current.execution.timed_amend_confirmations),
                confirmations_without_acquisition_time: current.execution.confirmations_without_acquisition_time,
                command_effect_counts: std::array::from_fn(|operation| {
                    let effects = &current.execution.command_races[operation];
                    [
                        effects.accepted_by_command.values().flatten().count() as u64,
                        effects.terminated_by_command.values().flatten().count() as u64,
                        effects.accepted_by_command.values().filter(|value| value.is_none()).count() as u64,
                        effects.terminated_by_command.values().filter(|value| value.is_none()).count() as u64,
                        effects.rejected,
                    ]
                }),
                attempt_public_samples: current.attempt_public_evidence.samples.len(),
                attempt_first_execution_samples: current.attempt_public_evidence.samples.iter()
                    .filter(|sample| sample.first_execution.is_some()).count(),
                attempt_first_execution_mature: current.attempt_public_evidence.samples.iter()
                    .filter(|sample| sample.first_execution.as_ref().is_some_and(|fill| fill.net_edge_18.is_some()))
                    .count(),
                attempt_first_execution_clock_qualified: current.attempt_public_evidence.samples.iter()
                    .filter(|sample| sample.first_execution.as_ref().is_some_and(|fill| {
                        fill.occurred_during(sample.attempted_ns, sample.review_deadline_ns)
                    })).count(),
                attempt_first_execution_settled: current.attempt_public_evidence.samples.iter()
                    .filter(|sample| sample.first_execution.as_ref().is_some_and(|fill| {
                        fill.settled_result.is_some() && fill.net_edge_18.is_some()
                            && fill.occurred_during(sample.attempted_ns, sample.review_deadline_ns)
                            && fill.through.sequence < sample.event_through.sequence
                    })).count(),
                attempt_command_forecasts: command_forecasts,
                attempt_command_forecasts_with_exact_label: command_forecasts_with_exact_label,
                attempt_command_forecast_exact_label_mse: (command_forecasts_with_exact_label > 0)
                    .then(|| command_forecast_squared_error.map(|error| {
                        error / command_forecasts_with_exact_label as f64
                    })),
                attempt_public_censored: current.attempt_public_evidence.censored,
                attempt_public_locally_not_sent: current.attempt_public_evidence.locally_not_sent,
                attempt_public_ordering_counts: trade_effects,
                attempt_touch_ordering_counts: touch_effects,
                attempt_coincident_ordering_counts: coincident_effects,
                attempt_review_ordering_counts: review_effects,
                recent_attempt_public_ordering_counts: recent_effects,
                recent_attempt_touch_ordering_counts: recent.map(|[_, touch, ..]| touch),
                recent_attempt_coincident_ordering_counts: recent.map(|[_, _, coincident, _]| coincident),
                recent_attempt_review_ordering_counts: recent.map(|[_, _, _, review]| review),
                minimum_effect_sample_count_met,
                amendments_terminated: current.execution.amendments_terminated,
                unresolved_attempts: current.execution.unresolved_attempts,
                windows_completed: current.windows.completed.len(),
                constraints: current.constraints.as_ref(),
                operating_constraints_persistently_violated: config.core.mandate.operating
                    .as_ref()
                    .map(|authorization| current.windows.persistently_violated(authorization).collect())
                    .unwrap_or_default(),
                joint_fill_labels: current.fill_learning.settled_labels,
                joint_fill_censored: current.fill_learning.censored_labels,
                interrupted_fill_exposures: current.fill_learning.interrupted_exposures,
                pending_fill_labels: current.fill_learning.pending(),
                fill_diagnostic_exposures_evicted: current.fill_learning.diagnostic_exposures_evicted,
                fill_labels_untracked_at_capacity: current.fill_learning.labels_untracked_at_capacity,
                fill_forecast_errors: &current.fill_learning.forecast_errors,
                published_fill_cells: model.as_ref().map_or(0, |(model, _)| model.execution.fill_cells.len()),
                funding_history: current.position.as_ref().and_then(|(_, _, state)| state.funding_history.as_ref()),
                inventory_exits: &current.inventory_exits,
                inventory_renewal_residual: renewal_residual.as_ref().filter(|observation| {
                    current.position.as_ref().is_some_and(|(sequence, _, _)| *sequence == observation.wal_sequence)
                        && model.as_ref().is_some_and(|(_, sha)| sha == &observation.model_sha256)
                }),
                terminal_disposal: current.terminal_disposal.as_ref()
                    .map(|observation| observation.status(current.position.as_ref())),
                terminal_disposal_realized_change_18: current.terminal_disposal.as_ref()
                    .and_then(|observation| {
                        let (_, _, state) = current.position.as_ref()?;
                        let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms
                            .checked_mul(1_000_000)?;
                        observation.realized_change(state, maximum_age_ns)
                    }),
                published_model: current.published.as_ref().map(|p| p.model_sha256.as_str()),
                published_snapshot: current.published.as_ref().and_then(|p| p.snapshot_sha256.as_deref()),
                last_refusal: current.last_refusal.as_deref(),
            },
        )?;
        std::thread::sleep(Duration::from_secs(5));
    }
}
