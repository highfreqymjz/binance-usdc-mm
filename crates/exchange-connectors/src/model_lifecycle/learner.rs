//! The independent control Learner tails the committed Core WAL and consumes
//! the public Learner's market law and own-order evidence. It calibrates the
//! execution law, updates constraint prices on completed windows and publishes
//! the model and local operating contract for the Trader.
mod fill_learning;
mod exit_value;
mod order_value;

use super::*;
use crate::daemon::ConfigFile;
use mm_core::{
    control::{
        interval::Interval,
        kernel,
        fill::FillCell,
        market::Touch,
        model::{
            CommandEffectCell, CommandEffectKey, CommandFillOutcome, CommandFillShape, COMMAND_NON_FILL_OUTCOMES,
            CommandGeometry, CommandOperation, CommandQuote,
            ExecutionEvidence, ExecutionLaw,
            ExecutionQualification, MarketFeature, MarketLaw, MarketQualification,
            MarketMemoryInitialization, MemoryInitializationBound, MemoryResidualMethod,
            MarketSupport, Model, Watermark, MODEL_SCHEMA_VERSION,
        },
        reward::{CAPITAL_SECONDS, OperatingConstraints, REQUESTS, RESOURCE_DIMENSIONS},
        snapshot::{ControlSnapshot, SNAPSHOT_SCHEMA_VERSION},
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

const CHECKPOINT: &str = "control-learner-v21.json.gz";
const CHECKPOINT_PREFIX: &str = "control-learner-v";
const PUBLICATION_FILE: &str = "control-publication.json";
const STATUS_FILE: &str = "control-learner.json";
const RETENTION: &str = "retention-v12.json";
pub(crate) const MAX_CONTROL_BYTES: u64 = 1 << 20;
pub(crate) const MAX_PUBLICATION_BYTES: u64 = 256 << 20;
const MAX_BUNDLE_BYTES: u64 = MAX_PUBLICATION_BYTES + MAX_CONTROL_BYTES;

fn evidence_window_start(now_ns: u64, authorization: &OperatingAuthorization) -> u64 {
    now_ns.saturating_sub((authorization.evidence_window_seconds * 1e9) as u64)
}

fn trajectory_market_scope(model: &Model) -> Result<String> {
    fingerprint(&("trajectory-market-scope-v1", model.market.basis_sha256()?, &model.support))
}

fn trajectory_market_changed(before: &State, after: &State) -> bool {
    match (before.model.as_ref(), after.model.as_ref()) {
        (Some(prior), Some(current)) if Arc::ptr_eq(prior, current) => false,
        (Some(prior), Some(current)) => match (
            trajectory_market_scope(prior), trajectory_market_scope(current),
        ) {
            (Ok(prior), Ok(current)) => prior != current,
            _ => true,
        },
        (None, None) => false,
        _ => true,
    }
}

fn prune_evidence_window<T>(
    recent: &mut VecDeque<T>,
    evicted_through_ns: &mut Option<u64>,
    start_ns: u64,
    started_at: impl Fn(&T) -> u64,
) {
    while let Some(expired) = recent.front().map(&started_at).filter(|&started| started < start_ns) {
        recent.pop_front();
        *evicted_through_ns = (*evicted_through_ns).max(Some(expired));
    }
}

fn retain_evidence<T>(
    recent: &mut VecDeque<T>, evicted_through_ns: &mut Option<u64>,
    sample: T, started_ns: u64, window_start_ns: u64,
) {
    if started_ns < window_start_ns || recent.try_reserve(1).is_err() {
        *evicted_through_ns = (*evicted_through_ns).max(Some(started_ns));
    } else {
        recent.push_back(sample);
    }
}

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

/// One atomic publication of the model and its operating evidence.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub model: Model,
    pub model_sha256: String,
    pub adapter_binding: String,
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
    if mm_core::journal::parse_hex(&published.adapter_binding).is_none() {
        return Err("learner publication lacks a valid deployment binding".into());
    }
    if let Some(snapshot) = &published.snapshot {
        snapshot.validate()?;
        if snapshot.active_model_sha256() != published.model_sha256.as_str() {
            return Err("published snapshot belongs to another model".into());
        }
    }
    if published.snapshot.as_ref().map(ControlSnapshot::sha256).transpose()? != published.snapshot_sha256 {
        return Err("published snapshot identity differs from its content".into());
    }
    Ok(Some(published))
}

#[derive(Deserialize)]
struct PublicationSchemaInspection {
    model: SchemaInspection,
    snapshot: Option<SchemaInspection>,
}

#[derive(Deserialize)]
struct SchemaInspection {
    schema_version: Option<u32>,
}

/// Old control releases are derived publications, not recovery state. Remove
/// their containing bundle before the Learner reads its current publication so
/// the current Learner can rebuild it from the authoritative Core and learner
/// state. The old payload is skipped and never deserialized into current model
/// or snapshot types.
fn remove_obsolete_publication(path: &Path) -> Result<()> {
    let Some(publication) = read_bounded::<PublicationSchemaInspection>(path, MAX_BUNDLE_BYTES)? else {
        return Ok(());
    };
    if publication.model.schema_version != Some(MODEL_SCHEMA_VERSION)
        || publication.snapshot.is_some_and(|snapshot| snapshot.schema_version != Some(SNAPSHOT_SCHEMA_VERSION))
    {
        fs::remove_file(path).map_err(|error| format!("{}: {error}", path.display()))?;
        sync_directory(path.parent().ok_or("publication directory missing")?)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- retention

type Bookmark = (u64, [u8; 32], mm_core::journal::ReadPosition);
const RETENTION_LOCK: &str = "wal-retention.lock";

pub(super) fn authenticate_consumer_checkpoint(
    config: &ConfigFile,
    position: Option<&(u64, [u8; 32], Arc<State>)>,
    bookmark: Option<mm_core::journal::ReadPosition>,
) -> Result<()> {
    let Some((sequence, hash, state)) = position else {
        return if bookmark.is_none() {
            Ok(())
        } else {
            Err("learner checkpoint has a WAL bookmark without state".into())
        };
    };
    let bookmark = bookmark.ok_or("learner checkpoint lacks its WAL bookmark")?;
    let cut = CoreWatermark::read(config)?.ok_or("learner checkpoint has no committed Core watermark")?;
    if *sequence > cut.sequence
        || (*sequence == cut.sequence && mm_core::journal::hex(hash) != cut.chain_hash)
    {
        return Err("learner checkpoint disagrees with the committed Core cut".into());
    }
    config.binding.check_state(state)?;
    mm_core::journal::Journal::reader_after_position(
        &config.core_wal,
        config.maximum_record_bytes,
        bookmark,
        (*sequence, *hash),
    )?;
    Ok(())
}

fn lock_retention(directory: &Path) -> Result<fs::File> {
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
    Ok(lock)
}

fn open_retention_lock(directory: &Path) -> Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(RETENTION_LOCK))
        .map_err(|error| format!("learner retention lock: {error}"))
}

pub(super) fn try_read_retention(directory: &Path) -> Result<fs::File> {
    let lock = open_retention_lock(directory)?;
    lock.try_lock_shared()
        .map_err(|error| format!("learner retention lock: {error}"))?;
    Ok(lock)
}

fn acknowledge(
    directory: &Path,
    contract: &str,
    bookmark: Option<Bookmark>,
    floor: Option<u64>,
) -> Result<()> {
    acknowledge_after(directory, contract, bookmark, floor, || Ok(()))
}

pub(super) fn acknowledge_after(
    directory: &Path,
    contract: &str,
    bookmark: Option<Bookmark>,
    floor: Option<u64>,
    publish_release: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let _lock = lock_retention(directory)?;
    publish_release()?;
    publish(&directory.join(RETENTION), &(contract, bookmark, floor))
}

impl Publication {
    fn retention_floor(&self, state: &State) -> Option<u64> {
        let market = &self.model.market;
        let scored = market.qualification.as_ref().map(|proof| &proof.scored_through);
        let received = state.has_market_cut_receipt(
            (market.trained_through.sequence, &market.trained_through.chain_sha256),
            scored.map(|cut| (cut.sequence, cut.chain_sha256.as_str())),
        );
        mm_core::engine::model_publication_cuts(&self.model).into_iter()
            .chain(self.snapshot.iter().flat_map(mm_core::engine::snapshot_publication_cuts))
            .filter(|cut| !received || (*cut != &market.trained_through && Some(*cut) != scored))
            .map(|cut| cut.sequence)
            .min()
    }

    fn release(&self, directory: &Path, contract: &str, state: &State) -> Result<()> {
        let _lock = lock_retention(directory)?;
        let path = directory.join(RETENTION);
        let saved = read::<(String, Option<Bookmark>, Option<u64>)>(&path)?;
        if saved.as_ref().is_some_and(|(identity, _, _)| identity != contract) {
            return Err("different control learner retention contract".into());
        }
        let (bookmark, floor) = saved.map_or((None, None), |(_, bookmark, floor)| (bookmark, floor));
        let protected_floor = floor.into_iter().chain(self.retention_floor(state)).min();
        if protected_floor != floor {
            // Protect both releases before the published name changes.
            // The next durable checkpoint advances the acknowledgement.
            publish(&path, &(contract, bookmark, protected_floor))?;
        }
        publish_control(&directory.join(PUBLICATION_FILE), self, MAX_BUNDLE_BYTES)
    }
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
            let lock = open_retention_lock(directory)?;
            lock.try_lock()
                .map_err(|error| format!("learner retention lock: {error}"))?;
            Ok(lock)
        })
        .collect()
}

pub(crate) fn retention_watermarks(
    config: &ConfigFile,
    durable_through: u64,
) -> Result<RetentionWatermarks> {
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
                durable_through,
            )?;
            watermarks.public_learner =
                Some(sequence.min(floor.unwrap_or(sequence)).saturating_sub(1));
        }
    }
    let Some(policy) = &config.model_lifecycle else {
        return Ok(watermarks);
    };
    watermarks.control_learner = Some(0);
    if let Some((contract, Some((sequence, hash, pos)), floor)) =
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
            durable_through,
        )?;
        watermarks.control_learner = Some(sequence.min(floor.unwrap_or(sequence)).saturating_sub(1));
    }
    Ok(watermarks)
}

pub(super) fn identity(policy: &Policy, binding: &Binding) -> Result<String> {
    fingerprint(&("control-learner-v52", policy, binding))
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
    last_ticker: Option<mm_core::facts::Ticker>,
    touch_shifts: [u64; 2],
    touch_shift_up: [u64; 2],
    touch_exposure_seconds: f64,
}

impl MarketStatistics {
    fn observe(&mut self, before: &State, after: &State, event: &Event) {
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
        let Some(ticker) = after.last_ticker.as_ref().filter(|ticker| {
            before.last_ticker.as_ref().is_none_or(|previous| previous.receive_ns < ticker.receive_ns)
        }) else {
            return;
        };
        // A duplicate frame can carry a ticker that Core did not apply.
        // Seed and advance the interval only on committed ticker changes.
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

// The existing command-effect family spends 2.5% across its cells,
// outcomes and two tails. Use the same nominal budget per touch regime.
const INVERSE_COVERAGE_MISSES: f64 = 40.0;

fn touch_log_threshold(count: u64) -> Result<Interval> {
    let count = i128::from(count);
    // Four touch estimands, two tails each, and telescoping count weights
    // 1 / ((n + 1)(n + 2)). The weights sum to one over all looks.
    Interval::point(8.0 * INVERSE_COVERAGE_MISSES).ln()?
        .add(Interval::from_integer(count + 1).ln()?)?
        .add(Interval::from_integer(count + 2).ln()?)
}

fn touch_rate(count: u64, exposure_seconds: f64) -> Result<Interval> {
    let n = Interval::from_integer(i128::from(count));
    let limit = touch_log_threshold(count)?;
    let deviation = n.scale(2.0)?.mul(limit)?.sqrt()?;
    // Invert the counting-process exponential bound. The Poisson
    // divergence is at least (n - a)^2 / (2 max(n, a)), for compensator a.
    let exposure = Interval::point(exposure_seconds);
    let lower = n.sub(deviation)?.div_positive(exposure)?.lower.max(0.0);
    let upper = n.add(deviation)?.add(limit.scale(2.0)?)?.div_positive(exposure)?.upper;
    Interval::new(lower, upper)
}

fn touch_direction(up: u64, total: u64) -> Result<Interval> {
    if up > total {
        return Err("touch improvements exceed observed shifts".into());
    }
    if total == 0 {
        return Interval::new(0.0, 1.0);
    }
    let n = Interval::from_integer(i128::from(total));
    let fraction = Interval::from_integer(i128::from(up)).div_positive(n)?;
    let margin = touch_log_threshold(total)?.div_positive(n.scale(2.0)?)?.sqrt()?.upper;
    fraction.add(Interval::new(-margin, margin)?)?.probability()
}

// ---------------------------------------------------------------- execution statistics

#[derive(Clone, Serialize, Deserialize)]
struct OrderTrack {
    resting_ns: Option<u64>,
    total_atoms: i64,
}

const MAX_FILL_OUTCOMES: usize = 20_000;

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
    #[serde(default)]
    markout_window: MarkoutWindow,
    markouts: [MarkoutStatistics; mm_core::learning::MARKOUT_HORIZONS_S.len()],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bbo_markouts: Option<[BboMarkoutStatistics; mm_core::learning::BBO_MARKOUT_HORIZONS_MS.len()]>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    markouts_awaiting_fee: BTreeMap<u64, Vec<(MarkoutSeries, f64)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    markout_fee_capacity_omissions: Option<u64>,
}

/// Diagnostic projection of existing schedule outcomes. The ledger supplies
/// quantity, side and fees at report time, including authoritative late fees.
#[derive(Default, Serialize, Deserialize)]
struct MarkoutWindow {
    started_ns: Option<u64>,
    evicted_fill_through_ns: Option<u64>,
    rows: VecDeque<WindowMarkout>,
}

#[derive(Serialize, Deserialize)]
struct WindowMarkout {
    trade_id: u64,
    fill_upper_ns: u64,
    horizon_ms: u64,
    official: bool,
    price: Option<f64>,
    displayed_exit: Option<f64>,
    reason: Option<String>,
}

#[derive(Default, Serialize)]
struct WindowMarkoutSummary {
    observed: u64,
    unavailable: u64,
    fee_observed: u64,
    gross_bps_sum: f64,
    after_fill_fee_bps_sum: f64,
    signed_quantity_price_delta_atoms_sum: f64,
    missing_reasons: BTreeMap<String, u64>,
}

impl MarkoutWindow {
    fn observe(&mut self, record: &serde_json::Value) {
        let Some(trade_id) = record["trade_id"].as_u64() else { return };
        let Some(fill_upper_ns) = record["fill_time_upper_ns"].as_u64().or(record["filled_ns"].as_u64()) else { return };
        let Some(horizon_ms) = record["horizon_ms"].as_u64() else { return };
        let official = record["reference"] == "official";
        if self.rows.len() >= MAX_FILL_OUTCOMES && let Some(row) = self.rows.pop_front() {
            self.evicted_fill_through_ns = Some(self.evicted_fill_through_ns.unwrap_or(0).max(row.fill_upper_ns));
        }
        self.rows.push_back(WindowMarkout {
            trade_id, fill_upper_ns, horizon_ms, official,
            price: record[if official { "mark_price_atoms" } else { "mid_price_atoms" }].as_f64(),
            displayed_exit: record["exit_bbo_price_atoms"].as_f64(),
            reason: record["reason"].as_str().map(str::to_owned),
        });
    }

    fn summary(&self, state: &State, window: &CompletedWindow) -> BTreeMap<String, WindowMarkoutSummary> {
        let mut result = BTreeMap::new();
        for row in self.rows.iter().filter(|r| window.start_ns < r.fill_upper_ns && r.fill_upper_ns <= window.end_ns) {
            let trade = state.ledger.recorded_trade(row.trade_id);
            let side = match trade.as_deref().map(|t| t.side) { Some(1) => "buy", Some(-1) => "sell", _ => "unknown" };
            let observations = [(if row.official { "official" } else { "mid" }, row.price),
                ("displayed_exit", row.displayed_exit)];
            for &(reference, price) in &observations[..if row.official { 1 } else { 2 }] {
                let group = result.entry(format!("{side}/{reference}/{}ms", row.horizon_ms))
                    .or_insert_with(WindowMarkoutSummary::default);
                let Some((trade, price)) = trade.as_deref().filter(|t| t.price > 0 && matches!(t.side,-1|1)).zip(price) else {
                    group.unavailable += 1;
                    *group.missing_reasons.entry(row.reason.as_deref().unwrap_or("missing_price_or_trade").to_owned()).or_default() += 1;
                    continue;
                };
                let delta = trade.side as f64 * (price - trade.price as f64);
                let gross = 1e4 * delta / trade.price as f64;
                group.observed += 1;
                group.signed_quantity_price_delta_atoms_sum += trade.quantity as f64 * delta;
                group.gross_bps_sum += gross;
                if let Some(fee) = markout_fee_bps(&state.config.contract, trade) {
                    group.fee_observed += 1;
                    group.after_fill_fee_bps_sum += gross - fee;
                }
            }
        }
        result
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum MarkoutSeries {
    Official(usize),
    Mid(usize),
    DisplayedExit(usize),
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkoutStatistics {
    mature: u64,
    unavailable: u64,
    signed_price_delta_atoms: i128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    official_bps: Option<MarkoutBps>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BboMarkoutStatistics {
    mid_bps: MarkoutBps,
    displayed_exit_bps: MarkoutBps,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkoutBps {
    observed: u64,
    unavailable: u64,
    gross_bps_sum: f64,
    fee_observed: u64,
    after_fill_fee_bps_sum: f64,
}

impl MarkoutBps {
    fn observe(&mut self, price: Option<f64>, record: &serde_json::Value) -> Option<f64> {
        let observation = price.zip(record["fill_price"].as_i64())
            .zip(record["side"].as_i64())
            .filter(|&((_, fill), side)| fill > 0 && matches!(side, -1 | 1));
        let Some(((price, fill), side)) = observation else {
            self.unavailable = self.unavailable.saturating_add(1);
            return None;
        };
        let gross_bps = 1e4 * side as f64 * (price - fill as f64) / fill as f64;
        self.observed = self.observed.saturating_add(1);
        self.gross_bps_sum += gross_bps;
        Some(gross_bps)
    }

    fn book_fee(&mut self, gross_bps: f64, fee_bps: f64) {
        self.fee_observed = self.fee_observed.saturating_add(1);
        self.after_fill_fee_bps_sum += gross_bps - fee_bps;
    }
}

fn markout_fee_bps(contract: &mm_core::contracts::Contract, trade: &mm_core::ledger::Trade) -> Option<f64> {
    let fee = trade.fee?;
    let notional = contract.notional(trade.price, trade.quantity).ok()?;
    let residual_scale = 10_f64.powi(i32::from(contract.money_decimals) - i32::from(mm_core::RESIDUAL_DECIMALS));
    Some(1e4 * (fee as f64 + trade.fee_residual as f64 * residual_scale) / notional as f64)
}

impl ExecutionStatistics {
    fn markout_series(&mut self, series: MarkoutSeries) -> Option<&mut MarkoutBps> {
        match series {
            MarkoutSeries::Official(i) => Some(self.markouts.get_mut(i)?.official_bps.get_or_insert_with(Default::default)),
            MarkoutSeries::Mid(i) => Some(&mut self.bbo_markouts.get_or_insert_with(Default::default).get_mut(i)?.mid_bps),
            MarkoutSeries::DisplayedExit(i) => Some(&mut self.bbo_markouts.get_or_insert_with(Default::default).get_mut(i)?.displayed_exit_bps),
        }
    }

    fn observe_markout(
        &mut self, series: MarkoutSeries, price: Option<f64>, record: &serde_json::Value, state: &State,
    ) {
        let Some(gross_bps) = self.markout_series(series).and_then(|stats| stats.observe(price, record)) else {
            return;
        };
        let Some(trade) = record["trade_id"].as_u64().and_then(|id| state.ledger.recorded_trade(id)) else {
            return;
        };
        if let Some(fee_bps) = markout_fee_bps(&state.config.contract, &trade) {
            if let Some(stats) = self.markout_series(series) {
                stats.book_fee(gross_bps, fee_bps);
            }
        } else if trade.fee.is_none() {
            if self.markouts_awaiting_fee.len() >= mm_core::learning::MAX_PENDING_MARKOUTS
                && !self.markouts_awaiting_fee.contains_key(&trade.id)
            {
                let omitted = self.markout_fee_capacity_omissions.get_or_insert(0);
                *omitted = omitted.saturating_add(1);
            } else {
                self.markouts_awaiting_fee.entry(trade.id).or_default().push((series, gross_bps));
            }
        }
    }

    fn settle_markout_fees(&mut self, before: &State, after: &State) {
        if self.markouts_awaiting_fee.is_empty() {
            return;
        }
        for (previous, trade) in before.ledger.trade_changes(&after.ledger) {
            if previous.is_none_or(|old| old.fee.is_some()) || trade.fee.is_none() {
                continue;
            }
            let Some(fee_bps) = markout_fee_bps(&after.config.contract, trade) else { continue };
            if let Some(samples) = self.markouts_awaiting_fee.remove(&trade.id) {
                for (series, gross_bps) in samples {
                    if let Some(stats) = self.markout_series(series) {
                        stats.book_fee(gross_bps, fee_bps);
                    }
                }
            }
        }
    }

    fn consume(&mut self, record: &serde_json::Value, state: &State) {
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
                self.markout_window.observe(record);
                let horizon_ms = record["horizon_ms"].as_u64();
                if record["reference"].as_str() == Some("bbo") {
                    let Some(index) = mm_core::learning::BBO_MARKOUT_HORIZONS_MS.iter()
                        .position(|&horizon| horizon_ms == Some(horizon))
                    else { return };
                    self.observe_markout(MarkoutSeries::Mid(index), record["mid_price_atoms"].as_f64(), record, state);
                    self.observe_markout(
                        MarkoutSeries::DisplayedExit(index), record["exit_bbo_price_atoms"].as_f64(), record, state,
                    );
                    return;
                }
                let Some(index) = mm_core::learning::MARKOUT_HORIZONS_S.iter()
                    .position(|&horizon| horizon_ms == Some(horizon * 1_000))
                else { return };
                self.observe_markout(MarkoutSeries::Official(index), record["mark_price_atoms"].as_f64(), record, state);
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
        &self, market: &MarketStatistics, through: Watermark,
        qualification: Option<ExecutionQualification>,
        fill_cells: Vec<FillCell>,
    ) -> Result<ExecutionLaw> {
        let service_fraction = Interval { lower: 0.0, upper: 1.0 };
        let exposure = market.touch_exposure_seconds;
        if !exposure.is_finite() || exposure <= 0.0 {
            return Err("touch statistics lack covered BBO exposure".into());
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authorization_sha256: Option<String>,
    opening_cut_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    opening_through: Option<Watermark>,
    opening_position_atoms: i64,
    /// Absent on left-censored recovery. Preserve cumulative fills and the
    /// pending action together so an amendment is one order across generations.
    #[serde(deserialize_with = "Option::deserialize")]
    opening_portfolio: Option<TerminalPortfolio>,
    opening_mark_receive_ns: Option<u64>,
    opening_wealth_18: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cutoff: Option<TerminalCutoff>,
    cutoff_cash_flows: Option<TerminalCashFlows>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cutoff_request_attempts: Option<u64>,
    /// Durable attempts from the operating end through closing reconciliation.
    #[serde(deserialize_with = "Option::deserialize")]
    disposal_request_attempts: Option<u64>,
    reductions: Option<TerminalReductions>,
    interrupted: bool,
    execution_settled_ns: Option<u64>,
    fees_reconciled_ns: Option<u64>,
    closing_trading_cash_18: Option<i128>,
}

/// Exact booking attribution from the opening record through the disposal cutoff.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalCashFlows {
    opening_trading_cash_18: i128,
    net_fill_atoms: i128,
    gross_trade_cash_18: i128,
    booked_fees_18: i128,
    funding_18: i128,
    other_trading_cash_18: i128,
}

impl TerminalCashFlows {
    fn start(state: &State) -> Option<Self> {
        let (opening_trading_cash_18, _) = state.ledger
            .exact_trading_cash_ratio(state.config.contract.money_decimals).ok()?;
        Some(Self {
            opening_trading_cash_18,
            net_fill_atoms: 0,
            gross_trade_cash_18: 0,
            booked_fees_18: 0,
            funding_18: 0,
            other_trading_cash_18: 0,
        })
    }

    fn advance(
        mut self,
        before: &State,
        after: &State,
        mut observe_trade: impl FnMut(&mm_core::ledger::Trade),
    ) -> Option<Self> {
        let contract = &after.config.contract;
        if &before.config.contract != contract {
            return None;
        }
        let scale = mm_core::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)?;
        let factor = 10i128.pow(u32::from(scale));
        let mut net_fill = 0i128;
        for (prior, trade) in before.ledger.trade_changes(&after.ledger) {
            observe_trade(trade);
            if prior.is_none() {
                let signed = i128::from(trade.quantity).checked_mul(i128::from(trade.side))?;
                net_fill = net_fill.checked_add(signed)?;
                let gross = contract.notional(trade.price, trade.quantity).ok()?
                    .checked_mul(factor)?.checked_mul(i128::from(trade.side))?;
                self.gross_trade_cash_18 = self.gross_trade_cash_18.checked_sub(gross)?;
            }
            if prior.is_none_or(|trade| trade.fee.is_none()) && let Some(fee) = trade.fee {
                let fee = fee.checked_mul(factor)?.checked_add(trade.fee_residual)?;
                self.booked_fees_18 = self.booked_fees_18.checked_add(fee)?;
            }
        }
        if net_fill != i128::from(after.ledger.position) - i128::from(before.ledger.position) {
            return None;
        }
        self.net_fill_atoms = self.net_fill_atoms.checked_add(net_fill)?;
        for id in before.ledger.new_cash_ids(&after.ledger) {
            let (atoms, residual, capital) = after.ledger.recorded_cash(id)?;
            if capital {
                continue;
            }
            let amount = atoms.checked_mul(factor)?.checked_add(residual)?;
            let total = if mm_core::input::is_funding_cash_identity(id) {
                &mut self.funding_18
            } else {
                &mut self.other_trading_cash_18
            };
            *total = total.checked_add(amount)?;
        }
        Some(self)
    }

    fn matches(self, closing_cash_18: i128, position_delta: i128) -> bool {
        self.net_fill_atoms == position_delta
            && self.opening_trading_cash_18.checked_add(self.gross_trade_cash_18)
                .and_then(|cash| cash.checked_sub(self.booked_fees_18))
                .and_then(|cash| cash.checked_add(self.funding_18))
                .and_then(|cash| cash.checked_add(self.other_trading_cash_18)) == Some(closing_cash_18)
    }

    fn marked_inventory_change(
        self, opening_wealth_18: i128, closing_wealth_18: i128, closing_cash_18: i128,
    ) -> Option<i128> {
        let opening_inventory_18 = opening_wealth_18.checked_sub(self.opening_trading_cash_18)?;
        let closing_inventory_18 = closing_wealth_18.checked_sub(closing_cash_18)?;
        closing_inventory_18.checked_sub(opening_inventory_18)
    }
}

/// Real reduce-only attempts within the authorized terminal evaluation window.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalReductions {
    authorization_sha256: String,
    disposal_cutoff_ns: u64,
    pending: BTreeMap<u64, TerminalReductionAttempt>,
    full: u64,
    partial: u64,
    zero: u64,
    rejected: u64,
    interrupted: bool,
    unresolved_at_cutoff: Option<usize>,
    latest_outcome: Option<TerminalReductionOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    late: Option<LateTerminalReductions>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LateTerminalReductions {
    full: u64,
    partial: u64,
    zero: u64,
    rejected: u64,
    latest_outcome: Option<TerminalReductionOutcome>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalReductionAttempt {
    command_id: u64,
    action: mm_core::joint::control::Action,
    through: Watermark,
    attempted_ns: u64,
    rule_version: u64,
    position_atoms: i64,
    requested_atoms: i64,
    pre_attempt_depth: Option<TerminalReductionDepthObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sweep: Option<mm_core::engine::TerminalSweepEvidence>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalReductionDepthObservation {
    through: Watermark,
    depth: Result<mm_core::engine::TerminalDisposalDepth>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TerminalReductionResult {
    Full,
    Partial,
    Zero,
    Rejected,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalReductionOutcome {
    attempt: TerminalReductionAttempt,
    through: Watermark,
    observed_ns: u64,
    result: TerminalReductionResult,
    booked_fill_atoms: i64,
    gross_fill_cash_18: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gross_cash_difference_18: Option<Result<i128>>,
    booked_fill_fees_18: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fee_through: Option<Watermark>,
    remaining_position_atoms: i64,
}

#[derive(Serialize)]
struct TerminalReductionStatus<'a> {
    authorization_sha256: &'a str,
    disposal_cutoff_ns: u64,
    full: u64,
    partial: u64,
    zero: u64,
    rejected: u64,
    interrupted: bool,
    awaiting_outcome: usize,
    unresolved_at_cutoff: Option<usize>,
    latest_outcome: Option<&'a TerminalReductionOutcome>,
    late: Option<&'a LateTerminalReductions>,
}

impl TerminalReductions {
    fn new(state: &State) -> Option<Self> {
        Some(Self {
            authorization_sha256: fingerprint(&state.config.mandate).ok()?,
            disposal_cutoff_ns: state.config.mandate.disposal_cutoff_ns?,
            pending: BTreeMap::new(),
            full: 0, partial: 0, zero: 0, rejected: 0,
            interrupted: false,
            unresolved_at_cutoff: None,
            latest_outcome: None,
            late: None,
        })
    }

    fn status(&self) -> TerminalReductionStatus<'_> {
        TerminalReductionStatus {
            authorization_sha256: &self.authorization_sha256,
            disposal_cutoff_ns: self.disposal_cutoff_ns,
            full: self.full, partial: self.partial, zero: self.zero, rejected: self.rejected,
            interrupted: self.interrupted,
            awaiting_outcome: self.pending.len(),
            unresolved_at_cutoff: self.unresolved_at_cutoff,
            latest_outcome: self.latest_outcome.as_ref(),
            late: self.late.as_ref(),
        }
    }

    fn observe(
        &mut self, sequence: u64, hash: &[u8; 32], before: &State, after: &State, event: &Event,
        previous: Option<(u64, [u8; 32])>,
    ) {
        if self.interrupted {
            return;
        }
        let Some((previous_sequence, previous_hash)) = previous else {
            self.interrupted = true;
            return;
        };
        let watermark = || Watermark { sequence, chain_sha256: mm_core::journal::hex(hash) };
        if after.clock_ns > self.disposal_cutoff_ns {
            self.unresolved_at_cutoff.get_or_insert(self.pending.len());
            self.late.get_or_insert_with(Default::default);
        }
        let after_cutoff = self.unresolved_at_cutoff.is_some();
        // Only commands admitted through the cutoff enter this cohort.
        // Keep consuming committed outcomes for those commands after cutoff.
        if !after_cutoff
            && let Event::Attempt { command_id, now_ns, .. } = event
            && let Some(intent) = after.commands.get(command_id)
            && let mm_core::joint::control::Action::Reduce { lots, .. } = &intent.command.action
            && let Some(order) = after.orders.get(command_id).filter(|order| order.reduce_only)
            && lots.checked_mul(after.config.contract.units().lot) == Some(order.order.total)
        {
            let depth = before.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)
                .ok_or_else(|| "terminal depth maximum market age overflow".to_owned())
                .and_then(|maximum| before.terminal_reduction_depth_at(
                    &intent.command.action, *now_ns, maximum,
                ));
            let (depth, sweep) = match depth {
                Ok((depth, sweep)) => (Ok(depth), sweep),
                Err(reason) => (Err(reason), None),
            };
            self.pending.insert(*command_id, TerminalReductionAttempt {
                command_id: *command_id,
                action: intent.command.action.clone(),
                through: watermark(),
                attempted_ns: *now_ns,
                rule_version: intent.rule_version,
                position_atoms: before.ledger.position,
                requested_atoms: order.order.total,
                pre_attempt_depth: Some(TerminalReductionDepthObservation {
                    through: Watermark {
                        sequence: previous_sequence,
                        chain_sha256: mm_core::journal::hex(&previous_hash),
                    },
                    depth,
                }),
                sweep,
            });
        }
        for outcome in [
            self.latest_outcome.as_mut(),
            self.late.as_mut().and_then(|late| late.latest_outcome.as_mut()),
        ].into_iter().flatten() {
            if outcome.booked_fill_fees_18.is_none()
                && let Some((_, Some(fees))) = Self::booked_cash(after, outcome.attempt.command_id, outcome.booked_fill_atoms)
            {
                outcome.booked_fill_fees_18 = Some(fees);
                outcome.fee_through = Some(watermark());
            }
        }
        loop {
            let resolved = self.pending.iter().find_map(|(&id, attempt)| {
                use mm_core::engine::{CommandStatus, ReceiptOutcome};
                let intent = after.commands.get(&id)?;
                let receipt = intent.receipt.as_ref()?;
                let order = after.orders.get(&id)?;
                if !order.reduce_only || !order.order.terminal || order.order.total != attempt.requested_atoms
                    || after.terminal_report(id).ok()?.is_some_and(|report| {
                        report.order.generation != order.generation || report.total != order.order.total
                            || report.filled != order.order.filled
                    })
                {
                    return None;
                }
                let filled = order.order.filled;
                let result = match (intent.status, receipt.outcome) {
                    (CommandStatus::Rejected, ReceiptOutcome::Rejected) if filled == 0 => TerminalReductionResult::Rejected,
                    (CommandStatus::Confirmed, ReceiptOutcome::Accepted) => {
                        match filled {
                            n if n == attempt.requested_atoms => TerminalReductionResult::Full,
                            0 => TerminalReductionResult::Zero,
                            n if (1..attempt.requested_atoms).contains(&n) => TerminalReductionResult::Partial,
                            _ => return None,
                        }
                    }
                    _ => return None,
                };
                let (gross, fees) = Self::booked_cash(after, id, filled)?;
                Some((id, result, filled, gross, fees))
            });
            let Some((id, result, booked_fill_atoms, gross_fill_cash_18, booked_fill_fees_18)) = resolved else { break };
            let Some(mut attempt) = self.pending.remove(&id) else { break };
            let sweep = attempt.sweep.take();
            let gross_cash_difference_18 = (|| {
                if booked_fill_atoms == 0 {
                    return Ok(0);
                }
                let ledger_cash = gross_fill_cash_18.ok_or("booked gross cash unavailable")?;
                let sweep = sweep.as_ref().ok_or_else(|| {
                    attempt.pre_attempt_depth.as_ref()
                        .and_then(|observation| observation.depth.as_ref().err())
                        .cloned().unwrap_or_else(|| "pre-attempt depth prefix unavailable".to_owned())
                })?;
                let displayed_cash = sweep.displayed_gross_cash_18(booked_fill_atoms)?;
                ledger_cash.checked_sub(displayed_cash)
                    .ok_or_else(|| "terminal gross cash difference overflow".into())
            })();
            let outcome = TerminalReductionOutcome {
                attempt, through: watermark(), observed_ns: after.clock_ns, result, booked_fill_atoms,
                gross_fill_cash_18, gross_cash_difference_18: Some(gross_cash_difference_18),
                booked_fill_fees_18,
                fee_through: booked_fill_fees_18.map(|_| watermark()),
                remaining_position_atoms: after.ledger.position,
            };
            let count = if after_cutoff {
                let late = self.late.get_or_insert_with(Default::default);
                late.latest_outcome = Some(outcome);
                match result {
                    TerminalReductionResult::Full => &mut late.full,
                    TerminalReductionResult::Partial => &mut late.partial,
                    TerminalReductionResult::Zero => &mut late.zero,
                    TerminalReductionResult::Rejected => &mut late.rejected,
                }
            } else {
                self.latest_outcome = Some(outcome);
                match result {
                    TerminalReductionResult::Full => &mut self.full,
                    TerminalReductionResult::Partial => &mut self.partial,
                    TerminalReductionResult::Zero => &mut self.zero,
                    TerminalReductionResult::Rejected => &mut self.rejected,
                }
            };
            *count = count.saturating_add(1);
        }
    }

    fn booked_cash(state: &State, id: u64, expected_atoms: i64) -> Option<(Option<i128>, Option<i128>)> {
        let order = &state.orders.get(&id)?.order;
        let contract = &state.config.contract;
        let scale = mm_core::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)?;
        let factor = 10i128.pow(u32::from(scale));
        let mut gross = Some(0i128);
        let mut fees = Some(0i128);
        let mut quantity = 0i64;
        for (trade_id, atoms) in order.trades_in(0, u64::MAX) {
            let trade = state.ledger.recorded_trade(trade_id)?;
            if trade.quantity != atoms || trade.side != order.side {
                return None;
            }
            quantity = quantity.checked_add(atoms)?;
            gross = gross.and_then(|total| {
                let notional = contract.notional(trade.price, atoms).ok()?.checked_mul(factor)?;
                total.checked_sub(notional.checked_mul(i128::from(trade.side))?)
            });
            fees = fees.and_then(|total| {
                total.checked_add(trade.fee?.checked_mul(factor)?)?.checked_add(trade.fee_residual)
            });
        }
        (quantity == expected_atoms).then_some((gross, fees))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalPortfolio {
    active_orders: BTreeMap<u64, mm_core::engine::ManagedOrder>,
    pending_commands: Vec<mm_core::engine::Intent>,
    unsettled_reports: BTreeMap<u64, mm_core::engine::TerminalReport>,
}

impl TerminalPortfolio {
    fn capture(state: &State) -> Self {
        Self {
            active_orders: state.active_orders().map(|(&id, order)| (id, order.clone())).collect(),
            pending_commands: state.pending_commands().map(|(_, intent)| intent.clone()).collect(),
            unsettled_reports: state.unsettled_terminal_reports()
                .map(|(id, report)| (id, report.clone())).collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
// Keep the payload typed while decoding the full-width ledger integers.
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum TerminalCutoff {
    Censored,
    Observed {
        through: Watermark,
        cut_ns: u64,
        position_atoms: i64,
        position_confirmed: bool,
        missing_fees: usize,
        portfolio: TerminalPortfolio,
        booked_trading_cash_18: Option<i128>,
        mark_receive_ns: Option<u64>,
        marked_trading_wealth_18: Option<i128>,
        marked_change_from_opening_18: Option<i128>,
    },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum TerminalCutoffStatus<'a> {
    Pending,
    Censored,
    Observed {
        through: &'a Watermark,
        cut_ns: u64,
        position_atoms: i64,
        position_confirmed: bool,
        missing_fees: usize,
        active_orders: usize,
        pending_commands: usize,
        unsettled_reports: usize,
        booked_trading_cash_18: Option<i128>,
        mark_receive_ns: Option<u64>,
        marked_trading_wealth_18: Option<i128>,
        marked_change_from_opening_18: Option<i128>,
        cash_flows: Option<&'a TerminalCashFlows>,
        marked_inventory_change_18: Option<i128>,
        execution_settled: Option<bool>,
        request_attempts: Option<u64>,
        settled_cash_change_from_opening_18: Option<i128>,
    },
}

/// Keep the bounded status file independent of the size of the checkpointed portfolio.
#[derive(Serialize)]
struct TerminalDisposalStatus<'a> {
    operating_end_ns: u64,
    authorization_sha256: Option<&'a str>,
    opening_cut_ns: u64,
    opening_through: Option<&'a Watermark>,
    opening_position_atoms: i64,
    opening_active_orders: Option<usize>,
    opening_pending_commands: Option<usize>,
    opening_unsettled_reports: Option<usize>,
    interrupted: bool,
    disposal_request_attempts: Option<u64>,
    reductions: Option<TerminalReductionStatus<'a>>,
    execution_settled_ns: Option<u64>,
    disposal_cutoff_ns: Option<u64>,
    cutoff: Option<TerminalCutoffStatus<'a>>,
    closing_reconciliation: Option<TerminalClosingReconciliation>,
    observed_cut: Option<TerminalDisposalCut>,
}

#[derive(Serialize)]
struct TerminalClosingReconciliation {
    through: Watermark,
    completed_ns: u64,
    reconciliation_sha256: String,
    trading_cash_18: i128,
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
    booked_trading_cash_18: Option<i128>,
    marked_trading_wealth_18: Option<i128>,
    marked_change_from_opening_18: Option<i128>,
    next_reduce_depth: Result<Option<mm_core::engine::TerminalDisposalDepth>>,
    session_settled: bool,
}

impl TerminalDisposalObservation {
    fn authorization_identity(&self) -> Option<&str> {
        self.authorization_sha256.as_deref()
            .or_else(|| self.reductions.as_ref().map(|reductions| reductions.authorization_sha256.as_str()))
    }

    fn matches_authorization(&self, state: &State) -> bool {
        state.config.mandate.expires_ns == Some(self.operating_end_ns)
            && self.authorization_identity().is_some_and(|identity| {
                self.reductions.as_ref().is_none_or(|reductions| {
                    reductions.authorization_sha256 == identity
                        && state.config.mandate.disposal_cutoff_ns == Some(reductions.disposal_cutoff_ns)
                }) && fingerprint(&state.config.mandate).is_ok_and(|current| current == identity)
            })
    }

    fn status(&self, cut: Option<&(u64, [u8; 32], Arc<State>)>) -> TerminalDisposalStatus<'_> {
        let portfolio = self.opening_portfolio.as_ref();
        let disposal_cutoff_ns = cut.and_then(|(_, _, state)| {
            self.matches_authorization(state)
                .then_some(state.config.mandate.disposal_cutoff_ns).flatten()
        }).or_else(|| self.reductions.as_ref().map(|reductions| reductions.disposal_cutoff_ns));
        TerminalDisposalStatus {
            operating_end_ns: self.operating_end_ns,
            authorization_sha256: self.authorization_identity(),
            opening_cut_ns: self.opening_cut_ns,
            opening_through: self.opening_through.as_ref(),
            opening_position_atoms: self.opening_position_atoms,
            opening_active_orders: portfolio.map(|p| p.active_orders.len()),
            opening_pending_commands: portfolio.map(|p| p.pending_commands.len()),
            opening_unsettled_reports: portfolio.map(|p| p.unsettled_reports.len()),
            interrupted: self.interrupted,
            disposal_request_attempts: self.disposal_request_attempts,
            reductions: self.reductions.as_ref().map(TerminalReductions::status),
            execution_settled_ns: self.execution_settled_ns,
            disposal_cutoff_ns,
            cutoff: disposal_cutoff_ns.map(|disposal_cutoff_ns| match &self.cutoff {
                None => TerminalCutoffStatus::Pending,
                Some(TerminalCutoff::Censored) => TerminalCutoffStatus::Censored,
                Some(TerminalCutoff::Observed {
                    through, cut_ns, position_atoms, position_confirmed, missing_fees, portfolio,
                    booked_trading_cash_18, mark_receive_ns, marked_trading_wealth_18,
                    marked_change_from_opening_18,
                }) => {
                    let cash_flows = self.cutoff_cash_flows.as_ref().filter(|flows| {
                        // A quiet interval can leave the last committed frame
                        // before T even though it is valid through the cutoff.
                        disposal_cutoff_ns >= self.operating_end_ns
                            && *cut_ns >= self.opening_cut_ns
                            && *cut_ns <= disposal_cutoff_ns
                            && self.opening_through.as_ref().is_some_and(|opening| through.covers(opening))
                            && booked_trading_cash_18.is_some_and(|cash| flows.matches(
                                cash, i128::from(*position_atoms) - i128::from(self.opening_position_atoms),
                            ))
                    });
                    let marked_inventory_change_18 = (|| {
                        let (_, _, state) = cut?;
                        let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)?;
                        let flows = cash_flows?;
                        let closing_cash = (*booked_trading_cash_18)?;
                        let inventory_change = flows.marked_inventory_change(
                            self.qualified_opening_wealth(maximum_age_ns)?,
                            (*marked_trading_wealth_18)?, closing_cash,
                        )?;
                        let cash_change = closing_cash.checked_sub(flows.opening_trading_cash_18)?;
                        (cash_change.checked_add(inventory_change)? == (*marked_change_from_opening_18)?)
                            .then_some(inventory_change)
                    })();
                    let has_obligations = !portfolio.active_orders.is_empty()
                        || !portfolio.pending_commands.is_empty() || !portfolio.unsettled_reports.is_empty();
                    let execution_settled = if has_obligations {
                        Some(false)
                    } else {
                        position_confirmed.then_some(*position_atoms == 0)
                    };
                    let settled_cash_change_from_opening_18 = (|| {
                        if execution_settled != Some(true) || *missing_fees != 0 {
                            return None;
                        }
                        let (_, _, state) = cut?;
                        let completed_ns = self.fees_reconciled_ns?;
                        let closing = self.committed_closing(state, completed_ns)?;
                        let anchor = closing.wal_anchor.as_ref()?;
                        if completed_ns > disposal_cutoff_ns || anchor.sequence > through.sequence
                            || (anchor.sequence == through.sequence && anchor.chain_sha256 != through.chain_sha256)
                            || Some(closing.trading_cash_18) != *booked_trading_cash_18
                        {
                            return None;
                        }
                        let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)?;
                        closing.trading_cash_18.checked_sub(self.qualified_opening_wealth(maximum_age_ns)?)
                    })();
                    TerminalCutoffStatus::Observed {
                        through,
                        cut_ns: *cut_ns,
                        position_atoms: *position_atoms,
                        position_confirmed: *position_confirmed,
                        missing_fees: *missing_fees,
                        active_orders: portfolio.active_orders.len(),
                        pending_commands: portfolio.pending_commands.len(),
                        unsettled_reports: portfolio.unsettled_reports.len(),
                        booked_trading_cash_18: *booked_trading_cash_18,
                        mark_receive_ns: *mark_receive_ns,
                        marked_trading_wealth_18: *marked_trading_wealth_18,
                        marked_change_from_opening_18: *marked_change_from_opening_18,
                        cash_flows,
                        marked_inventory_change_18,
                        execution_settled,
                        request_attempts: self.cutoff_request_attempts,
                        settled_cash_change_from_opening_18,
                    }
                }
            }),
            closing_reconciliation: cut.and_then(|(sequence, hash, state)| {
                let completed_ns = self.fees_reconciled_ns?;
                let closing = self.committed_closing(state, completed_ns)?;
                let anchor = closing.wal_anchor.as_ref()?;
                if self.closing_trading_cash_18 != Some(closing.trading_cash_18)
                    || *sequence < anchor.sequence
                    || (*sequence == anchor.sequence
                        && mm_core::journal::parse_hex(&anchor.chain_sha256) != Some(*hash))
                {
                    return None;
                }
                Some(TerminalClosingReconciliation {
                    through: Watermark {
                        sequence: anchor.sequence,
                        chain_sha256: anchor.chain_sha256.clone(),
                    },
                    completed_ns,
                    reconciliation_sha256: closing.reconciliation_sha256.clone(),
                    trading_cash_18: closing.trading_cash_18,
                })
            }),
            observed_cut: cut.and_then(|(sequence, hash, state)| {
                if !self.matches_authorization(state)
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
                let decimals = state.config.contract.money_decimals;
                let booked_cash = state.ledger.exact_trading_cash_ratio(decimals).ok().map(|(cash, _)| cash);
                let position_confirmed = Self::position_confirmed_at(state, state.clock_ns);
                let wealth = Self::observed_wealth(state, position_confirmed, mark);
                Some(TerminalDisposalCut {
                    through: Watermark { sequence: *sequence, chain_sha256: mm_core::journal::hex(hash) },
                    evaluated_ns: state.clock_ns,
                    remaining_position_atoms: state.ledger.position,
                    position_confirmed,
                    active_orders: state.active_orders().count(),
                    pending_commands: state.pending_commands().count(),
                    unsettled_reports: state.unsettled_terminal_reports().count(),
                    missing_fees: state.ledger.missing_fees(),
                    mark_receive_ns: mark.map(|mark| mark.receive_ns),
                    booked_trading_cash_18: booked_cash,
                    marked_trading_wealth_18: wealth,
                    marked_change_from_opening_18: wealth.zip(maximum_age_ns)
                        .and_then(|(wealth, maximum)| wealth.checked_sub(self.qualified_opening_wealth(maximum)?)),
                    next_reduce_depth: maximum_age_ns
                        .ok_or_else(|| "terminal depth maximum market age overflow".to_owned())
                        .and_then(|maximum| state.terminal_disposal_depth(maximum)),
                    session_settled: state.session_settled() && position_confirmed,
                })
            }),
        }
    }

    /// Reconciled, capital-neutral cash change from the pre-end marked cut
    /// through flat settlement, in 10^-18 settlement currency. The opening
    /// observation must be recent, including its Mark when inventory is nonzero.
    fn realized_change(&self, state: &State, maximum_age_ns: u64) -> Option<i128> {
        let opening = self.qualified_opening_wealth(maximum_age_ns)?;
        let settled = self.execution_settled_ns?;
        let reconciled = self.fees_reconciled_ns?;
        if settled < self.operating_end_ns || reconciled < settled {
            return None;
        }
        let closing_cash = self.committed_closing(state, reconciled)?.trading_cash_18;
        if self.closing_trading_cash_18 != Some(closing_cash) {
            return None;
        }
        closing_cash.checked_sub(opening)
    }

    fn qualified_opening_wealth(&self, maximum_age_ns: u64) -> Option<i128> {
        let observation_ns = if self.opening_position_atoms == 0 {
            self.opening_cut_ns
        } else {
            self.opening_mark_receive_ns?
        };
        if self.interrupted || self.opening_through.is_none()
            || self.opening_cut_ns >= self.operating_end_ns
            || observation_ns > self.opening_cut_ns
            || self.operating_end_ns.checked_sub(observation_ns)? > maximum_age_ns
        {
            return None;
        }
        self.opening_wealth_18
    }

    fn committed_closing<'a>(
        &self, state: &'a State, completed_ns: u64,
    ) -> Option<&'a mm_core::engine::OperatingOpening> {
        let closing = state.operating_ledger.closing.as_ref()?;
        if !self.matches_authorization(state)
            || closing.completed_ns != completed_ns
            || closing.completed_ns < self.operating_end_ns
            || closing.wal_anchor.is_none()
        {
            return None;
        }
        Some(closing)
    }

    fn observe(
        observation: &mut Option<Self>, sequence: u64, hash: [u8; 32],
        previous: Option<(u64, [u8; 32])>,
        before: &State, after: &State, event: &Event,
    ) {
        let Some(end) = after.config.mandate.expires_ns else {
            return;
        };
        let discontinuity = after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || matches!(event, Event::AuthorityUnavailable { reason, .. }
                if reason == crate::daemon::CLOCK_JUMP);
        if after.clock_ns < end {
            if discontinuity && let Some(record) = observation.as_mut()
                && record.operating_end_ns == end
            {
                if record.fees_reconciled_ns.is_none() {
                    record.interrupted = true;
                }
                if let Some(reductions) = &mut record.reductions {
                    reductions.interrupted = true;
                }
                if after.config.mandate.disposal_cutoff_ns.is_some() && record.cutoff.is_none() {
                    record.cutoff = Some(TerminalCutoff::Censored);
                    record.cutoff_cash_flows = None;
                    record.cutoff_request_attempts = None;
                }
            }
            return;
        }
        if observation.as_ref().is_none_or(|record| record.operating_end_ns != end) {
            let authorization_sha256 = fingerprint(&after.config.mandate).ok();
            // When resuming beyond T, the opening cut is left-censored.
            let opening = (before.clock_ns < end
                && before.config.mandate.expires_ns == Some(end)
                && authorization_sha256.as_ref().is_some_and(|identity| {
                    Arc::ptr_eq(&before.config, &after.config)
                        || fingerprint(&before.config.mandate).is_ok_and(|prior| prior == identity.as_str())
                })
                && previous.is_some_and(|(seq, _)| seq.checked_add(1) == Some(sequence))
                && !discontinuity)
                .then_some(before);
            let cut = opening.unwrap_or(after);
            let mark = opening.and_then(|state| state.official_mark.as_ref())
                .filter(|mark| mark.receive_ns <= cut.clock_ns);
            *observation = Some(Self {
                operating_end_ns: end,
                authorization_sha256,
                opening_cut_ns: cut.clock_ns,
                opening_through: opening.and(previous).map(|(sequence, hash)| Watermark {
                    sequence,
                    chain_sha256: mm_core::journal::hex(&hash),
                }),
                opening_position_atoms: cut.ledger.position,
                opening_portfolio: opening.map(TerminalPortfolio::capture),
                opening_mark_receive_ns: mark.map(|mark| mark.receive_ns),
                opening_wealth_18: opening.and_then(|state| Self::observed_wealth(
                    state, Self::position_confirmed_at(state, end), mark,
                )),
                cutoff: None,
                cutoff_cash_flows: opening.zip(after.config.mandate.disposal_cutoff_ns)
                    .and_then(|(state, _)| TerminalCashFlows::start(state)),
                cutoff_request_attempts: opening.zip(after.config.mandate.disposal_cutoff_ns).map(|_| 0),
                disposal_request_attempts: opening.map(|_| 0),
                reductions: opening.and_then(TerminalReductions::new),
                interrupted: opening.is_none(),
                execution_settled_ns: None,
                fees_reconciled_ns: None,
                closing_trading_cash_18: None,
            });
        }
        let Some(record) = observation.as_mut() else {
            return;
        };
        if !Arc::ptr_eq(&before.config, &after.config) && !record.matches_authorization(after) {
            record.interrupted = true;
            record.disposal_request_attempts = None;
            if let Some(reductions) = &mut record.reductions {
                reductions.interrupted = true;
            }
            if record.cutoff.is_none() {
                record.cutoff = Some(TerminalCutoff::Censored);
                record.cutoff_cash_flows = None;
                record.cutoff_request_attempts = None;
            }
            return;
        }
        let chain_contiguous = previous.is_some_and(|(seq, _)| seq.checked_add(1) == Some(sequence));
        if let Some(reductions) = record.reductions.as_mut() {
            let contiguous = !record.interrupted && !discontinuity && chain_contiguous;
            reductions.observe(sequence, &hash, before, after, event, previous.filter(|_| contiguous));
        }
        if let Some(cutoff_ns) = after.config.mandate.disposal_cutoff_ns
            && record.cutoff.is_none()
        {
            if discontinuity || !chain_contiguous || record.interrupted {
                record.cutoff = Some(TerminalCutoff::Censored);
                record.cutoff_cash_flows = None;
                record.cutoff_request_attempts = None;
            } else if after.clock_ns > cutoff_ns {
                // Wait until the clock passes T_g so all frames at exactly T_g
                // are included. The crossing frame belongs to later observation.
                record.cutoff = Some(match previous {
                    Some((previous_sequence, previous_hash))
                        if previous_sequence.checked_add(1) == Some(sequence)
                            && before.clock_ns <= cutoff_ns
                            && before.config.mandate.expires_ns == Some(end)
                            && before.config.mandate.disposal_cutoff_ns == Some(cutoff_ns) =>
                    {
                        record.capture_cutoff(previous_sequence, previous_hash, before, cutoff_ns)
                    }
                    _ => {
                        record.cutoff_cash_flows = None;
                        record.cutoff_request_attempts = None;
                        TerminalCutoff::Censored
                    }
                });
            } else {
                record.cutoff_cash_flows = record.cutoff_cash_flows
                    .and_then(|flows| flows.advance(before, after, |_| {}));
                if matches!(event, Event::Attempt { .. }) {
                    record.cutoff_request_attempts = record.cutoff_request_attempts
                        .and_then(|count| count.checked_add(1));
                }
            }
        }
        if record.fees_reconciled_ns.is_some() {
            return;
        }
        record.interrupted |= discontinuity || !chain_contiguous;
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
            && let Some(closing) = record.committed_closing(after, snapshot.completed_ns)
            && let Some(anchor) = closing.wal_anchor.as_ref()
            && anchor.sequence == sequence
            && mm_core::journal::parse_hex(&anchor.chain_sha256) == Some(hash)
        {
            record.closing_trading_cash_18 = Some(closing.trading_cash_18);
            record.fees_reconciled_ns = Some(snapshot.completed_ns);
        }
    }

    fn capture_cutoff(&self, sequence: u64, hash: [u8; 32], state: &State, cutoff_ns: u64) -> TerminalCutoff {
        let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000);
        let mark = state.official_mark.as_ref().filter(|mark| {
            cutoff_ns.checked_sub(mark.receive_ns).zip(maximum_age_ns)
                .is_some_and(|(age, maximum)| age <= maximum)
        });
        let position_confirmed = Self::position_confirmed_at(state, cutoff_ns);
        let decimals = state.config.contract.money_decimals;
        let cash = state.ledger.exact_trading_cash_ratio(decimals).ok().map(|(cash, _)| cash);
        let missing_fees = state.ledger.missing_fees();
        let wealth = Self::observed_wealth(state, position_confirmed, mark);
        TerminalCutoff::Observed {
            through: Watermark { sequence, chain_sha256: mm_core::journal::hex(&hash) },
            cut_ns: state.clock_ns,
            position_atoms: state.ledger.position,
            position_confirmed,
            missing_fees,
            portfolio: TerminalPortfolio::capture(state),
            booked_trading_cash_18: cash,
            mark_receive_ns: mark.map(|mark| mark.receive_ns),
            marked_trading_wealth_18: wealth,
            marked_change_from_opening_18: wealth.zip(maximum_age_ns)
                .and_then(|(wealth, maximum)| wealth.checked_sub(self.qualified_opening_wealth(maximum)?)),
        }
    }

    fn position_confirmed_at(state: &State, ns: u64) -> bool {
        state.position_confirmed
            && !state.halted.contains("reconciliation_required")
            && state.health.as_ref().is_some_and(|health| {
                health.observed_ns <= ns
                    && ns < health.valid_until_ns.min(health.private_valid_until_ns)
                    && health.reconciled_position == state.ledger.position
            })
    }

    fn observed_wealth(
        state: &State, position_confirmed: bool, mark: Option<&mm_core::facts::OfficialMark>,
    ) -> Option<i128> {
        if !position_confirmed || state.ledger.missing_fees() != 0 {
            return None;
        }
        let decimals = state.config.contract.money_decimals;
        if state.ledger.position == 0 {
            return state.ledger.exact_trading_cash_ratio(decimals).ok().map(|(cash, _)| cash);
        }
        let mark = mark.filter(|mark| mark.price_atoms > 0)?;
        state.ledger.exact_trading_wealth(mark.price_atoms, decimals).ok()
    }
}

/// Ordered same-clock changes observed in the committed operating WAL.
/// This is path evidence for the observed cuts only.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ZeroTimeObservation {
    from: Watermark,
    through: Watermark,
    clock_ns: u64,
    inventory_atoms: (i64, i64),
    order_or_command_changed: bool,
    executable_obligations_present: bool,
    mark_price_atoms: (Option<i64>, Option<i64>),
    booked_trading_cash_delta_18: Option<i128>,
    booked_funding_delta_18: Option<i128>,
    marked_wealth_delta_18: Option<i128>,
    newly_booked_fills: usize,
    maker_notional_bounds_atoms: Option<(i128, i128)>,
    attempted_order_requests: u64,
    inventory_reference: Option<ZeroTimeInventoryReference>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ZeroTimeInventoryReference {
    snapshot_sha256: String,
    inventory_value_delta: mm_core::control::reward::ValueVector,
    wealth_excluding_funding_plus_inventory_profit_delta: Option<Interval>,
    wealth_plus_inventory_profit_delta: Option<Interval>,
}

impl ZeroTimeObservation {
    fn from_transition(
        previous: Option<(u64, [u8; 32])>, sequence: u64, hash: [u8; 32],
        before: &State, event: &Event, after: &State,
    ) -> Option<Self> {
        let clock_ns = after.clock_ns;
        let end_ns = before.config.mandate.expires_ns?;
        if clock_ns != before.clock_ns || clock_ns >= end_ns || before.operating_opening.is_none()
            || after.config.mandate.expires_ns != Some(end_ns)
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || matches!(event, Event::AuthorityUnavailable { reason, .. } if reason == crate::daemon::CLOCK_JUMP)
        {
            return None;
        }
        let (previous_sequence, previous_hash) = previous?;
        if previous_sequence.checked_add(1) != Some(sequence) {
            return None;
        }
        let mark = (before.official_mark.as_ref().map(|mark| mark.price_atoms),
            after.official_mark.as_ref().map(|mark| mark.price_atoms));
        let inventory = (before.ledger.position, after.ledger.position);
        let order_key = |(&id, order): (&u64, &mm_core::engine::ManagedOrder)| {
            (id, order.generation, order.price, order.order.total, order.order.filled, order.order.pending)
        };
        let order_or_command_changed = !before.active_orders().map(order_key).eq(after.active_orders().map(order_key))
            || !before.pending_commands().map(|(id, intent)| (id, intent.status))
                .eq(after.pending_commands().map(|(id, intent)| (id, intent.status)));
        let executable_obligations_present = [before, after].into_iter().any(|state| {
            state.active_orders().len() != 0 || state.pending_commands().next().is_some()
                || state.unsettled_terminal_reports().next().is_some()
        });
        let cash = |state: &State| state.ledger.exact_trading_cash_ratio(state.config.contract.money_decimals)
            .ok().map(|(cash, _)| cash);
        let booked_cash = cash(before).zip(cash(after)).and_then(|(start, end)| end.checked_sub(start));
        let mut funding_cash_ids = before.ledger.new_cash_ids(&after.ledger).filter(|id| {
            mm_core::input::is_funding_cash_identity(id)
                && after.ledger.recorded_cash(id).is_some_and(|(_, _, capital)| !capital)
        }).peekable();
        let funding_booked = funding_cash_ids.peek().is_some();
        let booked_funding = funding_cash_ids.try_fold(0i128, |total, id| {
            let (atoms, residual, _) = after.ledger.recorded_cash(id)?;
            let scale = mm_core::RESIDUAL_DECIMALS.checked_sub(after.config.contract.money_decimals)?;
            let amount = atoms.checked_mul(10i128.pow(u32::from(scale)))?.checked_add(residual)?;
            total.checked_add(amount)
        });
        let mut fills = 0;
        let mut maker_notional = Some((0i128, 0i128));
        for (_, trade) in before.ledger.trade_changes(&after.ledger).filter(|(prior, _)| prior.is_none()) {
            fills += 1;
            if trade.maker == Some(false) {
                continue;
            }
            maker_notional = maker_notional.and_then(|(lower, upper)| {
                let notional = after.config.contract.notional(trade.price, trade.quantity).ok()?;
                let known_maker = if trade.maker == Some(true) { notional } else { 0 };
                Some((lower.checked_add(known_maker)?, upper.checked_add(notional)?))
            });
        }
        let attempted_requests = matches!(event, Event::Attempt { .. }) as u64;
        if inventory.0 == inventory.1 && mark.0 == mark.1 && booked_cash == Some(0)
            && !funding_booked && fills == 0 && attempted_requests == 0 && !order_or_command_changed
        {
            return None;
        }
        let wealth = |state: &State| -> Option<i128> {
            if !state.position_confirmed || state.ledger.missing_fees() != 0 {
                return None;
            }
            if state.ledger.position == 0 {
                return cash(state);
            }
            let mark = state.official_mark.as_ref()?;
            let maximum = state.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)?;
            if clock_ns.checked_sub(mark.receive_ns)? > maximum {
                return None;
            }
            state.ledger.exact_trading_wealth(mark.price_atoms, state.config.contract.money_decimals).ok()
        };
        let marked_wealth = wealth(before).zip(wealth(after)).and_then(|(start, end)| end.checked_sub(start));
        let reference = (|| {
            let snapshot = before.control.as_ref()?;
            if !Arc::ptr_eq(snapshot, after.control.as_ref()?) || !snapshot.covers(clock_ns) || snapshot.expires_ns != end_ns {
                return None;
            }
            let lot = before.config.contract.units().lot;
            if lot <= 0 || inventory.0 % lot != 0 || inventory.1 % lot != 0 || lot != after.config.contract.units().lot {
                return None;
            }
            let horizon = (end_ns - clock_ns) as f64 / 1e9;
            let delta = snapshot.inventory_values.same_time_difference(inventory.0 / lot, inventory.1 / lot, horizon).ok()?;
            let profit_delta = |wealth: i128| {
                Interval::from_integer(wealth)
                    .div_positive(Interval::from_integer(1_000_000_000_000_000_000)).ok()?
                    .add(delta.profit).ok()
            };
            // The ledger can receive a Funding receipt after its settlement atom.
            let profit_excluding_funding = marked_wealth.zip(booked_funding)
                .and_then(|(wealth, funding)| wealth.checked_sub(funding))
                .and_then(profit_delta);
            let profit_including_funding = marked_wealth.and_then(profit_delta);
            Some(ZeroTimeInventoryReference {
                snapshot_sha256: snapshot.sha256().ok()?,
                inventory_value_delta: delta,
                wealth_excluding_funding_plus_inventory_profit_delta: profit_excluding_funding,
                wealth_plus_inventory_profit_delta: profit_including_funding,
            })
        })();
        Some(Self {
            from: Watermark { sequence: previous_sequence, chain_sha256: mm_core::journal::hex(&previous_hash) },
            through: Watermark { sequence, chain_sha256: mm_core::journal::hex(&hash) },
            clock_ns,
            inventory_atoms: inventory,
            order_or_command_changed,
            executable_obligations_present,
            mark_price_atoms: mark,
            booked_trading_cash_delta_18: booked_cash,
            booked_funding_delta_18: booked_funding,
            marked_wealth_delta_18: marked_wealth,
            newly_booked_fills: fills,
            maker_notional_bounds_atoms: maker_notional,
            attempted_order_requests: attempted_requests,
            inventory_reference: reference,
        })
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
        }
        if let Some(last_mark) = self.last_mark
            && mark.price_atoms != last_mark
        {
            let change = (i128::from(mark.price_atoms) - i128::from(last_mark)) as f64;
            let exposure = before.ledger.position as f64
                * after.config.contract.notional_multiplier()? as f64 / money_scale;
            self.quadratic_variation += (exposure * change).powi(2);
        }
        self.last_clock_ns = Some(now_ns);
        self.last_mark = Some(mark.price_atoms);
        if matches!(event, Event::Attempt { .. }) {
            self.attempted_requests = self.attempted_requests.saturating_add(1);
        }
        let mut counted = std::collections::BTreeSet::new();
        let mut count_maker = |id| -> Result<()> {
            if !counted.insert(id)
                || before.ledger.lookup_trade(id)?.is_some_and(|trade| trade.maker == Some(true))
            {
                return Ok(());
            }
            if let Some(trade) = after.ledger.lookup_trade(id)?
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
}

// ---------------------------------------------------------------- learner state

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum AttemptPublicEvent {
    Trade(mm_core::facts::PublicTrade),
    Touch { bid_improved: Option<bool>, ask_improved: Option<bool> },
    CoincidentTradeAndTouch,
    ReviewDeadline,
    CoverageInterrupted,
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
    /// Quadratic variation on the observed receipt clock, in price atoms squared.
    review_mark_variation_atoms2: Option<u128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_mark_receipts: Option<u64>,
    matched_result: Option<AttemptPublicResult>,
    first_execution: Option<AttemptExecution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    following_executions: Vec<AttemptExecution>,
    intervening_cut: bool,
    origin: AttemptOrigin,
    event_through: Watermark,
    retained_through: Watermark,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_portfolio: Option<AttemptPortfolioCut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_inventory_reference: Option<AttemptInventoryReference>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptInventoryReference {
    snapshot_sha256: String,
    inventory_value_delta: mm_core::control::reward::ValueVector,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptPortfolioCut {
    through: Watermark,
    evaluated_ns: u64,
    position_atoms: i64,
    unsettled_reports: usize,
    active_orders: usize,
    pending_commands: usize,
    orders: Option<Vec<AttemptPortfolioOrder>>,
    pending: Option<Vec<AttemptPortfolioCommand>>,
    target_status: Option<mm_core::engine::CommandStatus>,
    marked_wealth_18: Option<i128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mark: Option<AttemptMark>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accounting_basis: Option<AttemptAccountingBasis>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptMark {
    price_atoms: i64,
    receive_ns: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptAccountingBasis {
    /// Exact settlement units in 10^-18 per price atom per quantity atom.
    multiplier_18: i128,
    price_decimals: u8,
    quantity_decimals: u8,
    lot_atoms: i64,
}

impl AttemptAccountingBasis {
    fn capture(state: &State) -> Option<Self> {
        let contract = &state.config.contract;
        let units = contract.units();
        units.validate().ok()?;
        let scale = mm_core::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)?;
        let multiplier_18 = contract.notional_multiplier().ok()?.checked_mul(10i128.pow(u32::from(scale)))?;
        Some(Self {
            multiplier_18,
            price_decimals: units.price_decimals,
            quantity_decimals: units.quantity_decimals,
            lot_atoms: units.lot,
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptPortfolioOrder {
    id: u64,
    generation: u64,
    side: i64,
    price_atoms: i64,
    filled_atoms: i64,
    remaining_atoms: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptPortfolioCommand {
    id: u64,
    action: mm_core::joint::control::Action,
    status: mm_core::engine::CommandStatus,
    attempted_ns: Option<u64>,
    expires_ns: u64,
}

impl AttemptPortfolioCut {
    fn capture(state: &State, through: Watermark, evaluated_ns: u64, command_id: u64) -> Option<Self> {
        if state.clock_ns > evaluated_ns {
            return None;
        }
        let orders = state.active_orders();
        let active_orders = orders.len();
        // Preserve the coverage count even when older obligations exceed
        // the normal two-slot portfolio retained per sample.
        let orders = (active_orders <= 2).then(|| orders.map(|(&id, order)| AttemptPortfolioOrder {
            id, generation: order.generation, side: order.order.side, price_atoms: order.price,
            filled_atoms: order.order.filled, remaining_atoms: order.order.remaining_bound(),
        }).collect());
        let mut pending = Vec::new();
        let mut pending_commands = 0;
        for (id, intent) in state.pending_commands() {
            pending_commands += 1;
            if pending.len() < 2 {
                pending.push(AttemptPortfolioCommand {
                    id, action: intent.command.action.clone(), status: intent.status,
                    attempted_ns: intent.attempted_ns, expires_ns: intent.expires_ns,
                });
            }
        }
        let accounting_basis = AttemptAccountingBasis::capture(state);
        let mark = (|| {
            let mark = state.official_mark.as_ref()?;
            let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)?;
            if mark.price_atoms <= 0 || evaluated_ns.checked_sub(mark.receive_ns)? > maximum_age_ns {
                return None;
            }
            Some(mark)
        })();
        let marked_wealth_18 = TerminalDisposalObservation::observed_wealth(state, state.position_confirmed, mark);
        let mark = mark.map(|mark| AttemptMark { price_atoms: mark.price_atoms, receive_ns: mark.receive_ns });
        Some(Self {
            through, evaluated_ns, position_atoms: state.ledger.position,
            unsettled_reports: state.unsettled_terminal_reports().count(),
            active_orders, pending_commands, orders,
            pending: (pending.len() == pending_commands).then_some(pending),
            target_status: state.commands.get(&command_id).map(|intent| intent.status),
            marked_wealth_18,
            mark,
            accounting_basis,
        })
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    economic_forecast: Option<AttemptEconomicForecast>,
    #[serde(deserialize_with = "Option::deserialize")]
    market_basis_sha256: Option<String>,
    ticker: mm_core::facts::Ticker,
    #[serde(deserialize_with = "Option::deserialize")]
    mark_atoms: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
    external_touch: Option<Touch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    portfolio: Option<AttemptPortfolioCut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inventory_snapshot_sha256: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptEconomicForecast {
    score: Interval,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inventory_jump_advantage_per_second: Option<Interval>,
    maximum_mark_age_ns: u64,
}

impl AttemptOrigin {
    fn review_inventory_reference(&self, state: &State, endpoint_ns: u64) -> Option<AttemptInventoryReference> {
        let origin = self.portfolio.as_ref()?;
        let snapshot = state.control.as_ref()?;
        let snapshot_sha256 = self.inventory_snapshot_sha256.as_ref()?;
        if !state.position_confirmed || state.clock_ns > endpoint_ns
            || endpoint_ns < snapshot.active_published_at_ns()
            || endpoint_ns > snapshot.active_valid_until_ns()
            || state.config.mandate.expires_ns != Some(snapshot.expires_ns)
            || *snapshot_sha256 != snapshot.sha256().ok()?
        {
            return None;
        }
        let remaining = snapshot.continuation.operating_end_ns.checked_sub(endpoint_ns)?;
        let basis = origin.accounting_basis?;
        let lot = basis.lot_atoms;
        if Some(basis) != AttemptAccountingBasis::capture(state) || lot <= 0
            || origin.position_atoms % lot != 0 || state.ledger.position % lot != 0
        {
            return None;
        }
        let delta = snapshot.inventory_values.same_time_difference(
            origin.position_atoms / lot, state.ledger.position / lot, remaining as f64 / 1e9,
        ).ok()?;
        Some(AttemptInventoryReference {
            snapshot_sha256: snapshot_sha256.clone(), inventory_value_delta: delta,
        })
    }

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
    mark_path: Option<AttemptMarkPath>,
    first_execution: Option<AttemptExecution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    following_executions: Vec<AttemptExecution>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptMarkPath {
    price_atoms: i64,
    receive_ns: u64,
    epoch: u64,
    connection: Option<u32>,
    variation_atoms2: u128,
    /// Counts accepted frames in WAL order, including equal receive times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipts: Option<u64>,
}

impl AttemptMarkPath {
    fn current(state: &State) -> Option<(&mm_core::facts::OfficialMark, &mm_core::input::PublicObservation)> {
        let mark = state.official_mark.as_ref()?;
        let cursor = state.public_sources.get(mm_core::input::PublicStream::Mark.source())?;
        let source = cursor.last.as_ref()?;
        (!cursor.identified_gap() && !source.historical && mark.price_atoms > 0
            && cursor.last_receive_ns == mark.receive_ns
            && source.sampled_receive_ns == Some(mark.receive_ns)).then_some((mark, source))
    }

    fn start(state: &State, attempted_ns: u64, maximum_age_ns: u64) -> Option<Self> {
        let (mark, source) = Self::current(state)?;
        (attempted_ns.checked_sub(mark.receive_ns)? <= maximum_age_ns).then_some(Self {
            price_atoms: mark.price_atoms,
            receive_ns: mark.receive_ns,
            epoch: source.epoch,
            connection: source.connection,
            variation_atoms2: 0,
            receipts: Some(0),
        })
    }

    fn advance(
        &mut self, state: &State, committed_mark: bool, clock_ns: u64, maximum_age_ns: u64,
    ) -> Option<(u128, Option<u64>)> {
        let (mark, source) = Self::current(state)?;
        if source.epoch != self.epoch || source.connection != self.connection {
            return None;
        }
        if committed_mark {
            if mark.receive_ns.checked_sub(self.receive_ns)? > maximum_age_ns {
                return None;
            }
            let change = (i128::from(mark.price_atoms) - i128::from(self.price_atoms)).unsigned_abs();
            self.variation_atoms2 = self.variation_atoms2.checked_add(change.checked_mul(change)?)?;
            if let Some(receipts) = &mut self.receipts {
                *receipts = receipts.checked_add(1)?;
            }
            self.price_atoms = mark.price_atoms;
            self.receive_ns = mark.receive_ns;
        } else if mark.price_atoms != self.price_atoms || mark.receive_ns != self.receive_ns {
            return None;
        }
        (clock_ns.checked_sub(self.receive_ns)? <= maximum_age_ns)
            .then_some((self.variation_atoms2, self.receipts))
    }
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
        if new.generation != old.generation {
            return None;
        }
        let mut trades = Vec::new();
        let mut seen = BTreeSet::new();
        let mut filled = 0i64;
        let mut position = before.ledger.position;
        for fact in &frame.facts {
            let Fact::Fill { order_id, generation, trade } = fact else { continue };
            if before.ledger.lookup_trade(trade.id).ok()?.is_some() { continue; }
            let trade = after.ledger.lookup_trade(trade.id).ok()??;
            if *order_id != key.id || *generation != Some(old.generation)
                || trade.side != old.order.side || trade.quantity <= 0 || trade.maker == Some(false)
                || !new.order.trades_in(trade.id, trade.id).any(|(_, quantity)| quantity == trade.quantity)
            {
                return None;
            }
            if seen.insert(trade.id) {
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
                && after.terminal_report(key.id).ok()?.is_none_or(|report| {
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
            && before.other_orders_unchanged(after, key.id);
        let count = trades.len();
        let mut position = before.ledger.position;
        let mut remaining = new.order.total.checked_sub(old.order.filled)?;
        trades.into_iter().enumerate().map(|(index, trade)| {
            let inventory_before_atoms = position;
            position = position.checked_add(trade.side.checked_mul(trade.quantity)?)?;
            remaining = remaining.checked_sub(trade.quantity)?;
            let mut execution = Self {
                order: mm_core::joint::control::OrderKey { id: key.id, generation: old.generation },
                trade: trade.as_ref().clone(), received_ns: frame.receive_ns,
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
            self.trade = trade.into_owned();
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
    #[serde(default)]
    capacity: AttemptEvidenceCapacity,
}

#[derive(Default, Clone, Copy, Serialize)]
struct AttemptMarkObservations {
    covered: u64,
    uncovered: u64,
    observed_ticks_squared: f64,
    covered_seconds: f64,
    receipt_count_covered_reviews: u64,
    receipt_count_covered_seconds: f64,
    observed_receipts: u128,
}

#[derive(Serialize)]
struct CommandReviewMarkObservations {
    key: CommandEffectKey,
    /// Each index selects an outcome in the published execution cell.
    training: Vec<(usize, AttemptMarkObservations)>,
    scoring: Vec<(usize, AttemptMarkObservations)>,
}

fn local_mark_risk(
    config: &ConfigFile, public: &super::public_learner::PublicLearning,
    state: &State, model: &Model, through: &Watermark, end: u64,
    minimum: u64, observations: &[CommandReviewMarkObservations],
) -> Result<mm_core::control::mark_risk::OfficialMarkRiskEvidence> {
    use mm_core::control::mark_risk::{MarkClock, MarkVariation, OfficialMarkRiskEvidence};
    let (mut rate, law) = super::public_learner::official_mark::local_rate(config, public, state,
        &model.market, through, minimum)?;
    // The Official Mark QR law gives the second-moment rate. Scored private
    // command strata, where present, can only widen it by their observed
    // conditional rates; without them the structural rate stands.
    let Some(proof) = model.execution.qualification.as_ref() else {
        return Ok(OfficialMarkRiskEvidence {
            through: through.clone(), conditional_law_sha256: law,
            future_domain_evidence_sha256: fingerprint(&("local-stationary-qr-rate-v1",
                state.working_transition_cut()?, end))?,
            market_parameters_sha256: model.market.parameters_sha256.clone(),
            tick_atoms: state.config.contract.units().tick, valid_from_ns: state.clock_ns, operating_end_ns: end,
            variation: MarkVariation { clock: MarkClock::Continuous { ticks_squared_per_second: rate },
                uncovered_mass: Interval::point(0.0), uncovered_review_ticks_squared: None },
        });
    };
    if observations.is_empty() || observations.len() != proof.command_effects.len() {
        return Err("no matching scored command Mark strata".into());
    }
    let mut omitted = None::<Interval>;
    let mark_width = Interval::from_integer(i128::from(model.support.maximum_mark_ticks)
        - i128::from(model.support.minimum_mark_ticks) + 1);
    let square_span = mark_width.mul(mark_width)?;
    for (branch, cell) in observations.iter().zip(&proof.command_effects) {
        if branch.key != cell.key { return Err("command Mark stratum mismatch".into()); }
        for (index, probability) in cell.probabilities.iter().chain(cell.settled_fills.iter().map(|fill| &fill.probability)).enumerate() {
            if probability.upper == 0.0 { continue; }
            let moment = |rows: &[(usize, AttemptMarkObservations)]| -> Result<Interval> {
                let (_, sample) = rows.iter().find(|(outcome, _)| *outcome == index)
                    .ok_or("unobserved conditional Mark outcome")?;
                if sample.covered < minimum.max(2) || sample.uncovered != 0 || sample.covered_seconds <= 0.0 {
                    return Err("conditional Mark outcome has insufficient continuous exposure".into());
                }
                Interval::point(sample.observed_ticks_squared).div_positive(Interval::point(sample.covered_seconds))
            };
            let (Ok(train), Ok(scored)) = (moment(&branch.training), moment(&branch.scoring)) else {
                // For unobserved private outcomes the local model assumes that
                // the public receipt count conditional on this event stratum has
                // the same Poisson exposure clock. Keep the entire branch mass.
                let receipts = |samples: &[(usize, AttemptMarkObservations)]| -> Result<(f64, f64, f64)> {
                    let mut count = 0_u128;
                    let mut exposure = 0.0;
                    for (_, obs) in samples {
                        if obs.uncovered != 0 || obs.receipt_count_covered_reviews != obs.covered {
                            return Err("Unknown: censored Official Mark receipt count".into());
                        }
                        count = count.saturating_add(obs.observed_receipts);
                        exposure += obs.receipt_count_covered_seconds;
                    }
                    if exposure <= 0.0 || !exposure.is_finite() { return Err("missing Mark clock exposure".into()); }
                    // Invert the one-sided Poisson lower-tail Chernoff bound.
                    let limit = (20.0_f64).ln();
                    let n = count as f64;
                    Ok((n, exposure, ((n + limit + (limit*limit + 2.0*n*limit).sqrt())/exposure).next_up()))
                };
                let (n1, t1, upper1) = receipts(&branch.training)?;
                let (n2, t2, upper2) = receipts(&branch.scoring)?;
                // Under a common Poisson clock the first count, conditional on the
                // total, is binomial with success probability t1/(t1+t2).
                let n = n1 + n2;
                if n > 0.0 {
                    let expected1 = n * (t1 / (t1 + t2));
                    let expected2 = n * (t2 / (t1 + t2));
                    let term = |count: f64, expected: f64| if count == 0.0 { 0.0 } else { count * (count / expected).ln() };
                    let divergence = term(n1, expected1) + term(n2, expected2);
                    if !divergence.is_finite() || divergence > 40.0_f64.ln() {
                        return Err("Unknown: forward receipt counts reject the shared Mark clock".into());
                    }
                }
                let intensity = upper1.max(upper2);
                let seconds = Interval::from_integer(i128::from(end.checked_sub(state.clock_ns)
                    .ok_or("Mark window elapsed")?)).div_positive(Interval::point(1e9))?;
                let bound = Interval::new(0.0, square_span.mul(seconds)?.scale(intensity)?.upper)?;
                omitted = Some(omitted.map_or(bound, |previous| previous.hull(bound)));
                continue;
            };
            // Retain the observed forward discrepancy in the conditional
            // second-moment rate in addition to the QR prediction uncertainty.
            let gap = train.sub(scored)?;
            let width = gap.lower.abs().max(gap.upper.abs());
            rate = rate.hull(train.hull(scored).add(Interval::new(-width, width)?)?.clamp(0.0, f64::MAX)?);
        }
    }
    Ok(OfficialMarkRiskEvidence {
        through: through.clone(), conditional_law_sha256: law,
        future_domain_evidence_sha256: fingerprint(&("local-stationary-qr-branch-rates-v1",
            &proof.scored_through, state.working_transition_cut()?, observations, end))?,
        market_parameters_sha256: model.market.parameters_sha256.clone(),
        tick_atoms: state.config.contract.units().tick, valid_from_ns: state.clock_ns, operating_end_ns: end,
        variation: MarkVariation { clock: MarkClock::Continuous { ticks_squared_per_second: rate },
            uncovered_mass: Interval::new(0.0, if omitted.is_some() { 1.0 } else { 0.0 })?, uncovered_review_ticks_squared: omitted },
    })
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptEvidenceCapacity {
    evicted_samples: u64,
    dropped_pending_attempts: u64,
    dropped_result_pairs: u64,
    latest_truncated_attempt_ns: Option<u64>,
}

impl AttemptEvidenceCapacity {
    fn truncate(&mut self, attempted_ns: u64) {
        let latest = self.latest_truncated_attempt_ns.get_or_insert(attempted_ns);
        *latest = (*latest).max(attempted_ns);
    }

    fn covers(&self, now_ns: u64, age_ns: u64) -> bool {
        self.latest_truncated_attempt_ns.is_none_or(|attempted_ns| {
            now_ns.checked_sub(attempted_ns).is_some_and(|age| age >= age_ns)
        })
    }
}

#[derive(Clone, Copy)]
struct AttemptEvidenceWindow<'a> {
    now_ns: u64,
    age_ns: u64,
    through_sequence: u64,
    units: &'a mm_core::rules::Units,
    minimum_effect_samples: u64,
}

struct SettledCommandFill {
    lots: i64,
    terminal: bool,
    amended_generation: bool,
    prior_generation_lots: Option<i64>,
}

impl AttemptPublicSample {
    fn review_mark_atoms(&self, maximum_age_ns: u64) -> Option<i64> {
        let mark = self.review_mark.as_ref()?;
        let endpoint_ns = self.attempted_ns.checked_add(self.delay_ns)?;
        let age_ns = endpoint_ns.checked_sub(mark.receive_ns)?;
        if endpoint_ns > self.review_deadline_ns || age_ns > maximum_age_ns {
            return None;
        }
        Some(mark.price_atoms)
    }

    fn review_mark_change_atoms(&self, maximum_age_ns: u64) -> Option<i64> {
        self.review_mark_atoms(maximum_age_ns)?.checked_sub(self.origin.mark_atoms?)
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
        let SettledCommandFill { lots, terminal, amended_generation, prior_generation_lots } =
            self.settled_fill_quantity(key, units)?;
        let origin_mark = self.origin.mark_atoms?;
        if self.origin.external_touch.as_ref()?.mark_ticks != origin_mark.checked_div(units.tick)?
            || !fees.usable_at(self.attempted_ns / 1_000_000)
        {
            return None;
        }
        let scale = 10_i128.checked_pow(u32::from(18_u8.checked_sub(contract.money_decimals)?))?;
        let denominator = mm_core::contracts::FEE_RATE_DENOMINATOR;
        let quantum = 10_i128.checked_pow(u32::from(18_u8.checked_sub(fees.rounding_scale)?))?;
        let max_fee_error = quantum.checked_mul(denominator)? as u128;
        for execution in self.first_execution.iter().chain(&self.following_executions) {
            if execution.net_edge_18.is_none()
                || execution.mark_before_atoms.is_none()
                || execution.mark_before_atoms != execution.mark_after_atoms
                || !fees.usable_at(execution.received_ns / 1_000_000)
            {
                return None;
            }
            let trade = &execution.trade;
            let fee = trade.fee?.checked_mul(scale)?.checked_add(trade.fee_residual)?;
            let notional = contract.notional(trade.price, trade.quantity).ok()?.checked_mul(scale)?;
            let fee_error = fee.checked_mul(denominator)?
                .checked_sub(notional.checked_mul(i128::from(fees.maker_fee_millibp))?)?;
            if fee_error.unsigned_abs() > max_fee_error {
                return None;
            }
        }
        let mark_direction = self.review_mark_change_atoms(maximum_mark_age_ns)?.signum() as i8;
        Some(CommandFillShape { lots, terminal, amended_generation, prior_generation_lots, mark_direction })
    }

    fn settled_fill_quantity(
        &self, key: CommandEffectKey, units: &mm_core::rules::Units,
    ) -> Option<SettledCommandFill> {
        use mm_core::engine::ReceiptOutcome;
        use mm_core::joint::control::Action;
        units.validate().ok()?;
        let fill = self.first_execution.as_ref()?;
        let result = self.matched_result.as_ref()?;
        let (cut_lower, cut_upper) = self.event_delay_bounds_ns?;
        if cut_lower > cut_upper || cut_upper > self.review_deadline_ns.checked_sub(self.attempted_ns)? {
            return None;
        }
        let cutoff = self.attempted_ns.checked_add(cut_lower.min(self.delay_ns))?;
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
            if !execution.isolated_cut || trade.maker != Some(true)
                || execution.through.sequence >= self.event_through.sequence
                || execution.received_ns >= cutoff || !execution.occurred_during(start, end)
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
            previous = Some(execution);
        }
        let terminal = previous?.successor_terminal;
        if !terminal {
            // Another fill may already have occurred and arrive after the
            // cut. The observed prefix proves presence, not final quantity.
            return None;
        }
        Some(SettledCommandFill { lots, terminal, amended_generation, prior_generation_lots })
    }

    /// Realized contribution of the target order's fills to wealth at
    /// the forecast's common review cut, in 10^-18 settlement units.
    fn realized_fill_edge(
        &self, lots: i64, contract: &mm_core::contracts::Contract, maximum_mark_age_ns: u64,
    ) -> Option<CommandFillEdge> {
        if lots == 0 {
            return Some(CommandFillEdge::default());
        }
        let origin = self.origin.mark_atoms?;
        let endpoint = self.review_mark_atoms(maximum_mark_age_ns)?;
        let scale = 10_i128.checked_pow(u32::from(mm_core::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)?))?;
        let multiplier = contract.notional_multiplier().ok()?.checked_mul(scale)?;
        let mut edge = CommandFillEdge::default();
        let mut quantity = 0_i64;
        for execution in self.first_execution.iter().chain(&self.following_executions) {
            let trade = &execution.trade;
            quantity = quantity.checked_add(trade.quantity)?;
            let signed_value_per_atom = i128::from(trade.side)
                .checked_mul(i128::from(trade.quantity))?.checked_mul(multiplier)?;
            edge.spread_18 = edge.spread_18.checked_add(
                (i128::from(origin) - i128::from(trade.price)).checked_mul(signed_value_per_atom)?)?;
            edge.mark_move_18 = edge.mark_move_18.checked_add(
                (i128::from(endpoint) - i128::from(origin)).checked_mul(signed_value_per_atom)?)?;
            edge.fees_18 = edge.fees_18.checked_add(
                trade.fee?.checked_mul(scale)?.checked_add(trade.fee_residual)?)?;
        }
        if quantity != lots.checked_mul(contract.units().lot)? {
            return None;
        }
        edge.net_18 = edge.spread_18.checked_add(edge.mark_move_18)?.checked_sub(edge.fees_18)?;
        Some(edge)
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

    fn zero_fill_category(&self) -> Option<usize> {
        use mm_core::{engine::ReceiptOutcome, joint::control::Action};
        if self.intervening_cut || self.first_execution.is_some() {
            return None;
        }
        let (lower, _) = self.event_delay_bounds_ns?;
        if self.matched_result.as_ref()?.commit_delay_ns >= lower {
            return None;
        }
        // Only a clean terminal receipt closes the fill count at this cut.
        match (&self.origin.action, self.confirmed_ordering()?) {
            (Action::Cancel { .. }, ReceiptOutcome::Accepted) => Some(0),
            (Action::Post { .. }, ReceiptOutcome::Rejected) => Some(1),
            (Action::Amend { .. }, ReceiptOutcome::AmendCancelled) => Some(2),
            _ => None,
        }
    }

    fn positive_fill_proven(&self) -> bool {
        if self.intervening_cut {
            return false;
        }
        let Some((cut_lower, cut_upper)) = self.event_delay_bounds_ns else { return false };
        let Some(duration) = self.review_deadline_ns.checked_sub(self.attempted_ns) else { return false };
        if cut_lower > cut_upper || cut_upper > duration {
            return false;
        }
        let Some(cutoff) = self.attempted_ns.checked_add(cut_lower.min(self.delay_ns)) else { return false };
        self.first_execution.as_ref().is_some_and(|execution| {
            execution.through.sequence < self.event_through.sequence
                && execution.trade.maker == Some(true)
                && execution.occurred_during(self.attempted_ns, cutoff)
        })
    }

    fn effect_without_settled_fill(&self) -> usize {
        if self.intervening_cut || self.first_execution.is_some() {
            return 4;
        }
        if self.matched_result.as_ref().is_none_or(|result| result.through.sequence > self.event_through.sequence) {
            return 3;
        }
        self.zero_fill_category().unwrap_or(4)
    }

    fn effect_index(&self, shape: Option<CommandFillShape>, shapes: &[CommandFillShape]) -> usize {
        match shape {
            Some(shape) => shapes.binary_search(&shape).map_or(4, |index| COMMAND_NON_FILL_OUTCOMES + index),
            None => self.effect_without_settled_fill(),
        }
    }
}

/// Fixed-cut marginal intervals, intersected with the probability simplex.
fn effect_bounds(
    samples: &[(&AttemptPublicSample, Option<CommandFillShape>)],
    operation: CommandOperation,
    cells: usize,
    maximum_fill_lots: i64,
    shapes: &[CommandFillShape],
) -> Result<Vec<Interval>> {
    let n = Interval::from_integer(samples.len() as i128);
    // Include every possible training-selected subset absorbed by unresolved.
    let maximum = Interval::from_integer(i128::from(maximum_fill_lots));
    let one = Interval::point(1.0);
    let fill_shapes = if operation == CommandOperation::Amend {
        maximum.mul(maximum.add(one)?)?
    } else {
        maximum.scale(2.0)?
    };
    let fill_categories = fill_shapes.scale(3.0)?;
    let log_selections = if shapes.is_empty() {
        Interval::point(0.0)
    } else {
        fill_categories.mul(Interval::point(2.0).ln()?)?
    };
    // A result outstanding at the cut and an unresolved result are possible
    // in every stratum. One terminal zero-fill category is operation-specific.
    let log_categories = Interval::point(3.0).add(fill_categories)?.ln()?;
    let larger = log_categories.max(log_selections);
    let smaller = log_categories.min(log_selections);
    let relative = smaller.sub(larger)?.min(Interval::point(0.0)).exp()?;
    let log_comparisons = larger.add(one.add(relative)?.ln()?)?;
    let log_family = Interval::from_integer(cells as i128).scale(4.0 * INVERSE_COVERAGE_MISSES)?.ln()?;
    let margin = log_family.add(log_comparisons)?.div_positive(n.scale(2.0)?)?.sqrt()?.upper;
    let deviations = Interval::new(-margin, margin)?;
    let mut counts = vec![0_u64; COMMAND_NON_FILL_OUTCOMES + shapes.len()];
    for &(sample, shape) in samples {
        counts[sample.effect_index(shape, shapes)] += 1;
    }
    let marginal: Vec<_> = counts.into_iter().enumerate().map(|(index, count)| {
        if (index == 0 && operation != CommandOperation::Cancel)
            || (index == 1 && operation != CommandOperation::Post)
            || (index == 2 && operation != CommandOperation::Amend)
        {
            return Ok(Interval::point(0.0));
        }
        Interval::from_integer(i128::from(count)).div_positive(n)?.add(deviations)?.probability()
    }).collect::<Result<_>>()?;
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
    ) -> Option<(ExecutionQualification, Vec<CommandReviewMarkObservations>)> {
        if !self.capacity.covers(window.now_ns, window.age_ns) {
            return None;
        }
        let market_basis_sha256 = market.basis_sha256().ok()?;
        let mut groups = BTreeMap::<CommandEffectKey, Vec<&AttemptPublicSample>>::new();
        for sample in &self.samples {
            if sample.regime != self.regime
                || sample.review_deadline_ns > window.now_ns
                || sample.retained_through.sequence > window.through_sequence
                || sample.attempted_ns < market.time_origin_ns
                || sample.origin.market_basis_sha256.as_deref() != Some(market_basis_sha256.as_str())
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
        let mut valid_until_ns = 0;
        let mut command_effects = Vec::new();
        let mut mark_observations = Vec::new();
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
            let prediction = effect_bounds(&train, stratum.operation, cells, maximum_fill_lots, &shapes).ok()?;
            let observed = effect_bounds(&score, stratum.operation, cells, maximum_fill_lots, &shapes).ok()?;
            if prediction.iter().zip(observed).any(|(predicted, actual)| {
                predicted.upper < actual.lower || actual.upper < predicted.lower
            }) {
                continue;
            }
            let cell_valid_until_ns = train.iter().chain(&score)
                .map(|(sample, _)| sample.attempted_ns.saturating_add(window.age_ns))
                .min()?.min(expires_ns);
            if cell_valid_until_ns <= window.now_ns {
                continue;
            }
            let mark_by_outcome = |samples: &[(&AttemptPublicSample, Option<CommandFillShape>)]| {
                let mut moments = vec![AttemptMarkObservations::default(); COMMAND_NON_FILL_OUTCOMES + shapes.len()];
                let tick_atoms = window.units.tick as f64;
                for &(sample, shape) in samples {
                    let outcome = &mut moments[sample.effect_index(shape, &shapes)];
                    if let Some(atoms2) = sample.review_mark_variation_atoms2.filter(|_| tick_atoms > 0.0 && (sample.delay_ns > 0 || sample.review_mark_receipts == Some(0))) {
                        outcome.covered += 1;
                        outcome.observed_ticks_squared += atoms2 as f64 / tick_atoms.powi(2);
                        outcome.covered_seconds += sample.delay_ns as f64 / 1e9;
                        if let Some(receipts) = sample.review_mark_receipts {
                            outcome.receipt_count_covered_reviews += 1;
                            outcome.receipt_count_covered_seconds += sample.delay_ns as f64 / 1e9;
                            outcome.observed_receipts += u128::from(receipts);
                        }
                    } else {
                        outcome.uncovered += 1;
                    }
                }
                moments.into_iter().enumerate()
                    .filter(|(_, outcome)| outcome.covered > 0 || outcome.uncovered > 0)
                    .collect()
            };
            mark_observations.push(CommandReviewMarkObservations {
                key: stratum,
                training: mark_by_outcome(&train),
                scoring: mark_by_outcome(&score),
            });
            let settled_fills = shapes.into_iter().zip(prediction[COMMAND_NON_FILL_OUTCOMES..].iter().copied())
                .map(|(shape, probability)| {
                    let fees = fees?;
                    Some(CommandFillOutcome {
                        shape, probability, maker_fee_millibp: fees.maker_fee_millibp,
                        fee_rounding_scale: fees.rounding_scale,
                    })
                }).collect::<Option<Vec<_>>>()?;
            command_effects.push(CommandEffectCell {
                key: stratum,
                valid_until_ns: cell_valid_until_ns,
                probabilities: prediction[..COMMAND_NON_FILL_OUTCOMES].try_into().ok()?,
                settled_fills,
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
            }
            valid_until_ns = valid_until_ns.max(cell_valid_until_ns);
        }
        if command_effects.is_empty() || qualified_at_ns >= valid_until_ns || window.now_ns >= valid_until_ns {
            return None;
        }
        Some((ExecutionQualification {
            qualified_at_ns, valid_until_ns,
            market_basis_sha256,
            trained_through: trained_through?,
            first_scored_attempt: first_scored_attempt?,
            scored_through: scored_through?,
            command_effects,
        }, mark_observations))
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
                AttemptPublicEvent::CoverageInterrupted => continue,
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

    fn observe(
        &mut self, sequence: u64, hash: [u8; 32], previous: Option<(u64, [u8; 32])>,
        before: &State, event: &Event, after: &State,
    ) {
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
        let predecessor = || previous.filter(|(prior, _)| prior.checked_add(1) == Some(sequence))
            .map(|(sequence, hash)| Watermark { sequence, chain_sha256: mm_core::journal::hex(&hash) });
        if discontinuity || gap(after) {
            if discontinuity || !gap(before) {
                self.regime = self.regime.saturating_add(1);
            }
            self.censored = self.censored.saturating_add(self.pending.len() as u64);
            for (command_id, pending) in std::mem::take(&mut self.pending) {
                if pending.origin.command_fill_forecast.is_none() && pending.origin.economic_forecast.is_none() {
                    continue;
                }
                let through = watermark();
                retain_attempt_public_sample(&mut self.samples, &mut self.capacity, AttemptPublicSample {
                    command_id,
                    operation: pending.operation,
                    attempted_ns: pending.attempted_ns,
                    review_deadline_ns: pending.deadline_ns,
                    regime: self.regime,
                    delay_ns: after.clock_ns.min(pending.deadline_ns).saturating_sub(pending.attempted_ns),
                    public_event: AttemptPublicEvent::CoverageInterrupted,
                    event_delay_bounds_ns: None,
                    review_mark: None,
                    review_mark_variation_atoms2: None,
                    review_mark_receipts: None,
                    matched_result: self.results_before_event.remove(&command_id),
                    first_execution: pending.first_execution,
                    following_executions: pending.following_executions,
                    intervening_cut: true,
                    origin: pending.origin,
                    event_through: through.clone(),
                    retained_through: through,
                    review_portfolio: None,
                    review_inventory_reference: None,
                });
            }
            self.results_before_event.clear();
            for (_, (_, _, mut sample)) in std::mem::take(&mut self.awaiting_result) {
                sample.retained_through = watermark();
                retain_attempt_public_sample(&mut self.samples, &mut self.capacity, sample);
            }
            return;
        }
        let maximum_mark_age_ns = after.config.price_band_gate.maximum_mark_age_ms.saturating_mul(1_000_000);
        let samples = &mut self.samples;
        let capacity = &mut self.capacity;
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
            retain_attempt_public_sample(samples, capacity, sample.clone());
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
                capacity.dropped_pending_attempts = capacity.dropped_pending_attempts.saturating_add(1);
                capacity.truncate(*now_ns);
                return;
            }
            let evaluated = (|| {
                let record = before.last_decision.as_ref()?;
                let certificate = intent.decision_certificate.as_ref()?;
                if record.certificate.as_ref() != Some(certificate)
                    || record.plan.commands.as_slice() != std::slice::from_ref(&intent.command)
                {
                    return None;
                }
                record.decision.chosen()
            })();
            let command_fill_forecast = evaluated.and_then(|chosen| chosen.command_fill_forecast);
            let economic_forecast = (|| {
                let chosen = evaluated?;
                let certificate = intent.decision_certificate.as_ref()?;
                let model = before.model.as_ref()?;
                if certificate.identification || certificate.model_sha256 != model.sha256().ok()? {
                    return None;
                }
                Some(AttemptEconomicForecast {
                    score: chosen.score,
                    inventory_jump_advantage_per_second: chosen.inventory_jump_advantage_per_second,
                    maximum_mark_age_ns: model.support.maximum_market_age_ns,
                })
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
                mark_path: predecessor()
                    .and_then(|_| AttemptMarkPath::start(before, *now_ns, maximum_mark_age_ns)),
                origin: AttemptOrigin {
                    through: watermark(),
                    action: intent.command.action.clone(),
                    previous_order,
                    concurrent_orders_sha256,
                    certificate: intent.decision_certificate.clone(),
                    command_fill_forecast,
                    economic_forecast,
                    market_basis_sha256: before.model.as_ref()
                        .and_then(|model| model.market.basis_sha256().ok()),
                    ticker: ticker.clone(),
                    mark_atoms: before.official_mark.as_ref().map(|mark| mark.price_atoms),
                    external_touch,
                    portfolio: predecessor().and_then(|cut| AttemptPortfolioCut::capture(before, cut, *now_ns, *command_id)),
                    inventory_snapshot_sha256: before.control.as_ref()
                        .filter(|snapshot| before.position_confirmed && snapshot.covers(*now_ns)
                            && !snapshot.review_expired(*now_ns)
                            && before.config.mandate.expires_ns == Some(snapshot.expires_ns))
                        .and_then(|snapshot| snapshot.sha256().ok()),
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
        let committed_mark = matches!(event, Event::EvidenceApplied { frame, .. }
            if frame.source == PublicStream::Mark.source()
                && frame.facts.iter().any(|fact| matches!(fact, Fact::OfficialMark(_)))
                && before.public_sources.get(PublicStream::Mark.source()).map(|source| &source.accepted_sha256)
                    != after.public_sources.get(PublicStream::Mark.source()).map(|source| &source.accepted_sha256));
        let contiguous = predecessor().is_some();
        self.pending.retain(|&command_id, pending| {
            let PendingPublicAttempt { operation, attempted_ns: attempted, deadline_ns: deadline, .. } = *pending;
            let mark_path_observation = if contiguous {
                pending.mark_path.as_mut().and_then(|path| {
                    if clock >= deadline {
                        path.advance(before, false, deadline, maximum_mark_age_ns)
                    } else {
                        path.advance(after, committed_mark, clock, maximum_mark_age_ns)
                    }
                })
            } else {
                None
            };
            if mark_path_observation.is_none() {
                pending.mark_path = None;
            }
            let (review_mark_variation_atoms2, review_mark_receipts) = mark_path_observation
                .map_or((None, None), |(variation, receipts)| (Some(variation), receipts));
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
            use mm_core::joint::control::Action;
            let target_fill = match &pending.origin.action {
                Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => {
                    let filled = |state: &State| state.orders.get(&key.id).map_or(0, |order| order.order.filled);
                    filled(before) != filled(after)
                }
                Action::Reduce { .. } => false,
            };
            if !recorded_execution && !observed_amend_switch && (had_execution || had_result || target_fill)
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
                retain_attempt_public_sample(samples, capacity, AttemptPublicSample {
                    command_id,
                    operation,
                    attempted_ns: attempted,
                    review_deadline_ns: deadline,
                    regime,
                    delay_ns,
                    public_event: AttemptPublicEvent::ReviewDeadline,
                    event_delay_bounds_ns: Some((delay_ns, delay_ns)),
                    review_mark,
                    review_mark_variation_atoms2,
                    review_mark_receipts,
                    matched_result: results_before_event.remove(&command_id),
                    first_execution: pending.first_execution.take(),
                    following_executions: std::mem::take(&mut pending.following_executions),
                    intervening_cut: pending.intervening_cut,
                    origin: pending.origin.clone(),
                    event_through: watermark(),
                    retained_through: watermark(),
                    review_portfolio: predecessor().and_then(|cut| AttemptPortfolioCut::capture(before, cut, deadline, command_id)),
                    review_inventory_reference: pending.origin.review_inventory_reference(before, deadline),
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
                review_mark_variation_atoms2,
                review_mark_receipts,
                matched_result: results_before_event.remove(&command_id),
                first_execution: pending.first_execution.take(),
                following_executions: std::mem::take(&mut pending.following_executions),
                intervening_cut: pending.intervening_cut,
                origin: pending.origin.clone(),
                event_through: watermark(),
                retained_through: watermark(),
                review_portfolio: AttemptPortfolioCut::capture(after, watermark(), clock, command_id),
                review_inventory_reference: pending.origin.review_inventory_reference(after, clock),
            };
            if sample.matched_result.is_none()
                && matches!(intent.status, CommandStatus::Attempted | CommandStatus::Unknown)
            {
                if awaiting_result.len() < MAX_FILL_OUTCOMES {
                    awaiting_result.insert(command_id, (attempted, deadline, sample));
                    return false;
                }
                capacity.dropped_result_pairs = capacity.dropped_result_pairs.saturating_add(1);
                capacity.truncate(attempted);
            }
            retain_attempt_public_sample(samples, capacity, sample);
            false
        });
    }
}

fn reference_inputs_changed(before: &State, after: &State) -> bool {
    before.last_public_trade != after.last_public_trade
        || reference_inputs_except_trade_changed(before, after)
}

fn feed_statuses(health: &Option<mm_core::health::SystemHealth>) -> Option<[mm_core::health::FeedStatus; 6]> {
    health.as_ref().map(|h| [h.book.status, h.trade.status, h.reference.status, h.private.status, h.account.status, h.model.status])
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
        // Feed statuses, not their receive times: a public trade refreshes
        // the trade and model feeds and would otherwise end every exposure
        // at the very arrival it is waiting for.
        || feed_statuses(&before.system_health) != feed_statuses(&after.system_health)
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
    if !before.other_orders_unchanged(after, key.id) {
        return false;
    }
    let Some(order) = after.orders.get(&key.id) else { return false; };
    if order.generation != generation
        || order.order.filled != filled
        || receipt.filled != filled
        || order.order.pending != mm_core::orders::Pending::None
        || after.terminal_report(key.id).map_or(true, |report| report.is_some_and(|report| {
            report.order.generation == generation
                && (report.total != order.order.total || report.filled != order.order.filled)
        }))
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

fn retain_attempt_public_sample(
    samples: &mut VecDeque<AttemptPublicSample>,
    capacity: &mut AttemptEvidenceCapacity,
    sample: AttemptPublicSample,
) {
    while samples.len() >= MAX_FILL_OUTCOMES {
        if let Some(evicted) = samples.pop_front() {
            capacity.evicted_samples = capacity.evicted_samples.saturating_add(1);
            capacity.truncate(evicted.attempted_ns);
        }
    }
    samples.push_back(sample);
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishedIdentity {
    model_sha256: String,
    snapshot_sha256: Option<String>,
}

impl From<&Publication> for PublishedIdentity {
    fn from(publication: &Publication) -> Self {
        Self {
            model_sha256: publication.model_sha256.clone(),
            snapshot_sha256: publication.snapshot_sha256.clone(),
        }
    }
}

/// Compare a forecast already committed before settlement to the public
/// settled rate. A late history refresh can label the immediately prior
/// schedule after the stream has advanced to the next one.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FundingForecastCalibration {
    current: Option<CommittedFundingForecast>,
    previous: Option<CommittedFundingForecast>,
    matched: u64,
    skipped_unlabelled: u64,
    latest: Option<FundingForecastPair>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    scored: VecDeque<FundingForecastPair>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommittedFundingForecast {
    through: Watermark,
    forecast: mm_core::facts::FundingForecast,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FundingForecastPair {
    forecast: CommittedFundingForecast,
    actual_through: Watermark,
    actual: mm_core::facts::FundingSettlementObservation,
    actual_less_forecast_rate: Interval,
}

impl FundingForecastCalibration {
    /// Conditional one-settlement prediction. The rank interval assumes
    /// exchangeable forecast errors at the same lead and regular cadence.
    fn prediction(&self, state: &State, minimum: u64) -> Option<mm_core::facts::LocalFundingPrediction> {
        let forecast = state.funding_forecast.as_ref()?;
        let history = state.funding_history.as_ref()?;
        let last = history.latest_regular?;
        if self.latest.as_ref()?.actual != last {
            return None;
        }
        let following_ms = history.following_regular_settlement_ms(forecast.next_funding_ms)?;
        let cadence = following_ms - forecast.next_funding_ms;
        let lead = forecast.next_funding_ms.checked_sub(forecast.event_ms)?;
        let mut errors = Vec::new();
        let mut expected = last.settlement_ms;
        for pair in self.latest.iter().chain(self.scored.iter().rev()) {
            if pair.actual.settlement_ms != expected || expected < history.since_ms
                || expected > history.requested_end_ms { break; }
            expected = match expected.checked_sub(cadence) { Some(previous) => previous, None => break };
            let old = &pair.forecast.forecast;
            let old_lead = old.next_funding_ms.checked_sub(old.event_ms)?;
            if old_lead.checked_ilog2() == lead.checked_ilog2() {
                errors.push(pair.actual_less_forecast_rate.lower.abs().max(pair.actual_less_forecast_rate.upper.abs()));
            }
        }
        // Absolute split-conformal score, 95% marginal prediction interval.
        let rank = ((errors.len() + 1) * 95).div_ceil(100);
        if errors.len() < usize::try_from(minimum).ok()? || rank > errors.len() { return None; }
        errors.sort_by(f64::total_cmp);
        let radius = errors[rank - 1];
        let rate = forecast.rate_interval().ok()?.add(Interval::new(-radius, radius).ok()?).ok()?;
        Some(mm_core::facts::LocalFundingPrediction {
            target_ms: forecast.next_funding_ms,
            following_ms,
            rate, evidence_sha256: fingerprint(&("regular-cadence-lead-band-conformal-95-v1",
                history, forecast, self.latest.as_ref()?, &self.scored, rate)).ok()?,
        })
    }

    fn observe(&mut self, sequence: u64, hash: &[u8; 32], before: &State, after: &State) -> Result<()> {
        let watermark = || Watermark { sequence, chain_sha256: mm_core::journal::hex(hash) };
        if let Some(forecast) = &after.funding_forecast
            && before.funding_forecast.as_ref() != Some(forecast)
            && forecast.event_ms < forecast.next_funding_ms
            && after.model.as_deref().is_some_and(|m| after.current_inventory_funding(m, after.clock_ns).is_ok())
            && after.funding_history.as_ref().and_then(|h| h.latest_regular)
                .is_none_or(|last| last.settlement_ms < forecast.next_funding_ms)
            && self.latest.as_ref().is_none_or(|pair| pair.actual.settlement_ms < forecast.next_funding_ms)
        {
            if self.current.as_ref().is_some_and(|current| {
                current.forecast.next_funding_ms != forecast.next_funding_ms
            }) {
                let prior = self.current.take();
                // A schedule correction can return to the previous target.
                // Replace that target's own old forecast without counting it.
                let evicted = std::mem::replace(&mut self.previous, prior);
                if evicted.is_some_and(|old| old.forecast.next_funding_ms != forecast.next_funding_ms) {
                    self.skipped_unlabelled = self.skipped_unlabelled.saturating_add(1);
                }
            }
            self.current = Some(CommittedFundingForecast { through: watermark(), forecast: forecast.clone() });
        }
        let Some(history) = after.funding_history.as_ref().filter(|history| {
            history.complete && before.funding_history.as_ref() != Some(*history)
        }) else { return Ok(()) };
        let Some(actual) = history.latest_regular.filter(|actual| {
            self.latest.as_ref().is_none_or(|pair| pair.actual.settlement_ms < actual.settlement_ms)
        }) else { return Ok(()) };
        let Some(forecast) = [self.current.as_ref(), self.previous.as_ref()].into_iter().flatten()
            .find(|entry| entry.through.sequence < sequence && entry.forecast.next_funding_ms == actual.settlement_ms)
        else { return Ok(()) };
        let actual_rate = Interval::from_integer(actual.rate_atoms)
            .div_positive(Interval::from_integer(1_000_000_000_000_000_000))?;
        let actual_less_forecast_rate = actual_rate.sub(forecast.forecast.rate_interval()?)?;
        if let Some(previous) = self.latest.take() {
            if self.scored.len() >= 256 { self.scored.pop_front(); }
            self.scored.push_back(previous);
        }
        self.latest = Some(FundingForecastPair {
            forecast: (*forecast).clone(), actual_through: watermark(), actual, actual_less_forecast_rate,
        });
        for entry in [&mut self.current, &mut self.previous] {
            if entry.as_ref().is_some_and(|entry| entry.forecast.next_funding_ms == actual.settlement_ms) {
                *entry = None;
            }
        }
        self.matched = self.matched.saturating_add(1);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinuationRefresh {
    source_sha256: String,
    through: Watermark,
}

impl ContinuationRefresh {
    fn source_identity(snapshot: &ControlSnapshot) -> Result<String> {
        fingerprint(&(
            &snapshot.model_sha256,
            &snapshot.authorization_sha256,
            &snapshot.evidence_through,
            &snapshot.valuation_cut_sha256,
            snapshot.published_at_ns,
            &snapshot.constraints,
        ))
    }

    fn matches_snapshot(&self, snapshot: &ControlSnapshot) -> Result<bool> {
        Ok(Self::source_identity(snapshot)? == self.source_sha256)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LearnerState {
    position: Option<(u64, [u8; 32], Arc<State>)>,
    /// The latest cut with a confirmed position and granted account health.
    /// Every fill, receipt or close clears both until the next recovery
    /// cycle, so the WAL tail is often between them; the continuation is
    /// solved at this cut and the Trader judges its applicability.
    #[serde(skip)]
    account_cut: Option<(u64, [u8; 32], Arc<State>)>,
    /// The model current when `account_cut` was the latest cut: its
    /// evidence is covered by that cut, as the continuation requires.
    #[serde(skip)]
    account_model: Option<(String, Arc<Model>)>,
    #[serde(deserialize_with = "Option::deserialize")]
    requests_ready: Option<[bool; 2]>,
    #[serde(deserialize_with = "Option::deserialize")]
    wal_position: Option<mm_core::journal::ReadPosition>,
    statistics: MarketStatistics,
    execution: ExecutionStatistics,
    #[serde(deserialize_with = "Option::deserialize")]
    continuation_refresh: Option<ContinuationRefresh>,
    pending_markouts: Vec<mm_core::learning::PendingMarkout>,
    #[serde(skip)]
    markout_schedule: Option<mm_core::learning::MarkoutSchedule>,
    fill_learning: fill_learning::FillLearning,
    attempt_public_evidence: AttemptPublicEvidence,
    windows: OperatingWindows,
    inventory_exits: InventoryExitStatistics,
    #[serde(default)]
    exit_value: exit_value::ExitLearning,
    #[serde(default)]
    order_value: order_value::OrderLearning,
    #[serde(default)]
    funding_forecast_calibration: FundingForecastCalibration,
    #[serde(deserialize_with = "Option::deserialize")]
    terminal_disposal: Option<TerminalDisposalObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_zero_time_observation: Option<ZeroTimeObservation>,
    constraints: Option<OperatingConstraints>,
    published: Option<PublishedIdentity>,
    #[serde(deserialize_with = "Option::deserialize")]
    last_refusal: Option<String>,
}

impl LearnerState {
    fn restore(directory: &Path, contract: &str) -> Result<Self> {
        let mut current: Self = evidence_checkpoint::read_state(directory, CHECKPOINT, contract, CHECKPOINT_PREFIX)?
            .unwrap_or_default();
        if let Some(request) = &current.continuation_refresh {
            request.through.validate()?;
            let (sequence, hash, state) = current.position.as_ref()
                .ok_or("continuation refresh lacks a checkpoint WAL cut")?;
            if request.through.sequence > *sequence
                || (request.through.sequence == *sequence && request.through.chain_sha256 != mm_core::journal::hex(hash))
                || !state.control.as_deref().map(|snapshot| request.matches_snapshot(snapshot)).transpose()?.unwrap_or(false)
            {
                return Err("continuation refresh does not bind the checkpoint WAL cut and installed snapshot".into());
            }
        }
        if let Some((_, _, state)) = &mut current.position {
            let readiness = current.requests_ready.ok_or(
                "control learner checkpoint lacks the request budget readiness of its state",
            )?;
            restore_replay_request_readiness(Arc::make_mut(state), readiness);
            if let Some(record) = current.terminal_disposal.as_mut() {
                let matches_authorization = record.matches_authorization(state);
                if !matches_authorization {
                    record.interrupted = true;
                    record.disposal_request_attempts = None;
                    record.cutoff.get_or_insert(TerminalCutoff::Censored);
                }
                if let Some(reductions) = record.reductions.as_mut() {
                    // A checkpoint that stopped at the cutoff cannot date any
                    // outcomes already committed before its saved WAL cut.
                    reductions.interrupted |= record.interrupted
                        || (reductions.unresolved_at_cutoff.is_some() && reductions.late.is_none());
                }
            }
        }
        Ok(current)
    }
    fn save(&mut self, directory: &Path, contract: &str, publication: Option<&Publication>) -> Result<()> {
        self.requests_ready = self.position.as_ref().map(|(_, _, state)| replay_request_readiness(state));
        evidence_checkpoint::publish_state(directory, CHECKPOINT, contract, self)?;
        evidence_checkpoint::remove_stale_artifacts(
            directory,
            CHECKPOINT_PREFIX,
            ".json.gz",
            CHECKPOINT,
        )?;
        evidence_checkpoint::remove_stale_artifacts(
            directory,
            "retention-v",
            ".json",
            RETENTION,
        )?;
        let bookmark = self
            .position
            .as_ref()
            .and_then(|(sequence, hash, _)| Some((*sequence, *hash, self.wal_position?)));
        let floor = self.position.as_ref().and_then(|(_, _, state)| {
            let mandate = &state.config.mandate;
            let age_ns = mandate.identification.as_ref().map(|scope| scope.evidence_window_ns)
                .or_else(|| mandate.operating.as_ref().map(|scope| (scope.evidence_window_seconds * 1e9) as u64));
            let recent = age_ns.and_then(|age_ns| {
                let attempts = &self.attempt_public_evidence;
                let within_window = |at| state.clock_ns.checked_sub(at).is_some_and(|age| age < age_ns);
                let samples = attempts.samples.iter().chain(
                    attempts.awaiting_result.values().map(|(_, _, sample)| sample),
                ).filter(|sample| sample.regime == attempts.regime && within_window(sample.attempted_ns))
                    .map(|sample| sample.origin.through.sequence);
                samples.chain(attempts.pending.values().filter(|pending| within_window(pending.attempted_ns))
                    .map(|pending| pending.origin.through.sequence))
                    .min().into_iter().chain(self.fill_learning.retention_floor(state.clock_ns, age_ns)).min()
            });
            // A retirement or withdrawal can invalidate the installed
            // receipt before this consumer sees the event. Keep the cuts
            // of the publication that Trader can still read.
            recent.into_iter().chain(publication.and_then(|release| release.retention_floor(state))).min()
        });
        acknowledge(directory, contract, bookmark, floor)
    }
    /// Read the committed journal from the last position through `cut`,
    /// feeding every record to the statistics.
    fn advance(
        &mut self,
        config: &ConfigFile,
        cut: &CoreWatermark,
        authorization: Option<&OperatingAuthorization>,
        money_scale: f64,
    ) -> Result<bool> {
        let hash = mm_core::journal::parse_hex(&cut.chain_hash).ok_or("invalid learner WAL hash")?;
        let position = self.position.take();
        let mut previous = position.as_ref().map(|(sequence, hash, _)| (*sequence, *hash));
        let mut wal_position = self.wal_position.take();
        let execution = &mut self.execution;
        let continuation_refresh = &mut self.continuation_refresh;
        let pending_markouts = &mut self.pending_markouts;
        let markout_schedule = &mut self.markout_schedule;
        let maximum_horizon_error_ns = config.public_learning.as_ref()
            .ok_or("execution learning requires a public policy")?.maximum_market_age_ns;
        let statistics = &mut self.statistics;
        let windows = &mut self.windows;
        let attempt_public_evidence = &mut self.attempt_public_evidence;
        let fill_learning = &mut self.fill_learning;
        let inventory_exits = &mut self.inventory_exits;
        let exit_value = &mut self.exit_value;
        let order_value = &mut self.order_value;
        let funding_forecast_calibration = &mut self.funding_forecast_calibration;
        let terminal_disposal = &mut self.terminal_disposal;
        let latest_zero_time_observation = &mut self.latest_zero_time_observation;
        let constraints = &mut self.constraints;
        let mut failure = None;
        let mut memory_continuity_interrupted = false;
        let mut visit = |sequence: u64, hash: [u8; 32], _pos, before: &Arc<State>, event: &Event, after: &Arc<State>| -> Result<()> {
            memory_continuity_interrupted |= matches!(event, Event::Restart | Event::ClockDiscontinuity { .. });
            execution.markout_window.started_ns.get_or_insert(before.clock_ns);
            let records = mm_core::learning::execution_increments(
                before, event, after, pending_markouts, markout_schedule, maximum_horizon_error_ns,
            );
            for record in &records {
                execution.consume(record, after);
            }
            execution.settle_markout_fees(before, after);
            if let Some(request) = continuation_refresh.as_mut() {
                let applies = if let Some(snapshot) = after.control.as_ref()
                    .filter(|value| value.covers_source(after.clock_ns) && !value.review_expired(after.clock_ns))
                {
                    if before.control.as_ref().is_some_and(|prior| Arc::ptr_eq(prior, snapshot))
                        || request.matches_snapshot(snapshot)?
                    {
                        true
                    } else if !snapshot.evidence_through.covers(&request.through)
                        && let Some(prior) = before.control.as_ref()
                        && prior.authorization_sha256 == snapshot.authorization_sha256
                        && prior.market_scope_sha256 == snapshot.market_scope_sha256
                        && prior.continuation.operating_end_ns == snapshot.continuation.operating_end_ns
                        && prior.inventory_values.lots() == snapshot.inventory_values.lots()
                        && request.matches_snapshot(prior)?
                    {
                        // This solve started before the decision that requested a refresh.
                        request.source_sha256 = ContinuationRefresh::source_identity(snapshot)?;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !applies {
                    *continuation_refresh = None;
                }
            }
            if let Event::Decision { record, .. } = event
                && record.decision.requests_learner_refresh()
                && continuation_refresh.is_none()
                && let Some(snapshot) = before.control.as_deref()
            {
                // Replay has already checked the economic Decision's snapshot identity.
                *continuation_refresh = Some(ContinuationRefresh {
                    source_sha256: ContinuationRefresh::source_identity(snapshot)?,
                    through: Watermark { sequence, chain_sha256: mm_core::journal::hex(&hash) },
                });
            }
            attempt_public_evidence.observe(sequence, hash, previous, before, event, after);
            let reconstructed_resting_forecasts = match event {
                Event::Decision { record, .. } if !record.decision.identification => Some(
                    before.reconstruct_resting_order_forecasts(record).map_err(|reason| reason.to_string()),
                ),
                _ => None,
            };
            fill_learning.observe(
                sequence, hash, before, event, after, config.binding.environment,
                reconstructed_resting_forecasts,
            );
            inventory_exits.observe(before, after, event);
            exit_value.observe(before, after, event);
            let origin = match event {
                Event::Attempt { command_id, .. } => attempt_public_evidence.pending.get(command_id)
                    .filter(|attempt| attempt.origin.through.sequence == sequence)
                    .map(|attempt| &attempt.origin),
                _ => None,
            };
            order_value.observe(before, after, event, origin);
            funding_forecast_calibration.observe(sequence, &hash, before, after)?;
            TerminalDisposalObservation::observe(terminal_disposal, sequence, hash, previous, before, after, event);
            if let Some(observation) = ZeroTimeObservation::from_transition(previous, sequence, hash, before, event, after) {
                *latest_zero_time_observation = Some(observation);
            }
            previous = Some((sequence, hash));
            statistics.observe(before, after, event);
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
        if state.position_confirmed && state.health.is_some() {
            self.account_cut = Some((cut.sequence, hash, state.clone()));
        }
        self.position = Some((cut.sequence, hash, state));
        Ok(memory_continuity_interrupted)
    }

}

// ---------------------------------------------------------------- model and snapshot

fn market_law(
    candidate: &super::public_learner::MarketCandidate,
    imbalance_levels: usize,
) -> MarketLaw {
    let qualification = candidate.prospective.as_ref().map(|p| MarketQualification {
        events: p.events,
        exposure_seconds: p.exposure_seconds,
        count_calibration: p.count_calibration.clone(),
        log_likelihood: p.log_likelihood,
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
    state: &State,
    law: &MarketLaw,
    through: &Watermark,
) -> Result<Option<MarketMemoryInitialization>> {
    let lot = state.config.contract.units().lot;
    if lot <= 0 {
        return Err("invalid contract lot for market memory reconstruction".into());
    }
    let mut observed = state.public_trade_bridge.trades.iter()
        .map(|(_, trade)| trade)
        .filter(|trade| trade.receive_ns >= law.time_origin_ns)
        .peekable();
    let Some(first) = observed.peek() else {
        return Ok(None);
    };
    // The retained suffix is exact from its first observed trade. History
    // omitted before that boundary is covered by the residual at formation.
    let last_recovery_ns = Some(first.receive_ns);
    let mut memory = mm_core::joint::hawkes::Memory::empty(
        &law.parameters, law.model_time(first.receive_ns)?,
    )?;
    let mut trades = 0u64;
    let mut last_trade_receive_ns = None;
    for trade in observed {
        if trade.quantity <= 0 || trade.quantity % lot != 0 {
            return Err("retained public trade is outside the lot lattice".into());
        }
        memory.advance(&law.parameters, law.model_time(trade.receive_ns)?)?;
        memory.excite(
            &law.parameters,
            law.channel_for_aggressor(trade.side)?,
            &mm_core::joint::hawkes::Mark { quantity: trade.quantity / lot, offset: 0 },
        )?;
        trades += 1;
        last_trade_receive_ns = Some(trade.receive_ns);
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
    Ok(Some(MarketMemoryInitialization {
        evidence_sha256,
        through: through.clone(),
        formed_ns,
        last_recovery_ns,
        memory_h: memory.h,
        trades,
        last_trade_receive_ns,
    }))
}

#[derive(Serialize)]
struct RenewalResidualObservation {
    computed_at_ns: u64,
    wal_sequence: u64,
    model_sha256: String,
    valuation_cut_sha256: String,
    /// A frozen-cut diagnostic has no whole-horizon publication qualification.
    scope: &'static str,
    weighted_residual_per_second: Option<WeightedRenewalResidual>,
    weighted_live_post_advantage_per_second: Option<WeightedRenewalResidual>,
    result: Result<mm_core::control::inventory::InventoryRenewalResidual>,
}

#[derive(Serialize)]
struct InventoryReplacementObservation {
    original_snapshot_sha256: String,
    replacement_snapshot_sha256: String,
    common_remaining_seconds: f64,
    result: Result<InventoryReplacementScore>,
}

#[derive(Serialize)]
struct InventoryReplacementScore {
    successor_score_change: Interval,
    /// Unnormalized action advantage for a pair of probability kernels.
    advantage_change_upper_before_time_normalization: f64,
}

#[derive(Serialize)]
struct WeightedRenewalResidual {
    profit: Interval,
    running_risk: Interval,
    requests: Interval,
    capital: Interval,
    total: Interval,
}

impl WeightedRenewalResidual {
    fn from_value(
        raw: &mm_core::control::reward::ValueVector, constraints: &OperatingConstraints,
    ) -> Result<Self> {
        Ok(Self {
            profit: raw.profit,
            running_risk: raw.running_risk.scale(-constraints.running_risk)?,
            requests: raw.resources[REQUESTS].scale(-constraints.resources[REQUESTS])?,
            capital: raw.resources[CAPITAL_SECONDS].scale(-constraints.resources[CAPITAL_SECONDS])?,
            total: constraints.score(raw)?,
        })
    }
}

#[derive(Clone, Copy, Default, Serialize)]
struct CommandFillEdge {
    spread_18: i128,
    mark_move_18: i128,
    fees_18: i128,
    net_18: i128,
}

impl CommandFillEdge {
    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            spread_18: self.spread_18.checked_add(other.spread_18)?,
            mark_move_18: self.mark_move_18.checked_add(other.mark_move_18)?,
            fees_18: self.fees_18.checked_add(other.fees_18)?,
            net_18: self.net_18.checked_add(other.net_18)?,
        })
    }
}

#[derive(Serialize)]
struct CommandEconomicObservations {
    forecasts: usize,
    labelled: usize,
    economically_positive: usize,
    totals: Option<CommandFillEdge>,
    mean_predicted_advantage_per_second: f64,
    mean_realized_fill_edge_money: f64,
    #[serde(skip)]
    squared_prediction: f64,
    #[serde(skip)]
    squared_realization: f64,
    #[serde(skip)]
    cross_product: f64,
    predicted_realized_correlation: Option<f64>,
}

impl Default for CommandEconomicObservations {
    fn default() -> Self {
        Self {
            forecasts: 0, labelled: 0, economically_positive: 0,
            totals: Some(CommandFillEdge::default()),
            mean_predicted_advantage_per_second: 0.0, mean_realized_fill_edge_money: 0.0,
            squared_prediction: 0.0, squared_realization: 0.0, cross_product: 0.0,
            predicted_realized_correlation: None,
        }
    }
}

impl CommandEconomicObservations {
    fn observe(&mut self, score: Interval, edge: CommandFillEdge) {
        let prediction = score.midpoint();
        let realization = edge.net_18 as f64 * 1e-18;
        self.labelled += 1;
        self.economically_positive += usize::from(edge.net_18 > 0);
        self.totals = self.totals.and_then(|total| total.checked_add(edge));
        let prediction_delta = prediction - self.mean_predicted_advantage_per_second;
        let realization_delta = realization - self.mean_realized_fill_edge_money;
        self.mean_predicted_advantage_per_second += prediction_delta / self.labelled as f64;
        self.mean_realized_fill_edge_money += realization_delta / self.labelled as f64;
        self.squared_prediction += prediction_delta * (prediction - self.mean_predicted_advantage_per_second);
        self.squared_realization += realization_delta * (realization - self.mean_realized_fill_edge_money);
        self.cross_product += prediction_delta * (realization - self.mean_realized_fill_edge_money);
        let denominator = self.squared_prediction.sqrt() * self.squared_realization.sqrt();
        if denominator.is_finite() && denominator > 0.0 {
            self.predicted_realized_correlation = Some((self.cross_product / denominator).clamp(-1.0, 1.0));
        }
    }
}

#[derive(Default)]
struct CommandMomentCalibration {
    labels: usize,
    observed_sum: f64,
    predicted_sum: Option<Interval>,
}

impl CommandMomentCalibration {
    fn observe(&mut self, predicted: Interval, observed: f64) {
        self.predicted_sum = if self.labels == 0 {
            Some(predicted)
        } else {
            self.predicted_sum.and_then(|prior| prior.add(predicted).ok())
        };
        self.observed_sum += observed;
        self.labels += 1;
    }

    fn summary(&self) -> Option<CommandMomentSummary> {
        let count = self.labels as f64;
        Some(CommandMomentSummary {
            observed_mean: self.observed_sum / count,
            predicted_mean: self.predicted_sum?.div_positive(Interval::point(count)).ok()?,
        })
    }
}

#[derive(Serialize)]
struct CommandMomentSummary {
    observed_mean: f64,
    predicted_mean: Interval,
}

#[derive(Serialize)]
struct CoreHistoryCounts {
    orders: usize,
    active_orders: usize,
    commands: usize,
    unresolved_commands: usize,
    booked_trades: usize,
    booked_cash_events: usize,
    missing_fees: usize,
}

#[derive(Default, Serialize)]
struct CommandFillCalibrationBin {
    forecasts: usize,
    exact_labels: usize,
    positive_labels: usize,
    prediction_sum: f64,
    labelled_prediction_sum: f64,
    /// Empirical binary outcome bounds over retained forecasts, including unlabelled outcomes.
    fill_frequency_bounds: Option<[f64; 2]>,
}

/// Empirical first-fill probability in [start, end), conditional on surviving
/// to start. A censored attempt can still be at risk and can still fill.
#[derive(Default, Serialize)]
struct CommandFirstFillBand {
    definite_at_risk: usize,
    possible_at_risk: usize,
    definite_first_fills: usize,
    possible_first_fills: usize,
    probability_bounds: Option<Interval>,
}

impl CommandFirstFillBand {
    fn observe(&mut self, start: u64, end: u64, first_fill: Option<(u64, u64)>, no_fill_before: u64) {
        let (definite_risk, possible_risk, definite_fill, possible_fill) = match first_fill {
            Some((lower, upper)) => (
                start <= lower,
                start <= upper,
                start <= lower && upper < end,
                start <= upper && lower < end,
            ),
            None => (start <= no_fill_before, true, false, no_fill_before < end),
        };
        self.definite_at_risk += usize::from(definite_risk);
        self.possible_at_risk += usize::from(possible_risk);
        self.definite_first_fills += usize::from(definite_fill);
        self.possible_first_fills += usize::from(possible_fill);
    }

    fn summarize(&mut self) {
        if self.possible_at_risk == 0 {
            return;
        }
        let lower = self.definite_first_fills as f64 / self.possible_at_risk as f64;
        let upper = self.possible_first_fills as f64
            / self.definite_at_risk.max(self.possible_first_fills).max(1) as f64;
        self.probability_bounds = Some(Interval {
            lower: lower.next_down().max(0.0),
            upper: upper.next_up().min(1.0),
        });
    }
}

#[derive(Serialize)]
struct Status<'a> {
    contract: &'a str,
    wal_sequence: Option<u64>,
    execution_fills: u64,
    core_history_counts: Option<CoreHistoryCounts>,
    pending_markouts: usize,
    markout_trades_awaiting_fee: usize,
    markout_fee_capacity_omissions: u64,
    markout_horizons_s: &'a [u64],
    markouts: &'a [MarkoutStatistics],
    bbo_markout_horizons_ms: &'a [u64],
    bbo_markouts: Option<&'a [BboMarkoutStatistics]>,
    execution_latency_samples: usize,
    cancel_confirmation_samples: usize,
    amend_confirmation_samples: usize,
    post_confirmation_quantiles_seconds: Option<Interval>,
    cancel_confirmation_quantiles_seconds: Option<Interval>,
    amend_confirmation_quantiles_seconds: Option<Interval>,
    confirmations_without_acquisition_time: u64,
    command_effect_counts: [[u64; 5]; 3],
    attempt_public_samples: usize,
    attempt_portfolio_pairs: usize,
    attempt_portfolio_inventory_profit_pairs: usize,
    latest_attempt_portfolio_pair: Option<AttemptPortfolioPair<'a>>,
    attempt_first_execution_samples: usize,
    attempt_first_execution_mature: usize,
    attempt_first_execution_clock_qualified: usize,
    attempt_first_execution_settled: usize,
    /// Post, Cancel, Amend from the durable send attempt. Bands reuse the public arrival edges.
    attempt_first_fill_band_ends_ns: &'a [u64],
    attempt_first_fill_bands: [[CommandFirstFillBand; kernel::ARRIVAL_BOUNDARIES_NS.len()]; 3],
    attempt_command_forecasts: usize,
    attempt_command_forecasts_coverage_interrupted: usize,
    /// Any fill, lots, squared lots, and lots times Mark move.
    attempt_command_forecast_label_counts: [usize; 4],
    attempt_command_forecast_exact_label_mse: [Option<f64>; 4],
    attempt_command_forecast_labelled_moments: [Option<CommandMomentSummary>; 4],
    attempt_command_forecast_fill_calibration: [CommandFillCalibrationBin; 10],
    /// Mean Brier score bounds over the retained forecasts, including
    /// unlabelled attempts with a possible binary outcome of either 0 or 1.
    attempt_command_forecast_fill_brier_bounds: Option<[f64; 2]>,
    /// Post, Cancel, Amend. Selected economic actions only.
    selected_command_fill_edge: [CommandEconomicObservations; 3],
    attempt_public_censored: u64,
    attempt_public_capacity: &'a AttemptEvidenceCapacity,
    attempt_public_window_within_capacity: Option<bool>,
    attempt_public_locally_not_sent: u64,
    // Post, Cancel, Amend. Columns: applied before event, rejected,
    // old generation terminated before event, ordering unknown.
    attempt_public_ordering_counts: [[u64; 4]; 3],
    attempt_touch_ordering_counts: [[u64; 4]; 3],
    attempt_coincident_ordering_counts: [[u64; 4]; 3],
    attempt_review_ordering_counts: [[u64; 4]; 3],
    /// Observed attempt-to-review variation using the execution law's cells and outcome order.
    attempt_review_mark_observations: &'a [CommandReviewMarkObservations],
    recent_attempt_public_ordering_counts: Option<[[u64; 4]; 3]>,
    recent_attempt_touch_ordering_counts: Option<[[u64; 4]; 3]>,
    recent_attempt_coincident_ordering_counts: Option<[[u64; 4]; 3]>,
    recent_attempt_review_ordering_counts: Option<[[u64; 4]; 3]>,
    minimum_effect_sample_count_met: Option<[bool; 3]>,
    amendments_terminated: u64,
    unresolved_attempts: u64,
    windows_completed: usize,
    markout_window_started_ns: Option<u64>,
    markout_evicted_fill_through_ns: Option<u64>,
    retained_window_markouts: Option<BTreeMap<String, WindowMarkoutSummary>>,
    latest_completed_window: Option<&'a CompletedWindow>,
    operating_profit_rate_target: Option<f64>,
    retained_first_arrival_coverage: Option<fill_learning::ArrivalCoverage>,
    constraints: Option<&'a OperatingConstraints>,
    consecutive_saturated_violations: std::collections::BTreeMap<&'static str, u32>,
    joint_fill_labels: u64,
    joint_fill_censored: u64,
    interrupted_fill_exposures: u64,
    pending_fill_labels: usize,
    fill_diagnostic_exposures_evicted: u64,
    fill_labels_untracked_at_capacity: u64,
    resting_forecast_reconstruction_omissions: u64,
    /// Scores recomputed over retained native-evidence exposures. Newly settled labels use a separate accumulator.
    fill_forecast_errors: &'a fill_learning::ForecastErrors,
    native_fill_forecast_errors: Option<&'a fill_learning::ForecastErrors>,
    /// Current attribution only. Buy, sell, each with zero and positive queue-ahead groups.
    kept_queue_observations: [[fill_learning::KeptQueueObservations; 2]; 2],
    published_fill_cells: usize,
    funding_history: Option<&'a mm_core::facts::FundingHistory>,
    funding_forecast_pairs: u64,
    funding_forecasts_evicted_before_label: u64,
    latest_funding_forecast_pair: Option<&'a FundingForecastPair>,
    inventory_exits: &'a InventoryExitStatistics,
    exit_evidence: exit_value::ExitEvidenceStatus,
    last_inventory_solve_ns: Option<u64>,
    inventory_renewal_residual: Option<&'a RenewalResidualObservation>,
    inventory_replacement: Option<&'a InventoryReplacementObservation>,
    latest_zero_time_observation: Option<&'a ZeroTimeObservation>,
    terminal_disposal: Option<TerminalDisposalStatus<'a>>,
    terminal_disposal_realized_change_18: Option<i128>,
    published_model: Option<&'a str>,
    published_snapshot: Option<&'a str>,
    last_refusal: Option<&'a str>,
}

#[derive(Serialize)]
struct AttemptPortfolioPair<'a> {
    command_id: u64,
    action: &'a mm_core::joint::control::Action,
    origin: &'a AttemptPortfolioCut,
    review: &'a AttemptPortfolioCut,
    marked_wealth_change_18: Option<i128>,
    hold_inventory_mark_change_18: Option<i128>,
    wealth_change_less_hold_mark_18: Option<i128>,
    inventory_reference: Option<&'a AttemptInventoryReference>,
    command_fill_forecast: Option<mm_core::control::fill::FillMoments>,
    economic_forecast: Option<&'a AttemptEconomicForecast>,
    marked_wealth_less_hold_mark_plus_inventory_profit: Option<Interval>,
}

impl AttemptPublicSample {
    fn portfolio_pair(&self) -> Option<AttemptPortfolioPair<'_>> {
        let origin = self.origin.portfolio.as_ref()?;
        let review = self.review_portfolio.as_ref()?;
        if origin.orders.is_none() || review.orders.is_none() || origin.pending.is_none() || review.pending.is_none()
            || !review.through.covers(&origin.through)
            || origin.evaluated_ns != self.attempted_ns
            || review.evaluated_ns.checked_sub(origin.evaluated_ns) != Some(self.delay_ns)
        {
            return None;
        }
        let basis = origin.accounting_basis.filter(|basis| review.accounting_basis == Some(*basis));
        let marked_wealth_change_18 = basis.and_then(|_| {
            let (start, end) = origin.marked_wealth_18.zip(review.marked_wealth_18)?;
            end.checked_sub(start)
        });
        let hold_inventory_mark_change_18 = (|| {
            let basis = basis?;
            if origin.position_atoms == 0 {
                return Some(0);
            }
            let start = origin.mark.as_ref()?;
            let end = review.mark.as_ref()?;
            if start.receive_ns > end.receive_ns {
                return None;
            }
            let mark_move = i128::from(end.price_atoms) - i128::from(start.price_atoms);
            i128::from(origin.position_atoms).checked_mul(mark_move)?.checked_mul(basis.multiplier_18)
        })();
        let wealth_change_less_hold_mark_18 = marked_wealth_change_18.zip(hold_inventory_mark_change_18)
            .and_then(|(wealth, hold)| wealth.checked_sub(hold));
        let inventory_reference = self.review_inventory_reference.as_ref();
        let marked_wealth_less_hold_mark_plus_inventory_profit = (|| {
            let adjusted_wealth = Interval::from_integer(wealth_change_less_hold_mark_18?)
                .div_positive(Interval::from_integer(1_000_000_000_000_000_000)).ok()?;
            adjusted_wealth.add(inventory_reference?.inventory_value_delta.profit).ok()
        })();
        Some(AttemptPortfolioPair {
            command_id: self.command_id,
            action: &self.origin.action,
            origin,
            review,
            marked_wealth_change_18,
            hold_inventory_mark_change_18,
            wealth_change_less_hold_mark_18,
            inventory_reference,
            command_fill_forecast: self.origin.command_fill_forecast,
            economic_forecast: self.origin.economic_forecast.as_ref(),
            marked_wealth_less_hold_mark_plus_inventory_profit,
        })
    }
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
    super::resource_pressure::start_observer();
    let learner_identity = identity(policy, &config.binding)?;
    let contract_sha256 = fingerprint(&config.binding.contract)?;
    let authorization_sha256 = fingerprint(&config.core.mandate)?;
    let mut current = LearnerState::restore(directory, &learner_identity)?;
    authenticate_consumer_checkpoint(config, current.position.as_ref(), current.wal_position)?;
    if current.position.is_some() {
        evidence_checkpoint::remove_stale_artifacts(
            directory,
            CHECKPOINT_PREFIX,
            ".json.gz",
            CHECKPOINT,
        )?;
        evidence_checkpoint::remove_stale_artifacts(
            directory,
            "retention-v",
            ".json",
            RETENTION,
        )?;
    }
    let units = *config.binding.contract.units();
    let money_scale = 10_f64.powi(i32::from(config.binding.contract.money_decimals));
    let progress = |learner: &LearnerState| {
        let sequence = learner.position.as_ref().map_or(0, |(sequence, _, _)| *sequence);
        (sequence, learner.wal_position)
    };
    let mut saved_progress = progress(&current);
    let mut previous_progress = saved_progress;
    let checkpoint_records = crate::daemon::CheckpointConfig::default().every_records;
    let checkpoint_bytes = match crate::daemon::CheckpointConfig::default().every_bytes {
        0 => config.core_wal_reserves().0.max(config.maximum_record_bytes as u64),
        bytes => bytes,
    };
    let adapter_binding = config.binding.adapter_fingerprint()?;
    // Trader can still consume the atomic release even if the Learner
    // stopped before saving the checkpoint that names it.
    let publication_path = directory.join(PUBLICATION_FILE);
    remove_obsolete_publication(&publication_path)?;
    let mut last_publication = read_publication(&publication_path)?.map(Arc::new);
    if last_publication.as_ref().is_some_and(|release| release.adapter_binding != adapter_binding) {
        return Err("control release belongs to another deployment or environment".into());
    }
    // A stop between checkpoint fsync and acknowledgement can leave the
    // identities equal while the acknowledgement still needs to advance.
    let mut publication_pending = last_publication.is_some() || current.published.is_some();
    let checkpointed_release = last_publication.as_ref().is_some_and(|release| {
        current.published.as_ref().is_some_and(|identity| {
            identity.model_sha256 == release.model_sha256
                && identity.snapshot_sha256 == release.snapshot_sha256
        }) && current.position.as_ref().is_some_and(|(sequence, hash, _)| {
            release.model.evidence_covered_by(&Watermark {
                sequence: *sequence, chain_sha256: mm_core::journal::hex(hash),
            })
        })
    });
    if !checkpointed_release {
        current.published = None;
    }
    let mut pending_recovery_checked = false;
    let mut model: Option<(Model, String)> = None;
    // State sequence at which this worker formed the pending cold-start memory.
    let mut pending_memory_cut = None;
    let mut execution_evaluated_cut = None;
    let mut command_review_mark_observations = Vec::new();
    let mut renewal_residual: Option<RenewalResidualObservation> = None;
    let mut inventory_replacement: Option<InventoryReplacementObservation> = None;
    let mut last_inventory_solve_ns = None;
    loop {
        let authorization = config.core.mandate.operating.as_ref();
        let cut = CoreWatermark::read(config)?;
        if let Some(cut) = &cut {
            if let Some((sequence, hash, _)) = &current.position
                && (*sequence > cut.sequence
                    || (*sequence == cut.sequence && mm_core::journal::hex(hash) != cut.chain_hash))
            {
                return Err("control Learner checkpoint disagrees with the committed Core cut".into());
            }
            if current.position.as_ref().is_none_or(|p| p.0 < cut.sequence) {
                // A failed visit must never publish or checkpoint partial statistics.
                if current.advance(config, cut, authorization, money_scale)? {
                    pending_memory_cut = None;
                    if current.position.as_ref().is_some_and(|(_, _, state)| state.model.is_none()) {
                        model = None;
                    }
                }
            }
        }
        let replay_state = current.position.as_ref().map(|(_, _, state)| state.as_ref());
        let replacement = replay_state.and_then(|state| state.replacement_market.as_ref());
        let matches_replacement = |market: &MarketLaw| {
            replacement.is_none_or(|expected| expected.covers(market).unwrap_or(false))
        };
        if model.as_ref().is_some_and(|(model, _)| !matches_replacement(&model.market)) {
            model = None;
            pending_memory_cut = None;
            execution_evaluated_cut = None;
        }
        let expires_ns = config.core.mandate.expires_ns;
        if model.is_none()
            && let Some(state) = replay_state
            && state.model_cuts_verified()
            && let Some(installed) = state.model.as_deref()
            && installed.contract_sha256 == contract_sha256
            && Some(installed.expires_ns) == expires_ns
            && state.clock_ns < installed.expires_ns
            && installed.support == public.support
            && last_publication.as_ref().is_none_or(|release| installed.covers_model_evidence(&release.model))
        {
            model = Some((installed.clone(), installed.sha256()?));
        }
        if model.is_none()
            && !pending_recovery_checked
            && let Some((release, pending)) = last_publication.as_deref().map(|release| (release, &release.model))
            && let Some((sequence, hash, state)) = current.position.as_ref()
            && pending.built_through.sequence <= *sequence
            && state.model_fault.is_none()
            && pending.contract_sha256 == contract_sha256
            && Some(pending.expires_ns) == expires_ns
            && state.clock_ns < pending.expires_ns
            && pending.support == public.support
            && match state.model.as_deref() {
                Some(installed) => state.model_cuts_verified()
                    && state.model_unavailable.is_none()
                    && state.market.as_ref().is_some_and(|market| market.degraded.is_none())
                    && pending.market.shares_memory_basis(&installed.market)
                    && pending.covers_model_evidence(installed),
                None => replacement.is_some() && matches_replacement(&pending.market),
            }
        {
            if checkpointed_release {
                model = Some((pending.clone(), release.model_sha256.clone()));
                pending_recovery_checked = true;
            } else if let Ok(_retention) = try_read_retention(directory) {
                pending_recovery_checked = true;
                match mm_core::engine::verify_pending_model_cuts(
                    &config.core_wal, config.maximum_record_bytes, state, (*sequence, *hash), pending,
                ) {
                    Ok(()) => {
                        current.published = Some(PublishedIdentity::from(release));
                        publication_pending = true;
                        model = Some((pending.clone(), release.model_sha256.clone()));
                    }
                    Err(reason) => current.last_refusal = Some(format!("pending model recovery: {reason}")),
                }
            }
        }
        let public_release = cut.as_ref().and_then(|cut| {
            super::public_learner::Committed::read(config, public, replay_state, cut).ok()
        });
        let candidate = public_release.as_ref().and_then(|release| release.incumbent()).filter(|candidate| {
            if replacement.is_some() && !matches_replacement(&market_law(candidate, public.imbalance_levels)) {
                return false;
            }
            let incumbent = model.as_ref().map(|(model, _)| model)
                .or_else(|| last_publication.as_ref().map(|release| &release.model)
                    .filter(|model| matches_replacement(&model.market)));
            incumbent.is_none_or(|model| {
                let trained = &model.market.trained_through;
                candidate.trained_through.sequence > trained.sequence
                    || (candidate.trained_through.sequence == trained.sequence
                        && candidate.trained_through.chain_hash == trained.chain_sha256)
            })
        });
        let mut revised_market = None;
        let cold_start_needs_memory = |market: &MarketLaw, sequence: u64, state: &State| {
            let memory_watermark = market.memory_initialization_bound.as_ref().map(|bound| {
                market.memory_initialization.as_ref().map_or(&bound.through, |initialization| &initialization.through)
            });
            !(pending_memory_cut.is_some_and(|cut| state.public_trade_bridge.covers(cut))
                && memory_watermark.is_some_and(|through| sequence.checked_sub(through.sequence)
                    .is_some_and(|lag| lag < mm_core::engine::Engine::APPENDED_CUTS as u64)))
        };
        let initialize_market = |market: &mut MarketLaw, state: &State, through: &Watermark| -> Result<()> {
            market.memory_initialization = reconstruct_market_memory(state, market, through)?;
            market.memory_initialization_bound = Some(stationary_memory_bound(
                market, through, public.statistical_confidence, state.clock_ns.max(market.time_origin_ns),
            )?);
            Ok(())
        };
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
                            cold_start_needs_memory(&m.market, *sequence, state)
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
                        initialize_market(&mut market, state, &through)?;
                        None
                    };
                    if let Some(formed_ns) = residual_from_ns {
                        market.memory_initialization_bound = Some(stationary_memory_bound(
                            &market,
                            &through,
                            public.statistical_confidence,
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
        } else if let Some((pending, _)) = &model
            && let Some((sequence, hash, state)) = current.position.as_ref()
            && state.model.is_none()
            && state.model_fault.is_none()
            && state.clock_ns < pending.expires_ns
            && (pending.market.memory_initialization_bound.is_none() || pending_memory_cut.is_some()
                || replacement.is_some())
            && cold_start_needs_memory(&pending.market, *sequence, state)
        {
            let through = Watermark { sequence: *sequence, chain_sha256: mm_core::journal::hex(hash) };
            let mut market = pending.market.clone();
            match initialize_market(&mut market, state, &through) {
                Ok(()) => revised_market = Some(market),
                Err(reason) => current.last_refusal = Some(format!("model: {reason}")),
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
            let (qualification, mark_observations) = window.and_then(|window| {
                current.attempt_public_evidence.qualify(
                    window, market, &public.support, expires_ns, &state.config.contract,
                )
            }).map_or_else(|| (None, Vec::new()), |(qualification, observations)| (Some(qualification), observations));
            let fill_window = config.core.mandate.identification.as_ref()
                .map(|scope| (scope.evidence_window_ns, scope.minimum_fills))
                .or_else(|| authorization.map(|scope| {
                    ((scope.evidence_window_seconds * 1e9) as u64, scope.minimum_window_fills)
                }));
            let market_basis_sha256 = market.basis_sha256()?;
            let fill_cells = fill_window.map_or_else(Vec::new, |(age_ns, minimum_fills)| {
                current.fill_learning.qualify(
                    state.clock_ns, age_ns, minimum_fills, &public.support,
                    &market_basis_sha256, expires_ns,
                )
            });
            match current.execution.law(&current.statistics, through.clone(), qualification, fill_cells) {
                Ok(execution) => {
                    let unchanged = revised_market.is_none() && previous_model.is_some_and(|previous| {
                        execution.same_execution_parameters(&previous.execution)
                    });
                    if unchanged {
                        execution_evaluated_cut = Some((*seq, *hash));
                        command_review_mark_observations = mark_observations;
                    } else {
                        let rebuilt = Model::new(contract_sha256.clone(), market.clone(), execution, public.support.clone(), expires_ns, through);
                        match rebuilt.validate() {
                            Ok(()) => {
                                let sha = rebuilt.sha256()?;
                                if revised_market.is_some() {
                                    pending_memory_cut = state.model.is_none().then_some(state.sequence);
                                }
                                model = Some((rebuilt, sha));
                                execution_evaluated_cut = Some((*seq, *hash));
                                command_review_mark_observations = mark_observations;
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
            let published_snapshot = previous.and_then(|publication| publication.snapshot.as_ref());
            // A model-only release can leave Trader on its verified bundle.
            // Keep that inventory solve available after publication and restart.
            let last_snapshot = current.position.as_ref().and_then(|(_, _, state)| {
                if let Some(snapshot) = published_snapshot
                    && state.check_control_publication_order(snapshot, state.clock_ns).is_ok()
                {
                    return Some(snapshot);
                }
                if !state.model_cuts_verified() || !state.control_cuts_verified() {
                    return None;
                }
                state.applicable_installed_control(state.clock_ns).ok()
            });
            let mut snapshot = last_snapshot.cloned();
            // Boundary construction precedes policy publication and uses the
            // current authoritative account and market cut independently.
            let solve_started = std::time::Instant::now();
            let latest_confirmed = current.position.as_ref()
                .is_some_and(|(_, _, state)| state.position_confirmed && state.health.is_some());
            if latest_confirmed && current.account_model.as_ref().is_none_or(|(held, _)| held != sha) {
                current.account_model = Some((sha.clone(), Arc::new(m.clone())));
            }
            // The continuation, its model and the publication all stand at
            // one cut: the latest when it is confirmed, else the account cut.
            let (solve_cut, held_model) = match (&current.account_cut, &current.account_model) {
                (Some(cut), Some((held_sha, held))) if !latest_confirmed =>
                    (Some(cut.clone()), Some((held_sha.clone(), Arc::clone(held)))),
                _ => (current.position.clone(), None),
            };
            let (m, sha): (&Model, &String) = match &held_model {
                Some((held_sha, held)) => (held.as_ref(), held_sha),
                None => (m, sha),
            };
            let continuation = authorization.zip(solve_cut.as_ref()).map(|(authorization, (seq, hash, state))| super::resource_pressure::with_solver_memory(|| {
                let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                let funding_prediction = current.funding_forecast_calibration.prediction(state, authorization.minimum_window_fills);
                let funding = state.funding_horizon_from_facts(m, &through, funding_prediction.as_ref());
                let terminal = funding.as_ref().map_err(Clone::clone).and_then(|scope|
                    current.exit_value.rows(state, m, &through, scope, authorization));
                let orders = terminal.as_ref().map_err(Clone::clone).and_then(|(_, rows)|
                    current.order_value.evidence(state, m, &through, &current.attempt_public_evidence, funding.as_ref().map_err(Clone::clone)?, rows, authorization));
                let inputs = mm_core::control::snapshot::ContinuationInputs {
                    official_mark: funding.as_ref().map_err(Clone::clone).and_then(|scope|
                        local_mark_risk(config, public, state, m, &through, scope.operating_end_ns, authorization.minimum_window_fills,
                            &command_review_mark_observations)),
                    terminal: terminal.as_ref().map(|(scope, rows)| (scope.clone(), rows.as_slice())).map_err(Clone::clone),
                    orders,
                    funding,
                    solver: mm_core::control::snapshot::ContinuationSolverSettings::for_review(
                        authorization, state.config.contract.money_decimals, usize::try_from(MAX_PUBLICATION_BYTES)
                            .map_err(|_| "control publication exceeds address space")?,
                    )?,
                };
                state.local_continuation_from_facts(
                    m, state.clock_ns, &through, inputs, solve_started, super::resource_pressure::check_solver_memory,
                ).map(Arc::new)
            })).transpose();
            let continuation = match continuation {
                Ok(Some(fresh)) => {
                    // Fresh construction proves the natural funded lattice is
                    // still exactly flat. Reuse the prior component only while
                    // its own parameters, mandate, horizon and time apply.
                    let reusable = last_snapshot.filter(|previous| {
                        let prior = &previous.continuation;
                        matches!(&fresh.approximation, mm_core::control::snapshot::ContinuationApproximation::ExactSettledFlat)
                            && previous.authorization_sha256 == authorization_sha256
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
            let operating = authorization.zip(solve_cut.as_ref())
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
                    let evidence_until_ns = m.expires_ns
                        .min(continuation.valid_until_ns)
                        .min(continuation.operating_end_ns);
                    let refresh_ns = ((authorization.review_seconds * 1e9).ceil() as u64).max(1);
                    let valid_until_ns = evidence_until_ns.min(now_ns.saturating_add(refresh_ns.saturating_mul(2)));
                    let incumbent_usable = last_snapshot.is_some_and(|previous| {
                        previous.active_model_sha256() == sha.as_str()
                            && previous.authorization_sha256 == authorization_sha256
                            && previous.constraints == constraints
                            && previous.active_continuation().matches_solve_inputs(continuation)
                            && previous.covers(now_ns)
                            && !previous.review_expired(now_ns)
                            && previous.active_valid_until_ns() <= evidence_until_ns
                            && state.check_inventory_funding(m, previous, now_ns).is_ok()
                    });
                    let refresh = !incumbent_usable || last_snapshot.is_some_and(|previous| {
                        previous.transport.is_some()
                            || current.continuation_refresh.as_ref()
                                .is_some_and(|request| !previous.evidence_through.covers(&request.through))
                            || now_ns >= previous.published_at_ns.saturating_add(refresh_ns)
                    });
                    if !incumbent_usable {
                        snapshot = None;
                    }
                    let transport_source = last_snapshot.filter(|previous| {
                        (refresh || previous.active_model_sha256() != sha.as_str())
                            && previous.authorization_sha256 == authorization_sha256
                            && previous.constraints == constraints
                            && previous.covers_source(now_ns)
                            && !previous.review_expired(now_ns)
                    });
                    let reuse_reference = |previous: &ControlSnapshot, estimate_change: bool| -> Result<Option<ControlSnapshot>> {
                        if state.inventory_lattice(
                            now_ns, m.support.maximum_inventory_lots, continuation.maximum_gross_lots,
                        ).and_then(|lattice| previous.inventory_values.require_lattice_coverage(&lattice)).is_err()
                        {
                            return Ok(None);
                        }
                        let same_active_model = previous.active_model_sha256() == sha.as_str();
                        let newer_evidence = evidence_through.sequence > previous.active_evidence_through().sequence;
                        let reused = if same_active_model && !newer_evidence {
                            if previous.transport.is_none() || !previous.covers(now_ns) {
                                return Ok(None);
                            }
                            previous.clone()
                        } else {
                            let valuation_cut = state.working_transition_cut()?;
                            let Ok(mut transported) = previous.try_transport(
                                m, sha, &evidence_through, valuation_cut, Arc::clone(continuation),
                            ) else {
                                return Ok(None);
                            };
                            let bound_required = transported.transport_requires_frozen_bound();
                            if (bound_required || estimate_change)
                                && let Some(_slot) = super::try_background_work(&config.core_wal)?
                                && let Ok(mm_core::engine::InventoryReferenceResult::FrozenPerturbation(change)) =
                                    super::resource_pressure::with_solver_memory(|| state.solve_inventory_reference(
                                        now_ns, m, continuation, &evidence_through, &constraints, authorization.review_seconds,
                                        valid_until_ns.min(previous.valid_until_ns), solve_started,
                                        super::resource_pressure::check_solver_memory, &mut None, Some(previous),
                                    ))
                                && let Some(transport) = &mut transported.transport
                            {
                                transport.frozen_score_change = Some(change);
                            }
                            if bound_required && transported.transport.as_ref().is_none_or(|value| value.frozen_score_change.is_none()) {
                                return Ok(None);
                            }
                            transported
                        };
                        if state.check_control_publication_order(&reused, now_ns).is_err()
                            || state.check_inventory_funding(m, &reused, now_ns).is_err()
                        {
                            return Ok(None);
                        }
                        Ok(Some(reused))
                    };
                    // A first reuse can bridge a model or evidence update. Once
                    // a refresh is due, leave the time budget to the full solve.
                    let early_source = transport_source.filter(|previous| {
                        previous.transport.is_none() && current.continuation_refresh.is_none()
                    });
                    if let Some(previous) = early_source
                        && let Some(reused) = reuse_reference(previous, true)?
                    {
                        snapshot = Some(reused);
                    }
                    let can_defer_solve = early_source.is_some()
                        && snapshot.as_ref().and_then(|candidate| candidate.transport.as_ref())
                            .is_some_and(|transport| transport.frozen_score_change.is_some());
                    let solve_slot = if refresh && !can_defer_solve && m.evidence_covered_by(&evidence_through) {
                        super::try_background_work(&config.core_wal)?
                    } else {
                        None
                    };
                    let inventory_values = if let Some(_slot) = solve_slot {
                        let mut residual = None;
                        let started = std::time::Instant::now();
                        let result = super::resource_pressure::with_solver_memory(|| state.solve_inventory_reference(
                            now_ns, m, continuation, &evidence_through, &constraints, authorization.review_seconds,
                            valid_until_ns, solve_started, super::resource_pressure::check_solver_memory, &mut residual, None,
                        ));
                        last_inventory_solve_ns = Some(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
                        if let Some(result) = residual {
                            let residual = result.as_ref().ok();
                            let weighted_residual_per_second = residual.and_then(|residual| {
                                WeightedRenewalResidual::from_value(&residual.residual_per_second, &constraints).ok()
                            });
                            let weighted_live_post_advantage_per_second = residual
                                .and_then(|residual| residual.live_post_advantage.as_ref())
                                .and_then(|comparison| WeightedRenewalResidual::from_value(
                                    &comparison.original_review_advantage_per_second, &constraints,
                                ).ok());
                            renewal_residual = Some(RenewalResidualObservation {
                                computed_at_ns: now_ns,
                                wal_sequence: evidence_through.sequence,
                                model_sha256: sha.clone(),
                                valuation_cut_sha256: state.working_transition_cut()?,
                                scope: "frozen_market_cut_full_review_steps_on_provisional_values",
                                weighted_residual_per_second,
                                weighted_live_post_advantage_per_second,
                                result,
                            });
                        }
                        match result {
                            Ok(mm_core::engine::InventoryReferenceResult::Solved(continuation, values, coverage)) =>
                                Some((continuation, values, coverage)),
                            Ok(mm_core::engine::InventoryReferenceResult::FrozenPerturbation(_)) =>
                                return Err("inventory solve returned a frozen perturbation".into()),
                            Err(reason) => {
                                current.last_refusal = Some(format!("inventory continuation: {reason}"));
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let mut published_at_cut = false;
                    if let Some((certified, inventory_values, stationary_wait_coverage)) = inventory_values {
                        let publishable = certified.map(Arc::new).or_else(|| {
                            matches!(
                                &continuation.approximation,
                                mm_core::control::snapshot::ContinuationApproximation::ExactSettledFlat
                            ).then(|| Arc::clone(continuation))
                        });
                        if let Some(publishable) = publishable {
                            let next = ControlSnapshot {
                                sha256_cache: Default::default(),
                                schema_version: SNAPSHOT_SCHEMA_VERSION,
                                model_sha256: sha.clone(),
                                market_scope_sha256: ControlSnapshot::market_scope(m)?,
                                authorization_sha256: authorization_sha256.clone(),
                                valuation_cut_sha256: state.working_transition_cut()?,
                                published_at_ns: now_ns,
                                valid_until_ns,
                                expires_ns: m.expires_ns,
                                evidence_through: evidence_through.clone(),
                                review_seconds: authorization.review_seconds,
                                continuation: publishable,
                                inventory_values: inventory_values.into(),
                                stationary_wait_coverage: stationary_wait_coverage.into(),
                                constraints: constraints.clone(),
                                transport: None,
                            };
                            if let Some(previous) = last_snapshot
                                && previous.authorization_sha256 == next.authorization_sha256
                                && previous.market_scope_sha256 == next.market_scope_sha256
                                && previous.continuation.operating_end_ns == next.continuation.operating_end_ns
                                && previous.continuation.inventory_boundary.terminal == next.continuation.inventory_boundary.terminal
                                && previous.continuation.inventory_boundary.funding == next.continuation.inventory_boundary.funding
                                && let Some(_slot) = super::try_background_work(&config.core_wal)?
                            {
                                let result = super::resource_pressure::with_solver_memory(|| {
                                    let mut work = mm_core::control::inventory::ResourceLimitedWork::new(
                                        continuation.inventory_boundary.maximum_solver_work,
                                        super::resource_pressure::check_solver_memory, solve_started,
                                        Duration::from_nanos(valid_until_ns.saturating_sub(now_ns)),
                                    )?;
                                    let change = previous.inventory_values.replacement_score_range(
                                        &next.inventory_values, &next.constraints, &mut work,
                                    )?;
                                    let width = Interval::point(change.upper).sub(Interval::point(change.lower))?;
                                    Ok(InventoryReplacementScore {
                                        successor_score_change: change,
                                        advantage_change_upper_before_time_normalization: width.upper,
                                    })
                                });
                                inventory_replacement = Some(InventoryReplacementObservation {
                                    original_snapshot_sha256: previous.sha256()?,
                                    replacement_snapshot_sha256: next.sha256()?,
                                    common_remaining_seconds: previous.continuation.maximum_remaining_seconds
                                        .min(next.continuation.maximum_remaining_seconds),
                                    result,
                                });
                            }
                            snapshot = Some(next);
                            published_at_cut = true;
                        } else {
                            current.last_refusal = Some("Unknown: renewal continuation has no publication certificate".into());
                        }
                    }
                    if !published_at_cut && early_source.is_none()
                        && let Some(previous) = transport_source
                        && let Some(reused) = reuse_reference(previous, current.continuation_refresh.is_none())?
                    {
                        snapshot = Some(reused);
                    }
                    if !published_at_cut && let Some(candidate) = snapshot.as_ref() {
                        let coverage = state.inventory_lattice(
                            now_ns, m.support.maximum_inventory_lots, continuation.maximum_gross_lots,
                        ).and_then(|lattice| candidate.inventory_values.require_lattice_coverage(&lattice));
                        if let Err(reason) = coverage {
                            snapshot = None;
                            current.last_refusal = Some(format!("inventory lattice: {reason}"));
                        }
                    }
                    if published_at_cut {
                        current.last_refusal = None;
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
                || snapshot.as_ref() != published_snapshot {
                if let Some(snapshot) = &snapshot {
                    snapshot.validate()?;
                }
                let publication = Publication {
                    model: m.clone(),
                    model_sha256: sha.clone(),
                    adapter_binding: adapter_binding.clone(),
                    snapshot_sha256: snapshot.as_ref().map(ControlSnapshot::sha256).transpose()?,
                    snapshot,
                };
                let (_, _, state) = current.position.as_ref().ok_or("control publication lacks a committed state")?;
                publication.release(directory, &learner_identity, state)?;
                current.published = Some(PublishedIdentity::from(&publication));
                last_publication = Some(Arc::new(publication));
                pending_recovery_checked = true;
                publication_pending = true;
            }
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
        if (current_progress != saved_progress || publication_pending) && (required_save || settled) {
            let slot = if required_save { None } else { super::try_background_work(&config.core_wal)? };
            if required_save || slot.is_some() {
                current.save(directory, &learner_identity, last_publication.as_deref())?;
                saved_progress = current_progress;
                publication_pending = false;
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
        let mut interrupted_command_forecasts = 0;
        let mut command_forecast_label_counts = [0; 4];
        let mut command_forecast_squared_error = [0.0; 4];
        let mut fill_brier_bounds = [0.0; 2];
        let mut calibration: [CommandFillCalibrationBin; 10] = Default::default();
        let mut labelled_moments: [CommandMomentCalibration; 4] = Default::default();
        let mut selected_command_fill_edge: [CommandEconomicObservations; 3] = Default::default();
        let mut attempt_first_fill_bands: [[CommandFirstFillBand; kernel::ARRIVAL_BOUNDARIES_NS.len()]; 3] = Default::default();
        let contract = &config.core.contract;
        for sample in &current.attempt_public_evidence.samples {
            let economic = sample.origin.economic_forecast.as_ref();
            let exact_lots = sample.stratum(&units).and_then(|key| {
                sample.settled_fill_quantity(key, &units).map(|shape| shape.lots)
                    .or_else(|| sample.zero_fill_category().map(|_| 0))
            });
            if let Some(bands) = attempt_first_fill_bands.get_mut(usize::from(sample.operation))
                && let Some(duration) = sample.review_deadline_ns.checked_sub(sample.attempted_ns)
            {
                let no_fill_before = if exact_lots == Some(0) {
                    sample.event_delay_bounds_ns.map_or(0, |(lower, _)| lower.min(sample.delay_ns))
                } else {
                    0
                };
                let first_fill = exact_lots.filter(|&lots| lots > 0).and_then(|_| {
                    let mut lower = u64::MAX;
                    let mut upper = u64::MAX;
                    for fill in sample.first_execution.iter().chain(&sample.following_executions) {
                        let (fill_lower, fill_upper) = fill.execution_time_bounds_ns?;
                        lower = lower.min(fill_lower);
                        upper = upper.min(fill_upper);
                    }
                    Some((lower.checked_sub(sample.attempted_ns)?, upper.checked_sub(sample.attempted_ns)?))
                });
                let mut start = 0;
                for (band, end) in bands.iter_mut().zip(kernel::ARRIVAL_BOUNDARIES_NS) {
                    if end > duration {
                        break;
                    }
                    band.observe(start, end, first_fill, no_fill_before);
                    start = end;
                }
            }
            if let Some(economic) = economic
                && let Some(observations) = selected_command_fill_edge.get_mut(usize::from(sample.operation))
            {
                observations.forecasts += 1;
                if let Some(edge) = exact_lots.and_then(|lots| {
                    sample.realized_fill_edge(lots, contract, economic.maximum_mark_age_ns)
                }) {
                    observations.observe(economic.score, edge);
                }
            }
            let Some(forecast) = sample.origin.command_fill_forecast else { continue };
            command_forecasts += 1;
            interrupted_command_forecasts += usize::from(matches!(sample.public_event, AttemptPublicEvent::CoverageInterrupted));
            let probability = forecast.probability.midpoint();
            let index = ((probability * calibration.len() as f64) as usize).min(calibration.len() - 1);
            let bin = &mut calibration[index];
            bin.forecasts += 1;
            bin.prediction_sum += probability;
            let error_if_zero = probability.powi(2);
            let error_if_one = (1.0 - probability).powi(2);
            let Some(filled) = exact_lots.map(|lots| lots > 0)
                .or_else(|| sample.positive_fill_proven().then_some(true))
            else {
                fill_brier_bounds[0] += error_if_zero.min(error_if_one);
                fill_brier_bounds[1] += error_if_zero.max(error_if_one);
                continue;
            };
            bin.exact_labels += 1;
            bin.positive_labels += usize::from(filled);
            bin.labelled_prediction_sum += probability;
            let brier = if filled { error_if_one } else { error_if_zero };
            fill_brier_bounds[0] += brier;
            fill_brier_bounds[1] += brier;
            command_forecast_label_counts[0] += 1;
            command_forecast_squared_error[0] += brier;
            labelled_moments[0].observe(forecast.probability, f64::from(u8::from(filled)));
            let Some(lots) = exact_lots else { continue };
            let observed_joint = if lots == 0 {
                Some(0.0)
            } else {
                economic.map(|origin| origin.maximum_mark_age_ns)
                    .and_then(|age| sample.observed_fill_mark(lots, &units, age))
            };
            for (index, prediction, observation) in [
                (1, Some(forecast.lots), Some(lots as f64)),
                (2, Some(forecast.lots_squared), Some((lots as f64).powi(2))),
                (3, forecast.lot_mark_ticks, observed_joint),
            ] {
                if let (Some(prediction), Some(observation)) = (prediction, observation) {
                    command_forecast_label_counts[index] += 1;
                    command_forecast_squared_error[index] += (prediction.midpoint() - observation).powi(2);
                    labelled_moments[index].observe(prediction, observation);
                }
            }
        }
        for band in attempt_first_fill_bands.iter_mut().flatten() {
            band.summarize();
        }
        for bin in &mut calibration {
            if bin.forecasts != 0 {
                let unknown = bin.forecasts - bin.exact_labels;
                let count = bin.forecasts as f64;
                bin.fill_frequency_bounds = Some([
                    (bin.positive_labels as f64 / count).next_down().max(0.0),
                    ((bin.positive_labels + unknown) as f64 / count).next_up().min(1.0),
                ]);
            }
        }
        let mut attempt_portfolio_pairs = 0;
        let mut attempt_portfolio_inventory_profit_pairs = 0;
        let mut latest_attempt_portfolio_pair = None;
        for pair in current.attempt_public_evidence.samples.iter().filter_map(AttemptPublicSample::portfolio_pair) {
            attempt_portfolio_pairs += 1;
            attempt_portfolio_inventory_profit_pairs += usize::from(pair.marked_wealth_less_hold_mark_plus_inventory_profit.is_some());
            latest_attempt_portfolio_pair = Some(pair);
        }
        publish(
            &directory.join(STATUS_FILE),
            &Status {
                contract: &learner_identity,
                wal_sequence: current.position.as_ref().map(|p| p.0),
                execution_fills: current.execution.fills,
                core_history_counts: current.position.as_ref().map(|(_, _, state)| CoreHistoryCounts {
                    orders: state.orders.len(),
                    active_orders: state.active_orders().len(),
                    commands: state.commands.len(),
                    unresolved_commands: state.pending_commands().count(),
                    booked_trades: state.ledger.trade_count(),
                    booked_cash_events: state.ledger.cash_event_count(),
                    missing_fees: state.ledger.missing_fees(),
                }),
                pending_markouts: current.pending_markouts.len(),
                markout_trades_awaiting_fee: current.execution.markouts_awaiting_fee.len(),
                markout_fee_capacity_omissions: current.execution.markout_fee_capacity_omissions.unwrap_or(0),
                markout_horizons_s: &mm_core::learning::MARKOUT_HORIZONS_S,
                markouts: &current.execution.markouts,
                bbo_markout_horizons_ms: &mm_core::learning::BBO_MARKOUT_HORIZONS_MS,
                bbo_markouts: current.execution.bbo_markouts.as_ref().map(|stats| stats.as_slice()),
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
                attempt_portfolio_pairs,
                attempt_portfolio_inventory_profit_pairs,
                latest_attempt_portfolio_pair,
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
                attempt_first_fill_band_ends_ns: &kernel::ARRIVAL_BOUNDARIES_NS,
                attempt_first_fill_bands,
                attempt_command_forecasts: command_forecasts,
                attempt_command_forecasts_coverage_interrupted: interrupted_command_forecasts,
                attempt_command_forecast_label_counts: command_forecast_label_counts,
                attempt_command_forecast_exact_label_mse: std::array::from_fn(|index| {
                    let count = command_forecast_label_counts[index];
                    (count > 0).then(|| command_forecast_squared_error[index] / count as f64)
                }),
                attempt_command_forecast_labelled_moments: labelled_moments.map(|moment| moment.summary()),
                attempt_command_forecast_fill_calibration: calibration,
                attempt_command_forecast_fill_brier_bounds: (command_forecasts > 0)
                    .then(|| fill_brier_bounds.map(|sum| sum / command_forecasts as f64)),
                selected_command_fill_edge,
                attempt_public_censored: current.attempt_public_evidence.censored,
                attempt_public_capacity: &current.attempt_public_evidence.capacity,
                attempt_public_window_within_capacity: scope.map(|scope| scope.evidence_window_ns)
                    .or_else(|| authorization.map(|scope| (scope.evidence_window_seconds * 1e9) as u64))
                    .zip(current.position.as_ref())
                    .map(|(age_ns, (_, _, state))| current.attempt_public_evidence.capacity
                        .covers(state.clock_ns, age_ns)),
                attempt_public_locally_not_sent: current.attempt_public_evidence.locally_not_sent,
                attempt_public_ordering_counts: trade_effects,
                attempt_touch_ordering_counts: touch_effects,
                attempt_coincident_ordering_counts: coincident_effects,
                attempt_review_ordering_counts: review_effects,
                attempt_review_mark_observations: &command_review_mark_observations,
                recent_attempt_public_ordering_counts: recent_effects,
                recent_attempt_touch_ordering_counts: recent.map(|[_, touch, ..]| touch),
                recent_attempt_coincident_ordering_counts: recent.map(|[_, _, coincident, _]| coincident),
                recent_attempt_review_ordering_counts: recent.map(|[_, _, _, review]| review),
                minimum_effect_sample_count_met,
                amendments_terminated: current.execution.amendments_terminated,
                unresolved_attempts: current.execution.unresolved_attempts,
                windows_completed: current.windows.completed.len(),
                markout_window_started_ns: current.execution.markout_window.started_ns,
                markout_evicted_fill_through_ns: current.execution.markout_window.evicted_fill_through_ns,
                retained_window_markouts: current.windows.completed.last().zip(current.position.as_ref())
                    .filter(|(w, _)| current.execution.markout_window.started_ns.is_some_and(|at| at <= w.start_ns))
                    .map(|(w, (_, _, state))| current.execution.markout_window.summary(state, w)),
                latest_completed_window: current.windows.completed.last(),
                operating_profit_rate_target: authorization.map(|scope| scope.minimum_profit_rate),
                retained_first_arrival_coverage: current.windows.completed.last().map(|w|
                    current.fill_learning.arrival_coverage(w.start_ns, w.end_ns)),
                constraints: current.constraints.as_ref(),
                consecutive_saturated_violations: CONSTRAINTS.into_iter()
                    .zip(current.windows.saturated_violations).collect(),
                joint_fill_labels: current.fill_learning.settled_labels,
                joint_fill_censored: current.fill_learning.censored_labels,
                interrupted_fill_exposures: current.fill_learning.interrupted_exposures,
                pending_fill_labels: current.fill_learning.pending(),
                fill_diagnostic_exposures_evicted: current.fill_learning.diagnostic_exposures_evicted,
                fill_labels_untracked_at_capacity: current.fill_learning.labels_untracked_at_capacity,
                resting_forecast_reconstruction_omissions:
                    current.fill_learning.resting_forecast_reconstruction_omissions,
                fill_forecast_errors: &current.fill_learning.forecast_errors,
                native_fill_forecast_errors: current.fill_learning.native_fill_forecast_errors.as_ref(),
                kept_queue_observations: current.fill_learning.kept_queue_observations(),
                published_fill_cells: model.as_ref().map_or(0, |(model, _)| model.execution.fill_cells.len()),
                funding_history: current.position.as_ref().and_then(|(_, _, state)| state.funding_history.as_ref()),
                funding_forecast_pairs: current.funding_forecast_calibration.matched,
                funding_forecasts_evicted_before_label: current.funding_forecast_calibration.skipped_unlabelled,
                latest_funding_forecast_pair: current.funding_forecast_calibration.latest.as_ref(),
                inventory_exits: &current.inventory_exits,
                exit_evidence: current.exit_value.status(),
                last_inventory_solve_ns,
                inventory_renewal_residual: renewal_residual.as_ref().filter(|observation| {
                    current.position.as_ref().is_some_and(|(sequence, _, _)| *sequence >= observation.wal_sequence)
                        && model.as_ref().is_some_and(|(_, sha)| sha == &observation.model_sha256)
                }),
                inventory_replacement: inventory_replacement.as_ref().filter(|observation| {
                    last_publication.as_ref().and_then(|publication| publication.snapshot_sha256.as_deref())
                        == Some(observation.replacement_snapshot_sha256.as_str())
                }),
                latest_zero_time_observation: current.latest_zero_time_observation.as_ref(),
                terminal_disposal: current.terminal_disposal.as_ref()
                    .map(|observation| observation.status(current.position.as_ref())),
                terminal_disposal_realized_change_18: current.terminal_disposal.as_ref()
                    .and_then(|observation| {
                        let (_, _, state) = current.position.as_ref()?;
                        let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms
                            .checked_mul(1_000_000)?;
                        observation.realized_change(state, maximum_age_ns)
                    }),
                published_model: last_publication.as_ref().map(|p| p.model_sha256.as_str()),
                published_snapshot: last_publication.as_ref().and_then(|p| p.snapshot_sha256.as_deref()),
                last_refusal: current.last_refusal.as_deref(),
            },
        )?;
        std::thread::sleep(Duration::from_secs(5));
    }
}
