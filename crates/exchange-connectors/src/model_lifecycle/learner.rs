//! The independent control Learner (final design §10, §11, §14.2): it tails
//! the Trader's committed Core WAL, consumes the public Learner's committed
//! market law and the Trader's own-order learning records, keeps the
//! evidence-backed reduced state space, calibrates the execution law, solves
//! the relative value of the continuation policy under the operating
//! authorization, updates the multipliers on completed evidence windows, and
//! publishes the model and the immutable control snapshot. It has no send
//! permission and never decides an order.
use super::*;
use crate::{
    daemon::ConfigFile,
    learning_store::{CoreWatermark, PendingIndex},
};
use mm_core::{
    control::{
        interval::Interval,
        kernel::{self, KernelInput, KernelOrder},
        market::{MarketState, Touch, depth_imbalance},
        model::{
            ExecutionEvidence, ExecutionLaw, MarketFeature, MarketLaw, MarketQualification,
            Model, Watermark,
        },
        reward::{CAPITAL_SECONDS, OperatingMultipliers, REQUESTS, RESOURCE_DIMENSIONS, ValueVector},
        snapshot::{
            COMPONENTS, CalibrationEvidence, ControlSnapshot, OperatingEligibility,
            SNAPSHOT_SCHEMA_VERSION, ValueContract, ValueTable,
        },
        solve::{Chain, ChainAction, ChainRow, Point, Solution},
        space::{Bins, InventoryAxis, MarketRepresentative, QueueClasses, ReducedState, StateSpace},
    },
    joint::controller::fingerprint,
    risk::OperatingAuthorization,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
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
}

pub(crate) fn read_publication(directory: &Path) -> Result<Option<Publication>> {
    let Some(published) = read_bounded::<PublishedModel>(&directory.join(MODEL_FILE), MAX_PUBLICATION_BYTES)? else {
        return Ok(None);
    };
    published.model.validate()?;
    if published.model.sha256()? != published.model_sha256 {
        return Err("published model identity differs from its content".into());
    }
    let snapshot = read_bounded::<ControlSnapshot>(&directory.join(SNAPSHOT_FILE), MAX_PUBLICATION_BYTES)?
        .filter(|snapshot| snapshot.model_sha256 == published.model_sha256);
    if let Some(snapshot) = &snapshot {
        snapshot.validate()?;
    }
    Ok(Some(Publication {
        model: published.model,
        model_sha256: published.model_sha256,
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
    fingerprint(&("control-learner-v1", policy, binding))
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
    /// Trades seen since the last ticker, by passive side (0 bid, 1 ask).
    trades_since_ticker: [bool; 2],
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
        review_seconds: f64,
        imbalance_levels: usize,
    ) -> Result<()> {
        let Event::EvidenceApplied { frame, .. } = event else {
            return Ok(());
        };
        if frame.source.starts_with("private/") || frame.source.ends_with("/transport") {
            return Ok(());
        }
        let units = after.config.contract.units();
        let market = match &mut self.market {
            Some(market) => market,
            None => self.market.insert(MarketState::new(model, model_sha256.to_owned(), frame.receive_ns)?),
        };
        for fact in &frame.facts {
            match fact {
                mm_core::input::Fact::PublicTrade(trade) => {
                    market.observe_trade(&model.market, trade, units.lot)?;
                    let passive = if trade.side > 0 { 1 } else { 0 };
                    self.trades_since_ticker[passive] = true;
                }
                mm_core::input::Fact::Ticker(ticker) => {
                    if let Some(last) = &self.last_ticker
                        && ticker.receive_ns > last.receive_ns
                    {
                        let dt = (ticker.receive_ns - last.receive_ns) as f64 / 1e9;
                        self.touch_exposure_seconds += dt;
                        if ticker.bid != last.bid && !self.trades_since_ticker[0] {
                            self.touch_shifts[0] += 1;
                            if ticker.bid > last.bid {
                                self.touch_shift_up[0] += 1;
                            }
                        }
                        if ticker.ask != last.ask && !self.trades_since_ticker[1] {
                            self.touch_shifts[1] += 1;
                            if ticker.ask < last.ask {
                                self.touch_shift_up[1] += 1;
                            }
                        }
                    }
                    self.last_ticker = Some(ticker.clone());
                    self.trades_since_ticker = [false; 2];
                }
                _ => {}
            }
        }
        let gap = after.public_sources.values().any(|s| s.identified_gap());
        if after.book.invalid.is_some() || gap || before.book.invalid.is_some() {
            market.degrade("coverage");
            self.pending_pairs.clear();
            return Ok(());
        }
        let own = after.own_displayed_bounds()?;
        market.advance(&model.market, frame.receive_ns)?;
        market.observe_book(&model.market, &after.book, &own)?;
        let Some(mark) = &after.official_mark else {
            return Ok(());
        };
        if market.degraded.is_some() {
            return Ok(());
        }
        let Ok(touch) = Touch::of_book(&after.book, &own, mark.price_atoms, units.tick, units.lot) else {
            return Ok(());
        };
        let Some(imbalance) = depth_imbalance(&after.book, imbalance_levels, &own)? else {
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
        let review_ns = (review_seconds * 1e9) as u64;
        while let Some((t, imb)) = self.pending_pairs.front().copied() {
            if now_ns >= t.saturating_add(review_ns) {
                self.pending_pairs.pop_front();
                self.imbalance_pairs.push((imb, imbalance), RESERVOIR);
            } else {
                break;
            }
        }
        if self.pending_pairs.len() < 4096 {
            self.pending_pairs.push_back((now_ns, imbalance));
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
    initial_ahead: Interval,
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

#[derive(Default, Serialize, Deserialize)]
struct ExecutionStatistics {
    tracks: BTreeMap<u64, OrderTrack>,
    /// Command id → order id for attempted posts awaiting their acknowledgement.
    attempts: BTreeMap<u64, (u64, u64)>,
    service_samples: Vec<f64>,
    latency_samples: Vec<f64>,
    fills: u64,
    partial_fills: u64,
    cancels: u64,
    rejections: u64,
    attempts_total: u64,
    exposure_seconds: f64,
    #[serde(default)]
    outcomes: VecDeque<FillOutcome>,
    through: Option<CoreWatermark>,
}

impl ExecutionStatistics {
    fn consume(&mut self, record: &serde_json::Value, tick: i64, lot: i64) {
        let kind = record["kind"].as_str().unwrap_or("");
        let clock_ns = record["clock_ns"].as_u64().unwrap_or(0);
        match kind {
            "command" => {
                let status = record["status"].as_str().unwrap_or("");
                let id = record["command_id"].as_u64().unwrap_or(0);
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
                            self.latency_samples.push((clock_ns - attempted_ns) as f64 / 1e9);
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
                        (Some(lo), Some(hi)) if lo <= hi => Interval { lower: lo, upper: hi },
                        _ => Interval::point(0.0),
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
                        if self.outcomes.len() >= MAX_FILL_OUTCOMES {
                            self.outcomes.pop_front();
                        }
                        self.outcomes.push_back(FillOutcome {
                            ahead_lots: track.initial_ahead.midpoint(),
                            served_lots: track.served_lots,
                            filled: track.filled || filled > 0,
                        });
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
                let served = trade["normal_quantity"]
                    .as_i64()
                    .or_else(|| trade["quantity"].as_i64())
                    .unwrap_or(0);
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
                    let initial = track.initial_ahead.midpoint();
                    if track.served_lots > 0.0 && initial > 0.0 {
                        self.service_samples.push((initial / track.served_lots).clamp(0.0, 1.0));
                    }
                }
            }
            _ => {}
        }
    }
    fn law(&self, scope: Option<&mm_core::risk::IdentificationScope>, market: &MarketStatistics, through: Watermark) -> Result<ExecutionLaw> {
        let quantiles = |samples: &[f64]| -> Option<Interval> {
            if samples.is_empty() {
                return None;
            }
            let mut sorted = samples.to_vec();
            sorted.sort_by(f64::total_cmp);
            let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
            Some(Interval {
                lower: at(0.1),
                upper: at(0.9),
            })
        };
        let minimum_fills = scope.map_or(u64::MAX, |s| s.minimum_fills);
        let minimum_latency = scope.map_or(u64::MAX, |s| s.minimum_latency_samples);
        let service_identified = self.service_samples.len() as u64 >= minimum_fills;
        let latency_identified = self.latency_samples.len() as u64 >= minimum_latency;
        let service_fraction = if service_identified {
            quantiles(&self.service_samples).unwrap_or(Interval { lower: 0.0, upper: 1.0 })
        } else {
            Interval { lower: 0.0, upper: 1.0 }
        };
        let activation_latency_seconds = if latency_identified {
            quantiles(&self.latency_samples).unwrap_or(Interval { lower: 0.0, upper: 1.0 })
        } else {
            // Unidentified: the deployment's declared public round trip is
            // not an identified own latency; the enclosure stays wide.
            Interval { lower: 0.0, upper: 1.0 }
        };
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
        // The structural correction δ (final design §6): observed fills of
        // rested orders against the fills the FIFO law with the identified
        // service fraction predicts on the realized served quantity, as a
        // log ratio shrunk toward zero by n/(n + n₀) with n₀ the
        // authorization's identification requirement; its half-width is the
        // delta-method error of the log ratio of two counts. Without an
        // identified service fraction there is no structural prediction and
        // the correction stays at zero.
        let (fill_log_correction, predicted, observed) = if service_identified && !self.outcomes.is_empty() {
            let sf = service_fraction.midpoint();
            let predicted: f64 = self
                .outcomes
                .iter()
                .filter(|o| o.served_lots * sf >= o.ahead_lots)
                .count() as f64;
            let observed = self.outcomes.iter().filter(|o| o.filled).count() as u64;
            let n = self.outcomes.len() as f64;
            let n0 = minimum_fills.min(u32::MAX as u64) as f64;
            let shrink = n / (n + n0);
            let ratio = ((observed as f64 + 0.5) / (predicted + 0.5)).ln();
            let half = (1.0 / (observed as f64 + 0.5) + 1.0 / (predicted + 0.5)).sqrt();
            let center = (shrink * ratio).clamp(-10.0, 10.0);
            let half = (shrink * half).min(10.0);
            (
                Interval {
                    lower: (center - half).max(-10.0),
                    upper: (center + half).min(10.0),
                },
                predicted,
                observed,
            )
        } else {
            (Interval::point(0.0), 0.0, 0)
        };
        Ok(ExecutionLaw {
            service_fraction,
            activation_latency_seconds,
            touch_shift_rates: [rate(market.touch_shifts[0]), rate(market.touch_shifts[1])],
            touch_shift_up_fraction: [
                fraction(market.touch_shift_up[0], market.touch_shifts[0]),
                fraction(market.touch_shift_up[1], market.touch_shifts[1]),
            ],
            fill_log_correction,
            identified: service_identified && latency_identified,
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
                structural_predicted_fills: predicted,
                observed_track_fills: observed,
                tracked_orders: self.outcomes.len() as u64,
                through,
            },
        })
    }
}

// ---------------------------------------------------------------- operating windows

/// Realized rates on frozen evidence windows (final design §14.1).
#[derive(Default, Serialize, Deserialize)]
struct OperatingWindows {
    window_start_ns: Option<u64>,
    start_wealth: Option<i128>,
    start_trades: usize,
    start_commands: u64,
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
    signal_variance: [f64; 4],
    #[serde(default)]
    signal_windows: u64,
    /// Windows in a row each constraint was violated while its multiplier
    /// sat at its cap.
    #[serde(default)]
    saturated_violations: [u32; 4],
    /// `OperatingConstraintInfeasible`: which constraint, once the evidence
    /// bound proved the legal policy domain cannot satisfy it.
    #[serde(default)]
    infeasible: Option<String>,
}

const CONSTRAINTS: [&str; 4] = ["profit_rate_floor", "running_risk_rate", "request_rate", "capital_occupancy"];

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
    signal_scale: [f64; 4],
    #[serde(default)]
    saturated: [bool; 4],
}

impl OperatingWindows {
    fn observe(
        &mut self,
        after: &State,
        event: &Event,
        authorization: &OperatingAuthorization,
        money_scale: f64,
        multipliers: &mut OperatingMultipliers,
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
            let position = after.ledger.position.unsigned_abs() as i64;
            let margin = after
                .config
                .contract
                .required_margin(after.config.contract.notional(mark.price_atoms, position)?)?
                as f64
                / money_scale;
            self.capital_seconds += margin * dt;
            if let Some(last_mark) = self.last_mark {
                let d = (mark.price_atoms - last_mark) as f64;
                let exposure = after.ledger.position as f64 * after.config.contract.notional_multiplier()? as f64 / money_scale;
                self.quadratic_variation += (exposure * d).powi(2);
            }
        }
        self.last_clock_ns = Some(now_ns);
        self.last_mark = Some(mark.price_atoms);
        if let Event::EvidenceApplied { frame, .. } = event {
            for fact in &frame.facts {
                if let mm_core::input::Fact::Fill { trade, .. } = fact
                    && trade.maker == Some(true)
                {
                    self.maker_notional_atoms += after
                        .config
                        .contract
                        .notional(trade.price, trade.quantity)?;
                }
            }
        }
        let Some(start) = self.window_start_ns else {
            self.window_start_ns = Some(now_ns);
            self.start_wealth = Some(wealth);
            self.start_trades = after.ledger.trade_count();
            self.start_commands = after.commands.len() as u64;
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
        let request_rate = (after.commands.len() as u64).saturating_sub(self.start_commands) as f64 / seconds;
        let capital_mean = self.capital_seconds / seconds;
        let sufficient = fills >= authorization.minimum_window_fills;
        let mut signal_scale = [0.0f64; 4];
        let mut saturated = [false; 4];
        if sufficient {
            // Violations e (positive: the constraint is violated).
            let violations = [
                authorization.minimum_profit_rate - profit_rate,
                risk_rate - authorization.running_risk_rate_limit,
                request_rate - authorization.request_rate_limit,
                capital_mean - authorization.capital_limit,
            ];
            let steps = [
                authorization.profit_multiplier_step,
                authorization.risk_multiplier_step,
                authorization.request_multiplier_step,
                authorization.capital_multiplier_step,
            ];
            let caps = [
                authorization.profit_multiplier_cap,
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
                multipliers.profit,
                multipliers.running_risk,
                multipliers.resources[REQUESTS],
                multipliers.resources[CAPITAL_SECONDS],
            ];
            for k in 0..4 {
                let scale = (self.signal_variance[k] + authorization.signal_noise_floor).sqrt();
                signal_scale[k] = scale;
                let step = (steps[k] * violations[k] / scale)
                    .clamp(-authorization.maximum_multiplier_step, authorization.maximum_multiplier_step);
                values[k] = (values[k] + step).clamp(0.0, caps[k]);
                saturated[k] = values[k] >= caps[k];
                if saturated[k] && violations[k] > 0.0 {
                    // The multiplier cannot push further and the constraint is
                    // still violated: the legal policy domain shows no
                    // feasible point along this direction.
                    self.saturated_violations[k] = self.saturated_violations[k].saturating_add(1);
                    if self.saturated_violations[k] >= authorization.maximum_missed_windows
                        && self.infeasible.is_none()
                    {
                        self.infeasible = Some(format!(
                            "OperatingConstraintInfeasible: {} violated for {} windows at the multiplier cap",
                            CONSTRAINTS[k], self.saturated_violations[k]
                        ));
                    }
                } else {
                    self.saturated_violations[k] = 0;
                }
            }
            multipliers.profit = values[0];
            multipliers.running_risk = values[1];
            multipliers.resources[REQUESTS] = values[2];
            multipliers.resources[CAPITAL_SECONDS] = values[3];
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
        self.start_commands = after.commands.len() as u64;
        self.maker_notional_atoms = 0;
        self.quadratic_variation = 0.0;
        self.capital_seconds = 0.0;
        Ok(())
    }
    fn budget_valid(&self, authorization: &OperatingAuthorization) -> bool {
        self.infeasible.is_none()
            && self.completed.iter().any(|w| w.sufficient)
            && self.missed_in_a_row < authorization.maximum_missed_windows
    }
}

// ---------------------------------------------------------------- learner state

#[derive(Serialize, Deserialize)]
struct PublishedIdentity {
    model_sha256: String,
    snapshot_sha256: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct LearnerState {
    position: Option<(u64, [u8; 32], Arc<State>)>,
    #[serde(default)]
    requests_ready: Option<[bool; 2]>,
    #[serde(default)]
    wal_position: Option<mm_core::journal::ReadPosition>,
    statistics: MarketStatistics,
    execution: ExecutionStatistics,
    windows: OperatingWindows,
    multipliers: Option<OperatingMultipliers>,
    published: Option<PublishedIdentity>,
    #[serde(default)]
    solution: Option<Solution>,
    #[serde(default)]
    last_refusal: Option<String>,
}

impl LearnerState {
    fn restore(directory: &Path, contract: &str) -> Result<Self> {
        let mut current: Self = evidence_checkpoint::read_state(directory, CHECKPOINT, contract)?.unwrap_or_default();
        if let (Some((_, _, state)), Some(readiness)) = (&mut current.position, current.requests_ready) {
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
        let multipliers = &mut self.multipliers;
        let mut failure = None;
        let review_seconds = authorization.map_or(1.0, |a| a.review_seconds);
        let mut visit = |_sequence: u64, _hash: [u8; 32], _pos, before: &State, event: &Event, after: &State| -> Result<()> {
            if let Some((model, sha)) = law {
                if statistics.law_sha256.as_deref() != Some(sha) {
                    statistics.reset(sha.to_owned());
                }
                if let Err(reason) = statistics.observe(model, sha, before, after, event, review_seconds, imbalance_levels) {
                    failure.get_or_insert(reason);
                }
            }
            if let Some(authorization) = authorization {
                let m = multipliers.get_or_insert_with(|| OperatingMultipliers {
                    profit: authorization.initial_profit_multiplier,
                    running_risk: authorization.initial_risk_multiplier,
                    resources: vec![0.0; RESOURCE_DIMENSIONS.len()],
                });
                if let Err(reason) = windows.observe(after, event, authorization, money_scale, m) {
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
        let mut reader = crate::learning_store::RecordReader::open(directory)?;
        let through = self.execution.through.clone();
        let mut skipping = through.is_some();
        while let Some(record) = reader.next_record()? {
            if skipping {
                if let (Some(mark), Some(now)) = (&through, reader.watermark())
                    && now.sequence > mark.sequence
                {
                    skipping = false;
                } else {
                    continue;
                }
            }
            self.execution.consume(&record, tick, lot);
        }
        if let Some(mark) = reader.watermark() {
            self.execution.through = Some(mark.clone());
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
    let market_count = imbalance_bins.count() * buy_bins.count() * sell_bins.count() * spread_bins.count();
    let index = |s: &MarketSample| -> Result<usize> {
        let i = imbalance_bins.bin(s.imbalance)?;
        let b = buy_bins.bin(s.rates[0])?;
        let c = sell_bins.bin(s.rates[1])?;
        let p = spread_bins.bin(s.spread_ticks as f64)?;
        Ok(((i * buy_bins.count() + b) * sell_bins.count() + c) * spread_bins.count() + p)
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
    let mut bins: Vec<Option<Accumulator>> = (0..market_count).map(|_| None).collect();
    for s in samples {
        let slot = bins[index(s)?].get_or_insert_with(|| Accumulator {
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
    let mut variance: Vec<(f64, f64)> = vec![(0.0, 0.0); market_count];
    for (imb, b, c, sp, d2, dt) in &stats.mark_increments.items {
        let i = imbalance_bins.bin(*imb)?;
        let bb = buy_bins.bin(*b)?;
        let cc = sell_bins.bin(*c)?;
        let p = spread_bins.bin(*sp as f64)?;
        let m = ((i * buy_bins.count() + bb) * sell_bins.count() + cc) * spread_bins.count() + p;
        variance[m].0 += d2;
        variance[m].1 += dt;
    }
    let global_variance = {
        let (d2, dt): (f64, f64) = variance.iter().fold((0.0, 0.0), |a, v| (a.0 + v.0, a.1 + v.1));
        if dt > 0.0 { d2 / dt } else { 0.0 }
    };
    // Nearest observed bin for an unobserved one: the bin with the most
    // samples (the representative is then an explicit substitution).
    let fallback = bins
        .iter()
        .enumerate()
        .filter_map(|(i, b)| b.as_ref().map(|b| (b.n, i)))
        .max()
        .map(|(_, i)| i)
        .ok_or("no observed market bin")?;
    let representative = |acc: &Accumulator, m: usize| -> MarketRepresentative {
        let n = acc.n as f64;
        let (d2, dt) = variance[m];
        let rate = if dt > 0.0 { d2 / dt } else { global_variance };
        // Poisson-style relative uncertainty of a variance estimate from the
        // increments counted in the bin.
        let increments = stats.mark_increments.items.len().max(1) as f64 / market_count as f64;
        let half = rate * (2.0 / increments.max(1.0)).sqrt();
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
    let mut representatives = Vec::with_capacity(market_count);
    for m in 0..market_count {
        match &bins[m] {
            Some(acc) => representatives.push(representative(acc, m)),
            None => {
                let mut substitute = representative(bins[fallback].as_ref().expect("fallback observed"), fallback);
                substitute.observations = 0;
                representatives.push(substitute);
            }
        }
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
    Ok(counts
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let total: f64 = row.iter().sum();
            if total <= 0.0 {
                // No evidence: the covariate holds.
                let mut hold = vec![0.0; n];
                hold[i] = 1.0;
                hold
            } else {
                row.into_iter().map(|c| c / total).collect()
            }
        })
        .collect())
}

struct ChainContext<'a> {
    model: &'a Model,
    space: &'a StateSpace,
    transitions: Vec<Vec<f64>>,
    money_per_lot_tick: f64,
    maker_fee_rate: f64,
    taker_fee_rate: f64,
    margin_rate: f64,
    buy_channel: usize,
    sell_channel: usize,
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
            });
        }
        orders
    }
    fn abstract_actions(&self, state: &ReducedState, touch: &Touch, orders: &[KernelOrder]) -> Vec<(String, Vec<KernelOrder>, f64)> {
        let latency = self.model.execution.activation_latency_seconds.midpoint();
        let mut actions = vec![("keep".to_string(), orders.to_vec(), 0.0)];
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
                    active_after_seconds: latency,
                });
                actions.push((format!("post-{name}-join"), with_post, 1.0));
                let mut behind = orders.to_vec();
                behind.push(KernelOrder {
                    order_id: None,
                    side,
                    price_ticks: touch_price - i64::from(side) * touch.next_gap_ticks[side_index],
                    remaining_lots: self.space.queue.representative_order_lots,
                    ahead_lots: Interval::point(touch.next_depth_lots[side_index] as f64),
                    active_after_seconds: latency,
                });
                actions.push((format!("post-{name}-behind"), behind, 1.0));
            } else {
                let without: Vec<KernelOrder> = orders.iter().filter(|o| o.side != side).cloned().collect();
                actions.push((format!("cancel-{name}"), without, 1.0));
            }
        }
        actions
    }
    fn classify(&self, orders: &[KernelOrder], side: i8, touch_ticks: i64) -> usize {
        self.space.classify(
            side,
            touch_ticks,
            orders.iter().filter(|o| o.side == side && o.remaining_lots > 0).map(|o| (o.price_ticks, o.ahead_lots)),
        )
    }
    fn chain_action(
        &self,
        evaluator: &mut kernel::Evaluator,
        label: String,
        state: &ReducedState,
        touch: &Touch,
        orders: Vec<KernelOrder>,
        requests: f64,
        representative: &MarketRepresentative,
        inventory_lots: i64,
    ) -> Result<ChainAction> {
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
            horizon_seconds: self.space.review_seconds,
            funding_at_horizon: None,
            money_per_lot_tick: self.money_per_lot_tick,
            maker_fee_rate: self.maker_fee_rate,
            mark_variance_ticks2_per_second: representative.mark_variance_ticks2_per_second,
            capital_money,
            requests,
        };
        let rows = evaluator.evaluate(&input)?;
        let (_, imbalance_bin, _, _) = self.space.market_bins(state.market);
        let mut reward = [0.0; COMPONENTS];
        let mut reward_half = [0.0; COMPONENTS];
        let mut holding = 0.0;
        let mut chain_rows = Vec::with_capacity(rows.len());
        let maximum = self.space.inventory.maximum_lots();
        for row in &rows {
            let p = row.probability.midpoint();
            if p <= 0.0 {
                continue;
            }
            let mid = row.reward.midpoints();
            let half = row.reward.half_widths();
            for c in 0..COMPONENTS {
                reward[c] += p * mid[c];
                reward_half[c] += p * half[c];
            }
            holding += p * row.elapsed_seconds.midpoint();
            // Successor market bin from the memory after the step.
            let rates = mm_core::joint::hawkes::Memory::rates_at(&self.model.market.parameters, &row.memory_after, &representative.features)?;
            let spread_after = row.ask_after_ticks - row.bid_after_ticks;
            let mut orders_after = orders.clone();
            for fill in &row.fills {
                orders_after[fill.order].remaining_lots = (orders_after[fill.order].remaining_lots - fill.lots.midpoint().round() as i64).max(0);
            }
            let bid_class = self.classify(&orders_after, 1, row.bid_after_ticks);
            let ask_class = self.classify(&orders_after, -1, row.ask_after_ticks);
            let inventory_after = row.inventory_after_lots.clamp(-maximum, maximum);
            let (q_index, w) = self.space.inventory.position(inventory_after)?;
            let mut successors = Vec::new();
            let transition = &self.transitions[imbalance_bin];
            for (imbalance_after, weight) in transition.iter().enumerate() {
                if *weight <= 0.0 {
                    continue;
                }
                let market = {
                    let b = self.space.buy_rate.bin(rates[self.buy_channel])?;
                    let s = self.space.sell_rate.bin(rates[self.sell_channel])?;
                    let sp = self.space.spread.bin(spread_after as f64)?;
                    ((imbalance_after * self.space.buy_rate.count() + b) * self.space.sell_rate.count() + s) * self.space.spread.count() + sp
                };
                for (q, qw) in [(q_index, 1.0 - w), (q_index + 1, w)] {
                    if qw <= 0.0 || q >= self.space.inventory.count() {
                        continue;
                    }
                    let index = self.space.index(&ReducedState { inventory: q, market, bid_class, ask_class })?;
                    successors.push((index, weight * qw));
                }
            }
            let total: f64 = successors.iter().map(|(_, w)| w).sum();
            if total <= 0.0 {
                continue;
            }
            for s in &mut successors {
                s.1 /= total;
            }
            chain_rows.push(ChainRow { probability: p, successors });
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
    fn terminal_value(&self, inventory_lots: i64, representative: &MarketRepresentative) -> Point {
        // Disposal at the authorization end: cross half the spread and pay
        // the Taker fee on the inventory.
        let notional = inventory_lots.abs() as f64 * representative.mark_ticks as f64 * self.money_per_lot_tick;
        let cost = inventory_lots.abs() as f64 * representative.spread_ticks as f64 / 2.0 * self.money_per_lot_tick
            + notional * self.taker_fee_rate;
        let mut point = [0.0; COMPONENTS];
        point[1] = -cost;
        point
    }
}

struct Solved {
    space: StateSpace,
    contract: ValueContract,
    solution: Solution,
    /// Average reward: b_T per grid point. Finite horizon: V(τ, s) per grid point.
    terminal: Vec<Vec<Point>>,
    residual: Point,
    /// Largest expected number of steps to the reference state (average
    /// reward), 1 for the exact backward evaluation of the finite horizon.
    amplification: f64,
    reference_reachable: bool,
    inventory_exit_seconds: Option<f64>,
}

fn solve_snapshot(
    model: &Model,
    stats: &MarketStatistics,
    authorization: &OperatingAuthorization,
    multipliers: &OperatingMultipliers,
    contract: &mm_core::contracts::Contract,
    remaining_seconds: f64,
    previous: Option<&Solution>,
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
        taker_fee_rate: fee.taker_fee_millibp as f64 / mm_core::contracts::FEE_RATE_DENOMINATOR as f64,
        margin_rate: margin_numerator as f64 / margin_denominator as f64,
        buy_channel: model.market.channel_for_aggressor(1)?,
        sell_channel: model.market.channel_for_aggressor(-1)?,
    };
    let states = space.count();
    let mut chain = Chain { actions: Vec::with_capacity(states) };
    let mut terminal = Vec::with_capacity(states);
    let mut evaluators: Vec<Option<kernel::Evaluator>> = (0..space.market_count()).map(|_| None).collect();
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
        let mut actions = Vec::new();
        for (label, action_orders, requests) in context.abstract_actions(&state, &touch, &orders) {
            match context.chain_action(evaluator, label.clone(), &state, &touch, action_orders, requests, representative, inventory_lots) {
                Ok(action) => actions.push(action),
                Err(reason) => {
                    if label == "keep" {
                        return Err(format!("state {index} keep action: {reason}"));
                    }
                }
            }
        }
        chain.actions.push(actions);
        terminal.push(context.terminal_value(inventory_lots, representative));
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
    let solution = mm_core::control::solve::solve(&chain, multipliers, reference, 1e-6, 400, 30, previous)?;
    let hitting = mm_core::control::solve::reference_hitting_steps(&chain, &solution.policy, reference, 4000)?;
    let flat = space.inventory.half_points;
    let exit = mm_core::control::solve::expected_seconds_to(
        &chain,
        &solution.policy,
        |s| space.decode(s).inventory == flat,
        4000,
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
    match hitting {
        Some(steps) if solution.converged => {
            let amplification = steps.iter().cloned().fold(0.0, f64::max).max(1.0);
            let terminal = mm_core::control::solve::terminal_corrections(&chain, &solution, &space.terminal_grid_seconds, &terminal)?;
            let residual = solution.residual;
            Ok(Solved {
                space,
                contract: ValueContract::AverageReward,
                solution,
                terminal,
                residual,
                amplification,
                reference_reachable: true,
                inventory_exit_seconds,
            })
        }
        reachable => {
            // The average-reward conditions are not supported (no single
            // recurrent class under the policy, or no convergence): the
            // finite-horizon contract under the same kernel, actions and
            // reward, chosen under the fixed multipliers (final design §9).
            let (values, policy) = mm_core::control::solve::finite_horizon(&chain, multipliers, &space.terminal_grid_seconds, &terminal)?;
            let solution = Solution {
                gain: [0.0; COMPONENTS],
                relative: vec![[0.0; COMPONENTS]; states],
                policy,
                residual: [0.0; COMPONENTS],
                sweeps: solution.sweeps,
                improvements: solution.improvements,
                converged: true,
            };
            Ok(Solved {
                space,
                contract: ValueContract::FiniteHorizon,
                solution,
                terminal: values,
                residual: [0.0; COMPONENTS],
                amplification: 1.0,
                reference_reachable: reachable.is_some(),
                inventory_exit_seconds,
            })
        }
    }
}

fn snapshot_from(
    solved: &Solved,
    model_sha256: &str,
    authorization_sha256: &str,
    multipliers: &OperatingMultipliers,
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
    let terminal_states = space.inventory.count() * space.market_count();
    let class_average = |grid: &Vec<Point>| -> Vec<Point> {
        let mut points = vec![[0.0; COMPONENTS]; terminal_states];
        for (index, value) in grid.iter().enumerate() {
            let state = space.decode(index);
            let slot = &mut points[state.inventory * space.market_count() + state.market];
            for c in 0..COMPONENTS {
                slot[c] += value[c] / (classes * classes) as f64;
            }
        }
        points
    };
    // Average reward: h^π widened by residual × amplification (final design
    // §9: ‖h − ĥ‖ ≤ ‖A⁻¹‖ ‖b − Aĥ‖). Finite horizon: the queue-class
    // deviation of V at the longest grid point, widened by the largest
    // change of that deviation over the grid.
    let mut amplified = solved.residual;
    for c in 0..COMPONENTS {
        amplified[c] *= solved.amplification;
    }
    let (relative_points, relative_half): (Vec<Point>, Vec<Point>) = match solved.contract {
        ValueContract::AverageReward => (solved.solution.relative.clone(), (0..states).map(|_| amplified).collect()),
        ValueContract::FiniteHorizon => {
            let deviation = |grid: &Vec<Point>| -> Vec<Point> {
                let average = class_average(grid);
                grid.iter()
                    .enumerate()
                    .map(|(index, value)| {
                        let state = space.decode(index);
                        let mean = average[state.inventory * space.market_count() + state.market];
                        let mut out = [0.0; COMPONENTS];
                        for c in 0..COMPONENTS {
                            out[c] = value[c] - mean[c];
                        }
                        out
                    })
                    .collect()
            };
            let last = deviation(solved.terminal.last().ok_or("empty finite-horizon grid")?);
            let mut widths = vec![[0.0f64; COMPONENTS]; states];
            for grid in &solved.terminal {
                for (s, d) in deviation(grid).iter().enumerate() {
                    for c in 0..COMPONENTS {
                        widths[s][c] = widths[s][c].max((d[c] - last[s][c]).abs());
                    }
                }
            }
            (last, widths)
        }
    };
    let relative = ValueTable::new(&relative_points, &relative_half)?;
    // Interpolation half-widths: half the largest second difference along
    // the inventory axis per component, over every state of the table the
    // Trader interpolates (h^π, or the finite-horizon value at the longest
    // grid point).
    let interpolated: Vec<Point> = match solved.contract {
        ValueContract::AverageReward => solved.solution.relative.clone(),
        ValueContract::FiniteHorizon => solved.terminal.last().cloned().unwrap_or_default(),
    };
    let mut interpolation = [0.0f64; COMPONENTS];
    for q in 1..space.inventory.count().saturating_sub(1) {
        for market in 0..space.market_count() {
            for bid in 0..classes {
                for ask in 0..classes {
                    let at = |inventory: usize| space.index(&ReducedState { inventory, market, bid_class: bid, ask_class: ask });
                    let (lo, mid, hi) = (at(q - 1)?, at(q)?, at(q + 1)?);
                    for c in 0..COMPONENTS {
                        let second = (interpolated[hi][c] - 2.0 * interpolated[mid][c] + interpolated[lo][c]).abs();
                        interpolation[c] = interpolation[c].max(second / 8.0);
                    }
                }
            }
        }
    }
    // Per (inventory, market) grid tables: the class average of b_T
    // (average reward) or of V (finite horizon).
    let mut terminal_tables = Vec::with_capacity(solved.terminal.len());
    for grid in &solved.terminal {
        let points = class_average(grid);
        let halves: Vec<Point> = (0..terminal_states).map(|_| half).collect();
        terminal_tables.push(ValueTable::new(&points, &halves)?);
    }
    let gain = ValueVector::from_midpoints(&solved.solution.gain, &half)?;
    let policy: Vec<u8> = solved.solution.policy.iter().map(|a| (*a).min(255) as u8).collect();
    let snapshot = ControlSnapshot {
        sha256_cache: std::sync::OnceLock::new(),
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        contract: solved.contract,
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
        policy_sha256: fingerprint(&policy)?,
        policy,
        multipliers: multipliers.clone(),
        calibration: CalibrationEvidence {
            residual: solved.residual,
            interpolation_half_widths: interpolation,
            coverage_observations: coverage.0,
            market_bins_observed: coverage.1,
            improvements: solved.solution.improvements,
            converged: solved.solution.converged,
            error_amplification: solved.amplification,
            reference_reachable: solved.reference_reachable,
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
    windows_completed: usize,
    multipliers: Option<&'a OperatingMultipliers>,
    constraint_infeasible: Option<&'a str>,
    fill_outcomes: usize,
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
                    let execution = current.execution.law(config.core.mandate.identification.as_ref(), &current.statistics, through.clone())?;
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
            match current.execution.law(config.core.mandate.identification.as_ref(), &current.statistics, through.clone()) {
                Ok(execution) => {
                    if execution != m.execution {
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
                current.published = Some(PublishedIdentity { model_sha256: sha.clone(), snapshot_sha256: None });
            }
            // The snapshot: solved when the evidence and the authorization allow.
            if let (Some(authorization), Some((seq, hash, state))) = (authorization, &current.position)
                && current.statistics.law_sha256.as_deref() == Some(sha.as_str())
                && current.statistics.samples.items.len() >= MINIMUM_SAMPLES
                && current.published.as_ref().is_some_and(|p| p.snapshot_sha256.is_none() || saved_at.elapsed() >= poll.max(Duration::from_secs(60)))
            {
                let now_ns = state.clock_ns;
                let remaining = m.expires_ns.saturating_sub(now_ns) as f64 / 1e9;
                if remaining > 0.0 {
                    let multipliers = current.multipliers.clone().unwrap_or(OperatingMultipliers {
                        profit: authorization.initial_profit_multiplier,
                        running_risk: authorization.initial_risk_multiplier,
                        resources: vec![0.0; RESOURCE_DIMENSIONS.len()],
                    });
                    let started = Instant::now();
                    let solved = solve_snapshot(m, &current.statistics, authorization, &multipliers, &config.binding.contract, remaining, current.solution.as_ref());
                    last_solve_seconds = Some(started.elapsed().as_secs_f64());
                    match solved {
                        Ok(solved) => {
                            let observed_bins = solved.space.representatives.iter().filter(|r| r.observations > 0).count();
                            let coverage = (current.statistics.samples.seen, observed_bins);
                            let mut notes = vec![
                                "imbalance transitions: empirical per review from sampled pairs; identity where no pair was observed".into(),
                                "terminal correction: class-averaged per inventory and market bin".into(),
                                "mark change on a sweep: half the next gap per exhausted level (mark follows mid)".into(),
                            ];
                            if observed_bins < solved.space.market_count() {
                                notes.push(format!(
                                    "{} of {} market bins unobserved: the most observed bin substitutes",
                                    solved.space.market_count() - observed_bins,
                                    solved.space.market_count()
                                ));
                            }
                            // Finite-horizon loss-touch bound by Kolmogorov's
                            // inequality on the running risk rate: P(max loss ≥ B)
                            // ≤ g_R · remaining / B².
                            let risk_rate = solved.solution.gain[2].max(0.0);
                            let loss_bound_money = config.core.mandate.maximum_loss_product_atoms as f64 / money_scale;
                            let touch_bound = if loss_bound_money > 0.0 { risk_rate * remaining / (loss_bound_money * loss_bound_money) } else { 1.0 };
                            let rho_max = authorization.maximum_loss_touch_probability;
                            notes.push(format!("loss-touch bound (Kolmogorov): {touch_bound:.4} against ρ_max {rho_max}"));
                            notes.push(match solved.contract {
                                ValueContract::AverageReward => format!(
                                    "value contract: average reward; error amplification {:.1} (expected steps to the reference)",
                                    solved.amplification
                                ),
                                ValueContract::FiniteHorizon => format!(
                                    "value contract: finite horizon (average-reward conditions unsupported: reference reachable {}, converged {})",
                                    solved.reference_reachable, solved.solution.converged
                                ),
                            });
                            if let Some(seconds) = solved.inventory_exit_seconds {
                                notes.push(format!("expected inventory exit from the grid edge: {seconds:.1} s"));
                            } else {
                                notes.push("inventory exit from the grid edge unresolved under the policy".into());
                            }
                            if let Some(reason) = &current.windows.infeasible {
                                notes.push(reason.clone());
                            }
                            let eligibility = OperatingEligibility {
                                statistical_scope_valid: m.market.qualification.is_some() && m.execution.identified,
                                operating_budget_valid: current.windows.budget_valid(authorization),
                                model_risk_valid: touch_bound <= rho_max,
                                snapshot_valid: solved.solution.converged
                                    && (solved.contract == ValueContract::FiniteHorizon || solved.reference_reachable),
                                constraint_infeasible: current.windows.infeasible.is_some(),
                            };
                            let snapshot = snapshot_from(
                                &solved,
                                sha,
                                &authorization_sha256,
                                &multipliers,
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
                                    current.published = Some(PublishedIdentity { model_sha256: sha.clone(), snapshot_sha256: Some(snapshot_sha) });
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
                execution_latency_samples: current.execution.latency_samples.len(),
                windows_completed: current.windows.completed.len(),
                multipliers: current.multipliers.as_ref(),
                constraint_infeasible: current.windows.infeasible.as_deref(),
                fill_outcomes: current.execution.outcomes.len(),
                published_model: current.published.as_ref().map(|p| p.model_sha256.as_str()),
                published_snapshot: current.published.as_ref().and_then(|p| p.snapshot_sha256.as_deref()),
                last_refusal: current.last_refusal.as_deref(),
                last_solve_seconds,
            },
        )?;
        std::thread::sleep(poll.min(Duration::from_secs(5)));
    }
}
