//! The independent control Learner (final design §10, §11, §14.2): it tails
//! the Trader's committed Core WAL, consumes the public Learner's committed
//! market law and the Trader's own-order learning records, keeps the
//! evidence-backed reduced state space, calibrates the execution law, solves
//! the relative value of the continuation policy under the operating
//! authorization, updates the constraints on completed evidence windows, and
//! publishes the model and the immutable control snapshot. It has no send
//! permission and never decides an order.
use super::*;
use crate::{
    daemon::ConfigFile,
    learning_store::{CoreWatermark, PendingIndex, RecordBookmark, RecordReader},
};
use mm_core::{
    control::{
        interval::Interval,
        kernel::{self, KernelInput, KernelOrder},
        market::{MarketState, Touch, depth_imbalance},
        model::{
            CommandOperation, ExecutionEvidence, ExecutionLaw, MarketFeature, MarketLaw, MarketQualification,
            Model, Watermark,
        },
        reward::{CAPITAL_SECONDS, OperatingConstraints, REQUESTS, RESOURCE_DIMENSIONS, ValueVector},
        snapshot::{
            COMPONENTS, CalibrationEvidence, ControlSnapshot, OperatingEligibility,
            SNAPSHOT_SCHEMA_VERSION, ValueTable,
        },
        solve::{Chain, ChainAction, ChainRow, Point, Solution},
        space::{Bins, InventoryAxis, MarketBins, MarketRepresentative, QueueClasses, ReducedState, StateSpace},
    },
    joint::controller::fingerprint,
    risk::OperatingAuthorization,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    sync::Arc,
    time::{Duration, Instant},
};

const CHECKPOINT: &str = "control-learner-v1.json.gz";
const MODEL_FILE: &str = "control-model.json";
const SNAPSHOT_FILE: &str = "control-snapshot.json";
const STATUS_FILE: &str = "control-learner.json";
const RETENTION: &str = "retention-v3.json";
const MAX_CONTROL_BYTES: u64 = 1 << 20;
pub(crate) const MAX_PUBLICATION_BYTES: u64 = 256 << 20;
/// Market samples kept for the state space, uniformly over the law's epoch.
const RESERVOIR: usize = 40_000;
/// Fewest market samples before a snapshot is solved.
const MINIMUM_SAMPLES: usize = 2_000;
const LEARNING_POLL: Duration = Duration::from_secs(30);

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

/// The model the Learner publishes, with its identity, so a reader checks
/// the bytes it read before installing them.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishedModel {
    contract: String,
    model_sha256: String,
    model: Model,
}

/// What the Trader's lifecycle reads from the Learner directory.
pub struct Publication {
    pub model: Model,
    pub model_sha256: String,
    pub snapshot: Option<ControlSnapshot>,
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
    fn read(path: &Path) -> Result<Option<Self>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        if !meta.is_file() || meta.len() > MAX_PUBLICATION_BYTES {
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

type PublicationFiles = [Option<PublicationFile>; 2];

#[derive(Default)]
pub(super) struct PublicationReader {
    files: Option<PublicationFiles>,
    publication: Option<Arc<Publication>>,
}

impl PublicationReader {
    pub(super) fn read(&mut self, directory: &Path) -> Result<Option<Arc<Publication>>> {
        let files = || -> Result<PublicationFiles> {
            Ok([
                PublicationFile::read(&directory.join(MODEL_FILE))?,
                PublicationFile::read(&directory.join(SNAPSHOT_FILE))?,
            ])
        };
        let current = files()?;
        if self.files.as_ref() == Some(&current) {
            return Ok(self.publication.clone());
        }
        let publication = read_publication(directory)?.map(Arc::new);
        if files()? != current {
            return Err("learner publication changed while being read".into());
        }
        self.files = Some(current);
        self.publication = publication.clone();
        Ok(publication)
    }
}

fn read_publication(directory: &Path) -> Result<Option<Publication>> {
    let Some(published) = read_bounded::<PublishedModel>(&directory.join(MODEL_FILE), MAX_PUBLICATION_BYTES)? else {
        return Ok(None);
    };
    published.model.validate()?;
    if published.model.sha256()? != published.model_sha256 {
        return Err("published model identity differs from its content".into());
    }
    let snapshot = read_bounded::<ControlSnapshot>(&directory.join(SNAPSHOT_FILE), MAX_PUBLICATION_BYTES)?;
    if let Some(snapshot) = &snapshot {
        snapshot.validate()?;
    }
    let snapshot = snapshot.filter(|snapshot| snapshot.model_sha256 == published.model_sha256);
    Ok(Some(Publication {
        model: published.model,
        model_sha256: published.model_sha256,
        snapshot_sha256: snapshot.as_ref().map(ControlSnapshot::sha256).transpose()?,
        snapshot,
    }))
}

// ---------------------------------------------------------------- retention

type Bookmark = (u64, [u8; 32], mm_core::journal::ReadPosition);

pub(super) fn acknowledge(
    directory: &Path,
    contract: &str,
    bookmark: Option<Bookmark>,
    floor: Option<u64>,
) -> Result<()> {
    publish(&directory.join(RETENTION), &(contract, bookmark, floor))
}

#[derive(Default)]
pub(crate) struct ArchiveWatermarks {
    pub public_learner: Option<u64>,
    pub control_learner: Option<u64>,
}
impl ArchiveWatermarks {
    pub(crate) fn limit(&self) -> u64 {
        [self.public_learner, self.control_learner]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(u64::MAX)
    }
}

fn retention_lock(directory: &Path) -> Result<fs::File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("release-retention.lock"))
        .map_err(|error| format!("learner retention lock: {error}"))
}

/// Hold through the archive operation so a new checkpoint cannot acquire a
/// dependency on a segment after the archive watermarks have been read.
pub(crate) fn try_lock_archive(config: &ConfigFile) -> Result<Option<fs::File>> {
    let Some(policy) = &config.model_lifecycle else {
        return Ok(None);
    };
    let lock = retention_lock(&policy.learner_directory)?;
    lock.try_lock()
        .map_err(|error| format!("learner retention lock: {error}"))?;
    Ok(Some(lock))
}

pub(crate) fn archive_watermarks(config: &ConfigFile) -> Result<ArchiveWatermarks> {
    let mut watermarks = ArchiveWatermarks::default();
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
                Some(floor.map_or(0, |floor| sequence.min(floor.saturating_sub(1))));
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
    fingerprint(&("control-learner-v8", policy, binding))
}

pub(super) fn replay_request_readiness(state: &State) -> [bool; 2] {
    [state.requests.budget.ready, state.config.requests.budget.ready]
}

pub(super) fn restore_replay_request_readiness(state: &mut State, [live, configured]: [bool; 2]) {
    state.requests.budget.ready = live;
    Arc::make_mut(&mut state.config).requests.budget.ready = configured;
}

// ---------------------------------------------------------------- market statistics

/// One observed market state under the current law.
#[derive(Clone, Serialize, Deserialize)]
struct MarketSample {
    receive_ns: u64,
    imbalance: f64,
    rates: Vec<f64>,
    spread_ticks: i64,
    mark_ticks: i64,
    depth_lots: [i64; 2],
    next_gap_ticks: [i64; 2],
    next_depth_lots: [i64; 2],
    memory_h: Vec<Vec<f64>>,
    features: Vec<f64>,
}

/// Uniform reservoir over the epoch's samples (Algorithm R).
#[derive(Serialize, Deserialize)]
struct Reservoir<T> {
    items: Vec<T>,
    seen: u64,
}
impl<T> Default for Reservoir<T> {
    fn default() -> Self {
        Self { items: Vec::new(), seen: 0 }
    }
}
impl<T> Reservoir<T> {
    fn push(&mut self, item: T, capacity: usize) {
        self.seen = self.seen.saturating_add(1);
        if self.items.len() < capacity {
            self.items.push(item);
            return;
        }
        // Deterministic hash-based replacement: reproducible across restarts
        // for the same evidence order, without a random source.
        let slot = (self.seen.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 11) % self.seen;
        if (slot as usize) < self.items.len() {
            self.items[slot as usize] = item;
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct MarketStatistics {
    /// The market law the samples were taken under; a new law restarts them.
    law_sha256: Option<String>,
    market: Option<MarketState>,
    samples: Reservoir<MarketSample>,
    /// (imbalance now, imbalance one review later).
    imbalance_pairs: Reservoir<(f64, f64)>,
    pending_pairs: VecDeque<(u64, f64)>,
    /// (sample coordinates, Δmark², Δt) for the conditional mark variance.
    mark_increments: Reservoir<(f64, f64, f64, i64, f64, f64)>,
    last_mark: Option<(u64, i64)>,
    last_ticker: Option<mm_core::facts::Ticker>,
    touch_shifts: [u64; 2],
    touch_shift_up: [u64; 2],
    touch_exposure_seconds: f64,
    last_sample_ns: Option<u64>,
}

impl MarketStatistics {
    fn reset(&mut self, law_sha256: String) {
        *self = Self::default();
        self.law_sha256 = Some(law_sha256);
    }
    /// Follow the Trader's committed facts under the current law.
    fn observe(
        &mut self,
        model: &Model,
        model_sha256: &str,
        before: &State,
        after: &State,
        event: &Event,
        review_seconds: Option<f64>,
        imbalance_levels: usize,
    ) -> Result<()> {
        let Event::EvidenceApplied { frame, .. } = event else {
            return Ok(());
        };
        if frame.source.starts_with("private/") || frame.source.ends_with("/transport") {
            return Ok(());
        }
        let units = after.config.contract.units();
        let gap = after.public_sources.values().any(|s| s.identified_gap());
        let covered = after.book.invalid.is_none() && !gap && before.book.invalid.is_none();
        if !covered {
            self.last_ticker = None;
        }
        let market = match &mut self.market {
            Some(market) => market,
            None => self.market.insert(MarketState::new(model, model_sha256.to_owned(), frame.receive_ns)?),
        };
        for fact in &frame.facts {
            match fact {
                mm_core::input::Fact::PublicTrade(trade) => {
                    market.observe_trade(&model.market, trade, units.lot)?;
                }
                mm_core::input::Fact::Ticker(ticker) if covered => {
                    if let Some(last) = &self.last_ticker
                        && ticker.receive_ns > last.receive_ns
                    {
                        let dt = (ticker.receive_ns - last.receive_ns) as f64 / 1e9;
                        self.touch_exposure_seconds += dt;
                        if ticker.bid != last.bid {
                            self.touch_shifts[0] += 1;
                            if ticker.bid > last.bid {
                                self.touch_shift_up[0] += 1;
                            }
                        }
                        if ticker.ask != last.ask {
                            self.touch_shifts[1] += 1;
                            if ticker.ask < last.ask {
                                self.touch_shift_up[1] += 1;
                            }
                        }
                    }
                    self.last_ticker = Some(ticker.clone());
                }
                _ => {}
            }
        }
        if !covered {
            market.degrade("coverage");
            self.pending_pairs.clear();
            return Ok(());
        }
        let own = after.own_displayed_bounds()?;
        market.advance(&model.market, frame.receive_ns)?;
        market.observe_book(&model.market, &after.book, own)?;
        let Some(mark) = &after.official_mark else {
            return Ok(());
        };
        if market.degraded.is_some() {
            return Ok(());
        }
        let Ok(touch) = Touch::of_book(&after.book, own, mark.price_atoms, units.tick, units.lot) else {
            return Ok(());
        };
        let Some(imbalance) = depth_imbalance(&after.book, imbalance_levels, own)? else {
            return Ok(());
        };
        let rates = market.rates(&model.market)?;
        let now_ns = frame.receive_ns;
        // At most one sample per receive millisecond: the reservoir weighs
        // time, not message bursts.
        if self.last_sample_ns.is_some_and(|last| now_ns < last.saturating_add(1_000_000)) {
            return Ok(());
        }
        self.last_sample_ns = Some(now_ns);
        if let Some((mark_ns, mark_ticks)) = self.last_mark
            && now_ns > mark_ns
        {
            let dt = (now_ns - mark_ns) as f64 / 1e9;
            let d = (touch.mark_ticks - mark_ticks) as f64;
            self.mark_increments.push(
                (imbalance, rates[0], rates[1], touch.spread_ticks(), d * d, dt),
                RESERVOIR,
            );
        }
        self.last_mark = Some((now_ns, touch.mark_ticks));
        if let Some(review_seconds) = review_seconds {
            let review_ns = (review_seconds * 1e9) as u64;
            while let Some((t, imb)) = self.pending_pairs.front().copied() {
                if now_ns < t.saturating_add(review_ns) {
                    break;
                }
                self.pending_pairs.pop_front();
                self.imbalance_pairs.push((imb, imbalance), RESERVOIR);
            }
            if self.pending_pairs.len() < 4096 {
                self.pending_pairs.push_back((now_ns, imbalance));
            }
        }
        self.samples.push(
            MarketSample {
                receive_ns: now_ns,
                imbalance,
                rates: rates.clone(),
                spread_ticks: touch.spread_ticks(),
                mark_ticks: touch.mark_ticks,
                depth_lots: touch.depth_lots,
                next_gap_ticks: touch.next_gap_ticks,
                next_depth_lots: touch.next_depth_lots,
                memory_h: market.memory.h.clone(),
                features: market.features.clone(),
            },
            RESERVOIR,
        );
        Ok(())
    }
}

// ---------------------------------------------------------------- execution statistics

#[derive(Clone, Serialize, Deserialize)]
struct OrderTrack {
    side: i8,
    price_ticks: i64,
    initial_ahead: Option<Interval>,
    served_lots: f64,
    resting_ns: Option<u64>,
    attempted_ns: Option<u64>,
    total_lots: i64,
    #[serde(default)]
    filled: bool,
}

/// One terminal own order: the external lots initially ahead of it, the
/// lots the public stream served at its price while it rested, and whether
/// it really filled. The structural FIFO prediction of the fill is
/// `served × service_fraction ≥ ahead`; the correction δ is the shrunk log
/// ratio of observed to structurally predicted fills (final design §6).
#[derive(Clone, Serialize, Deserialize)]
struct FillOutcome {
    ahead_lots: f64,
    served_lots: f64,
    filled: bool,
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

#[derive(Clone, Serialize, Deserialize)]
struct MarkoutFill {
    order_id: u64,
    side: i64,
    quantity: i64,
    price: i64,
    mark_before: i64,
    received_ns: u64,
    earliest_ns: u64,
    maker: Option<bool>,
    fee: Option<i128>,
    fee_residual: i128,
    origin: MarkoutOrigin,
    remaining: u8,
}

#[derive(Clone, Serialize, Deserialize)]
struct MarkoutOrigin {
    model_sha256: String,
    basis_sha256: String,
    decision_sha256: String,
    predicted_fill: Interval,
}

/// Observed Maker marks with fixed-window timing and known fees. Totals
/// remain in official price and quantity atoms until normalization.
#[derive(Clone, Default, Serialize, Deserialize)]
struct MarkoutSummary {
    fills: u64,
    quantity_atoms: f64,
    signed_mark_move_price_quantity_atoms: f64,
    gross_edge_price_quantity_atoms: f64,
    fee_money_atoms: f64,
    fee_residual_atoms: f64,
    maximum_excess_ns: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct MarkoutStatistics {
    origins: BTreeMap<u64, BTreeMap<u64, MarkoutOrigin>>,
    pending: BTreeMap<u64, MarkoutFill>,
    by_side_and_horizon: [[MarkoutSummary; 4]; 2],
    unavailable: [u64; 4],
}

impl MarkoutStatistics {
    fn consume(&mut self, kind: &str, record: &serde_json::Value) {
        let horizons = mm_core::learning::MARKOUT_HORIZONS_S;
        match kind {
            "decision" => {
                use mm_core::joint::control::Action;
                let Ok(decision) = serde_json::from_value::<mm_core::engine::DecisionRecord>(
                    record["record"].clone(),
                ) else {
                    return;
                };
                let Some(certificate) = decision.certificate.as_ref() else {
                    return;
                };
                let Some(predicted_fill) = decision.decision.chosen().and_then(|e| e.fill_probability) else {
                    return;
                };
                for command in &decision.plan.commands {
                    let (id, generation) = match &command.action {
                        Action::Post { key, .. } => (key.id, key.generation),
                        Action::Amend { key, new_generation, .. } => (key.id, *new_generation),
                        _ => continue,
                    };
                    if self.origins.len() < mm_core::learning::MAX_PENDING_MARKOUTS || self.origins.contains_key(&id) {
                        self.origins.entry(id).or_default().insert(generation, MarkoutOrigin {
                            model_sha256: certificate.model_sha256.clone(),
                            basis_sha256: certificate.basis_sha256.clone(),
                            decision_sha256: certificate.decision_sha256.clone(),
                            predicted_fill,
                        });
                    }
                }
            }
            "order" => {
                let Some(id) = record["order_id"].as_u64() else {
                    return;
                };
                if record["order"]["order"]["terminal"].as_bool() == Some(true) {
                    self.origins.remove(&id);
                } else if let Some(generation) = record["order"]["generation"].as_u64()
                    && let Some(origins) = self.origins.get_mut(&id)
                {
                    origins.retain(|key, _| *key >= generation);
                }
            }
            "command" => {
                if matches!(record["status"].as_str(), Some("Rejected" | "Abandoned"))
                    && let Some(command) = record.get("resolved_command")
                    && let Some(action) = command["action"].get("Post")
                    && let Some(id) = action["key"]["id"].as_u64()
                {
                    self.origins.remove(&id);
                } else if matches!(record["status"].as_str(), Some("Rejected" | "Abandoned"))
                    && let Some(action) = record["resolved_command"]["action"].get("Amend")
                    && let Some(id) = action["key"]["id"].as_u64()
                    && let Some(generation) = action["new_generation"].as_u64()
                    && let Some(origins) = self.origins.get_mut(&id)
                {
                    origins.remove(&generation);
                }
            }
            "fill" => {
                let trade = &record["trade"];
                let (Some(id), Some(order_id), Some(side @ (-1 | 1)), Some(quantity), Some(price),
                    Some(received_ns), Some(earliest_ns), Some(mark_before), Some(mark_ns)) = (
                    trade["id"].as_u64(), record["order_id"].as_u64(), trade["side"].as_i64(),
                    trade["quantity"].as_i64(), trade["price"].as_i64(), record["receive_ns"].as_u64(),
                    record["fill_time_lower_ns"].as_u64(), record["mark_before"]["price_atoms"].as_i64(),
                    record["mark_before"]["receive_ns"].as_u64(),
                ) else {
                    return;
                };
                let maker = trade["maker"].as_bool();
                if quantity <= 0 || price <= 0 || mark_before <= 0
                    || mark_ns > earliest_ns || earliest_ns > received_ns
                    || earliest_ns - mark_ns > 1_000_000_000 || maker == Some(false)
                    || record["order"]["reduce_only"].as_bool() != Some(false)
                    || self.pending.len() >= mm_core::learning::MAX_PENDING_MARKOUTS
                {
                    return;
                }
                let Some(origin) = record["order_before"]["generation"].as_u64()
                    .or_else(|| record["order"]["generation"].as_u64())
                    .and_then(|generation| self.origins.get(&order_id)?.get(&generation))
                    .cloned()
                else {
                    return;
                };
                self.pending.entry(id).or_insert(MarkoutFill {
                    order_id, side, quantity, price, mark_before, received_ns, earliest_ns, maker,
                    fee: serde_json::from_value(trade["fee"].clone()).ok(),
                    fee_residual: serde_json::from_value(trade["fee_residual"].clone()).unwrap_or(0),
                    origin,
                    remaining: (1 << horizons.len()) - 1,
                });
            }
            "fill_fee" | "fill_metadata" => {
                let trade = &record["trade"];
                if let Some(id) = trade["id"].as_u64()
                    && let Some(fill) = self.pending.get_mut(&id)
                    && record["order_id"].as_u64() == Some(fill.order_id)
                {
                    fill.maker = trade["maker"].as_bool();
                    fill.fee = serde_json::from_value(trade["fee"].clone()).ok();
                    fill.fee_residual = serde_json::from_value(trade["fee_residual"].clone()).unwrap_or(0);
                }
            }
            "markout" | "markout_unavailable" => {
                let (Some(id), Some(horizon)) = (record["trade_id"].as_u64(), record["horizon_s"].as_u64()) else {
                    return;
                };
                let Some(index) = horizons.iter().position(|&value| value == horizon) else {
                    return;
                };
                let Some(fill) = self.pending.get_mut(&id) else {
                    self.unavailable[index] = self.unavailable[index].saturating_add(1);
                    return;
                };
                let bit = 1 << index;
                if fill.remaining & bit == 0 || record["order_id"].as_u64() != Some(fill.order_id) {
                    return;
                }
                fill.remaining &= !bit;
                let elapsed = record["mark_receive_ns"].as_u64().and_then(|mark_ns| {
                    let due = fill.received_ns.checked_add(horizon * 1_000_000_000)?;
                    (mark_ns >= due && record["due_ns"].as_u64() == Some(due))
                        .then_some(mark_ns.saturating_sub(fill.earliest_ns))
                });
                if kind == "markout" && fill.maker == Some(true)
                    && let Some(fee) = fill.fee
                    && let Some(mark) = record["mark_price_atoms"].as_i64().filter(|&price| price > 0)
                    && let Some(excess) = elapsed.and_then(|ns| ns.checked_sub(horizon * 1_000_000_000))
                    && excess <= 100_000_000 + horizon * 1_000_000_000 / 10
                {
                    let summary = &mut self.by_side_and_horizon[usize::from(fill.side == -1)][index];
                    let quantity = fill.quantity as f64;
                    let signed = quantity * fill.side as f64;
                    summary.fills = summary.fills.saturating_add(1);
                    summary.quantity_atoms += quantity;
                    summary.signed_mark_move_price_quantity_atoms += signed * (mark - fill.mark_before) as f64;
                    summary.gross_edge_price_quantity_atoms += signed * (mark - fill.price) as f64;
                    summary.fee_money_atoms += fee as f64;
                    summary.fee_residual_atoms += fill.fee_residual as f64;
                    summary.maximum_excess_ns = summary.maximum_excess_ns.max(excess);
                } else {
                    self.unavailable[index] = self.unavailable[index].saturating_add(1);
                }
                if fill.remaining == 0 {
                    self.pending.remove(&id);
                }
            }
            _ => {}
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct CommandEffectObservations {
    accepted: VecDeque<[u64; 2]>,
    terminated: VecDeque<[u64; 2]>,
    accepted_without_time: u64,
    terminated_without_time: u64,
    rejected: u64,
}

impl CommandEffectObservations {
    fn consume(&mut self, status: &str, record: &serde_json::Value) {
        if status == "Rejected" {
            self.rejected = self.rejected.saturating_add(1);
            return;
        }
        let (samples, missing) = match record["receipt"]["outcome"].as_str() {
            Some("accepted") => (&mut self.accepted, &mut self.accepted_without_time),
            Some("amend_cancelled") => (&mut self.terminated, &mut self.terminated_without_time),
            _ => return,
        };
        let bound = record["effect_delay_ns"][0].as_u64()
            .zip(record["effect_delay_ns"][1].as_u64())
            .filter(|&(lower, upper)| lower <= upper);
        if let Some((lower, upper)) = bound {
            if samples.len() >= MAX_FILL_OUTCOMES {
                samples.pop_front();
            }
            samples.push_back([lower, upper]);
        } else {
            *missing = missing.saturating_add(1);
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionStatistics {
    tracks: BTreeMap<u64, OrderTrack>,
    /// Command id → order id for attempted posts awaiting their acknowledgement.
    attempts: BTreeMap<u64, (u64, u64)>,
    service_samples: VecDeque<f64>,
    #[serde(default)]
    amendments_terminated: u64,
    #[serde(default)]
    unresolved_attempts: u64,
    #[serde(default)]
    timed_post_confirmations: VecDeque<f64>,
    #[serde(default)]
    timed_cancel_confirmations: VecDeque<f64>,
    #[serde(default)]
    timed_amend_confirmations: VecDeque<f64>,
    #[serde(default)]
    confirmations_without_acquisition_time: u64,
    /// Post, Cancel, Amend. Sample enclosures describe individual outcomes.
    #[serde(default)]
    command_effects: [CommandEffectObservations; 3],
    fills: u64,
    partial_fills: u64,
    cancels: u64,
    rejections: u64,
    attempts_total: u64,
    exposure_seconds: f64,
    #[serde(default)]
    outcomes: VecDeque<FillOutcome>,
    #[serde(default)]
    markouts: MarkoutStatistics,
    through: Option<CoreWatermark>,
    #[serde(default)]
    learning_bookmark: Option<RecordBookmark>,
}

impl ExecutionStatistics {
    fn consume(&mut self, record: &serde_json::Value, tick: i64, lot: i64) {
        let kind = record["kind"].as_str().unwrap_or("");
        self.markouts.consume(kind, record);
        let clock_ns = record["clock_ns"].as_u64().unwrap_or(0);
        match kind {
            "command" => {
                let status = record["status"].as_str().unwrap_or("");
                let id = record["command_id"].as_u64().unwrap_or(0);
                if matches!(status, "Confirmed" | "Rejected")
                    && record["attempted_ns"].as_u64().is_some()
                {
                    let action = &record["resolved_command"]["action"];
                    if let Some(operation) = ["Post", "Cancel", "Amend"].iter()
                        .position(|name| action.get(*name).is_some())
                    {
                        self.command_effects[operation].consume(status, record);
                    }
                }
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
                let order = &record["order"];
                let managed = &order["order"];
                let terminal = managed["terminal"].as_bool().unwrap_or(false);
                let total = managed["total"].as_i64().unwrap_or(0);
                let filled = managed["filled"].as_i64().unwrap_or(0);
                let side = managed["side"].as_i64().unwrap_or(0) as i8;
                let price = order["price"].as_i64().unwrap_or(0);
                let reduce_only = order["reduce_only"].as_bool().unwrap_or(false);
                if reduce_only || tick <= 0 || lot <= 0 {
                    return;
                }
                if !self.tracks.contains_key(&id) && !terminal {
                    let ahead = record["belief"]["queue_ahead_lots"].clone();
                    let initial_ahead = match (ahead["lower"].as_f64(), ahead["upper"].as_f64()) {
                        (Some(lo), Some(hi)) if lo <= hi => Some(Interval { lower: lo, upper: hi }),
                        _ => None,
                    };
                    self.tracks.insert(
                        id,
                        OrderTrack {
                            side,
                            price_ticks: price / tick,
                            initial_ahead,
                            served_lots: 0.0,
                            resting_ns: None,
                            attempted_ns: None,
                            total_lots: total / lot,
                            filled: false,
                        },
                    );
                }
                if terminal && let Some(track) = self.tracks.remove(&id) {
                    if let Some(resting) = track.resting_ns
                        && clock_ns >= resting
                    {
                        self.exposure_seconds += (clock_ns - resting) as f64 / 1e9;
                        // Only an order that rested at the venue is evidence
                        // about the structural fill law.
                        if let Some(ahead) = track.initial_ahead {
                            if self.outcomes.len() >= MAX_FILL_OUTCOMES {
                                self.outcomes.pop_front();
                            }
                            self.outcomes.push_back(FillOutcome {
                                ahead_lots: ahead.midpoint(),
                                served_lots: track.served_lots,
                                filled: track.filled || filled > 0,
                            });
                        }
                    }
                    if filled < total {
                        self.cancels += 1;
                    }
                }
            }
            "public_trade_service" => {
                let trade = &record["trade"];
                let side = trade["side"].as_i64().unwrap_or(0) as i8;
                let price = trade["price"].as_i64().unwrap_or(0);
                let Some(served) = trade["normal_quantity"].as_i64() else {
                    return;
                };
                if tick <= 0 || lot <= 0 {
                    return;
                }
                let passive = -side;
                for track in self.tracks.values_mut() {
                    if track.side == passive && track.price_ticks == price / tick && track.resting_ns.is_some() {
                        track.served_lots += (served / lot) as f64;
                    }
                }
            }
            "fill" => {
                let id = record["order_id"].as_u64().unwrap_or(0);
                let quantity = record["trade"]["quantity"].as_i64().unwrap_or(0);
                self.fills += 1;
                if let Some(track) = self.tracks.get_mut(&id) {
                    track.filled = true;
                    if quantity < track.total_lots * lot {
                        self.partial_fills += 1;
                    }
                    if let Some(initial) = track.initial_ahead.map(|ahead| ahead.midpoint())
                        && track.served_lots > 0.0 && initial > 0.0
                    {
                        retain_execution_sample(
                            &mut self.service_samples,
                            (initial / track.served_lots).clamp(0.0, 1.0),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    fn law(&self, market: &MarketStatistics, through: Watermark) -> Result<ExecutionLaw> {
        let service_fraction = Interval { lower: 0.0, upper: 1.0 };
        let exposure = market.touch_exposure_seconds;
        let rate = |count: u64| -> Interval {
            if exposure <= 0.0 {
                return Interval { lower: 0.0, upper: 1.0 };
            }
            let point = count as f64 / exposure;
            // Poisson standard error of the count.
            let half = (count.max(1) as f64).sqrt() / exposure;
            Interval {
                lower: (point - 2.0 * half).max(0.0),
                upper: point + 2.0 * half,
            }
        };
        let fraction = |up: u64, total: u64| -> Interval {
            if total == 0 {
                return Interval { lower: 0.0, upper: 1.0 };
            }
            let p = up as f64 / total as f64;
            let half = (p * (1.0 - p) / total as f64).sqrt();
            Interval {
                lower: (p - 2.0 * half).max(0.0),
                upper: (p + 2.0 * half).min(1.0),
            }
        };
        Ok(ExecutionLaw {
            service_fraction,
            touch_shift_rates: [rate(market.touch_shifts[0]), rate(market.touch_shifts[1])],
            touch_shift_up_fraction: [
                fraction(market.touch_shift_up[0], market.touch_shifts[0]),
                fraction(market.touch_shift_up[1], market.touch_shifts[1]),
            ],
            // Counts and central quantiles are diagnostic. Conditional
            // coverage and the execution tail still require qualification.
            qualification: None,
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
                tracked_orders: self.outcomes.len() as u64,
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
    opening_active_orders: usize,
    opening_pending_commands: usize,
    opening_mark_receive_ns: Option<u64>,
    opening_wealth_atoms: Option<i128>,
    interrupted: bool,
    execution_settled_ns: Option<u64>,
    fees_reconciled_ns: Option<u64>,
    closing_trading_cash_atoms: Option<i128>,
}

impl TerminalDisposalObservation {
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
                opening_active_orders: cut.active_orders().len(),
                opening_pending_commands: cut.pending_commands().count(),
                opening_mark_receive_ns: mark.map(|mark| mark.receive_ns),
                opening_wealth_atoms: mark
                    .filter(|_| cut.ledger.missing_fees() == 0)
                    .and_then(|mark| cut.ledger.trading_wealth(mark.price_atoms, decimals).ok()),
                interrupted: opening.is_none(),
                execution_settled_ns: None,
                fees_reconciled_ns: None,
                closing_trading_cash_atoms: None,
            });
        }
        let Some(record) = observation.as_mut() else {
            return;
        };
        if record.fees_reconciled_ns.is_some() {
            return;
        }
        record.interrupted |= discontinuity;
        if discontinuity || !after.session_settled() || !after.position_confirmed {
            return;
        }
        let Some(health) = after.health.as_ref() else {
            return;
        };
        if health.reconciled_position != 0
            || health.observed_ns < end
            || health.observed_ns > after.clock_ns
            || after.clock_ns >= health.valid_until_ns
            || after.halted.contains("reconciliation_required")
        {
            return;
        }
        record.execution_settled_ns.get_or_insert(after.clock_ns);
        if after.ledger.missing_fees() == 0
            && let Ok(cash) = after.ledger.trading_cash(after.config.contract.money_decimals)
        {
            record.closing_trading_cash_atoms = Some(cash);
            record.fees_reconciled_ns = Some(after.clock_ns);
        }
    }
}

/// Realized rates on frozen evidence windows (final design §14.1).
#[derive(Default, Serialize, Deserialize)]
struct OperatingWindows {
    window_start_ns: Option<u64>,
    start_wealth: Option<i128>,
    start_trades: usize,
    #[serde(default)]
    attempted_requests: u64,
    maker_notional_atoms: i128,
    quadratic_variation: f64,
    last_mark: Option<i64>,
    capital_seconds: f64,
    last_clock_ns: Option<u64>,
    completed: Vec<CompletedWindow>,
    missed_in_a_row: u32,
    /// Running mean square of each constraint's violation signal over
    /// sufficient windows (profit, risk, requests, capital): the
    /// normalising scale v of final design §9.
    #[serde(default)]
    signal_variance: [f64; 3],
    #[serde(default)]
    signal_windows: u64,
    /// Windows in a row each constraint was violated while its multiplier
    /// sat at its cap.
    #[serde(default)]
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
    #[serde(default)]
    signal_scale: [f64; 3],
    #[serde(default)]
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
            // Running mean square of the signal: the scale the feedback is
            // normalised by, with the authorization's noise floor.
            self.signal_windows = self.signal_windows.saturating_add(1);
            let weight = 1.0 / self.signal_windows.min(64) as f64;
            for (variance, e) in self.signal_variance.iter_mut().zip(&violations) {
                *variance = (1.0 - weight) * *variance + weight * e * e;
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
    matched_result: Option<AttemptPublicResult>,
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
    certificate: Option<mm_core::engine::DecisionCertificate>,
    market_parameters_sha256: Option<String>,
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
}

#[derive(Clone, Serialize, Deserialize)]
struct AttemptPublicResult {
    receive_delay_ns: u64,
    outcome: mm_core::engine::ReceiptOutcome,
    through: Watermark,
}

impl AttemptPublicSample {
    fn confirmed_ordering(&self) -> Option<mm_core::engine::ReceiptOutcome> {
        use mm_core::engine::ReceiptOutcome;
        let review_duration_ns = self.review_deadline_ns.checked_sub(self.attempted_ns)?;
        let result = self.matched_result.as_ref()?;
        if result.receive_delay_ns >= review_duration_ns
            || result.through.sequence <= self.origin.through.sequence
            || result.through.sequence > self.retained_through.sequence
        {
            return None;
        }
        if result.outcome == ReceiptOutcome::Rejected {
            return Some(ReceiptOutcome::Rejected);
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
    #[serde(default)]
    results_before_event: BTreeMap<u64, AttemptPublicResult>,
    #[serde(default)]
    awaiting_result: BTreeMap<u64, (u64, u64, AttemptPublicSample)>,
    samples: VecDeque<AttemptPublicSample>,
    censored: u64,
    locally_not_sent: u64,
    regime: u64,
}

impl AttemptPublicEvidence {
    fn ordering_counts(&self, window: Option<(u64, u64, u64)>) -> [[[u64; 4]; 3]; 4] {
        use mm_core::engine::ReceiptOutcome;
        let mut counts = [[[0; 4]; 3]; 4];
        for sample in &self.samples {
            if window.is_some_and(|(now, age, through_sequence)| {
                sample.regime != self.regime || sample.review_deadline_ns > now
                    || sample.retained_through.sequence > through_sequence
                    || sample.event_through.sequence <= sample.origin.through.sequence
                    || sample.event_through.sequence > sample.retained_through.sequence
                    || now.checked_sub(sample.attempted_ns).is_none_or(|elapsed| elapsed >= age)
                    || sample.matched_result.as_ref().is_some_and(|result| {
                        sample.attempted_ns.checked_add(result.receive_delay_ns)
                            .is_none_or(|received| received > now)
                    })
            }) {
                continue;
            }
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
            if let Some(operation) = counts[event].get_mut(usize::from(sample.operation)) {
                operation[outcome] += 1;
            }
        }
        counts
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
        self.awaiting_result.retain(|&command_id, entry| {
            let (attempted, deadline, sample) = entry;
            if let Some(intent) = after.commands.get(&command_id)
                && matches!(intent.status, CommandStatus::Confirmed | CommandStatus::Rejected)
                && let Some(receipt) = intent.receipt.as_ref()
                && let Some(received) = mm_core::learning::command_result_receive_ns(event, command_id)
                && received < *deadline
                && let Some(receive_delay_ns) = received.checked_sub(*attempted)
            {
                sample.matched_result = Some(AttemptPublicResult {
                    receive_delay_ns,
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
            if self.pending.len() >= MAX_FILL_OUTCOMES {
                self.censored = self.censored.saturating_add(1);
                return;
            }
            self.pending.insert(*command_id, PendingPublicAttempt {
                operation,
                attempted_ns: *now_ns,
                deadline_ns: intent.expires_ns,
                origin: AttemptOrigin {
                    through: watermark(),
                    action: intent.command.action.clone(),
                    previous_order,
                    certificate: intent.decision_certificate.clone(),
                    market_parameters_sha256: before.model.as_ref().map(|model| model.market.parameters_sha256.clone()),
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
        let clock = arrival.as_ref().map_or(after.clock_ns, |(received, _, _)| *received);
        let (samples, censored) = (&mut self.samples, &mut self.censored);
        let regime = self.regime;
        let awaiting_result = &mut self.awaiting_result;
        let results_before_event = &mut self.results_before_event;
        self.pending.retain(|&command_id, pending| {
            let PendingPublicAttempt { operation, attempted_ns: attempted, deadline_ns: deadline, .. } = *pending;
            if let Some(intent) = after.commands.get(&command_id)
                && matches!(intent.status, CommandStatus::Confirmed | CommandStatus::Rejected)
                && let Some(receipt) = intent.receipt.as_ref()
                && let Some(received) = mm_core::learning::command_result_receive_ns(event, command_id)
                && received < deadline
                && let Some(receive_delay_ns) = received.checked_sub(attempted)
            {
                results_before_event.entry(command_id).or_insert(AttemptPublicResult {
                    receive_delay_ns,
                    outcome: receipt.outcome,
                    through: watermark(),
                });
            }
            if clock >= deadline {
                let delay_ns = deadline - attempted;
                retain_attempt_public_sample(samples, AttemptPublicSample {
                    command_id,
                    operation,
                    attempted_ns: attempted,
                    review_deadline_ns: deadline,
                    regime,
                    delay_ns,
                    public_event: AttemptPublicEvent::ReviewDeadline,
                    event_delay_bounds_ns: Some((delay_ns, delay_ns)),
                    matched_result: results_before_event.remove(&command_id),
                    origin: pending.origin.clone(),
                    event_through: watermark(),
                    retained_through: watermark(),
                });
                return false;
            }
            let Some((public_event, physical_range, delay_ns)) = arrival.as_ref().and_then(|(received, event, range)| {
                received.checked_sub(attempted).map(|delay_ns| (event, *range, delay_ns))
            }) else {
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
                matched_result: results_before_event.remove(&command_id),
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
    #[serde(default)]
    requests_ready: Option<[bool; 2]>,
    #[serde(default)]
    wal_position: Option<mm_core::journal::ReadPosition>,
    statistics: MarketStatistics,
    execution: ExecutionStatistics,
    #[serde(default)]
    attempt_public_evidence: AttemptPublicEvidence,
    windows: OperatingWindows,
    #[serde(default)]
    inventory_exits: InventoryExitStatistics,
    #[serde(default)]
    terminal_disposal: Option<TerminalDisposalObservation>,
    constraints: Option<OperatingConstraints>,
    published: Option<PublishedIdentity>,
    #[serde(default)]
    solution: Option<Solution>,
    #[serde(default)]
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
        law: Option<(&Model, &str)>,
        authorization: Option<&OperatingAuthorization>,
        imbalance_levels: usize,
        money_scale: f64,
    ) -> Result<()> {
        let hash = mm_core::journal::parse_hex(&cut.chain_hash).ok_or("invalid learner WAL hash")?;
        let position = self.position.take();
        let mut wal_position = self.wal_position.take();
        let statistics = &mut self.statistics;
        let windows = &mut self.windows;
        let attempt_public_evidence = &mut self.attempt_public_evidence;
        let inventory_exits = &mut self.inventory_exits;
        let terminal_disposal = &mut self.terminal_disposal;
        let constraints = &mut self.constraints;
        let mut failure = None;
        let review_seconds = authorization.map(|a| a.review_seconds);
        let mut visit = |sequence: u64, hash: [u8; 32], _pos, before: &State, event: &Event, after: &State| -> Result<()> {
            attempt_public_evidence.observe(sequence, hash, before, event, after);
            inventory_exits.observe(before, after, event);
            TerminalDisposalObservation::observe(terminal_disposal, before, after, event);
            if let Some((model, _)) = law {
                let sha = model.market.parameters_sha256.as_str();
                if statistics.law_sha256.as_deref() != Some(sha) {
                    statistics.reset(sha.to_owned());
                }
                if let Err(reason) = statistics.observe(model, sha, before, after, event, review_seconds, imbalance_levels) {
                    failure.get_or_insert(reason);
                }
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
    /// Consume the Trader's learning records after the stored watermark.
    fn consume_learning(&mut self, directory: &Path, tick: i64, lot: i64) -> Result<()> {
        let previous = self.execution.through.clone();
        let mut reader = match (&previous, &self.execution.learning_bookmark) {
            (Some(through), Some(bookmark)) => RecordReader::resume(directory, bookmark, through)?,
            _ => RecordReader::open(directory)?,
        };
        let mut anchored = previous.is_none() || reader.watermark() == previous.as_ref();
        let Some((wal_sequence, wal_hash, _)) = &self.position else {
            return Ok(());
        };
        while let Some((through, records)) = reader.next_batch()? {
            if through.sequence > *wal_sequence {
                break;
            }
            if through.sequence == *wal_sequence && through.chain_hash != mm_core::journal::hex(wal_hash) {
                return Err("learning batch differs from the Core checkpoint".into());
            }
            if let Some(previous) = &previous {
                if through.sequence <= previous.sequence {
                    if through.sequence == previous.sequence {
                        if through != *previous {
                            return Err("learning checkpoint lineage differs from the archive".into());
                        }
                        anchored = true;
                        self.execution.learning_bookmark = reader.bookmark().cloned();
                    }
                    continue;
                }
            }
            if !anchored {
                return Err("learning archive lacks the checkpoint batch".into());
            }
            if self.execution.through.as_ref() == Some(&through) {
                continue;
            }
            for record in &records {
                self.execution.consume(record, tick, lot);
            }
            self.execution.through = Some(through);
            self.execution.learning_bookmark = reader.bookmark().cloned();
        }
        if !anchored {
            return Err("learning archive ends before the checkpoint batch".into());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- model and snapshot

fn market_law(candidate: &super::public_learner::MarketCandidate, imbalance_levels: usize) -> Result<MarketLaw> {
    let beta_min = candidate
        .parameters
        .beta
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    if !beta_min.is_finite() || beta_min <= 0.0 {
        return Err("market law has no finite decay".into());
    }
    let qualification = candidate.prospective.as_ref().map(|p| MarketQualification {
        records: p.records,
        events: p.events,
        exposure_seconds: p.exposure_seconds,
        rescaled_mean: p.rescaled_mean,
        rescaled_samples: p.rescaled_samples,
        count_calibration: p.count_calibration.clone(),
        candidate_log_likelihood: p.candidate_log_likelihood,
        reference_log_likelihood: p.reference_log_likelihood,
        scored_through: Watermark {
            sequence: p.scored_through.sequence,
            chain_sha256: p.scored_through.chain_hash.clone(),
        },
    });
    let law = MarketLaw {
        time_origin_ns: candidate.time_origin_ns,
        instrument: candidate.instrument.clone(),
        parameters: candidate.parameters.clone(),
        parameters_sha256: candidate.parameters_sha256.clone(),
        features: vec![MarketFeature::Intercept, MarketFeature::DepthImbalance { levels: imbalance_levels }],
        // Five decay times of the slowest kernel: the memory from rest is
        // then within e^{-5} of the full-history memory.
        memory_warmup_seconds: 5.0 / beta_min,
        trained_through: Watermark {
            sequence: candidate.trained_through.sequence,
            chain_sha256: candidate.trained_through.chain_hash.clone(),
        },
        qualification,
    };
    law.validate()?;
    Ok(law)
}

fn quantile_edges(values: &mut Vec<f64>, bins: usize) -> Vec<f64> {
    values.sort_by(f64::total_cmp);
    let mut edges = Vec::new();
    for k in 1..bins {
        let index = ((values.len() - 1) as f64 * k as f64 / bins as f64).round() as usize;
        let edge = values[index];
        if edges.last().is_none_or(|last: &f64| edge > *last) {
            edges.push(edge);
        }
    }
    edges
}

/// The reduced state space from the sampled market states.
fn build_space(stats: &MarketStatistics, authorization: &OperatingAuthorization, remaining_seconds: f64) -> Result<StateSpace> {
    let samples = &stats.samples.items;
    if samples.len() < MINIMUM_SAMPLES {
        return Err(format!("{} market samples; {MINIMUM_SAMPLES} needed", samples.len()));
    }
    let mut imbalance: Vec<f64> = samples.iter().map(|s| s.imbalance).collect();
    let mut buy: Vec<f64> = samples.iter().map(|s| s.rates[0]).collect();
    let mut sell: Vec<f64> = samples.iter().map(|s| s.rates[1]).collect();
    let mut spread: Vec<f64> = samples.iter().map(|s| s.spread_ticks as f64).collect();
    let space_bins = |values: &mut Vec<f64>, n: usize| Bins { edges: quantile_edges(values, n) };
    let imbalance_bins = space_bins(&mut imbalance, 5);
    let buy_bins = space_bins(&mut buy, 4);
    let sell_bins = space_bins(&mut sell, 4);
    let spread_bins = Bins {
        edges: quantile_edges(&mut spread, 3).into_iter().map(|e| e.floor() + 0.5).collect(),
    };
    let coordinates = |imbalance, buy, sell, spread: i64| -> Result<MarketBins> {
        Ok(MarketBins {
            imbalance: imbalance_bins.bin(imbalance)?,
            buy_rate: buy_bins.bin(buy)?,
            sell_rate: sell_bins.bin(sell)?,
            spread: spread_bins.bin(spread as f64)?,
        })
    };
    // Means per bin.
    struct Accumulator {
        n: u64,
        h: Vec<Vec<f64>>,
        features: Vec<f64>,
        spread: f64,
        mark: f64,
        depth: [f64; 2],
        gap: [f64; 2],
        next_depth: [f64; 2],
    }
    let mut bins = BTreeMap::new();
    for s in samples {
        let cell = coordinates(s.imbalance, s.rates[0], s.rates[1], s.spread_ticks)?;
        let slot = bins.entry(cell).or_insert_with(|| Accumulator {
            n: 0,
            h: s.memory_h.iter().map(|row| vec![0.0; row.len()]).collect(),
            features: vec![0.0; s.features.len()],
            spread: 0.0,
            mark: 0.0,
            depth: [0.0; 2],
            gap: [0.0; 2],
            next_depth: [0.0; 2],
        });
        slot.n += 1;
        for (row, source) in slot.h.iter_mut().zip(&s.memory_h) {
            for (v, x) in row.iter_mut().zip(source) {
                *v += x;
            }
        }
        for (v, x) in slot.features.iter_mut().zip(&s.features) {
            *v += x;
        }
        slot.spread += s.spread_ticks as f64;
        slot.mark += s.mark_ticks as f64;
        for k in 0..2 {
            slot.depth[k] += s.depth_lots[k] as f64;
            slot.gap[k] += s.next_gap_ticks[k] as f64;
            slot.next_depth[k] += s.next_depth_lots[k] as f64;
        }
    }
    // Mark variance per bin.
    let mut variance = BTreeMap::<MarketBins, (f64, f64, u64)>::new();
    for (imb, b, c, sp, d2, dt) in &stats.mark_increments.items {
        if *dt > 0.0 {
            let cell = variance.entry(coordinates(*imb, *b, *c, *sp)?).or_default();
            cell.0 += d2;
            cell.1 += dt;
            cell.2 += 1;
        }
    }
    let representative = |acc: &Accumulator, (d2, dt, increments): (f64, f64, u64)| -> MarketRepresentative {
        let n = acc.n as f64;
        let rate = d2 / dt;
        // Poisson-style relative uncertainty of a variance estimate from the
        // increments counted in the bin.
        let half = rate * (2.0 / increments as f64).sqrt();
        MarketRepresentative {
            memory_h: acc.h.iter().map(|row| row.iter().map(|v| v / n).collect()).collect(),
            features: acc.features.iter().map(|v| v / n).collect(),
            spread_ticks: (acc.spread / n).round().max(1.0) as i64,
            mark_ticks: (acc.mark / n).round().max(1.0) as i64,
            depth_lots: [(acc.depth[0] / n).round() as i64, (acc.depth[1] / n).round() as i64],
            next_gap_ticks: [(acc.gap[0] / n).round().max(1.0) as i64, (acc.gap[1] / n).round().max(1.0) as i64],
            next_depth_lots: [(acc.next_depth[0] / n).round() as i64, (acc.next_depth[1] / n).round() as i64],
            mark_variance_ticks2_per_second: Interval { lower: (rate - half).max(0.0), upper: rate + half },
            observations: acc.n,
        }
    };
    let mut transition_covered = vec![false; imbalance_bins.count()];
    for (before, _) in &stats.imbalance_pairs.items {
        transition_covered[imbalance_bins.bin(*before)?] = true;
    }
    let mut observed_market_bins = Vec::new();
    let mut representatives = Vec::new();
    for (cell, accumulator) in bins {
        if transition_covered[cell.imbalance] && let Some(mark) = variance.get(&cell) {
            observed_market_bins.push(cell);
            representatives.push(representative(&accumulator, *mark));
        }
    }
    if observed_market_bins.is_empty() {
        return Err("no joint market cell has market, mark and transition evidence".into());
    }
    // Queue classes: the external depth at the touch gives the ahead buckets.
    let mut depths: Vec<f64> = samples
        .iter()
        .flat_map(|s| [s.depth_lots[0] as f64, s.depth_lots[1] as f64])
        .filter(|d| *d > 0.0)
        .collect();
    let ahead_edges: Vec<i64> = quantile_edges(&mut depths, 3)
        .into_iter()
        .map(|e| e.ceil() as i64)
        .filter(|e| *e > 0)
        .collect();
    let mut ahead_edges = ahead_edges;
    ahead_edges.dedup();
    let mut representative_ahead = Vec::with_capacity(ahead_edges.len() + 1);
    let mut lower = 0i64;
    for edge in &ahead_edges {
        representative_ahead.push((lower + edge) / 2);
        lower = *edge;
    }
    representative_ahead.push(lower + (lower / 2).max(1));
    // The representative resting order: the inventory grid step.
    let queue = QueueClasses {
        ahead_edges_lots: ahead_edges,
        representative_ahead_lots: representative_ahead,
        representative_order_lots: authorization.inventory_grid_lots,
    };
    // Terminal grid: geometric from one review up to the remaining time.
    let mut grid = vec![0.0];
    let mut t = authorization.review_seconds;
    while t < remaining_seconds && grid.len() < 24 {
        grid.push(t);
        t *= 2.0;
    }
    if remaining_seconds > *grid.last().expect("origin") {
        grid.push(remaining_seconds);
    }
    let space = StateSpace {
        inventory: InventoryAxis {
            step_lots: authorization.inventory_grid_lots,
            half_points: authorization.inventory_grid_half_points,
        },
        imbalance: imbalance_bins,
        buy_rate: buy_bins,
        sell_rate: sell_bins,
        spread: spread_bins,
        queue,
        observed_market_bins,
        representatives,
        review_seconds: authorization.review_seconds,
        terminal_grid_seconds: grid,
    };
    space.validate()?;
    Ok(space)
}

/// Imbalance transition weights per bin after one review.
fn imbalance_transitions(stats: &MarketStatistics, space: &StateSpace) -> Result<Vec<Vec<f64>>> {
    let n = space.imbalance.count();
    let mut counts = vec![vec![0.0f64; n]; n];
    for (before, after) in &stats.imbalance_pairs.items {
        counts[space.imbalance.bin(*before)?][space.imbalance.bin(*after)?] += 1.0;
    }
    counts
        .into_iter()
        .map(|row| {
            let total: f64 = row.iter().sum();
            if total <= 0.0 {
                return Err("imbalance transition row has no covered observations".into());
            }
            Ok(row.into_iter().map(|c| c / total).collect())
        })
        .collect()
}

struct ChainContext<'a> {
    model: &'a Model,
    space: &'a StateSpace,
    transitions: Vec<Vec<f64>>,
    money_per_lot_tick: f64,
    maker_fee_rate: f64,
    margin_rate: f64,
    buy_channel: usize,
    sell_channel: usize,
    amend_loses_priority: bool,
}

struct AbstractAction {
    label: String,
    orders: Vec<KernelOrder>,
    requests: f64,
    operation: Option<CommandOperation>,
    amend_target_side: Option<i8>,
}

impl ChainContext<'_> {
    fn touch(&self, representative: &MarketRepresentative) -> Touch {
        let bid = representative.mark_ticks - representative.spread_ticks / 2;
        Touch {
            bid_ticks: bid,
            ask_ticks: bid + representative.spread_ticks,
            depth_lots: representative.depth_lots,
            next_gap_ticks: representative.next_gap_ticks,
            next_depth_lots: representative.next_depth_lots,
            mark_ticks: representative.mark_ticks,
        }
    }
    /// The representative orders of the queue classes.
    fn orders(&self, state: &ReducedState, touch: &Touch) -> Vec<KernelOrder> {
        let mut orders = Vec::new();
        for (side, class) in [(1i8, state.bid_class), (-1i8, state.ask_class)] {
            if class == QueueClasses::NONE {
                continue;
            }
            let side_index = if side > 0 { 0 } else { 1 };
            let touch_price = if side > 0 { touch.bid_ticks } else { touch.ask_ticks };
            let (price, ahead) = match self.space.queue.ahead_of(class) {
                Some(ahead) => (touch_price, ahead as f64),
                None => (
                    touch_price - i64::from(side) * touch.next_gap_ticks[side_index],
                    touch.next_depth_lots[side_index] as f64,
                ),
            };
            orders.push(KernelOrder {
                order_id: Some(if side > 0 { 1 } else { 2 }),
                side,
                price_ticks: price,
                remaining_lots: self.space.queue.representative_order_lots,
                ahead_lots: Interval::point(ahead),
                active_after_seconds: 0.0,
                inactive_from_seconds: None,
            });
        }
        orders
    }
    fn abstract_actions(&self, state: &ReducedState, touch: &Touch, orders: &[KernelOrder]) -> Vec<AbstractAction> {
        let mut actions = vec![AbstractAction {
            label: "keep".into(),
            orders: orders.to_vec(),
            requests: 0.0,
            operation: None,
            amend_target_side: None,
        }];
        for (side, class) in [(1i8, state.bid_class), (-1i8, state.ask_class)] {
            let side_index = if side > 0 { 0 } else { 1 };
            let touch_price = if side > 0 { touch.bid_ticks } else { touch.ask_ticks };
            let name = if side > 0 { "bid" } else { "ask" };
            if class == QueueClasses::NONE {
                let mut with_post = orders.to_vec();
                with_post.push(KernelOrder {
                    order_id: None,
                    side,
                    price_ticks: touch_price,
                    remaining_lots: self.space.queue.representative_order_lots,
                    ahead_lots: Interval::point(touch.depth_lots[side_index] as f64),
                    active_after_seconds: 0.0,
                    inactive_from_seconds: None,
                });
                actions.push(AbstractAction {
                    label: format!("post-{name}-join"),
                    orders: with_post,
                    requests: 1.0,
                    operation: Some(CommandOperation::Post),
                    amend_target_side: None,
                });
                let mut behind = orders.to_vec();
                behind.push(KernelOrder {
                    order_id: None,
                    side,
                    price_ticks: touch_price - i64::from(side) * touch.next_gap_ticks[side_index],
                    remaining_lots: self.space.queue.representative_order_lots,
                    ahead_lots: Interval::point(touch.next_depth_lots[side_index] as f64),
                    active_after_seconds: 0.0,
                    inactive_from_seconds: None,
                });
                actions.push(AbstractAction {
                    label: format!("post-{name}-behind"),
                    orders: behind,
                    requests: 1.0,
                    operation: Some(CommandOperation::Post),
                    amend_target_side: None,
                });
            } else {
                let mut without = orders.to_vec();
                if let Some(order) = without.iter_mut().find(|order| order.side == side) {
                    order.inactive_from_seconds = Some(0.0);
                }
                if self.amend_loses_priority
                    && let Some(existing) = orders.iter().find(|order| order.side == side)
                {
                    let behind_price = touch_price - i64::from(side) * touch.next_gap_ticks[side_index];
                    for (target, price, depth) in [
                        ("join", touch_price, touch.depth_lots[side_index]),
                        ("behind", behind_price, touch.next_depth_lots[side_index]),
                    ] {
                        if price <= 0 || price == existing.price_ticks {
                            continue;
                        }
                        let mut amended: Vec<_> = orders.iter().filter(|order| order.side != side).cloned().collect();
                        amended.push(KernelOrder {
                            price_ticks: price,
                            ahead_lots: Interval::point(depth as f64),
                            ..existing.clone()
                        });
                        actions.push(AbstractAction {
                            label: format!("amend-{name}-{target}"),
                            orders: amended,
                            requests: 1.0,
                            operation: Some(CommandOperation::Amend),
                            amend_target_side: Some(side),
                        });
                    }
                }
                actions.push(AbstractAction {
                    label: format!("cancel-{name}"),
                    orders: without,
                    requests: 1.0,
                    operation: Some(CommandOperation::Cancel),
                    amend_target_side: None,
                });
            }
        }
        actions
    }
    fn classify(&self, orders: &[KernelOrder], side: i8, touch_ticks: i64) -> std::ops::RangeInclusive<usize> {
        self.space.classify(
            side,
            touch_ticks,
            orders.iter().filter(|o| o.side == side && o.remaining_lots > 0).map(|o| (o.price_ticks, o.ahead_lots)),
        )
    }
    fn chain_action(
        &self,
        evaluator: &mut kernel::Evaluator,
        action: AbstractAction,
        state: &ReducedState,
        touch: &Touch,
        representative: &MarketRepresentative,
        inventory_lots: i64,
        horizon_seconds: f64,
    ) -> Result<ChainAction> {
        let AbstractAction { label, orders, requests, operation, amend_target_side } = action;
        let order_lots: i64 = orders.iter().map(|o| o.remaining_lots).sum();
        let capital_money = (inventory_lots.abs() + order_lots) as f64 * representative.mark_ticks as f64 * self.money_per_lot_tick * self.margin_rate;
        let input = KernelInput {
            law: &self.model.market,
            execution: &self.model.execution,
            memory_h: &representative.memory_h,
            features: &representative.features,
            inventory_lots,
            touch: touch.clone(),
            orders: orders.clone(),
            horizon_seconds,
            funding_at_horizon: None,
            money_per_lot_tick: self.money_per_lot_tick,
            maker_fee_rate: self.maker_fee_rate,
            mark_variance_ticks2_per_second: representative.mark_variance_ticks2_per_second,
            capital_money,
            requests,
        };
        let mut inputs = vec![input];
        if requests > 0.0 {
            let mut unchanged = inputs[0].clone();
            unchanged.orders = self.orders(state, touch);
            let open_lots: i64 = unchanged.orders.iter().map(|order| order.remaining_lots).sum();
            unchanged.capital_money = (inventory_lots.abs() + open_lots) as f64
                * representative.mark_ticks as f64 * self.money_per_lot_tick * self.margin_rate;
            if let Some(side) = amend_target_side {
                let mut terminated = unchanged.clone();
                terminated.orders.retain(|order| order.side != side);
                let open_lots: i64 = terminated.orders.iter().map(|order| order.remaining_lots).sum();
                terminated.capital_money = (inventory_lots.abs() + open_lots) as f64
                    * representative.mark_ticks as f64 * self.money_per_lot_tick * self.margin_rate;
                inputs.push(terminated);
            }
            inputs.push(unchanged);
        }
        let partition = evaluator.evaluate_alternatives(&inputs, false)?;
        let rows = &partition[0];
        let imbalance_bin = self.space.market_bins(state.market).imbalance;
        let mut reward = [0.0; COMPONENTS];
        let mut reward_half = [0.0; COMPONENTS];
        let mut holding = 0.0;
        let mut chain_rows = Vec::with_capacity(rows.len());
        for (row_index, row) in rows.iter().enumerate() {
            let p = row.probability.midpoint();
            if p <= 0.0 {
                continue;
            }
            let mut weights = vec![Interval::point(1.0)];
            if let Some(operation) = operation {
                let effect = self.model.execution.command_effect(operation, row)?;
                weights[0] = effect.applied;
                if operation == CommandOperation::Amend {
                    weights.push(effect.old_generation_terminated);
                }
                weights.push(effect.rejected);
            }
            if weights.len() != partition.len()
                || weights.iter().any(|weight| weight.lower != weight.upper)
            {
                return Err("Unknown: point SMDP requires identified conditional command weights".into());
            }
            // Successor market bin from the memory after the step.
            let rates = row.successor_rates(&inputs[0])?;
            let spread_after = row.ask_after_ticks - row.bid_after_ticks;
            let spread = self.space.spread.bin(spread_after as f64)?;
            let buy_bins = self.space.buy_rate.support(rates[self.buy_channel])?;
            let sell_bins = self.space.sell_rate.support(rates[self.sell_channel])?;
            let mut market_distributions = Vec::new();
            for buy_rate in buy_bins {
                for sell_rate in sell_bins.clone() {
                    let mut distribution = Vec::new();
                    for (imbalance_after, &weight) in self.transitions[imbalance_bin].iter().enumerate() {
                        if weight <= 0.0 {
                            continue;
                        }
                        let market = self.space.market_index_from_bins(MarketBins {
                            imbalance: imbalance_after, buy_rate, sell_rate, spread,
                        })?;
                        distribution.push((market, weight));
                    }
                    market_distributions.push(distribution);
                }
            }
            holding += p * row.elapsed_seconds.midpoint();
            for ((branch, input), weight) in partition.iter().zip(&inputs).zip(weights) {
                let alternative = branch.get(row_index).ok_or("command branches differ in public support")?;
                if alternative.probability != row.probability
                    || alternative.event != row.event
                    || alternative.trade_lot_support != row.trade_lot_support
                    || alternative.time_support_seconds != row.time_support_seconds
                {
                    return Err("command branches differ in public support".into());
                }
                if weight.upper == 0.0 {
                    continue;
                }
                let probability = p * weight.lower;
                let mid = alternative.reward.midpoints();
                let half = alternative.reward.half_widths();
                for c in 0..COMPONENTS {
                    reward[c] += probability * mid[c];
                    reward_half[c] += probability * half[c];
                }
                let mut alternatives = Vec::new();
                for (inventory_after, orders_after) in alternative.successors(inventory_lots, &input.orders)? {
                let bids = self.classify(&orders_after, 1, row.bid_after_ticks);
                let asks = self.classify(&orders_after, -1, row.ask_after_ticks);
                let (q_index, inventory_weight) = self.space.inventory.position(inventory_after)?;
                for bid_class in bids {
                    for ask_class in asks.clone() {
                        for market_distribution in &market_distributions {
                            let mut distribution = Vec::new();
                            for (q, fraction) in [(q_index, 1.0 - inventory_weight), (q_index + 1, inventory_weight)] {
                                if fraction <= 0.0 {
                                    continue;
                                }
                                for &(market, weight) in market_distribution {
                                    let state = self.space.index(&ReducedState {
                                        inventory: q, market, bid_class, ask_class,
                                    })?;
                                    distribution.push((state, weight * fraction));
                                }
                            }
                            let total: f64 = distribution.iter().map(|&(_, weight)| weight).sum();
                            if total <= 0.0 {
                                return Err("successor has no reduced transition mass".into());
                            }
                            for (_, weight) in &mut distribution {
                                *weight /= total;
                            }
                            if !alternatives.contains(&distribution) {
                                alternatives.push(distribution);
                            }
                        }
                    }
                }
                }
                let successors = alternatives.pop().ok_or("empty successor support")?;
                chain_rows.push(ChainRow {
                    probability,
                    successors,
                    alternative_successors: alternatives,
                    elapsed_seconds: row.time_support_seconds,
                    reward: mid,
                    reward_half: half,
                });
            }
        }
        let mass: f64 = chain_rows.iter().map(|r| r.probability).sum();
        if mass <= 0.0 {
            return Err("chain action without probability mass".into());
        }
        for r in &mut chain_rows {
            r.probability /= mass;
        }
        Ok(ChainAction {
            label,
            reward,
            reward_half,
            holding_seconds: holding.max(1e-6),
            rows: chain_rows,
        })
    }
}

struct Solved {
    space: StateSpace,
    solution: Solution,
    /// Terminal correction b_T per grid point.
    terminal: Vec<Vec<Option<Point>>>,
    residual: Point,
    /// Largest expected number of steps to the reference state (average
    /// reward).
    amplification: f64,
    inventory_exit_seconds: Option<f64>,
}

#[derive(Default)]
struct ChainCache {
    basis: Option<String>,
    markets: Vec<Option<CachedMarketRows>>,
}

struct CachedMarketRows {
    representative: MarketRepresentative,
    imbalance_weights: Vec<f64>,
    actions: Vec<Vec<ChainAction>>,
}

fn solve_snapshot(
    model: &Model,
    stats: &MarketStatistics,
    authorization: &OperatingAuthorization,
    constraints: &OperatingConstraints,
    contract: &mm_core::contracts::Contract,
    remaining_seconds: f64,
    previous: Option<&Solution>,
    cache: &mut ChainCache,
) -> Result<Solved> {
    let space = build_space(stats, authorization, remaining_seconds)?;
    let transitions = imbalance_transitions(stats, &space)?;
    let units = contract.units();
    let money_scale = 10_f64.powi(i32::from(contract.money_decimals));
    let fee = contract.fee_schedule.as_ref().ok_or("contract lacks a fee schedule")?;
    let (margin_numerator, margin_denominator) = contract.initial_margin_rate();
    let context = ChainContext {
        model,
        space: &space,
        transitions,
        money_per_lot_tick: contract.notional(units.tick, units.lot)? as f64 / money_scale,
        maker_fee_rate: fee.maker_fee_millibp as f64 / mm_core::contracts::FEE_RATE_DENOMINATOR as f64,
        margin_rate: margin_numerator as f64 / margin_denominator as f64,
        buy_channel: model.market.channel_for_aggressor(1)?,
        sell_channel: model.market.channel_for_aggressor(-1)?,
        amend_loses_priority: contract.capabilities.amend_loses_priority,
    };
    let states = space.count();
    let execution_basis = &model.execution;
    let basis = fingerprint(&(
        SNAPSHOT_SCHEMA_VERSION,
        &space.inventory, &space.imbalance, &space.buy_rate, &space.sell_rate,
        &space.spread, &space.queue, &space.observed_market_bins, space.review_seconds, &model.market.parameters_sha256,
        execution_basis.service_fraction,
        execution_basis.touch_shift_rates, execution_basis.touch_shift_up_fraction,
        contract,
    ))?;
    let reuse_policy = cache.basis.as_deref() == Some(basis.as_str());
    if !reuse_policy {
        cache.basis = Some(basis);
        cache.markets = (0..space.market_count()).map(|_| None).collect();
    }
    let mut chain = Chain { actions: Vec::with_capacity(states) };
    let mut terminal = Vec::with_capacity(states);
    let mut evaluators: Vec<Option<kernel::Evaluator>> = (0..space.market_count()).map(|_| None).collect();
    let reusable_markets: Vec<bool> = cache.markets.iter().enumerate().map(|(market, cached)| {
        let imbalance = space.market_bins(market).imbalance;
        cached.as_ref().is_some_and(|rows| {
            rows.representative == space.representatives[market]
                && rows.imbalance_weights == context.transitions[imbalance]
        })
    }).collect();
    let mut market_offsets = vec![0; space.market_count()];
    for index in 0..states {
        let state = space.decode(index);
        let representative = &space.representatives[state.market];
        let touch = context.touch(representative);
        let orders = context.orders(&state, &touch);
        let inventory_lots = space.inventory.lots_at(state.inventory);
        let probe = KernelInput {
            law: &model.market,
            execution: &model.execution,
            memory_h: &representative.memory_h,
            features: &representative.features,
            inventory_lots,
            touch: touch.clone(),
            orders: Vec::new(),
            horizon_seconds: space.review_seconds,
            funding_at_horizon: None,
            money_per_lot_tick: context.money_per_lot_tick,
            maker_fee_rate: context.maker_fee_rate,
            mark_variance_ticks2_per_second: representative.mark_variance_ticks2_per_second,
            capital_money: 0.0,
            requests: 0.0,
        };
        let evaluator = match &mut evaluators[state.market] {
            Some(evaluator) => evaluator,
            slot @ None => slot.insert(kernel::Evaluator::new(&probe)?),
        };
        // The reduced market representative has no qualified disposal law.
        // Only flat inventory with no modeled order obligation settles here.
        terminal.push(
            (inventory_lots == 0
                && state.bid_class == QueueClasses::NONE
                && state.ask_class == QueueClasses::NONE)
                .then_some([0.0; COMPONENTS]),
        );
        if reusable_markets[state.market] {
            let rows = cache.markets[state.market].as_ref().ok_or("missing cached market rows")?;
            let offset = &mut market_offsets[state.market];
            chain.actions.push(rows.actions.get(*offset).ok_or("incomplete cached market rows")?.clone());
            *offset += 1;
            continue;
        }
        let mut actions = Vec::new();
        for action in context.abstract_actions(&state, &touch, &orders) {
            let keep = action.requests == 0.0;
            match context.chain_action(evaluator, action, &state, &touch, representative, inventory_lots, space.review_seconds) {
                Ok(action) => actions.push(action),
                Err(reason) => {
                    if keep {
                        return Err(format!("state {index} keep action: {reason}"));
                    }
                }
            }
        }
        chain.actions.push(actions);
    }
    // Reference state: flat inventory, the most observed market bin, no orders.
    let reference_market = space
        .representatives
        .iter()
        .enumerate()
        .max_by_key(|(_, r)| r.observations)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let reference = space.index(&ReducedState {
        inventory: space.inventory.half_points,
        market: reference_market,
        bid_class: QueueClasses::NONE,
        ask_class: QueueClasses::NONE,
    })?;
    if chain.actions.iter().flatten()
        .flat_map(|action| &action.rows)
        .any(|row| !row.alternative_successors.is_empty())
    {
        return Err("continuation transition probabilities are unresolved".into());
    }
    let previous = if reuse_policy { previous } else { None };
    let solution = mm_core::control::solve::solve(&chain, constraints, reference, 1e-6, 400, 30, previous)?;
    if !solution.converged {
        return Err("relative-value solve did not converge".into());
    }
    let steps = mm_core::control::solve::reference_hitting_steps(
        &chain, &solution.policy, reference, 4000,
    )?.ok_or("reference hitting-time bound unavailable")?;
    let flat = space.inventory.half_points;
    let exit = mm_core::control::solve::expected_seconds_to(
        &chain, &solution.policy, |state| space.decode(state).inventory == flat, 4000,
    )?;
    let extreme = |t: &Vec<f64>| -> f64 {
        (0..states)
            .filter(|s| {
                let q = space.decode(*s).inventory;
                q == 0 || q + 1 == space.inventory.count()
            })
            .map(|s| t[s])
            .fold(0.0, f64::max)
    };
    let inventory_exit_seconds = exit.as_ref().map(extreme);
    let mut actions_at = |index, remaining: f64| -> Result<Vec<ChainAction>> {
        let state = space.decode(index);
        let representative = &space.representatives[state.market];
        let touch = context.touch(representative);
        let orders = context.orders(&state, &touch);
        let inventory_lots = space.inventory.lots_at(state.inventory);
        let evaluator = evaluators[state.market].as_mut().ok_or("missing market evaluator")?;
        chain.actions[index].iter().map(|available| {
            if remaining >= space.review_seconds {
                return Ok(available.clone());
            }
            let action = context.abstract_actions(&state, &touch, &orders)
                .into_iter().find(|action| action.label == available.label)
                .ok_or("finite-horizon action missing from the active set")?;
            context.chain_action(
                evaluator, action, &state, &touch, representative, inventory_lots,
                remaining.min(space.review_seconds),
            )
        }).collect()
    };
    let (mut values, approximation) = mm_core::control::solve::evaluate_terminal_grid(
        states, &space.terminal_grid_seconds, &terminal, &solution.policy, &mut actions_at,
    )?;
    if values.iter().skip(1).flatten().all(Option::is_none) {
        return Err("terminal correction has no supported positive-time states".into());
    }
    for (layer, time) in values.iter_mut().zip(&space.terminal_grid_seconds) {
        for (point, relative) in layer.iter_mut().zip(&solution.relative) {
            let Some(point) = point else { continue };
            for component in 0..COMPONENTS {
                point[component] -= solution.gain[component] * time + relative[component];
            }
        }
    }
    let amplification = steps.iter().copied().fold(1.0, f64::max);
    let residual = std::array::from_fn(|c| solution.residual[c] + approximation[c]);
    // Keep at most this one review chain. Large spaces use the existing
    // uncached solve to avoid doubling resident transition memory.
    let cached_weight_limit = 500_000;
    let mut successor_weights = 0;
    let too_large = chain.actions.iter().flatten().flat_map(|action| &action.rows).any(|row| {
        successor_weights += row.successors.len()
            + row.alternative_successors.iter().map(Vec::len).sum::<usize>();
        successor_weights > cached_weight_limit
    });
    if too_large {
        cache.markets.iter_mut().for_each(|slot| *slot = None);
    } else {
        let mut updated: Vec<CachedMarketRows> = space.representatives.iter().enumerate().map(|(market, representative)| {
            let imbalance = space.market_bins(market).imbalance;
            CachedMarketRows {
                representative: representative.clone(),
                imbalance_weights: context.transitions[imbalance].clone(),
                actions: Vec::new(),
            }
        }).collect();
        for (index, actions) in chain.actions.into_iter().enumerate() {
            updated[space.decode(index).market].actions.push(actions);
        }
        cache.markets = updated.into_iter().map(Some).collect();
    }
    Ok(Solved {
        space,
        solution,
        terminal: values,
        residual,
        amplification,
        inventory_exit_seconds,
    })
}


fn snapshot_from(
    solved: &Solved,
    model_sha256: &str,
    authorization_sha256: &str,
    constraints: &OperatingConstraints,
    eligibility: OperatingEligibility,
    now_ns: u64,
    valid_seconds: f64,
    expires_ns: u64,
    evidence_through: Watermark,
    notes: Vec<String>,
    coverage: (u64, usize),
) -> Result<ControlSnapshot> {
    let space = &solved.space;
    let states = space.count();
    let half = [0.0; COMPONENTS];
    let classes = space.queue.count();
    let mut amplified = solved.residual;
    for component in &mut amplified {
        *component *= solved.amplification;
    }
    let relative = ValueTable::new(&solved.solution.relative, &vec![amplified; states])?;
    // Record an empirical interpolation diagnostic over every published layer.
    let mut interpolation = [0.0f64; COMPONENTS];
    let relative_points: Vec<_> = solved.solution.relative.iter().copied().map(Some).collect();
    for grid in std::iter::once(&relative_points).chain(&solved.terminal) {
        for q in 1..space.inventory.count().saturating_sub(1) {
            for market in 0..space.market_count() {
                for bid_class in 0..classes {
                    for ask_class in 0..classes {
                        let at = |inventory| space.index(&ReducedState { inventory, market, bid_class, ask_class });
                        let (lo, mid, hi) = (at(q - 1)?, at(q)?, at(q + 1)?);
                        let (Some(lo), Some(mid), Some(hi)) = (grid[lo], grid[mid], grid[hi]) else {
                            continue;
                        };
                        for c in 0..COMPONENTS {
                            let second = (hi[c] - 2.0 * mid[c] + lo[c]).abs();
                            interpolation[c] = interpolation[c].max(second / 8.0);
                        }
                    }
                }
            }
        }
    }
    let terminal_half = vec![solved.residual; states];
    let mut terminal_tables = Vec::with_capacity(solved.terminal.len());
    let mut terminal_unknown = Vec::with_capacity(solved.terminal.len());
    for layer in &solved.terminal {
        let mut unknown = Vec::new();
        let points: Vec<_> = layer.iter().enumerate().map(|(index, point)| {
            point.unwrap_or_else(|| {
                unknown.push(index);
                [0.0; COMPONENTS]
            })
        }).collect();
        terminal_tables.push(ValueTable::new(&points, &terminal_half)?);
        terminal_unknown.push(unknown);
    }
    let gain = ValueVector::from_midpoints(&solved.solution.gain, &half)?;
    let policy: Vec<u8> = solved.solution.policy.iter().map(|a| (*a).min(255) as u8).collect();
    let snapshot = ControlSnapshot {
        sha256_cache: std::sync::OnceLock::new(),
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        model_sha256: model_sha256.to_owned(),
        authorization_sha256: authorization_sha256.to_owned(),
        published_at_ns: now_ns,
        valid_until_ns: now_ns.saturating_add((valid_seconds * 1e9) as u64).min(expires_ns),
        expires_ns,
        evidence_through,
        space: solved.space.clone(),
        gain,
        relative,
        terminal: terminal_tables,
        terminal_unknown,
        policy_sha256: fingerprint(&policy)?,
        policy,
        constraints: constraints.clone(),
        calibration: CalibrationEvidence {
            residual: solved.residual,
            interpolation_half_widths: interpolation,
            coverage_observations: coverage.0,
            market_bins_observed: coverage.1,
            improvements: solved.solution.improvements,
            converged: solved.solution.converged,
            error_amplification: solved.amplification,
            reference_reachable: true,
            inventory_exit_seconds: solved.inventory_exit_seconds,
            notes,
        },
        eligibility,
    };
    snapshot.validate()?;
    let _ = snapshot.sha256()?;
    Ok(snapshot)
}

#[derive(Serialize)]
struct Status<'a> {
    contract: &'a str,
    wal_sequence: Option<u64>,
    market_samples: usize,
    market_samples_seen: u64,
    law_sha256: Option<&'a str>,
    execution_fills: u64,
    execution_service_samples: usize,
    execution_latency_samples: usize,
    cancel_confirmation_samples: usize,
    amend_confirmation_samples: usize,
    post_confirmation_quantiles_seconds: Option<Interval>,
    cancel_confirmation_quantiles_seconds: Option<Interval>,
    amend_confirmation_quantiles_seconds: Option<Interval>,
    confirmations_without_acquisition_time: u64,
    command_effect_counts: [[u64; 5]; 3],
    attempt_public_samples: usize,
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
    fill_outcomes: usize,
    pending_markout_fills: usize,
    maker_markouts_by_side_and_horizon: &'a [[MarkoutSummary; 4]; 2],
    unavailable_markouts_by_horizon: [u64; 4],
    inventory_exits: &'a InventoryExitStatistics,
    terminal_disposal: Option<&'a TerminalDisposalObservation>,
    published_model: Option<&'a str>,
    published_snapshot: Option<&'a str>,
    last_refusal: Option<&'a str>,
    last_solve_seconds: Option<f64>,
}

/// The control Learner. Returns when a failure ends this worker.
pub fn serve(config: &ConfigFile, poll: Duration) -> Result<()> {
    config.validate()?;
    let policy = config.model_lifecycle.as_ref().ok_or("missing model lifecycle policy")?;
    let public = config.public_learning.as_ref().ok_or("control learner requires the public learner")?;
    let directory = &policy.learner_directory;
    if poll.is_zero() {
        return Err("invalid learner polling interval".into());
    }
    fs::create_dir_all(directory).map_err(|e| format!("{}: {e}", directory.display()))?;
    let _lock = super::public_learner::lock_checkpoint(directory)?;
    lower_priority();
    let contract = identity(policy, &config.binding)?;
    let contract_sha256 = fingerprint(&config.binding.contract)?;
    let authorization_sha256 = fingerprint(&config.core.mandate)?;
    let mut current = LearnerState::restore(directory, &contract)?;
    let index = crate::daemon::state_dir(config).join("learning");
    let units = *config.binding.contract.units();
    let money_scale = 10_f64.powi(i32::from(config.binding.contract.money_decimals));
    let mut learning_at = Instant::now() - LEARNING_POLL;
    let mut saved_at = Instant::now();
    let mut last_solve_seconds = None;
    let mut chain_cache = ChainCache::default();
    let mut model: Option<(Model, String)> = None;
    loop {
        let authorization = config.core.mandate.operating.as_ref();
        // The committed public law.
        let committed = super::public_learner::Committed::read(public).ok();
        let candidate = committed.as_ref().and_then(|c| c.incumbent());
        if let Some(candidate) = candidate {
            let needs_model = model.as_ref().is_none_or(|(m, _)| m.market.parameters_sha256 != candidate.parameters_sha256);
            if needs_model {
                let built = (|| -> Result<Model> {
                    let market = market_law(candidate, public.imbalance_levels)?;
                    let (seq, hash) = current.position.as_ref().map(|p| (p.0, mm_core::journal::hex(&p.1))).unwrap_or((0, "0".repeat(64)));
                    let through = Watermark { sequence: seq, chain_sha256: hash };
                    let execution = current.execution.law(&current.statistics, through.clone())?;
                    let expires_ns = config.core.mandate.expires_ns.ok_or("mandate lacks the authorization end T")?;
                    let m = Model::new(contract_sha256.clone(), market, execution, public.support.clone(), expires_ns, through);
                    m.validate()?;
                    Ok(m)
                })();
                match built {
                    Ok(m) => {
                        let sha = m.sha256()?;
                        model = Some((m, sha));
                    }
                    Err(reason) => current.last_refusal = Some(format!("model: {reason}")),
                }
            }
        }
        // Follow the Trader's committed cut.
        if let Some(cut) = PendingIndex::published_cut(&index)? {
            if current.position.as_ref().is_none_or(|p| p.0 < cut.sequence) {
                let law = model.as_ref().map(|(m, sha)| (m, sha.as_str()));
                if let Err(reason) = current.advance(config, &cut, law, authorization, public.imbalance_levels, money_scale) {
                    current.last_refusal = Some(format!("advance: {reason}"));
                }
            }
        }
        if learning_at.elapsed() >= LEARNING_POLL && index.is_dir() {
            if let Err(reason) = current.consume_learning(&index, units.tick, units.lot) {
                current.last_refusal = Some(format!("learning records: {reason}"));
            }
            learning_at = Instant::now();
        }
        // Publish the model (with the current execution law) and the snapshot.
        if let Some((m, _)) = &mut model
            && let Some((seq, hash, _)) = &current.position
        {
            let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
            match current.execution.law(&current.statistics, through.clone()) {
                Ok(mut execution) => {
                    // Changes to the publication cut alone carry no new
                    // execution evidence and must not churn model identity.
                    execution.evidence.through = m.execution.evidence.through.clone();
                    if execution != m.execution {
                        execution.evidence.through = through.clone();
                        let rebuilt = Model::new(contract_sha256.clone(), m.market.clone(), execution, m.support.clone(), m.expires_ns, through);
                        if rebuilt.validate().is_ok() {
                            let sha = rebuilt.sha256()?;
                            model = Some((rebuilt, sha));
                        }
                    }
                }
                Err(reason) => current.last_refusal = Some(format!("execution law: {reason}")),
            }
        }
        if let Some((m, sha)) = &model {
            let published_model = current.published.as_ref().map(|p| p.model_sha256.as_str());
            if published_model != Some(sha.as_str()) {
                publish_control(
                    &directory.join(MODEL_FILE),
                    &PublishedModel { contract: contract.clone(), model_sha256: sha.clone(), model: m.clone() },
                    MAX_PUBLICATION_BYTES,
                )?;
                current.published = Some(PublishedIdentity {
                    model_sha256: sha.clone(),
                    snapshot_sha256: None,
                });
            }
            // The snapshot: solved when the evidence and the authorization allow.
            if let (Some(authorization), Some((seq, hash, state))) = (authorization, &current.position)
                && current.statistics.law_sha256.as_deref() == Some(m.market.parameters_sha256.as_str())
                && current.statistics.samples.items.len() >= MINIMUM_SAMPLES
                && current.published.as_ref().is_some_and(|p| p.snapshot_sha256.is_none() || saved_at.elapsed() >= poll.max(Duration::from_secs(60)))
            {
                let now_ns = state.clock_ns;
                let remaining = m.expires_ns.saturating_sub(now_ns) as f64 / 1e9;
                if remaining > 0.0 {
                    let constraints = current.constraints.clone().unwrap_or(OperatingConstraints {
                        running_risk: authorization.initial_risk_multiplier,
                        resources: vec![0.0; RESOURCE_DIMENSIONS.len()],
                    });
                    let started = Instant::now();
                    let solved = solve_snapshot(
                        m, &current.statistics, authorization, &constraints, &config.binding.contract,
                        remaining, current.solution.as_ref(), &mut chain_cache,
                    );
                    last_solve_seconds = Some(started.elapsed().as_secs_f64());
                    match solved {
                        Ok(solved) => {
                            let observed_bins = solved.space.representatives.iter().filter(|r| r.observations > 0).count();
                            let coverage = (current.statistics.samples.seen, observed_bins);
                            let mut notes = vec![
                                "imbalance transitions: empirical per review from covered sampled pairs".into(),
                                "terminal boundary: zero only for flat inventory with no modeled order obligation".into(),
                                "aggregate trade price-conditional fill law is unidentified; same-price FIFO alternatives include no fill".into(),
                                "observable touch changes are modeled separately from aggregate quantity".into(),
                            ];
                            if observed_bins < solved.space.market_count() {
                                notes.push(format!(
                                    "{} of {} market bins unobserved: excluded from Trader decision support",
                                    solved.space.market_count() - observed_bins,
                                    solved.space.market_count()
                                ));
                            }
                            notes.push("finite-horizon loss-touch risk: Unknown (no qualifying conditional wealth bound)".into());
                            let operating_risk_status = state.operating_risk_status(now_ns);
                            if authorization.operating_stress.is_some() {
                                notes.push(format!("authorized operating stress: {operating_risk_status:?}"));
                            }
                            let unsupported_terminal_states = solved.terminal[0]
                                .iter()
                                .filter(|point| point.is_none())
                                .count();
                            if unsupported_terminal_states > 0 {
                                notes.push(format!(
                                    "terminal disposal: Unknown for {unsupported_terminal_states} states with unresolved inventory or order obligations"
                                ));
                            }
                            notes.push(format!(
                                "expected steps to reference: at most {:.1}", solved.amplification
                            ));
                            if let Some(seconds) = solved.inventory_exit_seconds {
                                notes.push(format!("expected inventory exit from the grid edge: {seconds:.1} s"));
                            } else {
                                notes.push("inventory exit from the grid edge unresolved under the policy".into());
                            }
                            for constraint in current.windows.persistently_violated(authorization) {
                                notes.push(format!("Current policy persistently violates {constraint} at the multiplier cap"));
                            }
                            let eligibility = OperatingEligibility {
                                statistical_scope_valid: m.market.qualification.is_some()
                                    && m.execution.qualified_at(now_ns),
                                operating_budget_valid: current.windows.budget_valid(authorization),
                                model_risk_valid: operating_risk_status.refusal().is_none(),
                                operating_risk_status,
                                snapshot_valid: true,
                                constraint_infeasible: false,
                            };
                            let snapshot = snapshot_from(
                                &solved,
                                sha,
                                &authorization_sha256,
                                &constraints,
                                eligibility,
                                now_ns,
                                authorization.evidence_window_seconds.max(60.0) * 4.0,
                                m.expires_ns,
                                Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) },
                                notes,
                                coverage,
                            );
                            match snapshot {
                                Ok(snapshot) => {
                                    let snapshot_sha = snapshot.sha256()?;
                                    publish_control(&directory.join(SNAPSHOT_FILE), &snapshot, MAX_PUBLICATION_BYTES)?;
                                    current.solution = Some(solved.solution);
                                    current.published = Some(PublishedIdentity {
                                        model_sha256: sha.clone(),
                                        snapshot_sha256: Some(snapshot_sha),
                                    });
                                    current.last_refusal = None;
                                }
                                Err(reason) => current.last_refusal = Some(format!("snapshot: {reason}")),
                            }
                        }
                        Err(reason) => current.last_refusal = Some(format!("solve: {reason}")),
                    }
                    current.save(directory, &contract)?;
                    saved_at = Instant::now();
                }
            }
        }
        if saved_at.elapsed() >= poll.max(Duration::from_secs(30)) {
            current.save(directory, &contract)?;
            saved_at = Instant::now();
        }
        let scope = config.core.mandate.identification.as_ref();
        let [trade_effects, touch_effects, coincident_effects, review_effects] =
            current.attempt_public_evidence.ordering_counts(None);
        let recent = scope.zip(current.position.as_ref()).map(|(scope, (sequence, _, state))| {
            current.attempt_public_evidence.ordering_counts(Some((
                state.clock_ns, scope.evidence_window_ns, *sequence,
            )))
        });
        let recent_effects = recent.map(|[trade, ..]| trade);
        publish(
            &directory.join(STATUS_FILE),
            &Status {
                contract: &contract,
                wal_sequence: current.position.as_ref().map(|p| p.0),
                market_samples: current.statistics.samples.items.len(),
                market_samples_seen: current.statistics.samples.seen,
                law_sha256: current.statistics.law_sha256.as_deref(),
                execution_fills: current.execution.fills,
                execution_service_samples: current.execution.service_samples.len(),
                execution_latency_samples: current.execution.timed_post_confirmations.len(),
                cancel_confirmation_samples: current.execution.timed_cancel_confirmations.len(),
                amend_confirmation_samples: current.execution.timed_amend_confirmations.len(),
                post_confirmation_quantiles_seconds: execution_quantiles(&current.execution.timed_post_confirmations),
                cancel_confirmation_quantiles_seconds: execution_quantiles(&current.execution.timed_cancel_confirmations),
                amend_confirmation_quantiles_seconds: execution_quantiles(&current.execution.timed_amend_confirmations),
                confirmations_without_acquisition_time: current.execution.confirmations_without_acquisition_time,
                command_effect_counts: std::array::from_fn(|operation| {
                    let effects = &current.execution.command_effects[operation];
                    [
                        effects.accepted.len() as u64,
                        effects.terminated.len() as u64,
                        effects.accepted_without_time,
                        effects.terminated_without_time,
                        effects.rejected,
                    ]
                }),
                attempt_public_samples: current.attempt_public_evidence.samples.len(),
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
                minimum_effect_sample_count_met: scope.zip(recent_effects).map(|(scope, counts)| {
                    counts.map(|[accepted, rejected, terminated, _]| {
                        accepted + rejected + terminated >= scope.minimum_effect_samples
                    })
                }),
                amendments_terminated: current.execution.amendments_terminated,
                unresolved_attempts: current.execution.unresolved_attempts,
                windows_completed: current.windows.completed.len(),
                constraints: current.constraints.as_ref(),
                operating_constraints_persistently_violated: config.core.mandate.operating
                    .as_ref()
                    .map(|authorization| current.windows.persistently_violated(authorization).collect())
                    .unwrap_or_default(),
                fill_outcomes: current.execution.outcomes.len(),
                pending_markout_fills: current.execution.markouts.pending.len(),
                maker_markouts_by_side_and_horizon: &current.execution.markouts.by_side_and_horizon,
                unavailable_markouts_by_horizon: current.execution.markouts.unavailable,
                inventory_exits: &current.inventory_exits,
                terminal_disposal: current.terminal_disposal.as_ref(),
                published_model: current.published.as_ref().map(|p| p.model_sha256.as_str()),
                published_snapshot: current.published.as_ref().and_then(|p| p.snapshot_sha256.as_deref()),
                last_refusal: current.last_refusal.as_deref(),
                last_solve_seconds,
            },
        )?;
        std::thread::sleep(poll.min(Duration::from_secs(5)));
    }
}
