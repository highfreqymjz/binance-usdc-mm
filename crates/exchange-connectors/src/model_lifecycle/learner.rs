//! Control learning inside the Trader. The event thread observes every
//! committed record (`LearnerState::observe`); the background solver
//! (`ControlSolver::solve`) builds the model and the local operating contract
//! from an immutable snapshot and hands the release back to the lifecycle.
mod exit_value;
mod touch_depth;
mod report_delay;
mod private_calibration;
pub(crate) use private_calibration::ForecastCounts;
mod service;
mod queue_entry;
mod price_tilt;

use super::*;
use crate::daemon::ConfigFile;
use mm_core::{
    control::{
        interval::Interval,
        model::{
            ExecutionEvidence, ExecutionLaw,
            MarketFeature, MarketLaw, MarketQualification,
            MarketMemoryInitialization, MemoryInitializationBound, MemoryResidualMethod,
            Model, Watermark,
        },
        reward::{EconomicPrice, OperatingConstraints, booked_money},
        snapshot::ControlSnapshot,
    },
    joint::controller::fingerprint,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    sync::Arc,
};

pub(super) const STATUS_FILE: &str = "control-learner.json";
pub(crate) const MAX_CONTROL_BYTES: u64 = 1 << 20;

// ---------------------------------------------------------------- control files

/// Atomic, fsynced JSON publication bounded by `maximum_bytes`.
fn publish_control(path: &Path, data: &impl Serialize, maximum_bytes: u64) -> Result<()> {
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

/// Atomic, fsynced write of bytes already encoded elsewhere.
pub(super) fn publish_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("json.partial");
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .create(true)
        .mode(0o640)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    sync_directory(path.parent().ok_or("status directory missing")?)
}

fn publish(path: &Path, data: &impl Serialize) -> Result<()> {
    publish_control(path, data, MAX_CONTROL_BYTES)
}

/// One release of the model and its operating evidence, handed from the
/// background solver to the lifecycle on the event thread.
pub struct Publication {
    /// The model and the control snapshot, each with its journal JSON
    /// encoded here on the learning thread (`mm_core::engine::Encoded`):
    /// the event thread installs them without encoding them.
    pub model: mm_core::engine::Encoded<Model>,
    pub model_sha256: String,
    pub adapter_binding: String,
    /// Shared with the Core event that installs it: the event thread
    /// neither copies nor re-encodes it beyond its WAL record.
    pub snapshot: Option<mm_core::engine::Encoded<ControlSnapshot>>,
    pub snapshot_sha256: Option<String>,
}

pub(super) fn identity(policy: &Policy, binding: &Binding) -> Result<String> {
    fingerprint(&("control-learner-v69", policy, binding))
}

// ---------------------------------------------------------------- market statistics

/// Incremental public observations needed by the local execution kernel.
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct MarketStatistics {
    last_ticker: Option<mm_core::facts::Ticker>,
    condition_exposure: ConditionExposureStatistics,
    touch_shifts: [u64; 2],
    touch_shift_up: [u64; 2],
    touch_exposure_seconds: f64,
    /// Touch changes waiting for the trade stream to pass their exchange
    /// millisecond: (ms, [bid, ask] changed and whether it improved). A
    /// change in a trade's own millisecond is that trade's price mark
    /// (`TradeImpacts`), not a touch shift (final design §5: one node).
    /// Each waits only until the trade connection has passed its
    /// millisecond (`trade_through_ms`), so they span no more than that
    /// connection's delivery of one Mark interval and one publication lag.
    pending_shifts: VecDeque<(u64, [Option<bool>; 2])>,
    /// The signed best bid and ask changes (price atoms, 0 for an unchanged
    /// side) of each waiting change, in lockstep with `pending_shifts`.
    /// Same-length signed price changes for every pending touch shift.
    pending_shift_changes: VecDeque<[i64; 2]>,
    /// The joint law of a touch shift's marks: per observed (bid change,
    /// ask change) in price atoms, the frames that shifted by it, sorted.
    touch_shift_marks: Vec<([i64; 2], u64)>,
    /// Shift frames whose changes were not retained.
    touch_shift_unresolved: u64,
    /// Exchange milliseconds of the trades not yet behind the quote stream;
    /// every committed quote passes those before it.
    trade_ms: VecDeque<u64>,
    /// The aggregate-trade connection (epoch, connection), the latest event
    /// time (ms) it delivered, a trade's or a Mark's, and the largest event
    /// time less transaction time of its trades (ms) observed. A connection
    /// sends in event-time order, and a trade is published no later than
    /// that lag after it executed, as far as observed: no trade before
    /// latest − lag is still to come (`trade_through_ms`). A later trade
    /// that executed earlier widens the lag; the shifts it would have
    /// owned were already counted (a measured, declared approximation).
    trade_connection: Option<(u64, Option<u32>)>,
    trade_event_ms: Option<u64>,
    trade_lag_ms: Option<u64>,
    /// Identifiable removals of displayed lots at the best levels.
    level_removal: LevelRemovalStatistics,
    /// The evolution of the displayed levels behind the best, by distance.
    depth_levels: DepthLevelStatistics,
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct ConditionExposureStatistics {
    parameters_sha256: Option<String>,
    /// The most recent covered stay-time points under these parameters,
    /// oldest first. When the calibration memory budget is reached the
    /// oldest points leave (with their seconds and bytes): the publication
    /// is the real exposure of the retained recent window, never averaged
    /// memories (an average memory is not the average intensity, §4.2).
    points: std::collections::VecDeque<mm_core::control::model::ConditionExposurePoint>,
    covered_seconds: f64,
    retained_bytes: usize,
    /// False when an eligible interval could not be recorded at all (its
    /// memory could not be advanced, or one point exceeds the budget).
    complete: bool,
}

impl ConditionExposureStatistics {
    /// The channel of a public trade this transition excited into the
    /// installed market memory (exactly one more trade on the same model).
    fn excited_channel(before: &State, after: &State, event: &Event) -> Option<usize> {
        let Event::PublicTrade(trade) = event else { return None };
        let (Some(model), Some(market), Some(next_market)) = (
            after.model.as_deref(), before.market.as_deref(), after.market.as_deref(),
        ) else { return None };
        (market.model_sha256 == next_market.model_sha256 && next_market.trades == market.trades.checked_add(1)?)
            .then(|| model.market.channel_for_aggressor(trade.side).ok())
            .flatten()
    }

    fn record(&mut self, before: &State, after: &State, event: &Event) {
        let channel = Self::excited_channel(before, after, event);
        // An event at an instant the clock did not pass is counted with the
        // stay that ended at that instant (the newest point, of the same
        // parameters): same-instant events differ from it only by the
        // excitation of the earlier ones at that instant (declared).
        if after.clock_ns <= before.clock_ns
            && let Some(channel) = channel
            && after.model.as_deref().is_some_and(|model| self.parameters_sha256.as_deref() == Some(model.market.parameters_sha256.as_str()))
            && self.count_same_instant(channel)
        {
            return;
        }
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.clock_ns <= before.clock_ns
            || before.book.invalid.is_some()
            || after.book.invalid.is_some()
            || before.public_sources.values().any(|source| source.identified_gap())
            || after.public_sources.values().any(|source| source.identified_gap())
        {
            return;
        }
        let (Some(model), Some(next_model), Some(market), Some(next_market)) = (
            before.model.as_deref(), after.model.as_deref(),
            before.market.as_deref(), after.market.as_deref(),
        ) else { return };
        if market.degraded.is_some() || next_market.degraded.is_some()
            || market.model_sha256 != next_market.model_sha256
            || !before.model.as_ref().zip(after.model.as_ref())
                .is_some_and(|(prior, current)| std::sync::Arc::ptr_eq(prior, current))
            || model.market.parameters_sha256 != next_model.market.parameters_sha256
        {
            return;
        }
        let parameters_sha256 = &model.market.parameters_sha256;
        if self.parameters_sha256.as_deref() != Some(parameters_sha256) {
            *self = Self { parameters_sha256: Some(parameters_sha256.clone()), complete: true, ..Self::default() };
        }
        let mut memory = market.memory.clone();
        let Ok(time) = model.market.model_time(before.clock_ns) else { return };
        if time > memory.time && memory.advance(&model.market.parameters, time).is_err() {
            self.complete = false;
            return;
        }
        let features = market.features.clone();
        if features.iter().any(|value| !value.is_finite()) {
            return;
        }
        let seconds = (after.clock_ns - before.clock_ns) as f64 / 1e9;
        self.add_stay(
            memory.h, features, seconds, model.market.parameters.channels.len(), channel,
            after.calibration_index_budget_bytes() as usize,
        );
    }

    /// One more event of `channel` at an instant the clock did not pass,
    /// counted with the newest point. False when there is none to count
    /// it with.
    fn count_same_instant(&mut self, channel: usize) -> bool {
        let Some(count) = self.points.back_mut().and_then(|last| last.events.get_mut(channel)) else { return false };
        *count = count.saturating_add(1);
        true
    }

    /// A stay of `seconds` at intensity memory `memory` and covariates
    /// `features`, ended by one event of `channel` (a trade received at its
    /// end) or by none: merged into the newest point when its memory and
    /// covariates are the same, else retained as a new point within
    /// `budget` bytes.
    fn add_stay(
        &mut self, memory: Vec<Vec<f64>>, features: Vec<f64>, seconds: f64, channels: usize,
        channel: Option<usize>, budget: usize,
    ) {
        if !(seconds.is_finite() && seconds > 0.0) {
            return;
        }
        let mut events = vec![0u64; channels];
        if let Some(channel) = channel
            && let Some(count) = events.get_mut(channel)
        {
            *count = 1;
        }
        if let Some(last) = self.points.back_mut()
            && last.memory == memory && last.features == features
            && last.events.len() == events.len()
        {
            last.seconds += seconds;
            for (total, count) in last.events.iter_mut().zip(&events) {
                *total = total.saturating_add(*count);
            }
            self.covered_seconds += seconds;
            return;
        }
        let point = mm_core::control::model::ConditionExposurePoint { memory, features, seconds, events };
        self.retain(point, budget);
    }

    /// Keep `point` as the newest, dropping the oldest points while the
    /// budget would be exceeded; a point larger than the budget itself
    /// cannot be recorded and the exposure is incomplete.
    fn retain(&mut self, point: mm_core::control::model::ConditionExposurePoint, budget: usize) {
        let bytes = Self::point_bytes(&point);
        if bytes > budget {
            self.complete = false;
            return;
        }
        while self.retained_bytes.saturating_add(bytes) > budget {
            let Some(oldest) = self.points.pop_front() else { break };
            self.covered_seconds = (self.covered_seconds - oldest.seconds).max(0.0);
            self.retained_bytes = self.retained_bytes.saturating_sub(Self::point_bytes(&oldest));
        }
        if self.points.is_empty() {
            self.covered_seconds = 0.0;
        }
        self.covered_seconds += point.seconds;
        self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        self.points.push_back(point);
    }

    fn point_bytes(point: &mm_core::control::model::ConditionExposurePoint) -> usize {
        std::mem::size_of::<mm_core::control::model::ConditionExposurePoint>()
            .saturating_add(point.memory.iter().map(|row| row.len()).sum::<usize>()
                .saturating_add(point.features.len()).saturating_mul(std::mem::size_of::<f64>()))
            .saturating_add(point.events.len().saturating_mul(std::mem::size_of::<u64>()))
    }

    fn publication(
        &self,
        parameters_sha256: &str,
        through: Watermark,
    ) -> mm_core::control::model::ConditionalExposureEvidence {
        if self.parameters_sha256.as_deref() != Some(parameters_sha256) {
            return mm_core::control::model::ConditionalExposureEvidence::empty(parameters_sha256.into(), through);
        }
        mm_core::control::model::ConditionalExposureEvidence {
            parameters_sha256: parameters_sha256.into(),
            through,
            // Recomputed from the retained points: the published total is
            // their exact sum (`ConditionalExposureEvidence::validate`).
            covered_seconds: self.points.iter().map(|point| point.seconds).sum(),
            complete: self.complete,
            points: self.points.iter().cloned().collect(),
        }
    }
}

/// The best level of one side as the removal statistics follow it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FollowedLevel {
    price_atoms: i64,
    /// Lots displayed at the price, and the own confirmed lots among them.
    level_lots: i64,
    own_lots: i64,
    since_ns: u64,
    /// Exchange time (ms) of the depth update the level was read at.
    depth_ms: u64,
    /// (exchange ms, ordinary lots) of the prints at the price after it.
    pending_prints: Vec<(u64, i64)>,
    /// Own lots that left the level without a fill (a cancel or an
    /// amendment) and are not yet seen as a fall of it.
    own_left_lots: i64,
    /// Own confirmed lots at the price when `level_lots` was read, and the
    /// own lots filled there since: with them the net change of the
    /// external lots over a depth window is identified.
    own_at_depth: i64,
    own_filled_lots: i64,
}

/// The latest fall counted as a removal on one side: a print of its window
/// that arrives late, or an own cancellation confirmed late, takes it back.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CountedFall {
    price_atoms: i64,
    from_ms: u64,
    to_ms: u64,
    removed_lots: i64,
}

/// Public base law of the queue leaving without a trade (final design §6,
/// §12): over the covered canonical book, the lots of the best bid (0) and
/// best ask (1) level that left without an aggregate trade at that price
/// accounting for them, and the lot-seconds others displayed there. The
/// ratio is the removal rate per displayed lot,
/// `QueueRemovalLaw::per_lot_second`.
///
/// A print and the depth update that reflects it come on different
/// connections in no common order; both carry the exchange transaction
/// time. One depth update closes a window of exchange time: the ordinary
/// lots of the prints at the followed price inside it account for their
/// part of the level's fall, the rest is counted as removed. A print that
/// arrives after its window takes its lots back from that window's count.
/// Nothing is carried past the window it belongs to. Own lots are in
/// neither side of the ratio: an own fill is in its print, and an own
/// cancellation is taken out of the fall like a print. A print without its
/// ordinary quantity or exchange time, a depth update without its exchange
/// time and a rebuilt book leave the fall unattributable: the level is
/// followed afresh and that fall is not counted. Only the net fall of a
/// depth update is observable; a removal offset by an addition inside it
/// is not counted, so the rate is a lower estimate.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LevelRemovalStatistics {
    followed: [Option<FollowedLevel>; 2],
    counted: [Option<CountedFall>; 2],
    removed_lots: [f64; 2],
    lot_seconds: [f64; 2],
    /// External lots added at the best level, net of removals inside the
    /// same depth window (a lower estimate, like the removals), and the
    /// seconds the best level was followed: the addition rate per second
    /// of the visible level's evolution law.
    added_lots: [f64; 2],
    level_seconds: [f64; 2],
}

/// External additions less external removals at one level over a depth
/// window. With total displayed lots L₀ → L₁, prints P (external and own
/// ordinary lots), own lots O₀ → O₁ and own fills F in the window:
/// L₁ − L₀ = (added − removed − P_ext) + (O₁ − O₀) and P = P_ext + F, so
/// added − removed = (L₁ − L₀) + P − (O₁ − O₀) − F. Own cancellations are in
/// O₁ − O₀ already.
fn external_net_change(level: [i64; 2], printed: i64, own: [i64; 2], own_filled: i64) -> i64 {
    (level[1] - level[0])
        .saturating_add(printed)
        .saturating_sub(own[1] - own[0])
        .saturating_sub(own_filled)
}

impl LevelRemovalStatistics {
    fn forget(&mut self, side: usize) {
        self.followed[side] = None;
        self.counted[side] = None;
    }

    /// Take `lots` back from the counted fall of `side` at `price_atoms`.
    fn take_back(&mut self, side: usize, price_atoms: i64, lots: i64) -> i64 {
        let Some(fall) = self.counted[side].as_mut().filter(|fall| fall.price_atoms == price_atoms) else { return 0 };
        let taken = lots.min(fall.removed_lots).max(0);
        fall.removed_lots -= taken;
        self.removed_lots[side] = (self.removed_lots[side] - taken as f64).max(0.0);
        taken
    }

    fn observe(&mut self, before: &State, after: &State, event: &Event) {
        let covered = |state: &State| state.book.invalid.is_none() && state.book.coverage.is_some()
            && !state.public_sources.values().any(|source| source.identified_gap());
        let units = *after.config.contract.units();
        if !covered(before) || !covered(after) || after.clock_ns < before.clock_ns || units.lot <= 0 || units.tick <= 0
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
        {
            *self = Self {
                removed_lots: self.removed_lots, lot_seconds: self.lot_seconds,
                added_lots: self.added_lots, level_seconds: self.level_seconds, ..Self::default()
            };
            return;
        }
        let facts: &[mm_core::input::Fact] = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => &frame.facts,
            _ => return,
        };
        // The frame's stream and exchange transaction time.
        let frame = facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(observation) => Some((observation.stream, observation.transaction_ms)),
            _ => None,
        });
        let frame_ms = frame.and_then(|(_, ms)| ms);
        for fact in facts {
            let mm_core::input::Fact::PublicTrade(trade) = fact else { continue };
            // A buyer aggressor (+1) takes from the ask level.
            let side = usize::from(trade.side > 0);
            let (Some(ordinary), Some(ms)) = (trade.normal_quantity, frame_ms) else {
                // The total quantity is not what the ordinary level lost.
                self.forget(side);
                continue;
            };
            let lots = ordinary / units.lot;
            // A print at the closing time of the counted fall belongs to it
            // as far as that fall still has lots it can account for.
            let closes = self.counted[side].as_ref().is_some_and(|fall| fall.price_atoms == trade.price
                && ms == fall.to_ms && lots <= fall.removed_lots);
            match self.followed[side].as_mut().filter(|level| level.price_atoms == trade.price) {
                Some(level) if ms > level.depth_ms || (ms == level.depth_ms && !closes) => level.pending_prints.push((ms, lots)),
                _ => {
                    // Its window was closed without it.
                    if self.counted[side].as_ref().is_some_and(|fall| ms > fall.from_ms && ms <= fall.to_ms) {
                        self.take_back(side, trade.price, lots);
                    }
                }
            }
        }
        let depth = match frame {
            Some((mm_core::input::PublicStream::DepthDelta, ms)) => Some((ms, false)),
            Some((mm_core::input::PublicStream::DepthSnapshot, ms)) => Some((ms, true)),
            _ => None,
        };
        for side in 0..2 {
            let (levels, best, own_side) = if side == 0 {
                (&after.book.bids, after.book.bids.last_key_value().map(|(price, _)| *price), 1_i8)
            } else {
                (&after.book.asks, after.book.asks.first_key_value().map(|(price, _)| *price), -1_i8)
            };
            let own_at = |price_atoms: i64| -> i64 {
                after.execution.orders.values()
                    .filter(|order| order.resting && order.side == own_side
                        && order.price_ticks.checked_mul(units.tick) == Some(price_atoms))
                    .map(|order| order.remaining_lots).sum()
            };
            let level_at = |price_atoms: i64| levels.get(&price_atoms).copied().unwrap_or(0) / units.lot;
            // A depth update without an exchange time, or a rebuilt book,
            // orders nothing: follow afresh from the next timed update.
            if matches!(depth, Some((None, _)) | Some((_, true))) {
                self.forget(side);
            }
            if let Some(mut level) = self.followed[side].take() {
                let followed_seconds = after.clock_ns.saturating_sub(level.since_ns) as f64 / 1e9;
                self.lot_seconds[side] += (level.level_lots - level.own_lots).max(0) as f64 * followed_seconds;
                self.level_seconds[side] += followed_seconds;
                level.since_ns = after.clock_ns;
                let own = own_at(level.price_atoms);
                let own_filled: i64 = facts.iter().filter_map(|fact| match fact {
                    mm_core::input::Fact::Fill { trade, .. }
                        if trade.price == level.price_atoms && (trade.side > 0) == (own_side > 0) => Some(trade.quantity / units.lot),
                    _ => None,
                }).sum();
                // Own lots that left without a fill: out of the fall already
                // counted, or of the next one.
                level.own_filled_lots = level.own_filled_lots.saturating_add(own_filled);
                let own_left = (level.own_lots - own - own_filled).max(0);
                level.own_left_lots += own_left - self.take_back(side, level.price_atoms, own_left);
                level.own_lots = own;
                if let Some((Some(to), false)) = depth.filter(|(ms, _)| ms.is_some_and(|ms| ms > level.depth_ms)) {
                    let now = level_at(level.price_atoms);
                    let fall = (level.level_lots - now).max(0);
                    let mut printed = 0_i64;
                    level.pending_prints.sort_unstable();
                    level.pending_prints.retain(|&(ms, lots)| {
                        // A print at the update's own time belongs to it as
                        // far as the fall accounts for its lots.
                        let inside = ms < to || (ms == to && printed.saturating_add(lots) <= fall);
                        if inside {
                            printed = printed.saturating_add(lots);
                        }
                        !inside
                    });
                    let removed = (fall - printed - level.own_left_lots).max(0);
                    self.removed_lots[side] += removed as f64;
                    // External additions − removals over the window: the
                    // total change, plus the prints (external and own), less
                    // the own lots' change and own fills. Only a positive net
                    // is an observed addition.
                    let external_net = external_net_change(
                        [level.level_lots, now], printed, [level.own_at_depth, own], level.own_filled_lots,
                    );
                    self.added_lots[side] += external_net.max(0) as f64;
                    level.own_at_depth = own;
                    level.own_filled_lots = 0;
                    self.counted[side] = Some(CountedFall {
                        price_atoms: level.price_atoms, from_ms: level.depth_ms, to_ms: to, removed_lots: removed,
                    });
                    level.own_left_lots = 0;
                    level.depth_ms = to;
                    level.level_lots = now;
                }
                self.followed[side] = Some(level);
            }
            if self.followed[side].as_ref().map(|level| level.price_atoms) != best {
                // The level is followed from a timed depth update on.
                let depth_ms = self.followed[side].as_ref().map(|level| level.depth_ms)
                    .or(depth.and_then(|(ms, _)| ms));
                self.followed[side] = best.zip(depth_ms).map(|(price_atoms, depth_ms)| FollowedLevel {
                    price_atoms, level_lots: level_at(price_atoms), own_lots: own_at(price_atoms),
                    since_ns: after.clock_ns, depth_ms, pending_prints: Vec::new(), own_left_lots: 0,
                    own_at_depth: own_at(price_atoms), own_filled_lots: 0,
                });
            }
        }
    }
}

/// One side's displayed levels behind the best as read at a timed depth
/// update: price atoms, distance from the best in ticks and external whole
/// lots there.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DepthRead {
    depth_ms: u64,
    clock_ns: u64,
    levels: Vec<DepthLevelRead>,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DepthLevelRead {
    price_atoms: i64,
    distance: u64,
    external_lots: i64,
}

/// One counted window of one level: what it added to the evidence, kept
/// until the level's next window so that a print of it or an own change
/// confirmed late takes it back whole.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DepthWindow {
    price_atoms: i64,
    from_ms: u64,
    to_ms: u64,
    distance: u64,
    removed: f64,
    added: f64,
    lot_seconds: f64,
    seconds: f64,
}

/// Public law of the displayed levels behind the best (final design §3
/// FIFO: the queue an order behind the touch waits in), published as
/// `QueueRemovalEvidence::depth`.
///
/// Every timed depth update reads each price behind the best, from one
/// tick behind it to the covered book's edge, with its external lots (the
/// displayed lots less the own resting lots there). The next timed depth
/// update closes the window: a level that stayed behind the best counts
/// its net external fall as removed lots and its net rise as added lots,
/// with its external lots at the window's start times the window's
/// seconds as displayed lot-seconds and the seconds as followed seconds,
/// all at its distance when the window opened (declared: a window's
/// exposure belongs to its opening distance). A level the best reached in
/// the window, one with a print at its price, and one whose own lots
/// changed in it are not counted: their fall is not identified as
/// removal. A print or an own change arriving after its window closed
/// takes that window back whole. Only the net change of a window is
/// observable: a removal offset by an addition inside it is not counted,
/// so both rates are lower estimates, as at the best.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DepthLevelStatistics {
    revision: u64,
    read: [Option<DepthRead>; 2],
    /// Prices the best reached, printed at, or whose own lots changed,
    /// since the read, sorted.
    excluded: [Vec<i64>; 2],
    counted: [Vec<DepthWindow>; 2],
    evidence: Vec<mm_core::control::model::DepthLevelEvidence>,
}

impl DepthLevelStatistics {
    fn exclude(&mut self, side: usize, price_atoms: i64) {
        if let Err(index) = self.excluded[side].binary_search(&price_atoms) {
            self.excluded[side].insert(index, price_atoms);
        }
    }

    /// Take back the counted window of `price_atoms` on `side` when
    /// `belongs` holds for it.
    fn take_back(&mut self, side: usize, price_atoms: i64, belongs: impl Fn(&DepthWindow) -> bool) {
        let Some(index) = self.counted[side].iter().position(|window| window.price_atoms == price_atoms && belongs(window)) else {
            return;
        };
        let window = self.counted[side].swap_remove(index);
        if let Some(evidence) = usize::try_from(window.distance).ok()
            .and_then(|distance| distance.checked_sub(1)).and_then(|index| self.evidence.get_mut(index))
        {
            evidence.removed_lots[side] = (evidence.removed_lots[side] - window.removed).max(0.0);
            evidence.added_lots[side] = (evidence.added_lots[side] - window.added).max(0.0);
            evidence.lot_seconds[side] = (evidence.lot_seconds[side] - window.lot_seconds).max(0.0);
            evidence.level_seconds[side] = (evidence.level_seconds[side] - window.seconds).max(0.0);
            self.revision = self.revision.saturating_add(1);
        }
    }

    fn forget(&mut self) {
        self.read = [None, None];
        self.excluded = [Vec::new(), Vec::new()];
        self.counted = [Vec::new(), Vec::new()];
    }

    fn observe(&mut self, before: &State, after: &State, event: &Event) {
        let covered = |state: &State| state.book.invalid.is_none() && state.book.coverage.is_some()
            && !state.public_sources.values().any(|source| source.identified_gap());
        let units = *after.config.contract.units();
        if !covered(before) || !covered(after) || after.clock_ns < before.clock_ns || units.lot <= 0 || units.tick <= 0
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
        {
            self.forget();
            return;
        }
        let own_at = |state: &State, side: usize, price_atoms: i64| -> i64 {
            let sign = if side == 0 { 1 } else { -1 };
            state.execution.orders.values()
                .filter(|order| order.resting && order.side == sign && order.price_ticks.checked_mul(units.tick) == Some(price_atoms))
                .map(|order| order.remaining_lots).sum()
        };
        // An own change at a level read behind the best: that level's open
        // window is not counted, and its last counted window, which the
        // change may have been reflected in, is taken back.
        for side in 0..2 {
            let prices: Vec<i64> = self.read[side].iter().flat_map(|read| read.levels.iter())
                .map(|level| level.price_atoms)
                .chain(self.counted[side].iter().map(|window| window.price_atoms))
                .collect();
            for price in prices {
                if own_at(before, side, price) != own_at(after, side, price) {
                    self.exclude(side, price);
                    self.take_back(side, price, |_| true);
                }
            }
        }
        let facts: &[mm_core::input::Fact] = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => &frame.facts,
            _ => &[],
        };
        let frame = facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(observation) => Some((observation.stream, observation.transaction_ms)),
            _ => None,
        });
        let frame_ms = frame.and_then(|(_, ms)| ms);
        for fact in facts {
            let mm_core::input::Fact::PublicTrade(trade) = fact else { continue };
            // A buyer aggressor (+1) takes from the ask side.
            let side = usize::from(trade.side > 0);
            let Some(ms) = frame_ms else {
                // A print without its exchange time attributes to no window.
                self.forget();
                return;
            };
            match &self.read[side] {
                Some(read) if ms > read.depth_ms => self.exclude(side, trade.price),
                _ => self.take_back(side, trade.price, |window| ms > window.from_ms && ms <= window.to_ms),
            }
        }
        let books = [&after.book.bids, &after.book.asks];
        let best = [
            after.book.bids.last_key_value().map(|(price, _)| *price),
            after.book.asks.first_key_value().map(|(price, _)| *price),
        ];
        for side in 0..2 {
            if let Some(price) = best[side] {
                self.exclude(side, price);
            }
        }
        let depth = match frame {
            Some((mm_core::input::PublicStream::DepthDelta, ms)) => Some((ms, false)),
            Some((mm_core::input::PublicStream::DepthSnapshot, ms)) => Some((ms, true)),
            _ => None,
        };
        let Some((ms, rebuilt)) = depth else { return };
        let Some(to) = ms.filter(|_| !rebuilt) else {
            // A rebuilt book or an untimed update orders nothing: read
            // afresh at the next timed update.
            self.forget();
            if let (Some(ms), true) = (ms, rebuilt) {
                self.read_levels(after, ms, own_at);
            }
            return;
        };
        let level_at = |side: usize, price_atoms: i64| books[side].get(&price_atoms).copied().unwrap_or(0) / units.lot;
        for side in 0..2 {
            let Some(read) = self.read[side].take() else { continue };
            if to <= read.depth_ms {
                self.read[side] = Some(read);
                continue;
            }
            let seconds = after.clock_ns.saturating_sub(read.clock_ns) as f64 / 1e9;
            self.counted[side].clear();
            for level in &read.levels {
                let still_behind = best[side].is_some_and(|best| if side == 0 { level.price_atoms < best } else { level.price_atoms > best });
                if !still_behind || self.excluded[side].binary_search(&level.price_atoms).is_ok() || !(seconds > 0.0) {
                    continue;
                }
                let external = level_at(side, level.price_atoms) - own_at(after, side, level.price_atoms);
                let net = external - level.external_lots;
                let window = DepthWindow {
                    price_atoms: level.price_atoms, from_ms: read.depth_ms, to_ms: to, distance: level.distance,
                    removed: (-net).max(0) as f64, added: net.max(0) as f64,
                    lot_seconds: level.external_lots.max(0) as f64 * seconds, seconds,
                };
                let index = usize::try_from(level.distance - 1).unwrap_or(usize::MAX);
                if index >= self.evidence.len() {
                    self.evidence.resize(index.saturating_add(1), mm_core::control::model::DepthLevelEvidence::default());
                }
                let evidence = &mut self.evidence[index];
                evidence.removed_lots[side] += window.removed;
                evidence.added_lots[side] += window.added;
                evidence.lot_seconds[side] += window.lot_seconds;
                evidence.level_seconds[side] += window.seconds;
                self.revision = self.revision.saturating_add(1);
                self.counted[side].push(window);
            }
            self.excluded[side].clear();
        }
        self.read_levels(after, to, own_at);
    }

    /// Read every price behind the best on each side, from one tick behind
    /// it to the covered book's edge.
    fn read_levels(&mut self, state: &State, depth_ms: u64, own_at: impl Fn(&State, usize, i64) -> i64) {
        let units = *state.config.contract.units();
        let Some(coverage) = state.book.coverage.as_ref() else { return };
        let sides = [
            (state.book.bids.last_key_value().map(|(price, _)| *price), &state.book.bids, coverage.bid_floor),
            (state.book.asks.first_key_value().map(|(price, _)| *price), &state.book.asks, coverage.ask_ceiling),
        ];
        for (side, (best, book, edge)) in sides.into_iter().enumerate() {
            let Some(best) = best else {
                self.read[side] = None;
                continue;
            };
            let span = if side == 0 { best - edge } else { edge - best };
            let mut levels = Vec::with_capacity(usize::try_from(span / units.tick).unwrap_or(0));
            let mut distance = 1_u64;
            loop {
                let Some(price) = i64::try_from(distance).ok().and_then(|ticks| ticks.checked_mul(units.tick))
                    .and_then(|offset| if side == 0 { best.checked_sub(offset) } else { best.checked_add(offset) })
                else { break };
                if if side == 0 { price < edge } else { price > edge } {
                    break;
                }
                levels.push(DepthLevelRead {
                    price_atoms: price, distance,
                    external_lots: book.get(&price).copied().unwrap_or(0) / units.lot - own_at(state, side, price),
                });
                distance += 1;
            }
            self.read[side] = Some(DepthRead { depth_ms, clock_ns: state.clock_ns, levels });
        }
        self.excluded = [Vec::new(), Vec::new()];
    }
}

impl MarketStatistics {
    fn observe(&mut self, before: &State, after: &State, event: &Event) {
        self.condition_exposure.record(before, after, event);
        self.depth_levels.observe(before, after, event);
        let covered = |state: &State| {
            state.book.invalid.is_none()
                && !state.public_sources.values().any(|source| source.identified_gap())
        };
        if !covered(before) || !covered(after) || after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
        {
            self.last_ticker = None;
            self.pending_shifts.clear();
            self.pending_shift_changes.clear();
            self.trade_ms.clear();
            self.trade_connection = None;
            self.trade_event_ms = None;
            self.level_removal.observe(before, after, event);
            return;
        }
        self.level_removal.observe(before, after, event);
        let Event::EvidenceApplied { frame, .. } = event else {
            return;
        };
        if frame.source.starts_with("private/") || frame.source.ends_with("/transport") {
            return;
        }
        // The frame's exchange transaction time.
        let observation = frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(observation) => Some(observation),
            _ => None,
        });
        let frame_ms = observation.and_then(|observation| observation.transaction_ms);
        // How far the trade connection has delivered: its trades and its
        // Mark updates, in the order it sends them.
        if let Some(observation) = observation.filter(|observation| matches!(observation.stream,
            mm_core::input::PublicStream::AggregateTrade | mm_core::input::PublicStream::Mark))
        {
            let connection = (observation.epoch, observation.connection);
            // A trade names its connection; once the lag of its trades has
            // been measured, a Mark names it too (after a restart or a
            // coverage break, the next Mark bounds the shifts again).
            let names = observation.stream == mm_core::input::PublicStream::AggregateTrade
                || (self.trade_connection.is_none() && self.trade_lag_ms.is_some());
            if names && self.trade_connection != Some(connection) {
                self.trade_connection = Some(connection);
                self.trade_event_ms = None;
            }
            if self.trade_connection == Some(connection) {
                if observation.stream == mm_core::input::PublicStream::AggregateTrade
                    && let (Some(event), Some(executed)) = (observation.event_ms, observation.transaction_ms)
                {
                    self.trade_lag_ms = Some(self.trade_lag_ms.unwrap_or(0).max(event.saturating_sub(executed)));
                }
                if let Some(event) = observation.event_ms {
                    self.trade_event_ms = Some(self.trade_event_ms.map_or(event, |last| last.max(event)));
                }
            }
        }
        if frame.facts.iter().any(|fact| matches!(fact, mm_core::input::Fact::PublicTrade(_))) {
            match frame_ms {
                Some(ms) => {
                    // The trade stream is at `ms`: earlier touch changes
                    // belong to no trade, those in it to this one.
                    while let Some((shift_ms, sides)) = self.pending_shifts.front().copied().filter(|shift| shift.0 <= ms) {
                        self.pending_shifts.pop_front();
                        let changes = self.pop_shift_changes();
                        if shift_ms < ms {
                            self.count_shift(sides, changes);
                        }
                    }
                    if self.trade_ms.back() != Some(&ms) {
                        self.trade_ms.push_back(ms);
                    }
                }
                // A trade without its exchange time attributes nothing.
                None => {
                    self.pending_shifts.clear();
                    self.pending_shift_changes.clear();
                    self.trade_ms.clear();
                }
            }
        }
        // Shifts no trade can still share are touch shifts.
        if let Some(through) = self.trade_through_ms() {
            while let Some((_, sides)) = self.pending_shifts.front().copied().filter(|shift| shift.0 <= through) {
                self.pending_shifts.pop_front();
                let changes = self.pop_shift_changes();
                self.count_shift(sides, changes);
            }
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
            let sides = [
                (ticker.bid != last.bid).then_some(ticker.bid > last.bid),
                (ticker.ask != last.ask).then_some(ticker.ask < last.ask),
            ];
            let changes = [ticker.bid - last.bid, ticker.ask - last.ask];
            // The quote stream is at its own exchange time: trades before it
            // can no longer share a later change.
            if let Some(ms) = frame_ms {
                while self.trade_ms.front().is_some_and(|trade| *trade < ms) {
                    self.trade_ms.pop_front();
                }
            }
            if sides.iter().any(Option::is_some) {
                match frame_ms {
                    Some(ms) => {
                        if self.trade_ms.front() == Some(&ms) {
                            // The change of a trade's millisecond: its mark.
                        } else if self.trade_ms.front().is_some_and(|trade| *trade > ms)
                            || self.trade_through_ms().is_some_and(|through| ms <= through)
                        {
                            self.count_shift(sides, Some(changes));
                        } else {
                            // The change deque is aligned to the back of the
                            // waiting shifts: a checkpoint before the change
                            // field leaves only its own older shifts without one.
                            self.pending_shift_changes.push_back(changes);
                            self.pending_shifts.push_back((ms, sides));
                        }
                    }
                    // Without its exchange time the change cannot be told
                    // from a trade's: it is not counted.
                    None => {}
                }
            }
        }
        self.last_ticker = Some(ticker.clone());
    }

    /// The latest exchange millisecond no trade still to come executed in:
    /// the trade connection's latest event time less the largest lag of
    /// its trades observed. None before the connection has delivered.
    fn trade_through_ms(&self) -> Option<u64> {
        Some(self.trade_event_ms?.saturating_sub(self.trade_lag_ms?).saturating_sub(1))
    }

    /// The changes of the waiting shift just popped, when retained in
    /// lockstep: the change deque is aligned to the back of the shifts.
    fn pop_shift_changes(&mut self) -> Option<[i64; 2]> {
        if self.pending_shift_changes.len() > self.pending_shifts.len() {
            self.pending_shift_changes.pop_front()
        } else {
            None
        }
    }

    fn count_shift(&mut self, sides: [Option<bool>; 2], changes: Option<[i64; 2]>) {
        for (side, improved) in sides.into_iter().enumerate() {
            if let Some(improved) = improved {
                self.touch_shifts[side] += 1;
                self.touch_shift_up[side] += u64::from(improved);
            }
        }
        match changes {
            Some(changes) => match self.touch_shift_marks.binary_search_by_key(&changes, |entry| entry.0) {
                Ok(index) => self.touch_shift_marks[index].1 += 1,
                Err(index) => self.touch_shift_marks.insert(index, (changes, 1)),
            },
            None => self.touch_shift_unresolved += 1,
        }
    }
}

/// The touch laws' sufficient statistics: best-quote shifts and the
/// improving ones per side, over the covered touch exposure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct TouchEvidence {
    shifts: [u64; 2],
    up: [u64; 2],
    exposure_seconds: f64,
}

impl TouchEvidence {
    fn of(evidence: &ExecutionEvidence) -> Self {
        Self { shifts: evidence.touch_shifts, up: evidence.touch_shift_up, exposure_seconds: evidence.touch_exposure_seconds }
    }

    /// Whether what has been counted since this evidence (`current`)
    /// refutes the touch laws estimated from it, at `confidence`: the score
    /// test of the published laws on the later counts alone, predicted
    /// before they were observed. Per side the shift count over the later
    /// exposure ΔE is Poisson with mean r ΔE, r = n/E, and its improving
    /// shifts are binomial with share u = up/n; the statistic
    /// Σ (Δn − r ΔE)²/(r ΔE) + Σ (Δup − u Δn)²/(Δn u (1 − u)) is
    /// asymptotically χ² on the terms with data. A count the published
    /// laws give no probability (r = 0 or u ∈ {0, 1} contradicted), or
    /// counts that restarted below the published ones, refute them outright.
    /// Checked again at every cut, the χ² quantile is a re-estimation
    /// heuristic, not a test level: repeated looks and a misspecified count
    /// law leave its error rate unbounded (`public_learner` module
    /// documentation).
    pub(super) fn refuted_by(&self, current: &Self, confidence: f64) -> Result<bool> {
        let elapsed = current.exposure_seconds - self.exposure_seconds;
        if !(elapsed >= 0.0) || !(self.exposure_seconds > 0.0) {
            return Ok(true);
        }
        let mut statistic = 0.0;
        let mut degrees = 0;
        for side in 0..2 {
            let (Some(shifts), Some(up)) = (
                current.shifts[side].checked_sub(self.shifts[side]),
                current.up[side].checked_sub(self.up[side]),
            ) else {
                return Ok(true);
            };
            if elapsed > 0.0 {
                let mean = self.shifts[side] as f64 / self.exposure_seconds * elapsed;
                if mean > 0.0 {
                    statistic += (shifts as f64 - mean).powi(2) / mean;
                    degrees += 1;
                } else if shifts > 0 {
                    return Ok(true);
                }
            }
            if shifts > 0 && self.shifts[side] > 0 {
                let share = self.up[side] as f64 / self.shifts[side] as f64;
                let expected = share * shifts as f64;
                let variance = expected * (1.0 - share);
                if variance > 0.0 {
                    statistic += (up as f64 - expected).powi(2) / variance;
                    degrees += 1;
                } else if up as f64 != expected {
                    return Ok(true);
                }
            }
        }
        Ok(degrees > 0 && statistic > mm_core::joint::statistics::chi_squared_quantile(confidence, degrees)?)
    }
}

#[cfg(test)]
mod touch_evidence_tests {
    use super::TouchEvidence;

    /// The joint shift-mark table keeps each frame's (bid, ask) change
    /// once, sorted, beside the per-side counts; a waiting change from a
    /// checkpoint without the change field is counted unresolved, and the
    /// lockstep deque stays aligned to the back of the waiting shifts.
    /// The level's external net change: 10 → 14 displayed with 3 lots
    /// printed, of which 1 own fill, own lots 2 → 4 (one new own order of 3
    /// less the fill): external +4 − 2 + 3 − 1 = 4 added net.
    #[test]
    fn external_level_change_excludes_own_lots_and_fills() {
        assert_eq!(super::external_net_change([10, 14], 3, [2, 4], 1), 4);
        // Only own activity: an own order of 5 joins, nothing external.
        assert_eq!(super::external_net_change([10, 15], 0, [0, 5], 0), 0);
        // An own cancellation of 2 and an external print of 3: −5 total.
        assert_eq!(super::external_net_change([10, 5], 3, [2, 0], 0), 0);
        // External cancellations of 4: negative net, no addition observed.
        assert_eq!(super::external_net_change([10, 6], 0, [0, 0], 0), -4);
    }

    /// The retained exposure is the most recent window within the budget:
    /// the oldest points leave with their seconds, the publication's total
    /// is the retained points' exact sum, and an oversized point marks the
    /// exposure incomplete.
    #[test]
    fn condition_exposure_keeps_the_recent_window() {
        let point = |seconds: f64, h: f64| mm_core::control::model::ConditionExposurePoint {
            memory: vec![vec![h]], features: vec![1.0], seconds, events: Vec::new(),
        };
        let mut statistics = super::ConditionExposureStatistics {
            parameters_sha256: Some("a".repeat(64)), complete: true, ..Default::default()
        };
        let bytes = super::ConditionExposureStatistics::point_bytes(&point(1.0, 0.0));
        for (index, seconds) in [1.0, 2.0, 3.0, 4.0].into_iter().enumerate() {
            statistics.retain(point(seconds, index as f64), 3 * bytes);
        }
        assert_eq!(statistics.points.len(), 3);
        assert_eq!(statistics.points.front().unwrap().seconds, 2.0);
        assert_eq!(statistics.covered_seconds, 9.0);
        let watermark = mm_core::control::model::Watermark { sequence: 1, chain_sha256: "b".repeat(64) };
        let published = statistics.publication(&"a".repeat(64), watermark);
        assert!(published.complete);
        assert_eq!(published.covered_seconds, 9.0);
        statistics.retain(point(1.0, 9.0), bytes - 1);
        assert!(!statistics.complete);
    }

    /// A stay is ended by the trade received at its end: its channel
    /// counts one on that stay's point; a stay at the same memory and
    /// covariates merges seconds and counts; a trade at an instant the
    /// clock did not pass counts with the newest point; a new memory is a
    /// new point; a stay of no time records nothing.
    #[test]
    fn condition_exposure_attributes_each_event_to_the_stay_it_ends() {
        let mut statistics = super::ConditionExposureStatistics {
            parameters_sha256: Some("a".repeat(64)), complete: true, ..Default::default()
        };
        assert!(!statistics.count_same_instant(0), "no point to count with");
        let budget = 1 << 20;
        statistics.add_stay(vec![vec![0.5]], vec![1.0], 2.0, 2, Some(1), budget);
        statistics.add_stay(vec![vec![0.5]], vec![1.0], 1.0, 2, None, budget);
        assert_eq!(statistics.points.len(), 1);
        assert_eq!((statistics.points[0].seconds, statistics.points[0].events.clone()), (3.0, vec![0, 1]));
        assert!(statistics.count_same_instant(0));
        assert_eq!(statistics.points[0].events, vec![1, 1]);
        statistics.add_stay(vec![vec![0.9]], vec![1.0], 0.5, 2, Some(0), budget);
        statistics.add_stay(vec![vec![0.9]], vec![1.0], 0.0, 2, Some(0), budget);
        assert_eq!(statistics.points.len(), 2);
        assert_eq!((statistics.points[1].seconds, statistics.points[1].events.clone()), (0.5, vec![1, 0]));
        assert_eq!(statistics.covered_seconds, 3.5);
    }

    #[test]
    fn shift_frames_keep_their_joint_marks() {
        let mut statistics = super::MarketStatistics::default();
        statistics.count_shift([Some(true), None], Some([10, 0]));
        statistics.count_shift([Some(false), Some(false)], Some([-10, 10]));
        statistics.count_shift([Some(true), None], Some([10, 0]));
        assert_eq!(statistics.touch_shift_marks, vec![([-10, 10], 1), ([10, 0], 2)]);
        assert_eq!(statistics.touch_shifts, [3, 1]);
        assert_eq!(statistics.touch_shift_up, [2, 0]);
        assert_eq!(statistics.touch_shift_marks, vec![([-10, 10], 1), ([10, 0], 2)]);
    }

    #[test]
    fn later_counts_refute_touch_laws_only_beyond_their_sampling_error() {
        let published = TouchEvidence { shifts: [100, 100], up: [50, 50], exposure_seconds: 100.0 };
        let same = TouchEvidence { shifts: [200, 200], up: [100, 100], exposure_seconds: 200.0 };
        assert!(!published.refuted_by(&same, 0.99).unwrap());
        assert!(!published.refuted_by(&published, 0.99).unwrap());
        let faster = TouchEvidence { shifts: [400, 200], up: [200, 100], exposure_seconds: 200.0 };
        assert!(published.refuted_by(&faster, 0.99).unwrap());
        let one_sided = TouchEvidence { shifts: [200, 200], up: [190, 100], exposure_seconds: 200.0 };
        assert!(published.refuted_by(&one_sided, 0.99).unwrap());
        let silent = TouchEvidence { shifts: [0, 100], up: [0, 50], exposure_seconds: 100.0 };
        let first = TouchEvidence { shifts: [1, 100], up: [0, 50], exposure_seconds: 101.0 };
        assert!(silent.refuted_by(&first, 0.99).unwrap());
        let restarted = TouchEvidence { shifts: [10, 10], up: [5, 5], exposure_seconds: 10.0 };
        assert!(published.refuted_by(&restarted, 0.99).unwrap());
    }
}

// ---------------------------------------------------------------- execution statistics

#[derive(Clone, Serialize, Deserialize)]
struct OrderTrack {
    resting_ns: Option<u64>,
    total_atoms: i64,
}

/// One own resting generation followed from its first resting state to
/// its label: the ordinary same-price lots printed against it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueLabelTrack {
    /// Hard bound at the first strictly post-effect depth observation.
    /// All exposure and counts in this label start at that observation.
    ahead_upper: i64,
    anchor_ms: u64,
    first_print: Option<(u64, i64)>,
    initial_removals: mm_core::control::execution::AheadRemovals,
    order_id: u64,
    generation: u64,
}

/// A generation with an unresolved fill label stays indexed until a fill
/// identifies the outcome or account recovery covers its exposure.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingQueueLabel {
    ended_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_fill_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settled_positive_terminal: Option<(u64, bool)>,
    /// Exchange-time upper bound from a clean reconciled terminal record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reconciled_terminal_by_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    booked_fill_seen: bool,
    served_ahead: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_evidence_through_ms: Option<u64>,
    removals: mm_core::control::execution::AheadRemovals,
    track: QueueLabelTrack,
}

/// Private calibration of the removal allocation (final design §6, §12):
/// ω, the rate of a lot ahead of an own order leaving without a trade over
/// that of a lot behind it, the one ω of the queue belief and the forward
/// law (`mm_core::control::model::QueueRemovalLaw`).
///
/// Anchor at the first strictly post-effect public depth bound U. From
/// that cut through the first own fill or censoring, at most U external
/// lots can leave from ahead. No positive lower bound follows from L2.
/// Exposure before that anchor is excluded from the likelihood.
///
/// Quasi-likelihood: K has mean μ + sθ − b and Poisson variance μ on that
/// support. The lots of one removal leave together, so counts are
/// over-dispersed against Poisson; the weighted least-squares estimate
/// θ̂ = Σ s·y/μ / Σ s²/μ with y = K − μ + b does not depend on the
/// dispersion where K is exact, and the censored labels enter by their
/// conditional mean at the current θ̂ (one online EM step per label, no
/// history kept). Prior: one generation of average information showing
/// exactly the base law (θ = 0), so θ̂ = Σ s·y/μ / (Σ s²/μ · (1 + 1/G)) over
/// the G generations with information: ω = 1 without labels and the
/// private correction grows with their number (final design §12).
///
/// Information (final design §12, #409 M4): the state is that weighted
/// least-squares information and vector of θ, kept as
/// I′ = I₀ + ρ(I − I₀) + J, h′ = h₀ + ρ(h − h₀) + h_obs with
/// θ̂ = (h₀ + h)/(I₀ + I), ρ = exp(−η Δt) and η from these labels' own
/// forward error (`private_calibration::Information`); I₀ = (Σ J)/G and
/// h₀ = 0 are the prior above, so with η = 0 θ̂ is the estimate above. A
/// censored label adds its observed information only:
/// J = (s²/μ)(1 − Var(K | support)/μ) and
/// h_obs = θ̂·J + s(E[K | support] − E[K](θ̂))/μ, which are s²/μ and s·y/μ
/// when K is exact and nothing when the support excludes nothing.
/// The removal odds' member key in the queue block; the service cohorts
/// take the others (`service::member_key`).
const QUEUE_ODDS_MEMBER: u64 = 0;

#[derive(Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct QueueRemovalCalibration {
    open: Vec<QueueLabelTrack>,
    #[serde(default, with = "queue_entry::generation_index")]
    pending_unreached: BTreeMap<mm_core::joint::control::OrderKey, PendingQueueLabel>,
    reached_generations: u64,
    unreached_generations: u64,
    informative_generations: u64,
    /// Σ h_obs and Σ J over the informative generations, undiscounted: the
    /// evidence.
    odds_score: f64,
    odds_information: f64,
    information: private_calibration::Information,
    /// η of the queue block (the removal odds ω).
    forgetting: private_calibration::Forgetting,
    /// Generations whose label was open at a restart, a clock
    /// discontinuity or a public coverage gap: no label.
    interrupted_generations: u64,
    /// Forward log likelihood of the matured labels under the base law
    /// (ω = 1) and under the ω held before each label, on the same labels;
    /// labels outside both laws' numerical support are counted apart.
    forward_labels: u64,
    forward_log_likelihood_base: f64,
    forward_log_likelihood_corrected: f64,
    forward_outside_support: u64,
    memory_paused_generations: u64,
}

/// The removal odds with their information and the forward comparison of
/// the base law (ω = 1) and the calibrated ω on the same matured labels.
#[derive(Serialize)]
struct QueueRemovalStatus {
    ahead_odds: f64,
    open_generations: usize,
    pending_unreached_generations: usize,
    retained_index_bytes: usize,
    correction_budget_bytes: usize,
    memory_paused_generations: u64,
    reached_generations: u64,
    unreached_generations: u64,
    informative_generations: u64,
    interrupted_generations: u64,
    information: mm_core::control::model::CalibrationInformation,
    forward_labels: u64,
    forward_log_likelihood_base: f64,
    forward_log_likelihood_corrected: f64,
    forward_outside_support: u64,
}

impl QueueRemovalCalibration {
    fn interrupt_unobserved_span(&mut self) {
        // Open public exposure cannot continue through a missing span.
        // Frozen pending labels already carry their covered public cut.
        self.interrupted_generations = self.interrupted_generations
            .saturating_add(self.open.len() as u64);
        self.open = Vec::new();
    }

    fn retained_index_bytes(&self) -> usize {
        let tree_node_overhead = 4 * std::mem::size_of::<usize>();
        let open_bytes = queue_entry::estimated_vector_bytes::<QueueLabelTrack>(self.open.len())
            .saturating_add(self.open.len().saturating_mul(
                std::mem::size_of::<PendingQueueLabel>()
                    .saturating_add(std::mem::size_of::<mm_core::joint::control::OrderKey>())
                    .saturating_add(tree_node_overhead),
            ));
        let pending_bytes = self.pending_unreached.len().saturating_mul(
            std::mem::size_of::<PendingQueueLabel>()
                .saturating_add(std::mem::size_of::<mm_core::joint::control::OrderKey>())
                .saturating_add(tree_node_overhead),
        );
        open_bytes.saturating_add(pending_bytes).saturating_mul(3)
    }

    fn can_admit_generation(&self, budget_bytes: usize) -> bool {
        let capacity_growth = queue_entry::estimated_vector_bytes::<QueueLabelTrack>(1);
        let pending_reservation = std::mem::size_of::<PendingQueueLabel>()
            .saturating_add(std::mem::size_of::<mm_core::joint::control::OrderKey>())
            .saturating_add(4 * std::mem::size_of::<usize>());
        let added = capacity_growth
            .saturating_add(pending_reservation)
            .saturating_mul(3);
        self.retained_index_bytes().saturating_add(added)
            <= budget_bytes
    }

    /// (I₀, h₀) of θ = ln ω: one generation of average information at θ = 0.
    fn prior(&self) -> (f64, f64) {
        let generations = self.informative_generations as f64;
        (if generations > 0.0 { self.odds_information / generations } else { 0.0 }, 0.0)
    }

    /// θ̂ = ln ω at the matured labels; 0 without removal information.
    fn log_odds(&self) -> f64 {
        self.information.estimate(self.prior(), &self.forgetting, QUEUE_ODDS_MEMBER).unwrap_or(0.0)
    }

    /// ω at the matured labels; 1 without removal information.
    fn odds(&self) -> f64 {
        let odds = self.log_odds().exp();
        if odds.is_finite() && odds > 0.0 { odds } else { 1.0 }
    }

    /// For K ~ Poisson(mean) on least ≤ K ≤ most: ln P(least ≤ K ≤ most),
    /// E[K | ·] and Var(K | ·), by the terms from the largest one outward
    /// until they are below binary64 precision of it. None where the law
    /// has no mass on the support.
    fn conditional(mean: f64, least: i64, most: i64) -> Option<(f64, f64, f64)> {
        let (least, most) = (least.max(0), most.max(least.max(0)));
        if !(mean.is_finite() && mean > 0.0) {
            return (least == 0).then_some((0.0, 0.0, 0.0));
        }
        let mode = (mean.floor() as i64).clamp(least, most);
        let (mut mass, mut first, mut second) = (1.0, mode as f64, (mode as f64) * (mode as f64));
        let mut term = 1.0;
        let mut k = mode;
        while k < most {
            k += 1;
            term *= mean / k as f64;
            if term <= f64::EPSILON { break; }
            mass += term;
            first += term * k as f64;
            second += term * (k as f64) * (k as f64);
        }
        term = 1.0;
        k = mode;
        while k > least {
            term *= k as f64 / mean;
            k -= 1;
            if term <= f64::EPSILON { break; }
            mass += term;
            first += term * k as f64;
            second += term * (k as f64) * (k as f64);
        }
        // ln P(K = mode) = mode·ln(mean) − mean − ln(mode!).
        let log_mode = mode as f64 * mean.ln() - mean - (2..=mode).map(|j| (j as f64).ln()).sum::<f64>();
        let expected = first / mass;
        let log_mass = log_mode + mass.ln();
        log_mass.is_finite().then_some((log_mass, expected, (second / mass - expected * expected).max(0.0)))
    }

    /// Mature one label at `now_ns`, once: K removed ahead within
    /// [least, most], its belief's expected removals ahead `removals`.
    fn close_unreached(
        &mut self, now_ns: u64, prior_upper: i64, served_ahead: i64,
        removals: &mm_core::control::execution::AheadRemovals,
    ) {
        let (mean, slope, offset) = (removals.expected_lots, removals.slope_lots, removals.slope_log_odds_lots);
        if ![mean, slope, offset].iter().all(|value| value.is_finite()) {
            return;
        }
        self.unreached_generations = self.unreached_generations.saturating_add(1);
        // Without expected removals ahead, or without their dependence on
        // ω, the label says nothing of ω.
        if !(served_ahead > 0 && served_ahead <= prior_upper && mean > 0.0 && slope > 0.0) {
            return;
        }
        let (prior, log_odds) = (self.prior(), self.log_odds());
        let now = (mean + slope * log_odds - offset).max(0.0);
        let base = (mean - offset).max(0.0);
        // Condition both likelihoods on the hard support already known at the anchor.
        let update = |rate| {
            let prior = Self::conditional(rate, 0, prior_upper)?;
            let after = Self::conditional(rate, 0, prior_upper - served_ahead)?;
            Some((after.0 - prior.0, after.1 - prior.1, prior.2 - after.2))
        };
        let corrected = update(now);
        match corrected.zip(update(base)) {
            Some((corrected, base)) => {
                self.forward_labels = self.forward_labels.saturating_add(1);
                self.forward_log_likelihood_corrected += corrected.0;
                self.forward_log_likelihood_base += base.0;
            }
            None => self.forward_outside_support = self.forward_outside_support.saturating_add(1),
        }
        // The label linearized at an estimate θ of ln ω: its score, Fisher
        // information, observed information and vector.
        let fisher = slope * slope / mean;
        let linearized = |log_odds: f64| {
            let (_, innovation, variance_reduction) = update((mean + slope * log_odds - offset).max(0.0))?;
            let observed = fisher * (variance_reduction / mean).clamp(0.0, 1.0);
            let vector = log_odds * observed + slope * innovation / mean;
            (observed.is_finite() && vector.is_finite()).then_some((slope * innovation / mean, observed, vector))
        };
        let Some((_, observed, vector)) = corrected.and_then(|_| linearized(log_odds)) else { return };
        self.informative_generations = self.informative_generations.saturating_add(1);
        self.odds_score += vector;
        self.odds_information += observed;
        // Each copy of the block takes the label linearized at its own
        // estimate, scored by the label's weighted least-squares
        // quasi-likelihood in θ: ½ J (θ − θ̂ − s/J)², J = s²/μ, s the score
        // at θ̂.
        self.information.consume(now_ns, &mut self.forgetting, QUEUE_ODDS_MEMBER, prior, |estimate| {
            let held = estimate.unwrap_or(0.0);
            let (score, observed, vector) = linearized(held)?;
            Some(private_calibration::ScalarLabel {
                score, fisher, information: observed, vector,
                loss: move |theta: f64| 0.5 * fisher * (theta - held - score / fisher).powi(2),
            })
        });
    }

    fn status(&self, budget_bytes: usize) -> QueueRemovalStatus {
        QueueRemovalStatus {
            ahead_odds: self.odds(),
            open_generations: self.open.len(),
            pending_unreached_generations: self.pending_unreached.len(),
            retained_index_bytes: self.retained_index_bytes(),
            correction_budget_bytes: budget_bytes,
            memory_paused_generations: self.memory_paused_generations,
            reached_generations: self.reached_generations,
            unreached_generations: self.unreached_generations,
            informative_generations: self.informative_generations,
            interrupted_generations: self.interrupted_generations,
            information: self.information.published(self.prior(), &self.forgetting, QUEUE_ODDS_MEMBER),
            forward_labels: self.forward_labels,
            forward_log_likelihood_base: self.forward_log_likelihood_base,
            forward_log_likelihood_corrected: self.forward_log_likelihood_corrected,
            forward_outside_support: self.forward_outside_support,
        }
    }

    fn record_positive_terminals(&mut self, state: &State) {
        for terminal in state.settled_native_terminals().iter().filter(|terminal| terminal.filled > 0) {
            if let Some(pending) = self.pending_unreached.get_mut(&terminal.order) {
                pending.settled_positive_terminal = Some((terminal.transaction_ms, terminal.fully_filled));
            }
        }
    }

    fn observe_pending_fills(
        &mut self,
        fills: &BTreeMap<mm_core::joint::control::OrderKey, queue_entry::BookedFill>,
    ) {
        for (key, fill) in fills {
            if let Some(pending) = self.pending_unreached.get_mut(key) {
                pending.booked_fill_seen = true;
                if let Some(first) = fill.execution_ms.iter().copied().min() {
                    pending.first_fill_ms = Some(pending.first_fill_ms.map_or(first, |old| old.min(first)));
                }
            }
        }
    }

    fn observe(
        &mut self,
        before: &State,
        event: &Event,
        after: &State,
        entry_feedback: &queue_entry::EntryFeedback,
        fills: &BTreeMap<mm_core::joint::control::OrderKey, queue_entry::BookedFill>,
        zero_fill_terminals: &BTreeMap<&mm_core::joint::control::OrderKey, u64>,
    ) {
        let covered = |state: &State| state.book.invalid.is_none()
            && !state.public_sources.values().any(|source| source.identified_gap());
        let now_ns = after.clock_ns;
        for (&key, &terminal_ms) in zero_fill_terminals {
            if let Some(pending) = self.pending_unreached.remove(key)
                && !pending.booked_fill_seen && terminal_ms > pending.track.anchor_ms
            {
                let served = pending.public_evidence_through_ms
                    .filter(|&through| through < terminal_ms)
                    .map_or(0, |_| pending.served_ahead);
                self.close_unreached(now_ns, pending.track.ahead_upper, served, &pending.removals);
            }
        }
        self.observe_pending_fills(fills);
        self.record_positive_terminals(after);
        if let Event::Reconciliation(snapshot) = event
            && after.clock_ns >= before.clock_ns
            && entry_feedback.reconciliation_covers_fills(after, snapshot)
            && after.unsettled_terminal_reports().next().is_none()
        {
            for order in snapshot.orders.iter().filter(|order| order.terminal) {
                let key = mm_core::joint::control::OrderKey { id: order.id, generation: order.generation };
                if let Some(pending) = self.pending_unreached.get_mut(&key)
                    && let Some(bound) = order.terminal_observed_by_ms
                {
                    pending.reconciled_terminal_by_ms = Some(
                        pending.reconciled_terminal_by_ms.map_or(bound, |previous| previous.min(bound)),
                    );
                }
            }
            // The complete history window can settle a first fill on a
            // live partial order or one absent from this snapshot. Recover
            // terminal boundaries from Core's settled index.
            let mut recovered_zero = Vec::new();
            self.pending_unreached.retain(|key, pending| {
                let native_terminal = if pending.settled_positive_terminal.is_none() {
                    let Ok(terminal) = after.settled_native_terminal(key) else { return true };
                    terminal
                } else {
                    None
                };
                if let Some(terminal) = native_terminal.as_ref().filter(|terminal| terminal.filled == 0) {
                    if !pending.booked_fill_seen && terminal.transaction_ms > pending.track.anchor_ms {
                        let served = pending.public_evidence_through_ms
                            .filter(|&through| through < terminal.transaction_ms)
                            .map_or(0, |_| pending.served_ahead);
                        recovered_zero.push((pending.track.ahead_upper, served, pending.removals));
                    } else {
                        self.interrupted_generations = self.interrupted_generations.saturating_add(1);
                    }
                    return false;
                }
                let end = pending.settled_positive_terminal.or_else(|| {
                    native_terminal.map(|terminal| (terminal.transaction_ms, terminal.fully_filled))
                }).or_else(|| {
                    queue_entry::amendment_end_ms(after, key).map(|ms| (ms, false))
                });
                if let Some(first) = pending.first_fill_ms.filter(|&ms| ms > pending.track.anchor_ms)
                    && end.map_or_else(
                        || after.execution.orders.get(key).is_some_and(|order| order.resting),
                        |(ms, fully_filled)| queue_entry::before_terminal(first, ms, fully_filled),
                    )
                    && entry_feedback.fills_cover(after, pending.track.anchor_ms, first)
                {
                    self.reached_generations = self.reached_generations.saturating_add(1);
                    return false;
                }
                let retirement_end = end.map(|(ms, _)| ms).or(pending.reconciled_terminal_by_ms);
                if retirement_end.is_some_and(|ms| ms <= pending.track.anchor_ms
                    || entry_feedback.fills_cover(after, pending.track.anchor_ms, ms))
                {
                    self.interrupted_generations = self.interrupted_generations.saturating_add(1);
                    return false;
                }
                true
            });
            for (ahead_upper, served, removals) in recovered_zero {
                self.close_unreached(now_ns, ahead_upper, served, &removals);
            }
        }
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.clock_ns < before.clock_ns || !covered(before) || !covered(after)
        {
            // Prints may be missing: the open generations are not evidence.
            self.interrupted_generations = self.interrupted_generations.saturating_add(self.open.len() as u64);
            self.open = Vec::new();
            return;
        }
        let units = *after.config.contract.units();
        if units.lot <= 0 {
            self.open = Vec::new();
            return;
        }
        let orders = &after.execution.orders;
        let frame = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => Some(frame),
            _ => None,
        };
        let mut index = 0;
        while index < self.open.len() {
            let track = &mut self.open[index];
            let key = mm_core::joint::control::OrderKey { id: track.order_id, generation: track.generation };
            let current = orders.get(&key);
            let reached = fills.get(&key).is_some_and(|fill| {
                fill.execution_ms.iter().any(|&execution_ms| execution_ms > track.anchor_ms)
            });
            if track.first_print.is_none() && let Some(old) = before.execution.orders.get(&key)
                && let Some(frame) = frame && let Ok(Some(trade)) = frame.joint_aggregate_trade()
                && trade.side == -old.side && Some(trade.price) == old.price_ticks.checked_mul(units.tick)
                && let Some(lots) = trade.normal_quantity.map(|q| q / units.lot).filter(|q| *q > 0)
                && let Some(ms) = frame.facts.iter().find_map(|fact| match fact {
                    mm_core::input::Fact::PublicObservation(o) if !o.historical
                        && o.stream == mm_core::input::PublicStream::AggregateTrade
                        && o.native_sequence == Some(trade.trade_id) => o.transaction_ms,
                    _ => None,
                }).filter(|ms| *ms > track.anchor_ms) {
                track.first_print = Some((ms, lots));
            }
            if !reached && current.is_some_and(|order| {
                order.resting && order.queue_track.as_ref().is_some_and(|queue| !queue.reached)
            }) {
                index += 1;
                continue;
            }
            let track = self.open.swap_remove(index);
            if let Some(queue) = before.execution.orders.get(&key).and_then(|order| order.queue_track.as_ref()) {
                let exposure = queue.ahead_removals.since(track.initial_removals);
                // A strictly earlier print is evidence of service ahead only
                // with a zero cumulative terminal. Save its public cut
                // independently, including when the terminal settles later.
                let public_service = track.first_print.zip(queue.depth_ms)
                    .and_then(|((print_ms, lots), depth_ms)| {
                        let through = depth_ms.max(print_ms);
                        before.execution.continuous_prints
                            .filter(|&(first, last)| first < track.anchor_ms && last > through)
                            .map(|_| (through, lots))
                    });
                if let Some(&end) = zero_fill_terminals.get(&key) {
                    if end > track.anchor_ms {
                        let served = public_service.filter(|&(through, _)| through < end)
                            .map_or(0, |(_, lots)| lots);
                        self.close_unreached(now_ns, track.ahead_upper, served, &exposure);
                    }
                } else {
                    let fill = fills.get(&key);
                    let first_fill_ms = fill.and_then(|fill| fill.execution_ms.iter().copied().min());
                    let booked_fill_seen = fill.is_some() || after.execution.orders.get(&key)
                        .or_else(|| before.execution.orders.get(&key))
                        .is_some_and(|order| order.filled_lots > 0);
                    self.pending_unreached.insert(key.clone(), PendingQueueLabel {
                        ended_ns: now_ns,
                        first_fill_ms,
                        settled_positive_terminal: None,
                        reconciled_terminal_by_ms: None,
                        booked_fill_seen,
                        served_ahead: public_service.map_or(0, |(_, lots)| lots),
                        public_evidence_through_ms: public_service.map(|(through, _)| through),
                        removals: exposure,
                        track,
                    });
                }
            }
        }
        // Settlements can close an exposure that was still open when this
        // frame began, or book its final missing fill in the same frame.
        self.record_positive_terminals(after);
        for (key, order) in orders.iter() {
            if order.reduce_only || !order.resting || order.filled_lots != 0
                || order.queue_track.as_ref().is_none_or(|queue| queue.reached)
                || self.pending_unreached.contains_key(key)
                || self.open.iter().any(|track| (track.order_id, track.generation) == (key.id, key.generation))
                || before.execution.orders.get(key).is_some_and(|prior| prior.queue_track.is_some()
                    && prior.same_level_ahead_lots.is_some())
            {
                // Only a generation the Core has just placed in its queue
                // (it places one only from its recorded entry), unfilled.
                continue;
            }
            let (Some(ahead_upper), Some(queue)) = (order.same_level_ahead_lots, order.queue_track.as_ref()) else { continue };
            let Some(anchor_ms) = after.execution.depth_ms else { continue };
            if !self.can_admit_generation(after.calibration_index_budget_bytes() as usize) {
                self.memory_paused_generations = self.memory_paused_generations.saturating_add(1);
                continue;
            }
            self.open.push(QueueLabelTrack {
                ahead_upper, anchor_ms, first_print: None,
                initial_removals: queue.ahead_removals,
                order_id: key.id,
                generation: key.generation,
            });
        }
        queue_entry::release_excess_capacity(&mut self.open);
    }
}

/// See `ExecutionStatistics::law_inputs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ExecutionInputs {
    entry_revision: u64,
    outcomes: CommandOutcomes,
    /// The matured labels of the queue removal odds: reached and unreached
    /// generations, the informative ones, and the bits of Σ h_obs and Σ J
    /// (`QueueRemovalCalibration`).
    queue_removal: (u64, u64, u64, u64, u64),
    /// The command law's samples (`CommandCalibration::inputs`).
    commands: [u64; 5],
    service_revision: u64,
    disposal_depth_revision: u64,
    touch_depth_revision: u64,
    report_delay_revision: u64,
    depth_levels_revision: u64,
    best_level_evidence: [[u64; 2]; 4],
    /// Matured window labels of the fill price tilt, per side.
    price_residual_labels: [u64; 2],
    /// Booked fees consumed by the fee residual (including late commissions).
    fee_residual_observations: u64,
    /// The official schedule currently active for a new frozen fee law.
    fee_schedule: Option<mm_core::control::reward::MakerFeeScheduleIdentity>,
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct ExecutionStatistics {
    entry: queue_entry::EntryFeedback,
    tracks: BTreeMap<u64, OrderTrack>,
    /// Command id → order id for attempted posts awaiting their acknowledgement.
    attempts: BTreeMap<u64, (u64, u64)>,
    unresolved_attempts: u64,
    /// Matured decision commands as competing risks, and the outcome shares.
    commands: private_calibration::CommandCalibration,
    /// Frozen decision forecasts, their immature labels and the forward
    /// comparison of matured ones.
    labels: private_calibration::DecisionLabels,
    /// Recent committed cuts needed to match decisions to their facts.
    #[serde(skip)]
    decision_cuts: VecDeque<Arc<State>>,
    fills: u64,
    partial_fills: u64,
    cancels: u64,
    exposure_seconds: f64,
    tracked_orders: u64,
    /// Private calibration of the removal allocation ahead of own orders.
    queue_removal: QueueRemovalCalibration,
    /// Commands sent and unanswered when the process that timed them
    /// stopped (a restart, or the end of a span these statistics did not
    /// observe). Their later resolution is the outcome of an interrupted
    /// exposure, not a sample of the command law (final design §12): it is
    /// counted in `interrupted_command_outcomes` and nowhere else.
    interrupted_commands: BTreeSet<u64>,
    interrupted_command_outcomes: u64,
    /// Answered Posts and amendments. Not saved: the Core state holds every
    /// command, and each formation of these statistics takes the counts from
    /// it once (`CommandOutcomes::recount`); between formations they move
    /// with each command's own answer.
    #[serde(skip)]
    outcomes: CommandOutcomes,
}

/// The outcome counts of sent commands. The Core state keeps every command
/// of its ledger with its status and receipt, so these are a function of
/// that state: `recount` reads each retained command once, by its identity,
/// and gives what statistics that observed every record would hold. An
/// abandoned command (the venue's answer is unknown) and one still unanswered
/// have no outcome: they are trials of nothing (final design §12).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcomes {
    /// Sent Posts the venue accepted or rejected, and the rejected ones.
    pub posts: u64,
    pub post_rejections: u64,
    /// Sent amendments the venue answered, those it answered by
    /// terminating the order and those it rejected.
    pub amends: u64,
    pub amend_terminations: u64,
    pub amend_rejections: u64,
}

impl CommandOutcomes {
    fn recount(state: &State) -> (Self, RetainedCommands) {
        use mm_core::engine::{CommandStatus, ReceiptOutcome};
        use mm_core::joint::control::Action;
        let mut outcomes = Self::default();
        let mut retained = RetainedCommands::default();
        for (_, intent) in state.commands.iter() {
            let operation = match intent.command.action {
                Action::Post { .. } => 0,
                Action::Cancel { .. } => 1,
                Action::Amend { .. } => 2,
                Action::Reduce { .. } => continue,
            };
            retained.commands += 1;
            if intent.attempted_ns.is_none() {
                continue;
            }
            let answered = match intent.status {
                CommandStatus::Confirmed => true,
                CommandStatus::Rejected => false,
                CommandStatus::Abandoned => {
                    retained.abandoned[operation] += 1;
                    continue;
                }
                CommandStatus::Waiting | CommandStatus::Prepared | CommandStatus::Attempted
                | CommandStatus::Unknown => {
                    retained.unanswered[operation] += 1;
                    continue;
                }
            };
            if answered {
                retained.confirmed[operation] += 1;
            } else {
                retained.rejected[operation] += 1;
            }
            match operation {
                0 => {
                    outcomes.posts += 1;
                    outcomes.post_rejections += u64::from(!answered);
                }
                2 => {
                    outcomes.amends += 1;
                    outcomes.amend_terminations += u64::from(answered && intent.receipt.as_ref()
                        .is_some_and(|receipt| receipt.outcome == ReceiptOutcome::AmendCancelled));
                    outcomes.amend_rejections += u64::from(!answered);
                }
                _ => {}
            }
        }
        (outcomes, retained)
    }
}

/// What the Core state retains of sent Post, Cancel and Amend commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedCommands {
    pub commands: u64,
    pub confirmed: [u64; 3],
    pub rejected: [u64; 3],
    /// Sent, the venue's answer unknown.
    pub abandoned: [u64; 3],
    pub unanswered: [u64; 3],
}

/// One reconciliation of the statistics' command outcome counts with the
/// commands the Core state retains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandReconciliation {
    /// The Core cut whose state was read.
    pub through: u64,
    /// What the statistics held at that cut, and what the retained commands
    /// give: the counts took the difference.
    pub held: CommandOutcomes,
    pub retained: CommandOutcomes,
    pub commands: RetainedCommands,
    /// Decision commands with a retained answer time, per operation. The
    /// Core state keeps no receive time of an answer: the confirmation-time
    /// law has only what the statistics observed from WAL records, and a
    /// confirmed command beyond these has no latency sample.
    pub timed_confirmations: [u64; 3],
    /// Own resting generations whose label calibrates the queue removal
    /// odds. The prints they need are not retained in the Core state.
    pub queue_generations: u64,
}

impl ExecutionStatistics {
    /// The process that sent the open commands stopped, or the records up
    /// to `state` were not observed. A command sent and unanswered at
    /// `state` was timed by the interrupted process: its answer, whenever it
    /// comes, is no latency sample (the venue's accept or reject is still its
    /// outcome). An order these statistics still follow but `state` no
    /// longer holds ended in the unobserved span: its exposure is not counted.
    fn interrupt(&mut self, state: &State) {
        self.entry.interrupt();
        use mm_core::engine::CommandStatus;
        // An answered command keeps its answer: only the still unanswered
        // ones stay marked, and the pending index names the new ones.
        let unanswered = |id: &u64| state.commands.get(id).is_some_and(|intent| {
            matches!(intent.status, CommandStatus::Attempted | CommandStatus::Unknown)
        });
        self.interrupted_commands.retain(unanswered);
        self.interrupted_commands.extend(state.outstanding_attempts().map(|(id, _)| id));
        self.attempts.retain(|id, _| state.commands.get(id).is_some_and(|intent| {
            matches!(intent.status, CommandStatus::Waiting | CommandStatus::Prepared)
        }));
        self.tracks.retain(|id, _| state.orders.get(id).is_some_and(|order| !order.order.terminal));
    }

    /// Take the difference between the outcome counts `held` at a cut and
    /// those the retained commands gave there. Outcomes counted since that
    /// cut stay: every command is counted once, by the retained state up to
    /// the cut and by its own record after it.
    fn reconcile(&mut self, held: &CommandOutcomes, retained: &CommandOutcomes) {
        let moved = |now: u64, held: u64, retained: u64| retained.saturating_add(now.saturating_sub(held));
        let now = self.outcomes;
        self.outcomes = CommandOutcomes {
            posts: moved(now.posts, held.posts, retained.posts),
            post_rejections: moved(now.post_rejections, held.post_rejections, retained.post_rejections),
            amends: moved(now.amends, held.amends, retained.amends),
            amend_terminations: moved(now.amend_terminations, held.amend_terminations, retained.amend_terminations),
            amend_rejections: moved(now.amend_rejections, held.amend_rejections, retained.amend_rejections),
        };
        // The outcomes the retained commands hold beyond those the outcome
        // shares have consumed are matured labels without a record of
        // their own: they enter once, here, undated.
        self.commands.reconcile(&self.outcomes);
    }

    fn consume(&mut self, record: &serde_json::Value) {
        let kind = record["kind"].as_str().unwrap_or("");
        let clock_ns = record["clock_ns"].as_u64().unwrap_or(0);
        match kind {
            "command" | "command_effect_time" => {
                let status = record["status"].as_str().unwrap_or("");
                let timing_revision = kind == "command_effect_time";
                // The venue's answer to a sent command is its outcome whoever
                // receives it, and each command changes to an answered status
                // once: the same commands `CommandOutcomes::recount` reads.
                if !timing_revision && matches!(status, "Confirmed" | "Rejected")
                    && record["attempted_ns"].as_u64().is_some()
                {
                    let action = &record["resolved_command"]["action"];
                    let rejected = status == "Rejected";
                    let outcomes = &mut self.outcomes;
                    if action.get("Post").is_some() {
                        outcomes.posts = outcomes.posts.saturating_add(1);
                        outcomes.post_rejections = outcomes.post_rejections.saturating_add(u64::from(rejected));
                        self.commands.post_answered(clock_ns, rejected);
                    } else if action.get("Amend").is_some() {
                        outcomes.amends = outcomes.amends.saturating_add(1);
                        let terminated = !rejected && record["receipt"]["outcome"].as_str() == Some("amend_cancelled");
                        outcomes.amend_terminations = outcomes.amend_terminations.saturating_add(u64::from(terminated));
                        outcomes.amend_rejections = outcomes.amend_rejections.saturating_add(u64::from(rejected));
                        self.commands.amend_answered(clock_ns, terminated, rejected);
                    }
                }
                if record["command_id"].as_u64().is_some_and(|id| self.interrupted_commands.contains(&id)) {
                    if !timing_revision && matches!(status, "Confirmed" | "Rejected" | "Abandoned") {
                        self.interrupted_command_outcomes = self.interrupted_command_outcomes.saturating_add(1);
                    }
                    return;
                }
                // A matured decision command: one sample of its operation's
                // competing-risk law, revised when the venue's own effect
                // time arrives later.
                if matches!(status, "Confirmed" | "Rejected" | "Abandoned") {
                    let action = &record["resolved_command"]["action"];
                    if let Some(operation) = ["Post", "Cancel", "Amend"].iter()
                        .position(|name| action.get(*name).is_some())
                    {
                        self.commands.consume(operation, record, timing_revision);
                    }
                }
                if timing_revision {
                    return;
                }
                let id = record["command_id"].as_u64().unwrap_or(0);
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
                        self.attempts.remove(&id);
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
            _ => {}
        }
    }
    /// Identity of every own-order statistic `law` computes the command law
    /// (rejection, amend termination, answer times), the private odds of the
    /// queue removal law, and the fill-price and booked-fee residuals from.
    /// While it is unchanged those parts of the law are unchanged. The touch
    /// laws read `MarketStatistics`, which moves with every ticker and is
    /// re-estimated at the public cadence. Counts `law` only reports as
    /// evidence (fills, cancels, exposure, tracked orders) are not part of
    /// it. A statistic added to `law` belongs here too.
    fn law_inputs(&self, fee_schedule: Option<mm_core::control::reward::MakerFeeScheduleIdentity>) -> ExecutionInputs {
        ExecutionInputs {
            entry_revision: self.entry.revision,
            outcomes: self.outcomes,
            queue_removal: (
                self.queue_removal.reached_generations, self.queue_removal.unreached_generations,
                self.queue_removal.informative_generations,
                self.queue_removal.odds_score.to_bits(), self.queue_removal.odds_information.to_bits(),
            ),
            commands: self.commands.inputs(),
            service_revision: self.labels.service_revision(),
            disposal_depth_revision: 0,
            touch_depth_revision: 0,
            report_delay_revision: 0,
            depth_levels_revision: 0,
            best_level_evidence: [[0; 2]; 4],
            price_residual_labels: self.labels.price_residual_law().labels,
            fee_residual_observations: self.labels.fee_residual_observations_for(fee_schedule),
            fee_schedule,
        }
    }

    /// What `law`, an execution law already in force, rests on that these
    /// statistics do not hold, among the inputs of the law the Core state
    /// cannot give back: the queue generations behind the removal odds
    /// (cumulative over one ledger, so statistics that continue that law's
    /// history hold at least as many) and timed confirmations for each
    /// operation the law has times for, plus booked-fee observations.
    /// The outcome counts are not compared:
    /// they come from the Core's retained commands.
    /// The command laws' phase breakpoints of `law`, a new formation
    /// (`CommandCalibration::select_phases`) against `installed`, the law
    /// in force. Returns what could not be scored.
    fn select_command_phases(
        &mut self, law: &mut ExecutionLaw, installed: Option<&ExecutionLaw>,
        work: &mut dyn mm_core::control::inventory::SolverWork,
    ) -> Vec<String> {
        let Some(latency) = law.confirmation_latency.as_mut() else { return Vec::new() };
        self.commands.select_phases(latency, installed.and_then(|law| law.confirmation_latency.as_ref()), work)
    }

    fn missing_from(&self, law: &ExecutionLaw, compare_service: bool) -> Option<String> {
        if compare_service && law.service.rows.iter().any(|installed| {
            self.labels.service_observations_for(installed.condition) < installed.observations
        }) {
            return Some("service condition holds fewer observations than the law in force".into());
        }
        if let Some(installed) = &law.queue_removal {
            let current = self.queue_removal.reached_generations
                .saturating_add(self.queue_removal.unreached_generations);
            let held = installed.evidence.reached_generations
                .saturating_add(installed.evidence.unreached_generations);
            if current < held
                || self.queue_removal.informative_generations < installed.evidence.informative_generations
                || self.queue_removal.information.labels() < installed.evidence.information.labels
            {
                return Some("queue-removal calibration holds fewer matured generations than the law in force".into());
            }
        }
        if law.fee_residual.observations > 0
            && self.labels.fee_residual_observations_for(law.fee_residual.schedule)
                < law.fee_residual.observations
        {
            return Some("booked-fee calibration holds fewer observations than the law in force".into());
        }
        let price = self.labels.price_residual_law();
        if (0..2).any(|side| price.labels[side] < law.price_residual.labels[side]) {
            return Some("price-tilt calibration holds fewer side-specific labels than the law in force".into());
        }
        law.confirmation_latency.as_ref().and_then(|latency| {
            ["Post", "Cancel", "Amend"].into_iter().enumerate().find(|(operation, _)| {
                self.commands.own_samples(*operation) < latency.basis[*operation].own_samples
            }).map(|(_, name)| format!("fewer matured {name} commands than the law in force"))
        })
    }

    /// Retain only those fitted components whose cumulative evidence this
    /// checkpoint cannot reproduce. Current public exposure and every
    /// independently complete private component still advance in this law.
    fn retain_incomplete_components(
        &self,
        refreshed: &mut ExecutionLaw,
        installed: &ExecutionLaw,
        compare_service: bool,
    ) {
        let count = |law: &ExecutionLaw| law.queue_removal.as_ref().map_or(0, |removal| {
            removal.evidence.reached_generations.saturating_add(removal.evidence.unreached_generations)
        });
        if compare_service {
            let mut rows: BTreeMap<_, _> = installed.service.rows.iter()
                .cloned().map(|row| (row.condition, row)).collect();
            for row in &refreshed.service.rows {
                let replace = rows.get(&row.condition)
                    .is_none_or(|prior| row.observations > prior.observations);
                if replace {
                    rows.insert(row.condition, row.clone());
                }
            }
            refreshed.service.rows = rows.into_values().collect();
        }

        let old_removal = installed.queue_removal.as_ref();
        let incomplete_queue = count(refreshed) < count(installed)
            || refreshed.queue_removal.as_ref().zip(installed.queue_removal.as_ref()).is_some_and(|(fresh, prior)| {
                fresh.evidence.informative_generations < prior.evidence.informative_generations
                    || fresh.evidence.information.labels < prior.evidence.information.labels
            });
        if let Some(old) = old_removal {
            if refreshed.queue_removal.is_none() {
                refreshed.queue_removal = Some(old.clone());
            } else if incomplete_queue {
                if let Some(new) = refreshed.queue_removal.as_mut() {
                    new.ahead_odds = old.ahead_odds;
                    let key = |cohort: &mm_core::control::model::EntryCohort| {
                        (cohort.side, cohort.depth, cohort.offset_from_touch, cohort.amend)
                    };
                    let mut cohorts: BTreeMap<_, _> = old.evidence.entry_cohorts.iter()
                        .cloned().map(|cohort| (key(&cohort), cohort)).collect();
                    for cohort in new.evidence.entry_cohorts.iter().cloned() {
                        let cohort_key = key(&cohort);
                        let replace = cohorts.get(&cohort_key).is_none_or(|prior| {
                            cohort.observed >= prior.observed && cohort.accepted >= prior.accepted
                                && (cohort.observed > prior.observed || cohort.accepted > prior.accepted)
                        });
                        if replace {
                            cohorts.insert(cohort_key, cohort);
                        }
                    }
                    new.evidence.entry_cohorts = cohorts.into_values().collect::<Vec<_>>().into();
                    new.evidence.reached_generations = old.evidence.reached_generations;
                    new.evidence.unreached_generations = old.evidence.unreached_generations;
                    new.evidence.informative_generations = old.evidence.informative_generations;
                    new.evidence.odds_score = old.evidence.odds_score;
                    new.evidence.odds_information = old.evidence.odds_information;
                    new.evidence.information = old.evidence.information;
                }
            }
        }

        if installed.fee_residual.observations > 0
            && refreshed.fee_residual.schedule == installed.fee_residual.schedule
            && self.labels.fee_residual_observations_for(installed.fee_residual.schedule)
                < installed.fee_residual.observations
        {
            refreshed.fee_residual = installed.fee_residual;
        }

        // The tilt is one joint parameter of both sides: a history gap that
        // lost labels of either side keeps the installed fit whole.
        let price = self.labels.price_residual_law();
        if (0..2).any(|side| price.labels[side] < installed.price_residual.labels[side]) {
            refreshed.price_residual = installed.price_residual;
        }

        if let Some(old) = &installed.confirmation_latency
            && (0..3).any(|operation| self.commands.own_samples(operation) < old.basis[operation].own_samples)
        {
            refreshed.confirmation_latency = Some(old.clone());
        }
    }

    fn law(
        &self,
        market: &MarketStatistics,
        through: Watermark,
        fee_schedule: Option<mm_core::control::reward::MakerFeeScheduleIdentity>,
    ) -> Result<ExecutionLaw> {
        // The public base law needs displayed exposure on both sides; until
        // then the queue ahead has no removal law (Unknown, never a default).
        let removal = &market.level_removal;
        let queue_removal = removal.lot_seconds.iter().all(|exposure| exposure.is_finite() && *exposure > 0.0).then(|| {
            mm_core::control::model::QueueRemovalLaw {
                per_lot_second: [0, 1].map(|side| (removal.removed_lots[side] / removal.lot_seconds[side]).max(0.0)),
                ahead_odds: self.queue_removal.odds(),
                evidence: mm_core::control::model::QueueRemovalEvidence {
                    entry_cohorts: self.entry.cohorts.clone().into(),
                    removed_lots: removal.removed_lots,
                    lot_seconds: removal.lot_seconds,
                    added_lots: removal.added_lots,
                    level_seconds: removal.level_seconds,
                    depth: market.depth_levels.evidence.clone(),
                    reached_generations: self.queue_removal.reached_generations,
                    unreached_generations: self.queue_removal.unreached_generations,
                    informative_generations: self.queue_removal.informative_generations,
                    odds_score: self.queue_removal.odds_score,
                    odds_information: self.queue_removal.odds_information,
                    information: self.queue_removal.information.published(
                        self.queue_removal.prior(), &self.queue_removal.forgetting, QUEUE_ODDS_MEMBER,
                    ),
                },
            }
        });
        let exposure = market.touch_exposure_seconds;
        if !exposure.is_finite() || exposure <= 0.0 {
            return Err("touch statistics lack covered BBO exposure".into());
        }
        Ok(ExecutionLaw {
            service: self.labels.service_law(&self.queue_removal.forgetting),
            queue_removal,
            fee_residual: self.labels.fee_residual_law(fee_schedule)?,
            price_residual: self.labels.price_residual_law(),
            confirmation_latency: Some(self.commands.law()?),
            // Attached by the host from the disposal depth statistics.
            disposal_depth: None,
            touch_depth: None,
            report_delay: None,
            evidence: ExecutionEvidence {
                attempts: self.outcomes.posts,
                fills: self.fills,
                partial_fills: self.partial_fills,
                cancels: self.cancels,
                rejections: self.outcomes.post_rejections,
                exposure_seconds: self.exposure_seconds,
                touch_shifts: market.touch_shifts,
                touch_shift_up: market.touch_shift_up,
                touch_shift_marks: market.touch_shift_marks.clone(),
                touch_shift_unresolved: market.touch_shift_unresolved,
                touch_exposure_seconds: exposure,
                tracked_orders: self.tracked_orders,
                through,
            },
        })
    }
}

// ---------------------------------------------------------------- operating windows

#[derive(Default, Serialize, Deserialize, Clone)]
struct InventoryExitStatistics {
    open: Option<InventoryEpisode>,
    completed: u64,
    censored: u64,
    total_seconds: f64,
    censored_seconds: f64,
    total_trading_pnl_atoms: i128,
    pnl_observations: u64,
}

#[derive(Serialize, Deserialize, Clone)]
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
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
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
    opening_economic_wealth: Option<mm_core::engine::EconomicWealth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cutoff: Option<TerminalCutoff>,
    cutoff_cash_flows: Option<TerminalCashFlows>,
    cutoff_income_window: Option<TerminalIncomeWindow>,
    cutoff_income: Option<TerminalIncomeObservation>,
    disposal_exposure: Option<WindowExposure>,
    cutoff_risk_window: Option<TerminalRiskWindow>,
    cutoff_risk: Option<TerminalRealizedRisk>,
    closing_risk_window: Option<TerminalRiskWindow>,
    closing_risk: Option<TerminalRealizedRisk>,
    closing_capital_seconds: Option<Interval>,
    closing_economic_requests: Option<u64>,
    cutoff_capital_seconds: Option<Interval>,
    cutoff_economic_requests: Option<u64>,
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

/// Private executions matched by native time to a committed BBO path.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalRealizedRisk {
    through: Watermark,
    /// First BBO past the native cutoff support. An empty disposal window
    /// has no path to confirm.
    bbo_confirmed_native_ms: Option<u64>,
    opening_position_atoms: i64,
    closing_position_atoms: i64,
    running_risk_x: Interval,
    inventory_change_x: Interval,
    gross_trade_cash_18: i128,
    booked_execution_fees_18: i128,
    /// Inventory wealth change and execution cash after fees. Funding and
    /// other trading cash have their own attribution and evidence boundary.
    inventory_and_executions_x: Interval,
}

/// Native-time evidence still needed to value a frozen disposal boundary.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalRiskWindow {
    exposure: WindowExposure,
    end_ms: [u64; 2],
    bbo: [i64; 2],
    confirmed_bbo_ms: Option<u64>,
    /// The closing reconciliation establishes the final inventory exactly.
    final_position_atoms: Option<i64>,
}

impl TerminalRiskWindow {
    fn new(
        exposure: WindowExposure, state: &State, at_ns: u64, final_position_atoms: Option<i64>,
    ) -> Option<Self> {
        let end_ms = private_calibration::ExecutionClock::at_cut(state, at_ns)?
            .history_window_ms(at_ns, at_ns)?;
        let bbo = state.economic_bbo_at(at_ns).ok()??;
        Some(Self {
            exposure, end_ms, bbo: [bbo.bid, bbo.ask], confirmed_bbo_ms: None, final_position_atoms,
        })
    }

    fn advance(
        &mut self, sequence: u64, hash: [u8; 32], before: &State, after: &State, event: &Event,
        entry: &queue_entry::EntryFeedback,
    ) -> Result<Option<TerminalRealizedRisk>> {
        let [first_ambiguous, first_outside] = self.end_ms;
        let contract = &after.config.contract;
        let exposure = &mut self.exposure;
        if self.confirmed_bbo_ms.is_none() {
            let (native_ms, advanced) = WindowExposure::quote_progress(before, after)
                .ok_or("terminal BBO continuity interrupted")?;
            if advanced {
                let next = after.economic_bbo_at(after.clock_ns)?
                    .ok_or("terminal BBO advance lacks economic quote")?;
                if native_ms >= first_outside {
                    self.confirmed_bbo_ms = Some(native_ms);
                } else {
                    let [bid, ask] = self.bbo;
                    let previous = EconomicPrice::from_bbo_atoms(bid, ask)?;
                    let current = EconomicPrice::from_bbo_atoms(next.bid, next.ask)?;
                    if previous != current {
                        if native_ms >= first_ambiguous {
                            return Err("terminal BBO jump straddles the closing boundary".into());
                        }
                        exposure.record_quote_jump(contract, native_ms, previous, current, [next.bid, next.ask])?;
                        self.bbo = [next.bid, next.ask];
                    }
                }
            }
        }
        exposure.record_fills(before, after, event, Some(first_outside))?;
        if !exposure.quote_history_complete {
            return Err("terminal path lacks complete exposure evidence".into());
        }
        let [first_possible, first_inside] = exposure.opening_clock
            .and_then(|clock| clock.history_window_ms(exposure.opening_ns, exposure.opening_ns))
            .ok_or("terminal opening has no execution clock support")?;
        let last_possible = first_outside.checked_sub(1).ok_or("invalid terminal closing clock support")?;
        let Some(confirmed_bbo_ms) = self.confirmed_bbo_ms else { return Ok(None) };
        if !entry.fills_cover(after, first_possible, last_possible) {
            return Ok(None);
        }
        let Some((gross_trade_cash_18, booked_execution_fees_18)) = exposure.execution_cash(after)?
        else { return Ok(None) };
        let (running_risk_x, _, closing_position_atoms) = exposure.native_risk(first_inside, first_ambiguous)?
            .ok_or("terminal path has ambiguous native event order or boundary membership")?;
        if self.final_position_atoms.is_some_and(|position| position != closing_position_atoms) {
            return Err("terminal native executions disagree with the reconciled closing position".into());
        }
        let [bid, ask] = self.bbo;
        let closing_inventory_x = EconomicPrice::from_bbo_atoms(bid, ask)?
            .inventory_value(contract, closing_position_atoms)?;
        let inventory_change_x = closing_inventory_x
            .sub(exposure.opening_inventory_x.ok_or("missing terminal opening BBO")?)?;
        let net_cash_18 = gross_trade_cash_18.checked_sub(booked_execution_fees_18)
            .ok_or("terminal net execution cash overflow")?;
        let inventory_and_executions_x = inventory_change_x.add(booked_money(net_cash_18)?)?;
        Ok(Some(TerminalRealizedRisk {
            through: Watermark { sequence, chain_sha256: mm_core::journal::hex(&hash) },
            bbo_confirmed_native_ms: Some(confirmed_bbo_ms),
            opening_position_atoms: exposure.opening_position,
            closing_position_atoms,
            running_risk_x,
            inventory_change_x,
            gross_trade_cash_18,
            booked_execution_fees_18,
            inventory_and_executions_x,
        }))
    }
}

/// Exchange income report time has its own attribution. Funding settlement
/// time requires separate evidence linking the income id to that settlement.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalIncomeObservation {
    through: Watermark,
    funding_income_x: Interval,
    other_income_x: Interval,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalIncomeRow {
    reported_ms: u64,
    amount_18: i128,
    funding: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalIncomeBatch {
    receive_ns: u64,
    evidence_sha256: String,
    row_count: usize,
    rows: BTreeMap<String, TerminalIncomeRow>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalIncomeWindow {
    opening_ms: [u64; 2],
    closing_ms: Option<[u64; 2]>,
    batch: Option<TerminalIncomeBatch>,
    covered: Vec<[u64; 2]>,
    rows: BTreeMap<String, TerminalIncomeRow>,
}

impl TerminalIncomeWindow {
    fn new(state: &State, opening_ns: u64) -> Option<Self> {
        Some(Self {
            opening_ms: private_calibration::ExecutionClock::at_cut(state, opening_ns)?
                .history_window_ms(opening_ns, opening_ns)?,
            closing_ms: None,
            batch: None,
            covered: Vec::new(),
            rows: BTreeMap::new(),
        })
    }

    fn close(&mut self, closing_ms: [u64; 2]) {
        self.closing_ms = Some(closing_ms);
        self.rows.retain(|_, row| row.reported_ms < closing_ms[1]);
    }

    fn stage_history(&mut self, state: &State, frame: &mm_core::input::Frame) -> Option<()> {
        use mm_core::input::Fact;
        if !frame.facts.iter().any(|fact| matches!(fact, Fact::Cash { capital: false, .. })) {
            return Some(());
        }
        if self.batch.as_ref().is_none_or(|batch| {
            batch.receive_ns != frame.receive_ns || batch.evidence_sha256 != frame.evidence_hash
        }) {
            self.batch = Some(TerminalIncomeBatch {
                receive_ns: frame.receive_ns,
                evidence_sha256: frame.evidence_hash.clone(),
                row_count: 0,
                rows: BTreeMap::new(),
            });
        }
        let batch = self.batch.as_mut()?;
        for fact in &frame.facts {
            let Fact::Cash { id, delta, residual, capital: false, reported_income_ms } = fact else {
                continue;
            };
            let reported_ms = (*reported_income_ms)?;
            if state.ledger.recorded_cash(id) != Some((*delta, *residual, false)) {
                return None;
            }
            batch.row_count = batch.row_count.checked_add(1)?;
            if reported_ms < self.opening_ms[0]
                || self.closing_ms.is_some_and(|[_, end]| reported_ms >= end)
            {
                continue;
            }
            let row = TerminalIncomeRow {
                reported_ms,
                amount_18: state.ledger.booked_trading_cash_18(id, state.config.contract.money_decimals).ok()??,
                funding: mm_core::input::is_funding_cash_identity(id),
            };
            if batch.rows.insert(id.clone(), row).is_some_and(|previous| previous != row) {
                return None;
            }
        }
        Some(())
    }

    fn confirm_history(
        &mut self, state: &State, snapshot: &mm_core::recovery::Snapshot,
    ) -> Option<()> {
        let history = snapshot.cash_history.as_ref()?;
        let report = state.recovery.as_ref()?;
        if !snapshot.complete_cash || !report.issues.is_empty()
            || report.completed_ns != snapshot.completed_ns
            || fingerprint(snapshot).ok().as_deref() != Some(report.snapshot_hash.as_str())
        {
            return None;
        }
        let batch = self.batch.take().filter(|batch| {
            batch.receive_ns == snapshot.completed_ns
                && batch.evidence_sha256 == history.evidence_sha256
        });
        if batch.as_ref().map_or(0, |batch| batch.row_count) != history.trading_rows {
            return None;
        }
        let [start, end] = history.bounds_ms;
        if let Some(mut batch) = batch {
            if batch.rows.iter().any(|(id, row)| {
                !(start..end).contains(&row.reported_ms)
                    || self.rows.get(id).is_some_and(|previous| previous != row)
            }) {
                self.covered.clear();
                self.rows.clear();
                return None;
            }
            if let Some([_, closing_end]) = self.closing_ms {
                batch.rows.retain(|_, row| row.reported_ms < closing_end);
            }
            self.rows.append(&mut batch.rows);
        }
        let mut merged = [start.max(self.opening_ms[0]), end];
        if let Some([_, closing_end]) = self.closing_ms {
            merged[1] = merged[1].min(closing_end);
        }
        if merged[0] < merged[1] {
            let first = self.covered.partition_point(|range| range[1] < merged[0]);
            let count = self.covered[first..].partition_point(|range| range[0] <= merged[1]);
            for range in &self.covered[first..first + count] {
                merged = [merged[0].min(range[0]), merged[1].max(range[1])];
            }
            self.covered.splice(first..first + count, [merged]);
        }
        Some(())
    }

    fn value(&self, through: Watermark) -> Option<TerminalIncomeObservation> {
        let [closing_first, closing_end] = self.closing_ms?;
        let [opening_first, opening_end] = self.opening_ms;
        if closing_end <= opening_first
            || !self.covered.iter().any(|range| range[0] <= opening_first && closing_end <= range[1])
        {
            return None;
        }
        let mut funding = [0_i128; 2];
        let mut other = [0_i128; 2];
        for row in self.rows.values() {
            if !(opening_first..closing_end).contains(&row.reported_ms) {
                continue;
            }
            let total = if row.funding { &mut funding } else { &mut other };
            if (opening_end..closing_first).contains(&row.reported_ms) {
                total[0] = total[0].checked_add(row.amount_18)?;
                total[1] = total[1].checked_add(row.amount_18)?;
            } else {
                total[0] = total[0].checked_add(row.amount_18.min(0))?;
                total[1] = total[1].checked_add(row.amount_18.max(0))?;
            }
        }
        let interval = |[lower, upper]: [i128; 2]| {
            booked_money(lower).ok().zip(booked_money(upper).ok()).map(|(a, b)| a.hull(b))
        };
        Some(TerminalIncomeObservation {
            through,
            funding_income_x: interval(funding)?,
            other_income_x: interval(other)?,
        })
    }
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
        event: &Event,
    ) -> Option<Self> {
        let contract = &after.config.contract;
        if &before.config.contract != contract {
            return None;
        }
        let scale = mm_core::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)?;
        let factor = 10i128.pow(u32::from(scale));
        let mut net_fill = Some(0i128);
        let mut gross = Some(self.gross_trade_cash_18);
        let mut fees = Some(self.booked_fees_18);
        mm_core::learning::for_each_committed_fill(before, event, after, |_, prior, trade, _| {
            if prior.is_none() {
                let side = i128::from(trade.side);
                net_fill = net_fill.and_then(|net| {
                    net.checked_add(i128::from(trade.quantity).checked_mul(side)?)
                });
                gross = gross.and_then(|total| {
                    let amount = contract.notional(trade.price, trade.quantity).ok()?
                        .checked_mul(factor)?.checked_mul(side)?;
                    total.checked_sub(amount)
                });
            }
            if prior.is_none_or(|trade| trade.fee.is_none()) && trade.fee.is_some() {
                fees = fees.and_then(|total| total.checked_add(
                    trade.booked_fee_18(contract.money_decimals).ok().flatten()?,
                ));
            }
        }).ok()?;
        let net_fill = net_fill?;
        self.gross_trade_cash_18 = gross?;
        self.booked_fees_18 = fees?;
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
#[derive(Serialize, Deserialize, Clone)]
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

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct LateTerminalReductions {
    full: u64,
    partial: u64,
    zero: u64,
    rejected: u64,
    latest_outcome: Option<TerminalReductionOutcome>,
}

#[derive(Serialize, Deserialize, Clone)]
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

#[derive(Serialize, Deserialize, Clone)]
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

#[derive(Serialize, Deserialize, Clone)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    displayed_marked_change_before_fees_18: Option<Result<i128>>,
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
            let displayed_fill = (|| -> Result<(i128, i128)> {
                if booked_fill_atoms == 0 {
                    return Ok((0, 0));
                }
                let depth = attempt.pre_attempt_depth.as_ref().ok_or("pre-attempt depth unavailable")?
                    .depth.as_ref().map_err(Clone::clone)?;
                sweep.as_ref().ok_or("pre-attempt depth prefix unavailable")?
                    .displayed_fill_18(booked_fill_atoms, depth.mark_price_atoms)
            })();
            let gross_cash_difference_18 = (|| -> Result<i128> {
                if booked_fill_atoms == 0 {
                    return Ok(0);
                }
                let ledger_cash = gross_fill_cash_18.ok_or("booked gross cash unavailable")?;
                let &(displayed_cash, _) = displayed_fill.as_ref().map_err(Clone::clone)?;
                ledger_cash.checked_sub(displayed_cash).ok_or("terminal gross cash difference overflow".into())
            })();
            let outcome = TerminalReductionOutcome {
                attempt, through: watermark(), observed_ns: after.clock_ns, result, booked_fill_atoms,
                gross_fill_cash_18, gross_cash_difference_18: Some(gross_cash_difference_18),
                displayed_marked_change_before_fees_18: Some(displayed_fill.map(|(_, marked)| marked)),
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
            fees = fees.and_then(|total| total.checked_add(
                trade.booked_fee_18(contract.money_decimals).ok().flatten()?,
            ));
        }
        (quantity == expected_atoms).then_some((gross, fees))
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct TerminalPortfolio {
    active_orders: BTreeMap<u64, mm_core::engine::ManagedOrder>,
    pending_commands: Vec<mm_core::engine::Intent>,
    unsettled_reports: BTreeMap<u64, mm_core::engine::TerminalReport>,
    pending_fee_execution_ids: Vec<u64>,
}

impl TerminalPortfolio {
    fn capture(state: &State) -> Self {
        Self {
            active_orders: state.active_orders().map(|(&id, order)| (id, order.clone())).collect(),
            pending_commands: state.pending_commands().map(|(_, intent)| intent.clone()).collect(),
            unsettled_reports: state.unsettled_terminal_reports()
                .map(|(id, report)| (id, report.clone())).collect(),
            pending_fee_execution_ids: state.ledger.trades_awaiting_fee().map(|trade| trade.id).collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
// Keep the payload typed while decoding the full-width ledger integers.
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[derive(Clone)]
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
        economic_wealth: Option<mm_core::engine::EconomicWealth>,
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
        booked_cash_flows: Option<&'a TerminalCashFlows>,
        marked_inventory_change_18: Option<i128>,
        economic_wealth: Option<mm_core::engine::EconomicWealth>,
        booked_economic_change_from_opening: Option<Interval>,
        basis_change_from_opening: Option<Interval>,
        execution_settled: Option<bool>,
        request_attempts: Option<u64>,
        economic_requests: Option<u64>,
        committed_capital_seconds: Option<Interval>,
        risk_observation: Option<&'a TerminalRealizedRisk>,
        income_report_time_observation: Option<&'a TerminalIncomeObservation>,
        economic_change_by_native_report_time: Option<Interval>,
        risk_pending: bool,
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
    opening_pending_fees: Option<usize>,
    opening_economic_wealth: Option<mm_core::engine::EconomicWealth>,
    interrupted: bool,
    disposal_request_attempts: Option<u64>,
    reductions: Option<TerminalReductionStatus<'a>>,
    execution_settled_ns: Option<u64>,
    disposal_cutoff_ns: Option<u64>,
    cutoff: Option<TerminalCutoffStatus<'a>>,
    closing_reconciliation: Option<TerminalClosingReconciliation<'a>>,
    observed_cut: Option<TerminalDisposalCut>,
}

#[derive(Serialize)]
struct TerminalClosingReconciliation<'a> {
    through: Watermark,
    completed_ns: u64,
    reconciliation_sha256: String,
    trading_cash_18: i128,
    economic_change_x: Option<Interval>,
    economic_requests: Option<u64>,
    committed_capital_seconds: Option<Interval>,
    risk_observation: Option<&'a TerminalRealizedRisk>,
    risk_pending: bool,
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
    economic_wealth: Option<mm_core::engine::EconomicWealth>,
    economic_change_from_opening: Option<Interval>,
    basis_change_from_opening: Option<Interval>,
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
            opening_pending_fees: portfolio.map(|p| p.pending_fee_execution_ids.len()),
            opening_economic_wealth: self.qualified_opening_economic_wealth(),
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
                    marked_change_from_opening_18, economic_wealth,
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
                        booked_cash_flows: cash_flows,
                        marked_inventory_change_18,
                        economic_wealth: *economic_wealth,
                        booked_economic_change_from_opening: cash_flows.and_then(|_| self.economic_change(*economic_wealth)),
                        basis_change_from_opening: self.basis_change(*economic_wealth),
                        execution_settled,
                        request_attempts: self.cutoff_request_attempts,
                        economic_requests: self.cutoff_economic_requests,
                        committed_capital_seconds: self.cutoff_capital_seconds,
                        risk_observation: self.cutoff_risk.as_ref(),
                        income_report_time_observation: self.cutoff_income.as_ref(),
                        economic_change_by_native_report_time: self.cutoff_risk.as_ref()
                            .zip(self.cutoff_income.as_ref()).and_then(|(risk, income)| {
                                risk.inventory_and_executions_x.add(income.funding_income_x).ok()?
                                    .add(income.other_income_x).ok()
                            }),
                        risk_pending: self.cutoff_risk_window.is_some(),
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
                    economic_change_x: self.realized_change_x(state),
                    economic_requests: self.closing_economic_requests,
                    committed_capital_seconds: self.closing_capital_seconds,
                    risk_observation: self.closing_risk.as_ref(),
                    risk_pending: self.closing_risk_window.is_some(),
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
                let economic_wealth = Self::observed_economic_wealth(state, state.clock_ns);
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
                    economic_wealth,
                    economic_change_from_opening: self.economic_change(economic_wealth),
                    basis_change_from_opening: self.basis_change(economic_wealth),
                    next_reduce_depth: maximum_age_ns
                        .ok_or_else(|| "terminal depth maximum market age overflow".to_owned())
                        .and_then(|maximum| state.terminal_disposal_depth(maximum)),
                    session_settled: state.session_settled() && position_confirmed,
                })
            }),
        }
    }

    /// Settled disposal value relative to the economic opening wealth.
    fn realized_change_x(&self, state: &State) -> Option<Interval> {
        let opening = self.qualified_opening_economic_wealth()?;
        let settled = self.execution_settled_ns?;
        let reconciled = self.fees_reconciled_ns?;
        if settled < self.operating_end_ns || reconciled < settled {
            return None;
        }
        let closing_cash = self.committed_closing(state, reconciled)?.trading_cash_18;
        if self.closing_trading_cash_18 != Some(closing_cash) {
            return None;
        }
        opening.settled_change_x(closing_cash).ok()
    }

    fn qualified_opening_economic_wealth(&self) -> Option<mm_core::engine::EconomicWealth> {
        if self.interrupted || self.opening_through.is_none() || self.opening_cut_ns > self.operating_end_ns {
            return None;
        }
        self.opening_economic_wealth
    }

    fn economic_change(&self, closing: Option<mm_core::engine::EconomicWealth>) -> Option<Interval> {
        closing?.change_x_from(self.qualified_opening_economic_wealth()?).ok()
    }

    fn basis_change(&self, closing: Option<mm_core::engine::EconomicWealth>) -> Option<Interval> {
        closing?.basis?.sub(self.qualified_opening_economic_wealth()?.basis?).ok()
    }

    fn qualified_opening_wealth(&self, maximum_age_ns: u64) -> Option<i128> {
        let observation_ns = if self.opening_position_atoms == 0 {
            self.opening_cut_ns
        } else {
            self.opening_mark_receive_ns?
        };
        if self.interrupted || self.opening_through.is_none()
            || self.opening_cut_ns > self.operating_end_ns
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
        let closing = state.operating_ledger.disposal_settlement.as_ref()?;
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
        entry: &queue_entry::EntryFeedback,
    ) {
        let Some(end) = after.config.mandate.expires_ns else {
            return;
        };
        let discontinuity = after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || matches!(event, Event::AuthorityUnavailable { reason, .. }
                if reason == crate::daemon::CLOCK_JUMP);
        if after.clock_ns <= end {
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
                    record.censor_cutoff();
                }
                record.interrupt_open_disposal_evidence();
            }
            return;
        }
        if observation.as_ref().is_none_or(|record| record.operating_end_ns != end) {
            let authorization_sha256 = fingerprint(&after.config.mandate).ok();
            // Include all committed records at T in the opening state.
            // When resuming beyond T, the opening cut is left-censored.
            let opening = (before.clock_ns <= end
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
                opening_economic_wealth: opening.and_then(|state| Self::observed_economic_wealth(state, end)),
                cutoff: None,
                cutoff_cash_flows: opening.zip(after.config.mandate.disposal_cutoff_ns)
                    .and_then(|(state, _)| TerminalCashFlows::start(state)),
                cutoff_income_window: opening.zip(after.config.mandate.disposal_cutoff_ns)
                    .filter(|(_, cutoff)| *cutoff > end)
                    .and_then(|(state, _)| TerminalIncomeWindow::new(state, end)),
                cutoff_income: None,
                disposal_exposure: opening.filter(|state| Self::position_confirmed_at(state, end))
                    .and_then(|state| WindowExposure::start(state, end).ok().flatten()),
                cutoff_risk_window: None,
                cutoff_risk: None,
                closing_risk_window: None,
                closing_risk: None,
                closing_capital_seconds: opening.map(|_| Interval::point(0.0)),
                closing_economic_requests: opening.map(|_| 0),
                cutoff_capital_seconds: opening.zip(after.config.mandate.disposal_cutoff_ns)
                    .map(|_| Interval::point(0.0)),
                cutoff_economic_requests: opening.zip(after.config.mandate.disposal_cutoff_ns).map(|_| 0),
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
            record.cutoff_income_window = None;
            record.cutoff_income = None;
            record.disposal_request_attempts = None;
            if let Some(reductions) = &mut record.reductions {
                reductions.interrupted = true;
            }
            if record.cutoff.is_none() {
                record.censor_cutoff();
            }
            record.interrupt_open_disposal_evidence();
            return;
        }
        let chain_contiguous = previous.is_some_and(|(seq, _)| seq.checked_add(1) == Some(sequence));
        let contiguous = !record.interrupted && !discontinuity && chain_contiguous;
        if !contiguous {
            record.interrupt_open_disposal_evidence();
        }
        if let Some(reductions) = record.reductions.as_mut() {
            reductions.observe(sequence, &hash, before, after, event, previous.filter(|_| contiguous));
        }
        if let Some(cutoff_ns) = after.config.mandate.disposal_cutoff_ns {
            if record.cutoff.is_none() {
                if !contiguous {
                    record.censor_cutoff();
                } else {
                    record.observe_disposal_interval(sequence, previous, before, after, event, cutoff_ns);
                }
            }
            if contiguous {
                record.observe_cutoff_income(sequence, hash, after, event);
            } else {
                record.cutoff_income_window = None;
            }
        }
        if contiguous {
            for (window, value) in [
                (&mut record.cutoff_risk_window, &mut record.cutoff_risk),
                (&mut record.closing_risk_window, &mut record.closing_risk),
            ] {
                if let Some(open) = window {
                    match open.advance(sequence, hash, before, after, event, entry) {
                        Ok(None) => {}
                        Ok(Some(risk)) => {
                            *value = Some(risk);
                            *window = None;
                        }
                        Err(_) => *window = None,
                    }
                }
            }
            if let Some(exposure) = &mut record.disposal_exposure
                && (exposure.observe(before, after, event).is_err() || !exposure.quote_history_complete)
            {
                record.disposal_exposure = None;
            }
        }
        if record.fees_reconciled_ns.is_some() {
            return;
        }
        record.interrupted |= discontinuity || !chain_contiguous;
        if record.interrupted {
            record.disposal_request_attempts = None;
        } else {
            record.closing_capital_seconds = record.closing_capital_seconds.and_then(|total| {
                let start_ns = before.clock_ns.max(record.operating_end_ns);
                let occupancy = committed_capital_seconds(before, start_ns, after.clock_ns).ok().flatten()?;
                total.add(occupancy).ok()
            });
            if let Event::Attempt { command_id, .. } = event {
                record.disposal_request_attempts = record.disposal_request_attempts
                    .and_then(|count| count.checked_add(1));
                record.closing_economic_requests = record.closing_economic_requests.and_then(|count| {
                    count.checked_add(u64::from(before.is_economic_command(*command_id).ok()?))
                });
            }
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
            let cutoff_pending = after.config.mandate.disposal_cutoff_ns.is_some() && record.cutoff.is_none();
            let exposure = record.take_exposure_at_boundary(cutoff_pending);
            record.closing_risk_window = exposure.and_then(|exposure| {
                TerminalRiskWindow::new(exposure, after, snapshot.completed_ns, Some(after.ledger.position))
            });
        }
    }

    fn interrupt_open_disposal_evidence(&mut self) {
        self.disposal_exposure = None;
        self.cutoff_risk_window = None;
        self.closing_risk_window = None;
        if self.fees_reconciled_ns.is_none() {
            self.closing_capital_seconds = None;
            self.closing_economic_requests = None;
        }
    }

    fn take_exposure_at_boundary(&mut self, keep_observing: bool) -> Option<WindowExposure> {
        if keep_observing {
            self.disposal_exposure.as_ref()?.snapshot_for_terminal()
        } else {
            self.disposal_exposure.take()
        }
    }

    fn censor_cutoff(&mut self) {
        self.cutoff = Some(TerminalCutoff::Censored);
        self.cutoff_cash_flows = None;
        self.cutoff_income_window = None;
        self.cutoff_income = None;
        self.cutoff_request_attempts = None;
        self.cutoff_economic_requests = None;
        self.cutoff_capital_seconds = None;
        self.cutoff_risk_window = None;
    }

    fn observe_disposal_interval(
        &mut self, sequence: u64, previous: Option<(u64, [u8; 32])>,
        before: &State, after: &State, event: &Event, cutoff_ns: u64,
    ) {
        let end_ns = after.clock_ns.min(cutoff_ns);
        let start_ns = before.clock_ns.max(self.operating_end_ns);
        self.cutoff_capital_seconds = self.cutoff_capital_seconds.and_then(|total| {
            let occupancy = committed_capital_seconds(before, start_ns, end_ns).ok().flatten()?;
            total.add(occupancy).ok()
        });
        if after.clock_ns > cutoff_ns {
            // The first record strictly after T_g closes the committed cut.
            // Its private executions can still have occurred before T_g.
            let Some((previous_sequence, previous_hash)) = previous.filter(|(seq, _)| {
                seq.checked_add(1) == Some(sequence)
                    && before.clock_ns <= cutoff_ns
                    && before.config.mandate.expires_ns == Some(self.operating_end_ns)
                    && before.config.mandate.disposal_cutoff_ns == Some(cutoff_ns)
            }) else {
                self.censor_cutoff();
                return;
            };
            self.cutoff = Some(self.capture_cutoff(previous_sequence, previous_hash, before, cutoff_ns));
            if cutoff_ns == self.operating_end_ns {
                self.cutoff_risk_window = None;
                if self.fees_reconciled_ns.is_some() {
                    self.disposal_exposure = None;
                }
                if Self::position_confirmed_at(before, cutoff_ns) {
                    self.cutoff_income = Some(TerminalIncomeObservation {
                        through: Watermark {
                            sequence: previous_sequence,
                            chain_sha256: mm_core::journal::hex(&previous_hash),
                        },
                        funding_income_x: Interval::point(0.0),
                        other_income_x: Interval::point(0.0),
                    });
                    self.cutoff_risk = Some(TerminalRealizedRisk {
                        through: Watermark {
                            sequence: previous_sequence,
                            chain_sha256: mm_core::journal::hex(&previous_hash),
                        },
                        bbo_confirmed_native_ms: None,
                        opening_position_atoms: before.ledger.position,
                        closing_position_atoms: before.ledger.position,
                        running_risk_x: Interval::point(0.0),
                        inventory_change_x: Interval::point(0.0),
                        gross_trade_cash_18: 0,
                        booked_execution_fees_18: 0,
                        inventory_and_executions_x: Interval::point(0.0),
                    });
                }
                return;
            }
            let cutoff_support = private_calibration::ExecutionClock::at_cut(before, cutoff_ns)
                .and_then(|clock| clock.history_window_ms(cutoff_ns, cutoff_ns));
            if let Some(window) = &mut self.cutoff_income_window {
                if let Some(closing_ms) = cutoff_support {
                    window.close(closing_ms);
                } else {
                    self.cutoff_income_window = None;
                }
            }
            let exposure = self.take_exposure_at_boundary(self.fees_reconciled_ns.is_none());
            self.cutoff_risk_window = exposure.and_then(|exposure| {
                TerminalRiskWindow::new(exposure, before, cutoff_ns, None)
            });
            return;
        }

        self.cutoff_cash_flows = self.cutoff_cash_flows.and_then(|flows| flows.advance(before, after, event));
        if let Event::Attempt { command_id, .. } = event {
            self.cutoff_request_attempts = self.cutoff_request_attempts.and_then(|count| count.checked_add(1));
            self.cutoff_economic_requests = self.cutoff_economic_requests.and_then(|count| {
                count.checked_add(u64::from(before.is_economic_command(*command_id).ok()?))
            });
        }
    }

    fn observe_cutoff_income(&mut self, sequence: u64, hash: [u8; 32], state: &State, event: &Event) {
        let Some(window) = &mut self.cutoff_income_window else { return };
        match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
                if frame.source == "private/history" =>
            {
                if window.stage_history(state, frame).is_none() {
                    self.cutoff_income_window = None;
                    self.cutoff_income = None;
                }
            }
            Event::Reconciliation(snapshot) => {
                if window.confirm_history(state, snapshot).is_some() {
                    self.cutoff_income = window.value(Watermark {
                        sequence,
                        chain_sha256: mm_core::journal::hex(&hash),
                    });
                } else if window.covered.is_empty() {
                    self.cutoff_income = None;
                }
            }
            _ => {}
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
            economic_wealth: Self::observed_economic_wealth(state, cutoff_ns),
        }
    }

    fn observed_economic_wealth(state: &State, at_ns: u64) -> Option<mm_core::engine::EconomicWealth> {
        if !Self::position_confirmed_at(state, at_ns) {
            return None;
        }
        state.economic_wealth_at(at_ns).ok().flatten()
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
#[derive(Serialize, Deserialize, Clone)]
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
        let wealth = |state: &State| state.marked_trading_wealth(clock_ns).and_then(|wealth| wealth.trading_wealth_18());
        let marked_wealth = wealth(before).zip(wealth(after)).and_then(|(start, end)| end.checked_sub(start));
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
        })
    }
}

/// Integral of the margin of the committed position and working orders.
fn committed_capital_seconds(state: &State, start_ns: u64, end_ns: u64) -> Result<Option<Interval>> {
    if end_ns <= start_ns {
        return Ok(Some(Interval::point(0.0)));
    }
    if state.position_confirmed && state.ledger.position == 0 && state.execution_settled() {
        return Ok(Some(Interval::point(0.0)));
    }
    let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)
        .ok_or("capital Mark age overflow")?;
    let Some(mark) = state.official_mark.as_ref().filter(|mark| {
        mark.receive_ns <= start_ns && end_ns - mark.receive_ns <= maximum_age_ns
    }) else {
        return Ok(None);
    };
    let Some(margin) = state.occupied_margin_at(mark.margin_atoms()?)? else {
        return Ok(None);
    };
    let seconds = Interval::from_integer(i128::from(end_ns - start_ns))
        .div_positive(Interval::point(1_000_000_000.0))?;
    mm_core::control::reward::capital_money_seconds(&state.config.contract, margin, seconds).map(Some)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowExecution {
    execution_ms: u64,
    native_id: u64,
    ledger_id: u64,
    quantity: i64,
}

impl WindowExecution {
    fn validate_trade(&self, trade: &mm_core::ledger::Trade) -> Result<()> {
        if trade.id != self.ledger_id || trade.native_trade_id != Some(self.native_id)
            || trade.execution_ms != Some(self.execution_ms)
            || trade.quantity.checked_mul(trade.side) != Some(self.quantity)
        {
            return Err("terminal booked trade differs from its native path identity".into());
        }
        Ok(())
    }

}

/// The BBO changes of one native millisecond: the quote variation in
/// money² per squared quantity atom, the rising and the falling changes of
/// X in money per quantity atom (their order against the millisecond's
/// fills is not identified), and the BBO after its last change.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QuoteRow {
    ms: u64,
    variation: Interval,
    rise: Interval,
    fall: Interval,
    bbo: [i64; 2],
}

/// Committed quote changes and executions in one covered window. Quote
/// variation is accumulated within each native millisecond in money² per
/// squared quantity atom. Separate fill rows preserve the inventory prefixes.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowExposure {
    opening_ns: u64,
    opening_position: i64,
    opening_inventory_x: Option<Interval>,
    opening_clock: Option<private_calibration::ExecutionClock>,
    quotes: Vec<QuoteRow>,
    fills: Vec<WindowExecution>,
    constant_risk: Option<Interval>,
    /// With `constant_risk` (no fill in the window): the opening
    /// inventory's mark-to-market on X, Σ u·q·ΔX.
    constant_mtm: Option<Interval>,
    quote_history_complete: bool,
}

/// What one diagnostic window's exposure realized (§6.3 实际库存盯市损益及
/// 已授权 BBO 风险代理对比, 成交条件 markout): the risk proxy
/// Σ(u q₋ ΔX)², the inventory's mark-to-market Σ u q₋ ΔX on the same BBO
/// changes, and the fills' markouts.
struct RealizedExposure {
    risk: Interval,
    inventory_mtm: Interval,
    markout: Option<WindowMarkout>,
}

/// Markouts of the window's own fills on the economic price X, per side
/// [ask (sells), bid (buys)], money: s·u·f·(X − p) with X at the end of the
/// first native millisecond with a BBO change after the fill (`next`; a
/// change in the fill's own millisecond may come before or after it, so
/// both ends are enclosed) and X at the window end (`end`, the next real
/// release, model or ordinary Funding boundary). Fills without a later BBO
/// change in the window have no `next` and are counted apart. Diagnostic
/// time structure of the existing windows, not a decision horizon.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowMarkout {
    fills: [u64; 2],
    next: [Interval; 2],
    without_next: [u64; 2],
    end: [Interval; 2],
}

impl WindowExposure {
    fn snapshot_for_terminal(&self) -> Option<Self> {
        let row_bytes = self.quotes.len().checked_mul(size_of::<QuoteRow>())?
            .checked_add(self.fills.len().checked_mul(size_of::<WindowExecution>())?)?;
        if row_bytes > super::resource_pressure::calibration_index_budget() as usize {
            return None;
        }
        let mut quotes = Vec::new();
        quotes.try_reserve_exact(self.quotes.len()).ok()?;
        quotes.extend_from_slice(&self.quotes);
        let mut fills = Vec::new();
        fills.try_reserve_exact(self.fills.len()).ok()?;
        fills.extend_from_slice(&self.fills);
        Some(Self {
            opening_ns: self.opening_ns,
            opening_position: self.opening_position,
            opening_inventory_x: self.opening_inventory_x,
            opening_clock: self.opening_clock,
            quotes,
            fills,
            constant_risk: self.constant_risk,
            constant_mtm: self.constant_mtm,
            quote_history_complete: self.quote_history_complete,
        })
    }

    fn start(state: &State, opening_ns: u64) -> Result<Option<Self>> {
        if !state.position_confirmed {
            return Ok(None);
        }
        let bbo = state.economic_bbo_at(opening_ns)?;
        let quote_covered = bbo.is_some();
        let opening_inventory_x = if state.ledger.position == 0 {
            Some(Interval::point(0.0))
        } else {
            bbo.map(|quote| EconomicPrice::from_bbo_atoms(quote.bid, quote.ask)?
                .inventory_value(&state.config.contract, state.ledger.position)).transpose()?
        };
        Ok(Some(Self {
            opening_ns,
            opening_position: state.ledger.position,
            opening_inventory_x,
            opening_clock: private_calibration::ExecutionClock::at_cut(state, opening_ns),
            quotes: Vec::new(),
            fills: Vec::new(),
            constant_risk: (quote_covered || state.ledger.position == 0).then_some(Interval::point(0.0)),
            constant_mtm: (quote_covered || state.ledger.position == 0).then_some(Interval::point(0.0)),
            quote_history_complete: quote_covered,
        }))
    }

    fn observe(&mut self, before: &State, after: &State, event: &Event) -> Result<()> {
        if !before.position_confirmed || !after.position_confirmed {
            self.constant_risk = None;
            self.constant_mtm = None;
        }
        self.record_fills(before, after, event, None)?;
        let time = Self::quote_progress(before, after);
        let endpoints = before.economic_bbo_at(after.clock_ns)?.zip(after.economic_bbo_at(after.clock_ns)?);
        let Some(((from, to), (time, changed))) = endpoints.zip(time) else {
            self.quote_history_complete = false;
            if self.opening_position != 0 {
                self.constant_risk = None;
                self.constant_mtm = None;
            }
            return Ok(());
        };
        if !changed {
            return Ok(());
        }
        let bbo = [to.bid, to.ask];
        let from = EconomicPrice::from_bbo_atoms(from.bid, from.ask)?;
        let to = EconomicPrice::from_bbo_atoms(to.bid, to.ask)?;
        self.record_quote_jump(&after.config.contract, time, from, to, bbo)
    }

    fn record_quote_jump(
        &mut self, contract: &mm_core::contracts::Contract, time: u64, from: EconomicPrice, to: EconomicPrice,
        bbo: [i64; 2],
    ) -> Result<()> {
        use mm_core::control::reward::economic_quote_change;
        if from == to {
            return Ok(());
        }
        if let Some(total) = self.constant_risk {
            let (cash, risk) = economic_quote_change(contract, self.opening_position, Some(from), Some(to))?;
            self.constant_risk = Some(total.add(risk)?.max(Interval::point(0.0)));
            self.constant_mtm = self.constant_mtm.map(|mtm| mtm.add(cash)).transpose()?;
        }
        if self.quote_history_complete {
            let (change, variation) = economic_quote_change(contract, 1, Some(from), Some(to))?;
            let zero = Interval::point(0.0);
            let (rise, fall) = if to > from { (change, zero) } else { (zero, change) };
            if let Some(row) = self.quotes.last_mut()
                && row.ms == time
            {
                row.variation = row.variation.add(variation)?.max(zero);
                row.rise = row.rise.add(rise)?;
                row.fall = row.fall.add(fall)?;
                row.bbo = bbo;
            } else if Self::reserve_row(&mut self.quotes, self.fills.capacity() * size_of::<WindowExecution>()) {
                self.quotes.push(QuoteRow { ms: time, variation, rise, fall, bbo });
            } else {
                self.quote_history_complete = false;
            }
        }
        Ok(())
    }

    fn quote_progress(before: &State, after: &State) -> Option<(u64, bool)> {
        let source = mm_core::input::PublicStream::BookTicker.source();
        let previous = before.public_sources.get(source)?;
        let next = after.public_sources.get(source)?;
        if previous.epoch != next.epoch || previous.identified_gap() || next.identified_gap() {
            return None;
        }
        let (a, b) = previous.last.as_ref().zip(next.last.as_ref())?;
        let (from_ms, to_ms) = a.transaction_ms.zip(b.transaction_ms)?;
        (a.connection == b.connection && !a.historical && !b.historical && from_ms <= to_ms)
            .then_some((to_ms, a.payload_sha256 != b.payload_sha256))
    }

    /// Retain first bookings through the frozen exchange-time support. For
    /// later WAL records, executions definitely past the cutoff are ignored.
    fn record_fills(&mut self, before: &State, after: &State, event: &Event, before_ms: Option<u64>) -> Result<()> {
        let mut observed_delta = Some(0i64);
        let mut observed_fills = 0usize;
        mm_core::learning::for_each_committed_fill(before, event, after, |_, prior, trade, _| {
            if prior.is_some() {
                return;
            }
            self.constant_risk = None;
            self.constant_mtm = None;
            observed_fills += 1;
            let quantity = trade.quantity.checked_mul(trade.side);
            observed_delta = observed_delta.zip(quantity).and_then(|(total, quantity)| total.checked_add(quantity));
            if !self.quote_history_complete {
                return;
            }
            if trade.execution_ms.zip(before_ms).is_some_and(|(ms, end)| ms >= end) {
                return;
            }
            if let (Some(ms), Some(id), Some(quantity)) = (trade.execution_ms, trade.native_trade_id, quantity)
                && Self::reserve_row(&mut self.fills, self.quotes.capacity() * size_of::<QuoteRow>())
            {
                self.fills.push(WindowExecution {
                    execution_ms: ms,
                    native_id: id,
                    ledger_id: trade.id,
                    quantity,
                });
            } else {
                self.quote_history_complete = false;
            }
        })?;
        let position_delta = i128::from(after.ledger.position) - i128::from(before.ledger.position);
        if observed_delta.map(i128::from) != Some(position_delta)
            || after.ledger.trade_count().checked_sub(before.ledger.trade_count()) != Some(observed_fills)
            || (&before.config.contract != &after.config.contract
                && !before.config.contract.same_accounting_basis(&after.config.contract)?)
        {
            self.constant_risk = None;
            self.constant_mtm = None;
            self.quote_history_complete = false;
        }
        Ok(())
    }

    fn reserve_row<T>(rows: &mut Vec<T>, other_capacity_bytes: usize) -> bool {
        if rows.len() < rows.capacity() {
            return true;
        }
        let budget = super::resource_pressure::calibration_index_budget() as usize;
        let available_rows = budget.saturating_sub(other_capacity_bytes) / size_of::<T>();
        let target = rows.capacity().saturating_mul(2).max(rows.len() + 1).min(available_rows);
        target > rows.len() && rows.try_reserve_exact(target - rows.len()).is_ok()
    }

    /// Settlement proves the set of portfolio executions is closed. Source
    /// arrival order can differ from the native execution clock.
    fn finish(mut self, state: &State) -> Result<Option<RealizedExposure>> {
        if !state.position_confirmed || !state.execution_settled() {
            return Ok(None);
        }
        if let Some((risk, inventory_mtm)) = self.constant_risk.zip(self.constant_mtm) {
            return Ok(Some(RealizedExposure { risk, inventory_mtm, markout: None }));
        }
        let Some([_, first_inside]) = self.opening_clock
            .and_then(|clock| clock.history_window_ms(self.opening_ns, self.opening_ns))
        else {
            return Ok(None);
        };
        let Some([first_ambiguous, _]) = private_calibration::ExecutionClock::at_cut(state, state.clock_ns)
            .and_then(|clock| clock.history_window_ms(state.clock_ns, state.clock_ns))
        else {
            return Ok(None);
        };
        let Some((risk, inventory_mtm, position)) = self.native_risk(first_inside, first_ambiguous)? else {
            return Ok(None);
        };
        if position != state.ledger.position {
            return Ok(None);
        }
        let markout = self.markout(state)?;
        Ok(Some(RealizedExposure { risk, inventory_mtm, markout }))
    }

    /// The fills' markouts (`WindowMarkout`) at the window's close, with the
    /// fills sorted on the native clock (`native_risk`). None without the
    /// closing economic BBO or a booked fill's ledger record.
    fn markout(&self, state: &State) -> Result<Option<WindowMarkout>> {
        use mm_core::control::reward::booked_money;
        let Some(closing) = state.economic_bbo_at(state.clock_ns)? else {
            return Ok(None);
        };
        let closing = EconomicPrice::from_bbo_atoms(closing.bid, closing.ask)?;
        let contract = &state.config.contract;
        let scale = mm_core::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)
            .ok_or("markout precision exceeds ledger precision")?;
        let factor = 10_i128.pow(u32::from(scale));
        let zero = Interval::point(0.0);
        let mut out = WindowMarkout { fills: [0; 2], next: [zero; 2], without_next: [0; 2], end: [zero; 2] };
        for fill in &self.fills {
            let Some(trade) = state.ledger.lookup_trade(fill.ledger_id)? else {
                return Ok(None);
            };
            fill.validate_trade(&trade)?;
            // s·u·f·(X − p): the signed quantity valued at X less its cost.
            let cost = contract.notional(trade.price, trade.quantity)?
                .checked_mul(factor).and_then(|value| value.checked_mul(i128::from(trade.side)))
                .ok_or("markout execution cost overflow")?;
            let cost = booked_money(cost)?;
            let value_at = |x: EconomicPrice| x.inventory_value(contract, fill.quantity)?.sub(cost);
            let side = usize::from(fill.quantity > 0);
            out.fills[side] += 1;
            out.end[side] = out.end[side].add(value_at(closing)?)?;
            // The first millisecond after the fill's with a BBO change; a
            // change in the fill's own millisecond is not ordered against it.
            let later = self.quotes.partition_point(|row| row.ms <= fill.execution_ms);
            let Some(next) = self.quotes.get(later) else {
                out.without_next[side] += 1;
                continue;
            };
            let mut markout = value_at(EconomicPrice::from_bbo_atoms(next.bbo[0], next.bbo[1])?)?;
            if let Some(same) = later.checked_sub(1).and_then(|index| self.quotes.get(index))
                .filter(|row| row.ms == fill.execution_ms)
            {
                markout = markout.hull(value_at(EconomicPrice::from_bbo_atoms(same.bbo[0], same.bbo[1])?)?);
            }
            out.next[side] = out.next[side].add(markout)?;
        }
        Ok(Some(out))
    }

    /// Read the booked gross cash and fee for the same execution identities
    /// used by the risk path, including fills first booked after the cutoff.
    fn execution_cash(&self, state: &State) -> Result<Option<(i128, i128)>> {
        let contract = &state.config.contract;
        let scale = mm_core::RESIDUAL_DECIMALS.checked_sub(contract.money_decimals)
            .ok_or("terminal execution cash precision exceeds ledger precision")?;
        let factor = 10_i128.pow(u32::from(scale));
        let mut gross = 0i128;
        let mut fees = Some(0i128);
        for fill in &self.fills {
            let trade = state.ledger.lookup_trade(fill.ledger_id)?
                .ok_or("terminal path execution is absent from the ledger")?;
            fill.validate_trade(&trade)?;
            let cost = contract.notional(trade.price, trade.quantity)?
                .checked_mul(factor).and_then(|value| value.checked_mul(i128::from(trade.side)))
                .ok_or("terminal execution cash overflow")?;
            gross = gross.checked_sub(cost).ok_or("terminal gross execution cash overflow")?;
            let booked_fee = trade.booked_fee_18(contract.money_decimals)?;
            fees = fees.zip(booked_fee).map(|(total, fee)| {
                total.checked_add(fee).ok_or("terminal execution fee total overflow")
            }).transpose()?;
        }
        Ok(fees.map(|fees| (gross, fees)))
    }

    /// The running risk Σ(u q₋ ΔX)², the inventory's mark-to-market
    /// Σ u q₋ ΔX on the same changes (each millisecond's rises and falls
    /// enclosed over the inventories its fills reach), and the closing
    /// position.
    fn native_risk(&mut self, first_inside: u64, first_ambiguous: u64) -> Result<Option<(Interval, Interval, i64)>> {
        use mm_core::control::reward::economic_batch_risk;
        if !self.quote_history_complete
            || self.fills.iter().any(|fill| fill.execution_ms < first_inside || fill.execution_ms >= first_ambiguous)
            || self.quotes.first().is_some_and(|row| row.ms < first_inside)
            || self.quotes.last().is_some_and(|row| row.ms >= first_ambiguous)
        {
            return Ok(None);
        }
        self.fills.sort_unstable_by_key(|fill| (fill.execution_ms, fill.native_id));
        if self.fills.windows(2).any(|pair| pair[0].native_id >= pair[1].native_id) {
            return Ok(None);
        }
        let mut position = self.opening_position;
        let mut risk = Interval::point(0.0);
        let mut inventory_mtm = Interval::point(0.0);
        let mut fills = self.fills.iter().peekable();
        for row in &self.quotes {
            let ms = row.ms;
            while let Some(fill) = fills.next_if(|fill| fill.execution_ms < ms) {
                position = position.checked_add(fill.quantity).ok_or("window position overflow")?;
            }
            // The signed inventories the millisecond's fills reach.
            let mut reached = (position, position);
            let mut running = position;
            let same_ms = std::iter::from_fn(|| {
                fills.next_if(|fill| fill.execution_ms == ms).map(|fill| fill.quantity)
            }).inspect(|quantity| {
                running = running.saturating_add(*quantity);
                reached = (reached.0.min(running), reached.1.max(running));
            });
            risk = risk.add(economic_batch_risk(row.variation, &mut position, same_ms)?)?;
            let held = Interval::from_integer(i128::from(reached.0)).hull(Interval::from_integer(i128::from(reached.1)));
            inventory_mtm = inventory_mtm.add(row.rise.mul(held)?)?.add(row.fall.mul(held)?)?;
        }
        for fill in fills {
            position = position.checked_add(fill.quantity).ok_or("window position overflow")?;
        }
        Ok(Some((risk.max(Interval::point(0.0)), inventory_mtm, position)))
    }
}

/// Realized rates over each installed control publication: diagnostics of
/// the approved weights against realized wealth (#410), never fed back.
#[derive(Default, Serialize, Deserialize, Clone)]
struct OperatingWindows {
    window_start_ns: Option<u64>,
    start_economic_wealth: Option<mm_core::engine::EconomicWealth>,
    start_trades: usize,
    attempted_requests: u64,
    maker_notional_atoms: i128,
    capital_seconds: Option<Interval>,
    exposure: Option<WindowExposure>,
    last_clock_ns: Option<u64>,
    completed_count: u64,
    latest_completed: Option<CompletedWindow>,
    /// The completed windows' inventory mark-to-market against the risk
    /// proxy and their fills' markouts, summed (`ExposureComparison`).
    comparison: ExposureComparison,
    /// The release and calendar the open window began under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boundary: Option<WindowBoundary>,
}

/// What ends a diagnostic window: a real model install, a renewed value
/// release (its evidence cut), or a booked ordinary Funding settlement —
/// whichever comes first, with or without an installed control.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct WindowBoundary {
    model_epoch: u64,
    value_through_sequence: Option<u64>,
    latest_regular_funding_ms: Option<u64>,
}

impl WindowBoundary {
    fn of(state: &State) -> Self {
        Self {
            model_epoch: state.model_epoch,
            value_through_sequence: state.control.as_ref().map(|control| control.evidence_through.sequence),
            latest_regular_funding_ms: state.funding_history.as_ref()
                .and_then(|history| history.latest_regular)
                .map(|settlement| settlement.settlement_ms),
        }
    }
}

impl OperatingWindows {
    /// Records were not observed: the open window lacks their requests,
    /// BBO changes and held margin, so it is dropped unfinished and the
    /// next record opens a new one. Completed windows stay.
    fn interrupt(&mut self) {
        self.window_start_ns = None;
        self.start_economic_wealth = None;
        self.last_clock_ns = None;
        self.capital_seconds = None;
        self.exposure = None;
        self.boundary = None;
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CompletedWindow {
    start_ns: u64,
    end_ns: u64,
    fills: u64,
    maker_rate: f64,
    profit_rate_x: Option<Interval>,
    risk_rate_x: Option<Interval>,
    /// The inventory's mark-to-market on X over the window, Σ u q₋ ΔX at
    /// the BBO changes the risk proxy squares (money; not a rate).
    inventory_mtm_x: Option<Interval>,
    /// The window's fills' markouts (`WindowMarkout`).
    markout: Option<WindowMarkout>,
    request_rate: f64,
    capital_mean: Option<Interval>,
}

/// The realized inventory mark-to-market against the approved BBO risk
/// proxy (final design §6.3 实际库存盯市损益及已授权 BBO 风险代理对比), over
/// every completed window that has both: their count, Σ MTM (money),
/// Σ MTM² of each window and Σ of its risk proxy Σ(u q₋ ΔX)² (money²).
/// The proxy is the per-change quadratic variation of the same MTM; set
/// against the windows' squared MTM it shows whether the per-change proxy
/// overstates (BBO bounce) or understates the variation over a window.
/// Records only: a systematic gap goes to the owner for the objective's
/// approval (§6.3), never into the weights. With the fills' markouts per
/// side [ask, bid] (`WindowMarkout`, summed over the windows that have one).
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExposureComparison {
    windows: u64,
    inventory_mtm_x: Interval,
    inventory_mtm_squared_x: Interval,
    risk_x: Interval,
    markout_windows: u64,
    markout: WindowMarkout,
}

impl Default for ExposureComparison {
    fn default() -> Self {
        let zero = Interval::point(0.0);
        Self {
            windows: 0,
            inventory_mtm_x: zero,
            inventory_mtm_squared_x: zero,
            risk_x: zero,
            markout_windows: 0,
            markout: WindowMarkout { fills: [0; 2], next: [zero; 2], without_next: [0; 2], end: [zero; 2] },
        }
    }
}

impl ExposureComparison {
    fn add(&mut self, realized: &RealizedExposure) -> Result<()> {
        let mtm = realized.inventory_mtm;
        self.windows += 1;
        self.inventory_mtm_x = self.inventory_mtm_x.add(mtm)?;
        self.inventory_mtm_squared_x = self.inventory_mtm_squared_x.add(mtm.mul(mtm)?.max(Interval::point(0.0)))?;
        self.risk_x = self.risk_x.add(realized.risk)?;
        if let Some(markout) = &realized.markout {
            self.markout_windows += 1;
            let total = &mut self.markout;
            for side in 0..2 {
                total.fills[side] += markout.fills[side];
                total.without_next[side] += markout.without_next[side];
                total.next[side] = total.next[side].add(markout.next[side])?;
                total.end[side] = total.end[side].add(markout.end[side])?;
            }
        }
        Ok(())
    }
}

impl OperatingWindows {
    fn observe(
        &mut self,
        before: &State,
        after: &State,
        event: &Event,
        money_scale: f64,
    ) -> Result<()> {
        let now_ns = after.clock_ns;
        if now_ns < before.clock_ns || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || matches!(event, Event::AuthorityUnavailable { reason, .. } if reason == crate::daemon::CLOCK_JUMP)
        {
            self.interrupt();
        }
        let economic_wealth = after.economic_wealth_at(now_ns)?;
        if let Some((start_ns, total)) = self.last_clock_ns.zip(self.capital_seconds) {
            self.capital_seconds = committed_capital_seconds(before, start_ns, now_ns)?
                .map(|seconds| total.add(seconds)).transpose()?;
        }
        if let Some(exposure) = self.exposure.as_mut() {
            exposure.observe(before, after, event)?;
        }
        self.last_clock_ns = Some(now_ns);
        // The requests the constraint prices: economic commands as they are
        // sent. A protective reduction is outside the request authorization.
        if let Event::Attempt { command_id, .. } = event
            && before.is_economic_command(*command_id)?
        {
            self.attempted_requests = self.attempted_requests.saturating_add(1);
        }
        let mut maker_notional: Result<i128> = Ok(self.maker_notional_atoms);
        mm_core::learning::for_each_committed_fill(before, event, after, |_, prior, trade, _| {
            if trade.maker == Some(true) && prior.is_none_or(|prior| prior.maker != Some(true)) {
                maker_notional = std::mem::replace(&mut maker_notional, Ok(0)).and_then(|total| {
                    let notional = after.config.contract.notional(trade.price, trade.quantity)?;
                    total.checked_add(notional).ok_or_else(|| "operating maker notional overflow".into())
                });
            }
        })?;
        self.maker_notional_atoms = maker_notional?;
        let Some(start) = self.window_start_ns else {
            self.window_start_ns = Some(now_ns);
            self.start_economic_wealth = economic_wealth;
            self.start_trades = after.ledger.trade_count();
            self.attempted_requests = 0;
            self.maker_notional_atoms = 0;
            self.capital_seconds = Some(Interval::point(0.0));
            self.exposure = after.execution_settled().then(|| WindowExposure::start(after, now_ns))
                .transpose()?.flatten();
            self.boundary = Some(WindowBoundary::of(after));
            return Ok(());
        };
        // Diagnostic window: it ends at the next real release, model or
        // ordinary Funding boundary (`WindowBoundary`), or as soon as its
        // exposure record is no longer admitted inside the calibration
        // budget, so its memory never outgrows that budget.
        let exhausted = self.exposure.as_ref().is_some_and(|exposure| !exposure.quote_history_complete);
        if self.boundary == Some(WindowBoundary::of(after)) && !exhausted {
            return Ok(());
        }
        let seconds = (now_ns - start) as f64 / 1e9;
        let fills = after.ledger.trade_count().saturating_sub(self.start_trades) as u64;
        let duration = Interval::from_integer(i128::from(now_ns - start));
        let profit_rate_x = self.start_economic_wealth.zip(economic_wealth)
            .map(|(start, end)| {
                end.change_x_from(start)?.mul(Interval::point(1_000_000_000.0))?.div_positive(duration)
            }).transpose()?;
        let maker_rate = self.maker_notional_atoms as f64 / money_scale / seconds;
        let request_rate = self.attempted_requests as f64 / seconds;
        let rate = |total: Interval| total.mul(Interval::point(1_000_000_000.0))?.div_positive(duration);
        let capital_mean = self.capital_seconds.map(rate).transpose()?;
        let realized = self.exposure.take().map(|exposure| exposure.finish(after))
            .transpose()?.flatten();
        let risk_rate_x = realized.as_ref().map(|realized| rate(realized.risk)).transpose()?;
        if let Some(realized) = &realized {
            self.comparison.add(realized)?;
        }
        self.latest_completed = Some(CompletedWindow {
            start_ns: start,
            end_ns: now_ns,
            fills,
            maker_rate,
            profit_rate_x,
            risk_rate_x,
            inventory_mtm_x: realized.as_ref().map(|realized| realized.inventory_mtm),
            markout: realized.as_ref().and_then(|realized| realized.markout),
            request_rate,
            capital_mean,
        });
        self.completed_count = self.completed_count.saturating_add(1);
        self.window_start_ns = Some(now_ns);
        self.start_economic_wealth = economic_wealth;
        self.start_trades = after.ledger.trade_count();
        self.attempted_requests = 0;
        self.maker_notional_atoms = 0;
        self.capital_seconds = Some(Interval::point(0.0));
        self.exposure = after.execution_settled().then(|| WindowExposure::start(after, now_ns))
                .transpose()?.flatten();
        self.boundary = Some(WindowBoundary::of(after));
        Ok(())
    }
}

// ---------------------------------------------------------------- learner state

fn local_mark_risk(
    official_mark: &super::public_learner::official_mark::Learning,
    state: &State, model: &Model, through: &Watermark, end: u64, confidence: f64,
) -> Result<mm_core::control::mark_risk::OfficialMarkRiskEvidence> {
    use mm_core::control::mark_risk::OfficialMarkRiskEvidence;
    let law = official_mark.coverage_at_cut(state, &model.market, through)?;
    // The response of the installed law at the learned event marks (#407
    // K1), over the operating horizon, or why none applies. The operator is
    // built here, on the Learner thread, and carried in memory with the
    // evidence. A response that cannot be formed, or whose forecast its own
    // prospective score rejects at some interval length, leaves the rest of
    // the Official Mark evidence standing and the point rows Unknown.
    let horizon_seconds = end.saturating_sub(state.clock_ns) as f64 / 1e9;
    let scores = official_mark.response_scores(&model.market.parameters_sha256);
    let formed = official_mark.trade_impacts()
        .response(&model.market, &model.market_basis_sha256()?, horizon_seconds)
        .and_then(|mut response| {
            let operator = response.operator(&model.market.parameters)
                .map_err(|reason| format!("conditional price response operator: {reason}"))?;
            if !operator.defect.is_finite() {
                return Err("conditional price response operator has no finite defect".into());
            }
            response.prospective = scores.clone();
            if let Some(score) = scores.iter().find(|score| score.rejects(confidence, scores.len())) {
                return Ok((response, Some(format!(
                    "prospective score rejects the conditional price response over {} Official Mark receipts ({:.3} s): squared error exceeds the zero forecast by {:e} ticks² (mean squared excess {:e}) over {:.1} effective intervals, {} lengths tested at confidence {confidence}",
                    score.receipts, score.seconds, score.excess_ticks_squared, score.excess_second_moment,
                    score.effective_intervals, scores.len(),
                ))));
            }
            // The numerical value at this cut's memory, against its own
            // sampling error.
            let numerical = state.market.as_ref().filter(|market| market.degraded.is_none())
                .ok_or_else(|| -> String { "market coordinates unavailable".into() })
                .and_then(|market| {
                    let mut memory = market.memory.clone();
                    memory.advance(&model.market.parameters, model.market.model_time(state.clock_ns)?)?;
                    response.numerical_check(&model.market.parameters, &memory.h)
                });
            if let Err(reason) = numerical {
                return Ok((response, Some(format!("conditional price response not numerically identified: {reason}"))));
            }
            Ok((response, None))
        });
    let (price_response, price_response_unavailable) = match formed {
        Ok((response, rejected)) => (Some(response), rejected),
        Err(reason) => (None, Some(reason)),
    };
    // Published truncated at δ (`mark_risk::truncation_tolerance`): the
    // tail share of the release budget (one money unit per lot and tick)
    // over 2·rate·horizon·span, span that of the release in force; with
    // none yet, untruncated.
    let mark_updates = official_mark.mark_update_statistics(through.sequence)?
        .map(|statistics| {
            let contract = &state.config.contract;
            let units = contract.units();
            let budget = contract.notional(units.tick, units.lot)? as f64 / 10_f64.powi(i32::from(contract.money_decimals));
            let span = state.control.as_ref().and_then(|control| control.continuation.released.as_ref())
                .map_or(0.0, |released| released.value_span());
            let delta = mm_core::control::mark_risk::truncation_tolerance(
                budget, statistics.weight / statistics.seconds, horizon_seconds, span,
            );
            statistics.truncated(delta)
        })
        .transpose()?;
    let law = fingerprint(&(
        "local-conditional-price-response-v8", &law, &price_response,
        &price_response_unavailable, &mark_updates,
    ))?;
    Ok(OfficialMarkRiskEvidence {
        through: through.clone(),
        conditional_law_sha256: law,
        future_domain_evidence_sha256: fingerprint(&(
            "local-official-mark-coverage-v2", state.working_transition_cut()?, end,
        ))?,
        market_parameters_sha256: model.market.parameters_sha256.clone(),
        tick_atoms: state.config.contract.units().tick,
        valid_from_ns: state.clock_ns,
        operating_end_ns: end,
        mark_updates,
        price_response,
        price_response_unavailable,
    })
}

/// Funding rate calibration: learns from the venue's forecast errors to
/// produce a calibrated point law for each settlement with a committed forecast.
/// Uses signed errors from matching lead bands of completed regular
/// settlements. Future targets must have a committed venue forecast.
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct FundingForecastCalibration {
    /// Private Funding updates, keyed by the exact exchange transaction time.
    /// Conflicting positions leave the label unresolved.
    positions: BTreeMap<u64, Option<i64>>,
    /// Forecasts by target settlement (ms), by lead band.
    pending: BTreeMap<u64, BTreeMap<u32, CommittedFundingForecast>>,
    matched: u64,
    /// Targets dropped without any settlement pairing them.
    skipped_unlabelled: u64,
    /// The most recent matched settlement, at one recorded lead band.
    latest: Option<FundingForecastPair>,
    /// Matched pairs for each lead band, oldest first.
    scored: BTreeMap<u32, VecDeque<FundingForecastPair>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommittedFundingForecast {
    through: Watermark,
    forecast: mm_core::facts::FundingForecast,
    mark_price_18: Option<i128>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FundingForecastPair {
    forecast: CommittedFundingForecast,
    actual_through: Watermark,
    actual: mm_core::facts::FundingSettlementObservation,
    actual_less_forecast_rate: Interval,
    settlement_lots: Option<i64>,
}

/// The calibrated point law for one settlement, where it came from, and the
/// pairs of its lead band that also give its support.
struct FundingPoint<'a> {
    target_ms: u64,
    /// Regular settlements after the venue's next one (0: that one).
    step: u64,
    lead_band: u32,
    rate: f64,
    /// w of the shrinkage: 0 is the venue's forecast alone (the prior).
    data_weight: f64,
    samples: u64,
    within: Option<f64>,
    between: Option<f64>,
    absolute: Vec<f64>,
    /// Each matched forecast with the pair that holds the settlement
    /// `step` regular settlements after its own target.
    evidence: Vec<(&'a CommittedFundingForecast, &'a FundingForecastPair)>,
}

impl FundingForecastCalibration {
    /// Signed and absolute errors (settled − forecast) of one (lead band,
    /// step) group: each forecast of the band for a regular settlement X,
    /// against the settled rate of X + step·cadence, over consecutive
    /// regular X ending at the latest settlement less step·cadence, newest
    /// first, with the forecasts and the pairs that hold the settlements.
    /// Step 0 is the forecast's own settlement.
    fn group_errors<'a>(
        &'a self, next_ms: u64, band: u32, step: u64, through: &Watermark, history: &mm_core::facts::FundingHistory,
    ) -> (Vec<f64>, Vec<f64>, Vec<(&'a CommittedFundingForecast, &'a FundingForecastPair)>) {
        let (mut signed, mut absolute, mut evidence) = (Vec::new(), Vec::new(), Vec::new());
        let Some(last) = history.latest_regular else { return (signed, absolute, evidence) };
        let Some(cadence) = history.following_regular_settlement_ms(next_ms).map(|following| following - next_ms)
        else { return (signed, absolute, evidence) };
        let Some(pairs) = self.scored.get(&band) else { return (signed, absolute, evidence) };
        let Some(offset) = step.checked_mul(cadence) else { return (signed, absolute, evidence) };
        let Some(mut expected) = last.settlement_ms.checked_sub(offset) else { return (signed, absolute, evidence) };
        // The settled rate of every retained settlement, from any group (one
        // settlement observation is shared by all its pairs).
        let settled = |settlement_ms: u64| self.scored.values().flat_map(|pairs| pairs.iter().rev())
            .find(|pair| pair.actual.settlement_ms == settlement_ms && through.covers(&pair.actual_through));
        let start = expected;
        for pair in pairs.iter().rev()
            .filter(|pair| through.covers(&pair.forecast.through))
            .skip_while(move |pair| pair.actual.settlement_ms > start)
        {
            if pair.actual.settlement_ms != expected || expected < history.since_ms
                || expected > history.requested_end_ms { break; }
            let Some(actual) = expected.checked_add(offset).and_then(settled) else { break };
            let Ok(error) = actual.actual.rate_interval().and_then(|rate| rate.sub(pair.forecast.forecast.rate_interval()?))
            else { break };
            // Both rates rounded to binary64, then subtracted.
            signed.push(actual.actual.rate() - pair.forecast.forecast.rate());
            absolute.push(error.lower.abs().max(error.upper.abs()));
            evidence.push((&pair.forecast, actual));
            let Some(previous) = expected.checked_sub(cadence) else { break };
            expected = previous;
        }
        (signed, absolute, evidence)
    }

    /// The calibrated point law of the regular settlement `step` after the
    /// venue's next one, at the current forecast's lead band. The venue's
    /// forecast is the prior; it shrinks toward the bias of the past errors
    /// of forecasts of the same band against the settlement `step` after
    /// theirs, by the between-band to within-band variance ratio.
    fn point<'a>(&'a self, state: &'a State, through: &Watermark, step: u64, lead_band: u32) -> Option<FundingPoint<'a>> {
        let forecast = state.funding_forecast.as_ref()?;
        let history = state.funding_history.as_ref()?;
        let next_ms = forecast.next_funding_ms;
        let target_ms = if step == 0 {
            next_ms
        } else {
            let cadence = history.following_regular_settlement_ms(next_ms)? - next_ms;
            next_ms.checked_add(step.checked_mul(cadence)?)?
        };
        let mean = |errors: &[f64]| errors.iter().sum::<f64>() / errors.len() as f64;
        let variance = |errors: &[f64]| {
            let center = mean(errors);
            errors.iter().map(|error| (error - center).powi(2)).sum::<f64>() / (errors.len() - 1) as f64
        };
        let mut moments = Vec::new();
        let mut own = (Vec::new(), Vec::new(), Vec::new());
        for &band in self.scored.keys() {
            let errors = self.group_errors(next_ms, band, step, through, history);
            if errors.0.len() >= 2 {
                moments.push(mean(&errors.0).powi(2) - variance(&errors.0) / errors.0.len() as f64);
            }
            if band == lead_band {
                own = errors;
            }
        }
        let between = (!moments.is_empty()).then(|| (moments.iter().sum::<f64>() / moments.len() as f64).max(0.0));
        let within = (own.0.len() >= 2).then(|| variance(&own.0));
        let weight = match (within, between) {
            (Some(within), Some(between)) if between > 0.0 =>
                own.0.len() as f64 / (own.0.len() as f64 + within / between),
            _ => 0.0,
        };
        let bias = if own.0.is_empty() { 0.0 } else { mean(&own.0) };
        let rate = forecast.rate() + weight * bias;
        rate.is_finite().then_some(FundingPoint {
            target_ms, step, lead_band, rate, data_weight: weight, samples: own.0.len() as u64,
            within, between, absolute: own.1, evidence: own.2,
        })
    }

    /// Predictions of the venue's next settlement and of every regular one
    /// after it whose settlement window ends by the authorized disposal
    /// cutoff T_g (the calendar the release values,
    /// `Engine::funding_horizon_from_facts`), in order. Each settlement
    /// needs its own prediction: the list stops at the first one without.
    fn predictions(&self, state: &State, through: &Watermark) -> Vec<mm_core::facts::LocalFundingPrediction> {
        let mut predictions = Vec::new();
        let (Some(forecast), Some(history)) = (
            state.funding_forecast.as_ref(),
            state.funding_history.as_ref().filter(|history| history.complete),
        ) else { return predictions };
        let Some(lead_band) = forecast.lead_ms().filter(|&lead| lead > 0).map(u64::ilog2) else { return predictions };
        let clock = state.model.as_deref()
            .and_then(|model| state.current_inventory_funding(model, state.clock_ns).ok())
            .map(|(_, clock, _)| clock);
        for step in 0u64.. {
            let Some(point) = self.point(state, through, step, lead_band) else { break };
            if step > 0 {
                let ends_by_cutoff = clock.zip(state.config.mandate.disposal_cutoff_ns)
                    .and_then(|(clock, cutoff)| clock.exchange_clock_bounds_ns(point.target_ms)
                        .map(|(_, latest)| latest <= cutoff));
                if ends_by_cutoff != Some(true) { break; }
            }
            let Some(prediction) = Self::prediction(state, forecast, history, through, &point) else { break };
            predictions.push(prediction);
        }
        predictions
    }

    /// One settlement's prediction: the point law and its support. The
    /// support is the 95% split-conformal interval of the lead band's
    /// absolute errors around the current forecast (assuming exchangeability
    /// within that band) once the
    /// group holds the samples its rank needs, otherwise the venue's rate
    /// floor and cap: the adjusted ones fundingInfo published for the
    /// symbol, or else the standard ones of the venue's rules
    /// (`facts::standard_funding_rate_bounds`), each hulled with the point.
    fn prediction(
        state: &State,
        forecast: &mm_core::facts::FundingForecast,
        history: &mm_core::facts::FundingHistory,
        through: &Watermark,
        point: &FundingPoint<'_>,
    ) -> Option<mm_core::facts::LocalFundingPrediction> {
        let mut absolute = point.absolute.clone();
        let rank = ((absolute.len() + 1) * 95).div_ceil(100);
        let support = if !absolute.is_empty() && rank <= absolute.len() {
            absolute.sort_by(f64::total_cmp);
            let radius = absolute[rank - 1];
            forecast.rate_interval().ok()?.add(Interval::new(-radius, radius).ok()?).ok()?
        } else {
            history.rate_bounds(&state.config.contract)?
        };
        let rate = support.hull(Interval::point(point.rate));
        let cash = Self::settlement_cash(state, point)?;
        Some(mm_core::facts::LocalFundingPrediction {
            target_ms: point.target_ms,
            rate, point_rate: point.rate, point_data_weight: point.data_weight,
            evidence_sha256: fingerprint(&("settled-mark-rate-position-step-v2", &cash,
                through, history, forecast, point.step, point.lead_band, point.samples, point.data_weight,
                point.within, point.between, &point.evidence, rate, point.rate)).ok()?,
            cash,
        })
    }

    fn settlement_cash(state: &State, point: &FundingPoint<'_>) -> Option<mm_core::facts::SettlementCash> {
        let contract = &state.config.contract;
        let mark = state.official_mark.as_ref()?;
        let mark_money = mark.exact_atoms().ok()? as f64 / 1e18
            * contract.notional(1, contract.units().lot).ok()? as f64 / 10_f64.powi(i32::from(contract.money_decimals));
        // Learn the error of the forecast in cash units, preserving the same
        // settlement's price return and rate, and its reported inventory.
        let mut pooled = (0.0, 0usize);
        let mut conditional = BTreeMap::<i64, (f64, usize)>::new();
        for &(forecast, pair) in &point.evidence {
            let (Some(at), Some(from)) = (pair.actual.mark_price_18, forecast.mark_price_18) else { continue };
            if at <= 0 || from <= 0 { continue; }
            let delta = (at as f64 / from as f64) * pair.actual.rate() - forecast.forecast.rate();
            pooled.0 += delta;
            pooled.1 += 1;
            if let Some(q) = pair.settlement_lots {
                let group = conditional.entry(q).or_default();
                group.0 += delta;
                group.1 += 1;
            }
        }
        let prior = state.funding_forecast.as_ref()?.rate();
        let estimate = |(sum, n): (f64, usize)| -mark_money * (prior + sum / n as f64);
        let per_long_lot = if pooled.1 == 0 { -mark_money * point.rate } else { estimate(pooled) };
        let conditional_per_long_lot = conditional.into_iter().map(|(q, sum)| (q, estimate(sum))).collect();
        Some(mm_core::facts::SettlementCash { per_long_lot, conditional_per_long_lot })
    }

    fn observe(&mut self, sequence: u64, hash: &[u8; 32], before: &State, after: &State, event: &Event) -> Result<()> {
        let watermark = || Watermark { sequence, chain_sha256: mm_core::journal::hex(hash) };
        if let Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) = event {
            for fact in &frame.facts {
                if let mm_core::input::Fact::FundingPosition { transaction_ms, quantity_atoms } = fact {
                    let lot = after.config.contract.units().lot;
                    let lots = (quantity_atoms % lot == 0).then(|| quantity_atoms / lot);
                    let position = self.positions.entry(*transaction_ms).or_insert(lots);
                    if *position != lots { *position = None; }
                    for pair in self.scored.values_mut().flat_map(|pairs| pairs.iter_mut().rev().take_while(|p| p.actual.settlement_ms >= *transaction_ms))
                    {
                        if pair.actual.settlement_ms == *transaction_ms && pair.settlement_lots != *position {
                            pair.settlement_lots = *position;
                            pair.actual_through = watermark();
                        }
                    }
                }
            }
        }
        if let Some(forecast) = &after.funding_forecast
            && before.funding_forecast.as_ref() != Some(forecast)
            && let Some(band) = forecast.lead_ms().filter(|lead| *lead > 0).and_then(u64::checked_ilog2)
            && after.model.as_deref().is_some_and(|m| after.current_inventory_funding(m, after.clock_ns).is_ok())
            && after.funding_history.as_ref().and_then(|h| h.latest_regular)
                .is_none_or(|last| last.settlement_ms < forecast.next_funding_ms)
        {
            self.pending.entry(forecast.next_funding_ms).or_default()
                .insert(band, CommittedFundingForecast { through: watermark(), forecast: forecast.clone(),
                    mark_price_18: after.official_mark.as_ref().filter(|m| m.receive_ns == forecast.receive_ns)
                        .and_then(|m| m.exact_atoms().ok()?.checked_div(10_i128.pow(u32::from(after.config.contract.units().price_decimals)))) });
        }
        // A settlement pairs once, when its history and a forecast of the
        // settlement after it are both committed: the history refresh and
        // the forecast stream's advance can come in either order.
        let Some(history) = after.funding_history.as_ref().filter(|history| {
            history.complete && (before.funding_history.as_ref() != Some(*history)
                || before.funding_forecast != after.funding_forecast)
        }) else { return Ok(()) };
        let Some(actual) = history.latest_regular.filter(|actual| {
            self.latest.as_ref().is_none_or(|pair| pair.actual.settlement_ms < actual.settlement_ms)
        }) else { return Ok(()) };
        let Some(next_ms) = after.funding_forecast.as_ref().map(|forecast| forecast.next_funding_ms)
        else { return Ok(()) };
        let Some(cadence) = history.following_regular_settlement_ms(next_ms).map(|following| following - next_ms)
        else { return Ok(()) };
        // Pair the result only with earlier forecasts for this exact settlement.
        let actual_rate = actual.rate_interval()?;
        self.positions.retain(|ms, _| *ms >= history.since_ms);
        let mut paired = false;
        let mut groups_paired = BTreeSet::new();
        let target_ms = actual.settlement_ms;
        if let Some(bands) = self.pending.get_mut(&target_ms) {
            for (&band, forecast) in bands {
                if forecast.through.sequence >= sequence {
                    continue;
                }
                let pair = FundingForecastPair {
                    actual_less_forecast_rate: actual_rate.sub(forecast.forecast.rate_interval()?)?,
                    forecast: forecast.clone(), actual_through: watermark(), actual,
                    settlement_lots: self.positions.get(&actual.settlement_ms).copied().flatten(),
                };
                groups_paired.insert(band);
                self.scored.entry(band).or_default().push_back(pair.clone());
                self.latest = Some(pair);
                paired = true;
            }
        }
        if !paired {
            // Nothing committed for this settlement yet: keep every group
            // as it is and try again at the next forecast or history.
            return Ok(());
        }
        self.matched = self.matched.saturating_add(1);
        // Older targets are outside the current forecast and this settlement
        // is paired exactly once. All keys here are venue timestamps.
        let stale = self.pending.range(..target_ms).map(|(&target, _)| target).collect::<Vec<_>>();
        for target in stale {
            self.skipped_unlabelled = self.skipped_unlabelled.saturating_add(1);
            self.pending.remove(&target);
        }
        self.pending.remove(&target_ms);
        // Retain only the pairs a prediction can still use (`group_errors`):
        // each group's consecutive regular settlements ending at this one,
        // inside the committed Funding history. A group without a pair at
        // this settlement can never start its run at the latest one again,
        // and a pair older than a gap in its run or than the history cannot
        // join it. The retained history is the venue history's own span.
        self.scored.retain(|band, _| groups_paired.contains(band));
        for pairs in self.scored.values_mut() {
            let mut expected = actual.settlement_ms;
            let mut keep = 0;
            for pair in pairs.iter().rev() {
                if pair.actual.settlement_ms != expected || expected < history.since_ms { break; }
                keep += 1;
                let Some(previous) = expected.checked_sub(cadence) else { break };
                expected = previous;
            }
            let drop = pairs.len() - keep;
            pairs.drain(..drop);
        }
        Ok(())
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LearnerState {
    /// The Core state of a solve snapshot, set only on that copy: the
    /// observing statistics hold no state `Arc`, which would make the
    /// writer's next in-place state update copy it.
    #[serde(skip)]
    position: Option<(u64, [u8; 32], Arc<State>)>,
    /// The latest observed record.
    #[serde(skip)]
    previous: Option<(u64, [u8; 32])>,
    /// A restart or clock discontinuity since the last solve request.
    #[serde(skip)]
    memory_continuity_interrupted: bool,
    /// The command outcome counts were reconciled with the commands the Core
    /// state retains since these statistics were formed. Not saved: every
    /// formation (a start, a continued checkpoint, a rebuild, an empty
    /// start) reconciles once, on the learning thread.
    #[serde(skip)]
    commands_reconciled: bool,
    /// Set when these statistics were formed without continuing a learning
    /// checkpoint (rebuilt from the retained WAL, or started empty), with the
    /// reason, and saved with them: they hold less than the deployment's
    /// history by construction, so a model installed before they began may
    /// rest on more own-order evidence than they do.
    began_without_history: Option<String>,
    statistics: MarketStatistics,
    execution: ExecutionStatistics,
    windows: OperatingWindows,
    inventory_exits: InventoryExitStatistics,
    funding_forecast_calibration: FundingForecastCalibration,
    /// The public displayed-depth law of the terminal disposal (#407 K4/K6).
    exit_depth: exit_value::ExitDepthLaw,
    /// The public law of the external lots at a new best level.
    touch_depth: touch_depth::TouchDepthStatistics,
    /// The private report clock of own fills.
    report_delay: report_delay::ReportDelayStatistics,
    #[serde(deserialize_with = "Option::deserialize")]
    terminal_disposal: Option<TerminalDisposalObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_zero_time_observation: Option<ZeroTimeObservation>,
    constraints: Option<OperatingConstraints>,
    /// The authorization `constraints` was derived from.
    #[serde(skip)]
    constraints_of: Option<mm_core::risk::OperatingAuthorization>,
    #[serde(deserialize_with = "Option::deserialize")]
    last_refusal: Option<String>,
}

impl LearnerState {
    /// The fill forecast counts of the decision labels (by cause and exact
    /// queue leaves), for the run log's per-window deltas (A4).
    pub(super) fn forecast_counts(&self) -> ForecastCounts {
        self.execution.labels.forecast_counts()
    }
    pub(super) fn price_tilt_reading(&self) -> (mm_core::control::model::FillPriceResidualLaw, Option<[f64; 2]>) {
        self.execution.labels.price_tilt_reading()
    }
    /// Bind restored statistics to the Core cut they were saved at and
    /// check what their encoding cannot carry.
    pub(super) fn resume_at(&mut self, sequence: u64, hash: [u8; 32], state: &Arc<State>) -> Result<()> {
        self.rebind_terminal_disposal(state);
        self.previous = Some((sequence, hash));
        Ok(())
    }

    /// What the encoding of a restored terminal disposal observation cannot
    /// carry, checked against the Core state it continues at.
    fn rebind_terminal_disposal(&mut self, state: &State) {
        let Some(record) = self.terminal_disposal.as_mut() else { return };
        if !record.matches_authorization(state) {
            record.interrupted = true;
            record.cutoff_income_window = None;
            record.cutoff_income = None;
            record.disposal_request_attempts = None;
            if record.cutoff.is_none() {
                record.censor_cutoff();
            }
            record.interrupt_open_disposal_evidence();
        }
        if let Some(reductions) = record.reductions.as_mut() {
            // A checkpoint that stopped at the cutoff cannot date any
            // outcomes already committed before its saved WAL cut.
            reductions.interrupted |= record.interrupted
                || (reductions.unresolved_at_cutoff.is_some() && reductions.late.is_none());
        }
    }

    /// Continue statistics saved at `saved` from the later Core cut `cut`,
    /// whose state is `state`, when the records between them are not
    /// available to observe. Sufficient statistics of matured labels stay as
    /// they are; everything still open at `saved` is closed the way a restart
    /// closes it (final design §12: an interrupted exposure is truncated or
    /// censored, never a zero): immature decision labels are interrupted, open
    /// queue generations and the open inventory episode are censored, sent
    /// commands are interrupted, the open operating window is dropped.
    pub(super) fn resume_after_gap(
        &mut self,
        config: &ConfigFile,
        saved: (u64, [u8; 32]),
        cut: (u64, [u8; 32]),
        state: &Arc<State>,
    ) -> Result<()> {
        if cut.0 <= saved.0 {
            return Err("an unobserved span must end after the saved learning cut".into());
        }
        config.public_learning.as_ref().ok_or("execution learning requires a public policy")?;
        // The snapshot a pending refresh named may have been replaced unseen.
        self.rebind_terminal_disposal(state);
        self.memory_continuity_interrupted = true;
        let interruption = Event::Restart;
        let records = mm_core::learning::execution_increments(state, &interruption, state)?;
        for record in &records {
            self.execution.consume(record);
        }
        self.execution.queue_removal.interrupt_unobserved_span();
        // Immature decision labels are interrupted, never zeros; matured
        // sufficient statistics stay and nothing is consumed twice. A fee
        // booked in the unobserved span was not seen arriving: the trades
        // waiting for it are settled from the ledger when it next changes.
        self.execution.entry.invalidate_decision_fill_history();
        self.execution.labels.resume_after_gap(state, &self.execution.entry, &mut self.execution.queue_removal.forgetting)?;
        self.execution.interrupt(state);
        // An order still open rested through records that were not observed
        // (its fills there are not counted): its exposure is not counted
        // either.
        for track in self.execution.tracks.values_mut() {
            track.resting_ns = None;
        }
        self.statistics.observe(state, state, &interruption);
        self.inventory_exits.observe(state, state, &interruption);
        self.windows.interrupt();
        TerminalDisposalObservation::observe(
            &mut self.terminal_disposal, cut.0, cut.1, Some(saved), state, state, &interruption, &self.execution.entry,
        );
        self.previous = Some(cut);
        Ok(())
    }

    /// Mark statistics formed without continuing a learning checkpoint.
    pub(super) fn begin_without_history(&mut self, reason: &str) {
        self.began_without_history = Some(reason.to_owned());
    }

    /// Whether statistics saved at record `saved`, whose cut the ledger can
    /// no longer authenticate, are consistent with the model the Core holds
    /// installed: statistics that continue the deployment's whole history
    /// hold at least the own-order evidence of a law formed at or before
    /// their cut. Statistics that began without history are exempt: holding
    /// less is what they are.
    pub(super) fn continues_installed(&self, saved: u64, installed: &Model) -> Result<()> {
        if self.began_without_history.is_some() || installed.execution.evidence.through.sequence > saved {
            return Ok(());
        }
        match self.execution.missing_from(&installed.execution,
            installed.schema_version == mm_core::control::model::MODEL_SCHEMA_VERSION) {
            Some(missing) => Err(format!(
                "learning checkpoint holds less own-order evidence than the installed model ({missing})"
            )),
            None => Ok(()),
        }
    }

    /// Track at least `lots` in the disposal depth law (#407 K4/K6): the
    /// funded domain a solve on a copy of these statistics needed.
    pub(super) fn require_exit_depth(&mut self, lots: usize) {
        self.exit_depth.require(lots);
    }

    /// Apply a reconciliation the solver made on a copy of these statistics
    /// taken at its cut: the counts take its difference, outcomes observed
    /// since stay.
    pub(super) fn reconcile_commands(&mut self, reconciliation: &CommandReconciliation) {
        self.execution.reconcile(&reconciliation.held, &reconciliation.retained);
        self.commands_reconciled = true;
    }

    /// The latest observed record.
    pub(super) fn observed(&self) -> Option<(u64, [u8; 32])> {
        self.previous
    }

    /// Inputs for the next model’s private execution laws (`ExecutionStatistics::law_inputs`).
    pub(super) fn execution_inputs(&self, state: &State) -> ExecutionInputs {
        let fee_schedule = mm_core::control::reward::MakerFee::new(
            &state.config.contract, state.clock_ns,
        ).ok().map(|fee| fee.schedule_identity());
        let mut inputs = self.execution.law_inputs(fee_schedule);
        inputs.disposal_depth_revision = self.exit_depth.revision();
        inputs.touch_depth_revision = self.touch_depth.revision();
        inputs.report_delay_revision = self.report_delay.revision();
        inputs.depth_levels_revision = self.statistics.depth_levels.revision;
        let removal = &self.statistics.level_removal;
        inputs.best_level_evidence = [removal.removed_lots, removal.lot_seconds,
            removal.added_lots, removal.level_seconds].map(|values| values.map(f64::to_bits));
        inputs
    }

    /// The touch counts so far: what the touch laws in force are tested on.
    pub(super) fn touch_evidence(&self) -> TouchEvidence {
        TouchEvidence {
            shifts: self.statistics.touch_shifts,
            up: self.statistics.touch_shift_up,
            exposure_seconds: self.statistics.touch_exposure_seconds,
        }
    }

    /// The operating constraint prices the next control is solved under.
    pub(super) fn constraints(&self) -> Option<&OperatingConstraints> {
        self.constraints.as_ref()
    }

    /// A copy for the background solver at the latest observed record,
    /// whose Core state is `state`.
    pub(super) fn snapshot_at(&self, state: Arc<State>) -> Result<Self> {
        let (sequence, hash) = self.previous.ok_or("no observed record for a solve snapshot")?;
        let mut snapshot = self.clone();
        snapshot.position = Some((sequence, hash, state));
        Ok(snapshot)
    }

    /// Whether a restart or clock discontinuity was observed since the
    /// last call; the next solve re-forms the cold-start market memory.
    pub(super) fn take_memory_continuity_interrupted(&mut self) -> bool {
        std::mem::take(&mut self.memory_continuity_interrupted)
    }

    pub(super) fn last_refusal(&self) -> Option<&str> {
        self.last_refusal.as_deref()
    }

    pub(super) fn note_refusal(&mut self, refusal: Option<String>) {
        self.last_refusal = refusal;
    }

    /// One committed record and the states around it, in WAL order.
    pub(super) fn observe(
        &mut self,
        config: &ConfigFile,
        sequence: u64,
        hash: [u8; 32],
        before: &Arc<State>,
        event: &Event,
        after: &Arc<State>,
    ) -> Result<()> {
        config.public_learning.as_ref().ok_or("execution learning requires a public policy")?;
        let authorization = config.core.mandate.operating.as_ref();
        let money_scale = 10_f64.powi(i32::from(config.binding.contract.money_decimals));
        let previous = self.previous;
        self.memory_continuity_interrupted |= matches!(event, Event::Restart | Event::ClockDiscontinuity { .. });

        let cut = if let Event::Decision { record, .. } = event {
            if before.sequence == record.sequence {
                Some(Arc::clone(before))
            } else {
                self.execution.decision_cuts.iter().rev()
                    .find(|state| state.sequence == record.sequence).cloned()
            }
        } else {
            None
        };

        let execution = &mut self.execution;

        let (fills, repeated_history_fills) = queue_entry::booked_fills(before, event, after, |key| {
            execution.entry.needs_fill_history(key)
                || execution.queue_removal.pending_unreached.contains_key(key)
        })?;
        let zero_fill_terminals = after.settled_native_terminals().iter()
            .filter(|terminal| terminal.filled == 0)
            .map(|terminal| (&terminal.order, terminal.transaction_ms)).collect();
        execution.entry.observe(before, event, after, cut.as_deref(), &fills, &zero_fill_terminals);
        execution.entry.observe_censored_fills(after, &repeated_history_fills);
        let records = mm_core::learning::execution_increments(before, event, after)?;
        for record in &records {
            execution.consume(record);
        }
        execution.queue_removal.observe_pending_fills(&repeated_history_fills);
        execution.queue_removal.observe(
            before, event, after, &execution.entry, &fills, &zero_fill_terminals,
        );
        execution.labels.observe(sequence, before, event, after, cut.as_deref(), &execution.entry, &mut execution.queue_removal.forgetting)?;
        execution.commands.observe_channel(event);
        let recent = &mut execution.decision_cuts;
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            recent.clear();
        }
        let age = after.model.as_ref().map_or(0, |model| model.support.maximum_market_age_ns);
        if recent.back().is_none_or(|last| !Arc::ptr_eq(last, before)) {
            recent.push_back(Arc::clone(before));
        }
        recent.push_back(Arc::clone(after));
        while recent.front().is_some_and(|state| state.clock_ns.saturating_add(age) < after.clock_ns) {
            recent.pop_front();
        }
        if matches!(event, Event::Restart) {
            execution.interrupt(after);
        }
        self.inventory_exits.observe(before, after, event);
        self.funding_forecast_calibration.observe(sequence, &hash, before, after, event)?;
        self.exit_depth.observe(after);
        self.touch_depth.observe(after);
        self.report_delay.observe(after, event);
        TerminalDisposalObservation::observe(
            &mut self.terminal_disposal, sequence, hash, previous, before, after, event, &execution.entry,
        );
        if let Some(observation) = ZeroTimeObservation::from_transition(previous, sequence, hash, before, event, after) {
            self.latest_zero_time_observation = Some(observation);
        }
        self.previous = Some((sequence, hash));
        self.statistics.observe(before, after, event);
        if let Some(authorization) = authorization {
            // The owner's approved weights, never moved here: derived once
            // per loaded authorization. A relative preference has no W*
            // wired yet, so it stays Unknown.
            if self.constraints_of.as_ref() != Some(authorization) {
                self.constraints_of = Some(*authorization);
                self.constraints = match authorization.constraints(None) {
                    Ok(constraints) => Some(constraints),
                    Err(reason) => {
                        self.last_refusal = Some(reason);
                        None
                    }
                };
            }
            if let Err(reason) = self.windows.observe(before, after, event, money_scale) {
                self.windows.interrupt();
                self.last_refusal = Some(reason);
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- model and snapshot

fn market_law(
    candidate: &super::public_learner::MarketCandidate,
    imbalance_levels: usize,
    conditional_exposure: mm_core::control::model::ConditionalExposureEvidence,
) -> MarketLaw {
    let qualification = candidate.prospective.as_ref().map(|p| MarketQualification {
        events: p.events,
        exposure_seconds: p.exposure_seconds,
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
        conditional_exposure,
        features: vec![
            MarketFeature::Intercept, MarketFeature::DepthImbalance { levels: imbalance_levels },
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
struct CoreHistoryCounts {
    orders: usize,
    active_orders: usize,
    commands: usize,
    unresolved_commands: usize,
    booked_trades: usize,
    booked_cash_events: usize,
    missing_fees: usize,
}

#[derive(Serialize)]
struct Status<'a> {
    contract: &'a str,
    wal_sequence: Option<u64>,
    execution_fills: u64,
    core_history_counts: Option<CoreHistoryCounts>,
    /// The private execution calibration (final design §12, #409 M4):
    /// matured command samples, the frozen decision forecasts' labels with
    /// the base and corrected forward errors on the same matured samples,
    /// and the queue removal odds.
    command_calibration: private_calibration::CommandCalibrationStatus,
    decision_labels: private_calibration::DecisionLabelStatus<'a>,
    queue_removal_calibration: QueueRemovalStatus,
    queue_entry_feedback: queue_entry::EntryFeedbackStatus<'a>,
    amendments_terminated: u64,
    unresolved_attempts: u64,
    interrupted_command_outcomes: u64,
    /// The last reconciliation of the command outcome counts with the
    /// commands the Core state retains, by this solver.
    command_reconciliation: Option<&'a CommandReconciliation>,
    windows_completed: u64,
    latest_completed_window: Option<&'a CompletedWindow>,
    /// Inventory mark-to-market against the risk proxy, and the fills'
    /// markouts, over the completed windows (`ExposureComparison`).
    exposure_comparison: &'a ExposureComparison,
    constraints: Option<&'a OperatingConstraints>,
    funding_history: Option<&'a mm_core::facts::FundingHistory>,
    funding_forecast_pairs: u64,
    funding_forecasts_evicted_before_label: u64,
    latest_funding_forecast_pair: Option<&'a FundingForecastPair>,
    /// The disposal depth law's learned forgetting rate (1/s) and the
    /// prospective scores of its forecasts at the operating end, per
    /// reducing side [sell, buy] (#407 K4/K6).
    exit_depth_forgetting_rate: f64,
    exit_depth_scores: [exit_value::DepthScore; 2],
    /// Censoring by levels ambiguous between own and external quantity
    /// (#816 two bounds): the disposal depth's profiles and unscored
    /// forecasts per reducing side, the touch law's moves per side.
    exit_depth_censored: exit_value::ExitCensoring,
    touch_depth_censored: [u64; 2],
    inventory_exits: &'a InventoryExitStatistics,
    latest_zero_time_observation: Option<&'a ZeroTimeObservation>,
    terminal_disposal: Option<TerminalDisposalStatus<'a>>,
    terminal_disposal_realized_change_x: Option<Interval>,
    published_model: Option<&'a str>,
    published_snapshot: Option<&'a str>,
    /// The own-order evidence the model in force holds and the statistics do
    /// not: while set, that model keeps its execution law.
    execution_law_withheld: Option<&'a str>,
    /// Why these statistics hold no history from before they were formed.
    statistics_began_without_history: Option<&'a str>,
    last_refusal: Option<&'a str>,
}

/// The public layer a pass keeps unless refuted (#801 C2): that of the
/// model the solver last published, which the rebuild decision compares
/// with whether or not the Core installed it yet; the installed model's
/// only when nothing was published in this run.
fn public_base<'a>(
    published: Option<&'a ExecutionLaw>, installed: Option<&'a ExecutionLaw>,
) -> Option<&'a mm_core::control::model::PublicServiceLaw> {
    published.or(installed).and_then(|law| law.service.public.as_ref())
}

/// Measure the queue filter's CPU time per entry with the Core's probe on
/// this real cut (thread CPU time, A4), then the budget from the measured
/// quantities (`resource_pressure::queue_filter_budget`). None while any is
/// missing (cold start): the Core then rejects every expansion and the
/// queue law is Unknown.
fn queue_filter_budget_at(
    state: &State, published: Option<mm_core::control::model::QueueFilterBudget>, confidence: f64,
) -> Option<mm_core::control::model::QueueFilterBudget> {
    use mm_core::control::inventory::thread_cpu_ns;
    use super::resource_pressure;
    let other_apply_p99_ns = crate::runlog::apply_besides_queue_filter_p99_ns();
    // Both probes are bounded alike: by the live entries the memory admits
    // and by one event's share of the 5 ms SLO (the SLO itself before that
    // share is measured). The Core reads `stop` each time the entries formed
    // double, so the clock's own cost stays out of the cost per entry.
    let states = resource_pressure::memory_for_queue_filter().and_then(|memory| {
        u64::try_from(mm_core::control::model::QueueFilterBudget::bytes_per_state()).ok()
            .filter(|bytes| *bytes > 0).map(|bytes| memory / bytes)
    });
    let slice_ns = resource_pressure::queue_filter_share_ns(other_apply_p99_ns);
    // Each probe times itself on this thread's CPU clock: entries formed
    // over the time spent, complete or not.
    let timed = |probe: &mut dyn FnMut(&mut dyn FnMut() -> bool) -> mm_core::Result<(u64, bool)>| -> Option<(u64, u64)> {
        let (slice_ns, started) = (slice_ns?, thread_cpu_ns()?);
        let mut stop = || thread_cpu_ns().is_none_or(|now| now.saturating_sub(started) >= slice_ns);
        let (units, _) = probe(&mut stop).ok()?;
        Some((units, thread_cpu_ns()?.saturating_sub(started)))
    };
    // The tracked orders' own expansions; with none (cold start: no
    // budget, no track) the Core's order-free probe at the book's best
    // prices, at the published public layer's p̃ at the best price for one
    // lot, as the hot path uses it now.
    let measured = states.and_then(|states| {
        timed(&mut |stop| state.execution.queue_filter_work(states, stop)).filter(|(units, _)| *units > 0).or_else(|| {
            let allocation = state.model.as_ref()
                .and_then(|model| model.execution.service.public.as_ref())
                .and_then(|law| law.probability(mm_core::control::model::ServiceCondition {
                    side: 0, distance_ticks: 0, order_lots: 1, ordinary_lots: 1,
                }))
                .unwrap_or(mm_core::control::model::PUBLIC_FIFO_ALLOCATION);
            timed(&mut |stop| state.queue_filter_probe(allocation, states, stop))
        })
    });
    if let Some((units, cpu_ns)) = measured {
        resource_pressure::record_queue_filter_probe(units, cpu_ns);
    }
    let refusals = state.execution.filter_refusals().map(|(key, count)| (*key, count));
    resource_pressure::queue_filter_budget(other_apply_p99_ns, published, refusals, confidence)
}

/// The public service layer to publish (#801 C1): the installed layer while
/// `later`, the accumulated evidence, does not refute it at `confidence`
/// (`PublicServiceLaw::refuted_by`), else `later`. The evidence keeps
/// accumulating either way; only its publication waits for a refutation.
fn public_layer(
    installed: Option<&mm_core::control::model::PublicServiceLaw>,
    later: mm_core::control::model::PublicServiceLaw,
    confidence: f64,
) -> Result<mm_core::control::model::PublicServiceLaw> {
    match installed {
        Some(installed) if !installed.refuted_by(&later, confidence)? => Ok(installed.clone()),
        _ => Ok(later),
    }
}

/// The execution law of the model the Core holds installed with verified
/// publication cuts, when a model on `market` would replace that model in
/// place (`MarketLaw::shares_memory_basis`: the lifecycle switches instead
/// of retiring it).
fn installed_law_in_force<'a>(state: &'a State, market: &MarketLaw) -> Option<&'a ExecutionLaw> {
    state.model.as_deref()
        .filter(|installed| installed.schema_version == mm_core::control::model::MODEL_SCHEMA_VERSION
            && state.model_cuts_verified() && market.shares_memory_basis(&installed.market))
        .map(|installed| &installed.execution)
}

/// What a solve's refusal waits for when no later cut alone can change
/// it. The host restarts such a solve only when that input changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Awaits {
    /// No market law: neither a public incumbent nor an installed model.
    MarketLaw,
    /// The control needs the Official-Mark conditional law, which has not
    /// frozen; the model release itself stands.
    OfficialMarkLaw,
}

/// Work the background solver keeps between solves: the model it last
/// built and the observations its operator status reports.
#[derive(Default)]
pub(super) struct ControlSolver {
    /// What the last solve's refusal waits for, if no later cut can change it.
    awaits: Option<Awaits>,
    /// The candidate model with its journal encoding and identity: it is
    /// serialized once, when it is formed (`Model::encoded`).
    model: Option<(mm_core::engine::Encoded<Model>, String)>,
    /// State sequence at which this solver formed the pending cold-start memory.
    pending_memory_cut: Option<u64>,
    execution_evaluated_cut: Option<(u64, [u8; 32])>,
    last_publication: Option<Arc<Publication>>,
    /// The last reconciliation of command outcome counts, and whether the
    /// host has yet to apply it to the observing statistics.
    command_reconciliation: Option<CommandReconciliation>,
    reconciliation_unapplied: bool,
    /// The funded domain's largest |q| the last solve needed tracked.
    exit_depth_required: Option<usize>,
    /// The solve of the Value release this Learner last built (A0 #485,
    /// §6.2 evidence-driven refresh), keyed by its snapshot digest: offered
    /// to the next solve, which reuses the table unrecomputed when the new
    /// law provably changes no decision. Its rows stay resident while held.
    release_solve: Option<(String, mm_core::engine::ReleaseSolve)>,
    /// How the last solve refreshed the release in force (§6.2), for the
    /// host's run log (`take_release_refresh`).
    release_refresh: Option<mm_core::engine::RefreshOutcome>,
    /// The most atoms a deep installation's level law took in the last
    /// solved release (`ReleaseSolve::level_law_atoms`), for the run log.
    release_level_law_atoms: Option<usize>,
}

impl ControlSolver {
    /// The most atoms a deep installation's level law took in the last
    /// solved release, once, for the host's run log.
    pub(super) fn take_release_level_law_atoms(&mut self) -> Option<usize> {
        self.release_level_law_atoms.take()
    }

    /// How the last solve refreshed the release in force (reused, or why
    /// it solved anew), once, for the host's run log.
    pub(super) fn take_release_refresh(&mut self) -> Option<mm_core::engine::RefreshOutcome> {
        self.release_refresh.take()
    }

    /// The lots the disposal depth law must track for the funded
    /// continuation this solve built, for the host to apply to the
    /// observing statistics (`LearnerState::require_exit_depth`).
    pub(super) fn take_exit_depth_required(&mut self) -> Option<usize> {
        self.exit_depth_required.take()
    }

    /// The reconciliation this solve made on its copy of the statistics,
    /// for the host to apply to the observing ones.
    pub(super) fn take_reconciliation(&mut self) -> Option<CommandReconciliation> {
        std::mem::take(&mut self.reconciliation_unapplied).then(|| self.command_reconciliation.clone()).flatten()
    }

    /// One solve over an immutable snapshot: the Core state at the latest
    /// observed record and a copy of the statistics through it. Returns the
    /// release, if any, for the lifecycle to install on the event thread.
    pub(super) fn solve(
        &mut self,
        config: &ConfigFile,
        current: &mut LearnerState,
        incumbent: Option<&super::public_learner::MarketCandidate>,
        official_mark: &super::public_learner::official_mark::Learning,
        public_service: mm_core::control::model::PublicServiceLaw,
        memory_continuity_interrupted: bool,
        status_path: &Path,
    ) -> Result<Option<Arc<Publication>>> {
        let mut model = self.model.take();
        let mut pending_memory_cut = self.pending_memory_cut.take();
        let mut execution_evaluated_cut = self.execution_evaluated_cut.take();
        let mut last_publication = self.last_publication.take();
        // Statistics formed since the last reconciliation (restored, continued
        // across unobserved records, rebuilt or started empty) take the
        // outcome counts of every command the Core state retains before any
        // law is formed from them. One pass over the retained commands, here
        // on the learning thread; afterwards the counts move by observation.
        if !current.commands_reconciled
            && let Some((sequence, _, state)) = current.position.as_ref()
        {
            let held = current.execution.outcomes;
            let (retained, commands) = CommandOutcomes::recount(state);
            let timed = |operation: usize| current.execution.commands.timed(operation);
            let reconciliation = CommandReconciliation {
                through: *sequence,
                held,
                retained,
                commands,
                timed_confirmations: [timed(0), timed(1), timed(2)],
                queue_generations: current.execution.queue_removal.reached_generations
                    .saturating_add(current.execution.queue_removal.unreached_generations),
            };
            current.reconcile_commands(&reconciliation);
            self.command_reconciliation = Some(reconciliation);
            self.reconciliation_unapplied = true;
        }
        let command_reconciliation = self.command_reconciliation.clone();
        let result = (|| -> Result<()> {
        let policy = config.model_lifecycle.as_ref().ok_or("missing model lifecycle policy")?;
        let public = config.public_learning.as_ref().ok_or("control learning requires the public policy")?;
        let learner_identity = identity(policy, &config.binding)?;
        let contract_sha256 = fingerprint(&config.binding.contract)?;
        let authorization_sha256 = fingerprint(&config.core.mandate)?;
        let adapter_binding = config.binding.adapter_fingerprint()?;
        {
        let authorization = config.core.mandate.operating.as_ref();
        if memory_continuity_interrupted {
            pending_memory_cut = None;
            if current.position.as_ref().is_some_and(|(_, _, state)| state.model.is_none()) {
                model = None;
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
            && let Some(installed) = state.model.as_ref()
            && installed.contract_sha256 == contract_sha256
            && Some(installed.expires_ns) == expires_ns
            && state.clock_ns < installed.expires_ns
            && installed.support == public.support
            && last_publication.as_ref().is_none_or(|release| installed.covers_model_evidence(&release.model))
        {
            let encoded = Arc::clone(installed).encoded()?;
            let sha = encoded.sha256();
            model = Some((encoded, sha));
        }
        let exposure_through = current.position.as_ref().map(|(sequence, hash, _)| Watermark {
            sequence: *sequence,
            chain_sha256: mm_core::journal::hex(hash),
        });
        let candidate = incumbent.filter(|candidate| {
            let Some(through) = exposure_through.clone() else { return false };
            let exposure = current.statistics.condition_exposure.publication(
                &candidate.parameters_sha256, through,
            );
            if replacement.is_some() && !matches_replacement(&market_law(candidate, candidate.imbalance_levels, exposure)) {
                return false;
            }
            let incumbent = model.as_ref().map(|(model, _)| &**model)
                .or_else(|| last_publication.as_ref().map(|release| &*release.model)
                    .filter(|model| matches_replacement(&model.market)));
            incumbent.is_none_or(|model| {
                let trained = &model.market.trained_through;
                candidate.trained_through.sequence > trained.sequence
                    || (candidate.trained_through.sequence == trained.sequence
                        && candidate.trained_through.chain_hash == trained.chain_sha256)
            })
        });
        let mut revised_market = None;
        // The model whose control this pass solves.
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
            // The reconstruction is exact from the first retained trade; the
            // stationary residual covers only history omitted before it, so
            // it applies there and decays over the replayed span.
            let residual_ns = market.memory_initialization.as_ref()
                .and_then(|initial| initial.last_recovery_ns)
                .unwrap_or(state.clock_ns)
                .max(market.time_origin_ns);
            market.memory_initialization_bound = Some(stationary_memory_bound(
                market, through, public.statistical_confidence, residual_ns,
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
                    let exposure_through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                    let mut market = market_law(candidate, candidate.imbalance_levels,
                        current.statistics.condition_exposure.publication(
                            &candidate.parameters_sha256, exposure_through,
                        ));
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
        // The installed execution law this pass keeps, and what the
        // statistics lack of it.
        // The public FIFO service layer this pass publishes: the one last
        // published while the accumulated evidence does not refute it at the
        // statistical confidence, else the accumulated one (#801 C1, C2). It
        // is the layer the rebuild decision below compares with (the last
        // published model, installed or not), so a closed block alone
        // rebuilds nothing, also while a publication awaits installation.
        let installed_law = market.zip(current.position.as_ref())
            .and_then(|(market, (_, _, state))| installed_law_in_force(state, market));
        let base_public = public_base(previous_model.map(|model| &model.execution), installed_law);
        let public_service = public_layer(base_public, public_service, public.statistical_confidence)?;
        let withheld = market.zip(current.position.as_ref()).and_then(|(market, (_, _, state))| {
            let installed = installed_law_in_force(state, market)?;
            Some((installed.clone(), current.execution.missing_from(installed, true)?))
        });
        if let Some(market) = market
            && let Some(expires_ns) = expires_ns
            && let Some((seq, hash, state)) = &current.position
            && (revised_market.is_some() || execution_evaluated_cut != Some((*seq, *hash)))
        {
            let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
            let fee_schedule = mm_core::control::reward::MakerFee::new(
                &state.config.contract,
                state.clock_ns,
            ).ok().map(|fee| fee.schedule_identity());
            let refreshed = current.execution.law(&current.statistics, through.clone(), fee_schedule)
                .map(|mut law| {
                    law.disposal_depth = current.exit_depth.published();
                    law.touch_depth = current.touch_depth.published();
                    law.report_delay = current.report_delay.published();
                    // The public FIFO service layer the private rows are
                    // the exceptions to (`ConditionalServiceLaw::public`),
                    // read with the Official Mark snapshot of this job.
                    law.service.public = Some(public_service.clone());
                    law
                });
            // The command laws' phase counts, chosen against the law in
            // force on the commands matured since, within the background
            // solver's memory admission and time rule.
            let refreshed = match refreshed {
                Ok(mut law) => {
                    let mut work = mm_core::control::inventory::ResourceLimitedWork::new(
                        usize::MAX,
                        super::resource_pressure::check_solver_memory,
                        std::time::Instant::now(),
                        mm_core::control::inventory::ResourceLimitedWork::budget(state.clock_ns, expires_ns),
                    )?;
                    let unscored = current.execution.select_command_phases(&mut law, installed_law, &mut work);
                    if !unscored.is_empty() {
                        current.last_refusal = Some(unscored.join("; "));
                    }
                    Ok(law)
                }
                Err(error) => Err(error),
            };
            let execution = match (withheld.as_ref(), refreshed) {
                (Some((installed, _)), Ok(mut law)) => {
                    current.execution.retain_incomplete_components(
                        &mut law,
                        installed,
                        previous_model.is_some_and(|previous| {
                            previous.schema_version == mm_core::control::model::MODEL_SCHEMA_VERSION
                        }),
                    );
                    Ok(law)
                }
                (Some((installed, reason)), Err(error)) => {
                    current.last_refusal = Some(format!(
                        "execution law refresh: {error}; retained installed components because {reason}"
                    ));
                    Ok(installed.clone())
                }
                (None, refreshed) => refreshed,
            };
            match execution {
                Ok(execution) => {
                    // Every touch law is an anytime enclosure (its threshold
                    // spends the coverage over all counts at once), so an
                    // earlier law stays a valid enclosure and a refreshed one
                    // only tightens it. The private calibration (the command
                    // law, queue removal odds, and fill-price and fee
                    // residuals) changes only when an own label matures and
                    // is taken at once (final design §12: the update
                    // reaches the next valuation, not only a report);
                    // the touch laws, which move with every ticker, are
                    // re-estimated when the counts since refute the ones in
                    // force (`TouchEvidence::refuted_by`).
                    // The Core's queue filter budget (#819), from what this
                    // host measures now (A4): the probe's CPU time per entry
                    // at this cut, the memory headroom and the rest of an
                    // event's application within the 5 ms SLO.
                    let queue_filter_budget = queue_filter_budget_at(
                        state, previous_model.and_then(|previous| previous.queue_filter_budget), public.statistical_confidence,
                    );
                    let unchanged = revised_market.is_none() && match previous_model {
                        Some(previous) => {
                            let prior = &previous.execution;
                            // The budget is kept until the measurements since
                            // its publication refute it (`queue_filter_budget`):
                            // only a refuted or first budget rebuilds.
                            previous.queue_filter_budget == queue_filter_budget &&
                            // Publish the observation watermark even when the
                            // new observations leave the mean rate unchanged.
                            previous.schema_version == mm_core::control::model::MODEL_SCHEMA_VERSION
                                && execution.fee_residual.observations == prior.fee_residual.observations
                                && (execution.same_execution_parameters(prior)
                                    || (execution.same_command_parameters(prior)
                                    && execution.queue_removal.is_some() == prior.queue_removal.is_some()
                                    && execution.queue_removal.as_ref().map(|law| law.ahead_odds)
                                        == prior.queue_removal.as_ref().map(|law| law.ahead_odds)
                                    && !TouchEvidence::of(&prior.evidence).refuted_by(
                                        &TouchEvidence::of(&execution.evidence),
                                        public.statistical_confidence,
                                    )?))
                        }
                        None => false,
                    };
                    if unchanged {
                        execution_evaluated_cut = Some((*seq, *hash));
                    } else {
                        let mut rebuilt = Model::new(contract_sha256.clone(), market.clone(), execution, public.support.clone(), expires_ns, through);
                        rebuilt.queue_filter_budget = queue_filter_budget;
                        match rebuilt.validate() {
                            Ok(()) => {
                                let encoded = Arc::new(rebuilt).encoded()?;
                                let sha = encoded.sha256();
                                if revised_market.is_some() {
                                    pending_memory_cut = state.model.is_none().then_some(state.sequence);
                                }
                                model = Some((encoded, sha));
                                execution_evaluated_cut = Some((*seq, *hash));
                            }
                            Err(reason) => current.last_refusal = Some(format!("model refresh: {reason}")),
                        }
                    }
                }
                Err(reason) => current.last_refusal = Some(format!("execution law: {reason}")),
            }
        }
        if let Some((candidate, candidate_sha)) = &model {
            let previous = last_publication.as_deref();
            let published_snapshot = previous
                .and_then(|publication| publication.snapshot.as_ref())
                .map(|snapshot| &**snapshot);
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
            // The bundle in force: that snapshot and the model it was solved
            // for, published or installed, on the candidate's market memory.
            // A newer model replaces it only together with its own control.
            // The pass renews the bundle in force once its renewal is due
            // (`ControlSnapshot::renewal_due`, counted from the cut its values
            // were solved at); before that it solves the
            // newest candidate, which is released only with a snapshot. So a
            // model change never ends the control in force, and a run of
            // changes never postpones its renewal: each pass rebuilds the
            // candidate from the newest law.
            let in_force = last_snapshot.zip(current.position.as_ref()).and_then(|(control, (_, _, state))| {
                let model = match (previous, published_snapshot) {
                    (Some(publication), Some(published)) if std::ptr::eq(published, control) => &*publication.model,
                    _ => state.model.as_deref()?,
                };
                let sha = control.active_model_sha256();
                (sha != candidate_sha.as_str()
                    && model.sha256().is_ok_and(|model_sha| model_sha == sha)
                    && model.market.shares_memory_basis(&candidate.market))
                    .then(|| (model, sha.to_owned(), control.renewal_due(state.clock_ns)))
            });
            // `encoded`: the candidate comes with its journal encoding; the
            // model in force is the one already published or installed.
            let (m, sha, released_with_control, encoded) = match &in_force {
                Some((model, sha, true)) => (*model, sha, false, None),
                Some(_) => (&**candidate, candidate_sha, true, Some(candidate)),
                None => (&**candidate, candidate_sha, false, Some(candidate)),
            };
            let mut snapshot = last_snapshot.cloned();
            // Boundary construction precedes policy publication and uses the
            // current authoritative account and market cut independently.
            let solve_started = std::time::Instant::now();
            // The continuation, its model and the release all stand at the
            // snapshot's cut: the event thread hands over confirmed cuts only.
            let solve_cut = current.position.clone();
            // The disposal depth law tracks the inventories this funded
            // continuation can hold (#407 K4/K6), not the model's support.
            // This solve runs on a copy: the host applies the requirement to
            // the observing statistics (`take_exit_depth_required`).
            if let Some((_, _, state)) = solve_cut.as_ref()
                && let Ok((lattice, _)) = state.funded_continuation_domain(state.clock_ns, m.support.maximum_inventory_lots)
                && let Ok(lots) = usize::try_from(lattice.start().unsigned_abs().max(lattice.end().unsigned_abs()))
            {
                self.exit_depth_required = Some(lots);
            }
            // The reference in force already answers this cut: it values this
            // model under these constraint prices and this authorization, no
            // decision asked for evidence past its own, its renewal is not
            // due and the current facts lie inside the domain it priced. None
            // of its inputs changed, so nothing is rebuilt or re-evaluated:
            // no continuation, no reference rows (K5: the reference is
            // updated on its actual dependencies, not at every cut).
            let serving = authorization.is_some()
                && last_snapshot.zip(solve_cut.as_ref()).is_some_and(|(reference, (_, _, state))| {
                    let now_ns = state.clock_ns;
                    reference.active_model_sha256() == sha.as_str()
                        && reference.authorization_sha256 == authorization_sha256
                        && current.constraints.as_ref() == Some(&reference.constraints)
                        && !reference.renewal_due(now_ns)
                        && reference.covers(now_ns)
                        && state.check_control_applicability(m, reference, now_ns).is_ok()
                });
            // The release in force, offered for reuse (§6.2): its table, the
            // solve this Learner kept for it, and the model it was solved for.
            let incumbent_model = last_snapshot.and_then(|control| match (previous, published_snapshot) {
                (Some(publication), Some(published)) if std::ptr::eq(published, control) => Some(&*publication.model),
                _ => current.position.as_ref().and_then(|(_, _, state)| state.model.as_deref()),
            }.filter(|model| model.sha256().is_ok_and(|model_sha| model_sha == control.active_model_sha256())));
            let incumbent = last_snapshot.zip(incumbent_model).and_then(|(control, model)| {
                let table = control.continuation.released.as_ref()?;
                let (key, solve) = self.release_solve.as_ref()?;
                (control.sha256().ok()? == *key).then_some(mm_core::engine::IncumbentRelease { model, solve, table })
            });
            let continuation = authorization.zip(solve_cut.as_ref()).filter(|_| !serving).map(|(_, (seq, hash, state))| super::resource_pressure::with_solver_memory(|| {
                let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                let funding_predictions = current.funding_forecast_calibration.predictions(state, &through);
                let funding = state.funding_horizon_from_facts(m, &through, &funding_predictions);
                let official_mark = funding.as_ref().map_err(Clone::clone).and_then(|scope|
                    local_mark_risk(official_mark, state, m, &through, scope.operating_end_ns, public.statistical_confidence));
                let inputs = mm_core::control::snapshot::ContinuationInputs {
                    official_mark,
                    funding,
                    constraints: current.constraints.clone()
                        .ok_or_else(|| "operating constraint prices have no committed evidence".to_string()),
                    solver: mm_core::control::snapshot::ContinuationSolverSettings::for_review()?,
                };
                let (continuation, solve, refresh) = state.local_continuation_from_facts(
                    m, state.clock_ns, &through, inputs, solve_started, super::resource_pressure::check_solver_memory,
                    incumbent,
                )?;

                Ok((Arc::new(continuation), solve, refresh))
            })).transpose();
            let (continuation, fresh_solve) = match continuation {
                Ok(Some((continuation, solve, refresh))) => {
                    self.release_refresh = refresh;
                    self.release_level_law_atoms = solve.as_ref().map(|solve| solve.level_law_atoms());
                    (Ok(Some(continuation)), solve)
                }
                Ok(None) => (Ok(None), None),
                Err(reason) => (Err(reason), None),
            };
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
            if !serving
                && let Some((_authorization, (seq, hash, state), continuation)) = operating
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
                    let incumbent_usable = last_snapshot.is_some_and(|previous| {
                        previous.active_model_sha256() == sha.as_str()
                            && previous.authorization_sha256 == authorization_sha256
                            && previous.constraints == constraints
                            && previous.active_continuation().matches_solve_inputs(continuation)
                            && previous.covers(now_ns)
                            && previous.active_valid_until_ns() <= evidence_until_ns
                            && state.check_inventory_funding(m, previous, now_ns).is_ok()
                    });
                    // A new Value release of this model at this cut (A0
                    // #485) when the one in force no longer applies or its
                    // renewal is due (half its cover elapsed,
                    // `ControlSnapshot::renewal_due`): one compatible
                    // Model+Value whole from the continuation
                    // `local_continuation_from_facts` just solved for `m`.
                    // A refused construction publishes nothing new: the
                    // incumbent stays only while it still applies (a
                    // partial, defaulted or no longer applicable table is
                    // never published).
                    let renewal_due = last_snapshot.is_some_and(|previous| previous.renewal_due(now_ns));
                    let (next, refusal) = mm_core::control::snapshot::next_publication(
                        snapshot.take(), incumbent_usable, renewal_due,
                        || if m.evidence_covered_by(&evidence_through) {
                            state.control_snapshot(m, Arc::clone(continuation), constraints.clone(), evidence_through.clone())
                        } else {
                            Err("Unknown: the local operating evidence cut does not cover the model evidence".into())
                        },
                    );
                    snapshot = next;
                    match refusal {
                        mm_core::control::snapshot::RefusalUpdate::Keep => {}
                        mm_core::control::snapshot::RefusalUpdate::Clear => {
                            current.last_refusal = None;
                            // Keep the solve of the release just built for
                            // the next pass's refresh.
                            self.release_solve = match (snapshot.as_ref(), fresh_solve.clone()) {
                                (Some(fresh), Some(solve)) => Some((fresh.sha256()?, solve)),
                                _ => None,
                            };
                        }
                        mm_core::control::snapshot::RefusalUpdate::Set(reason) => current.last_refusal = Some(reason),
                    }
                    if let Some(candidate) = snapshot.as_ref() {
                        let coverage = state.inventory_lattice(
                            now_ns, m.support.maximum_inventory_lots, continuation.maximum_gross_lots,
                        ).and_then(|lattice| candidate.continuation.inventory_boundary.require_lattice_coverage(&lattice));
                        if let Err(reason) = coverage {
                            snapshot = None;
                            current.last_refusal = Some(format!("inventory lattice: {reason}"));
                        }
                    }
                    if !m.evidence_covered_by(&evidence_through) {
                        current.last_refusal = Some("Unknown: the local operating evidence cut does not cover the model evidence".into());
                    }
                } else {
                    snapshot = None;
                    current.last_refusal = Some("Unknown: operating constraint prices have no committed evidence".into());
                }
            } else if !serving {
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
            if released_with_control && snapshot.is_none() {
                current.last_refusal.get_or_insert_with(|| {
                    "Unknown: the new model has no control snapshot yet; the bundle in force stays published".into()
                });
            } else if previous.is_none_or(|publication| publication.model_sha256 != *sha)
                || snapshot.as_ref() != published_snapshot {
                if let Some(snapshot) = &snapshot {
                    snapshot.validate()?;
                }
                // Each value is serialized once per publication that
                // changes it: a release that changes only one of the two
                // keeps the other's encoding, and the snapshot's identity
                // is the digest of the text just encoded.
                let model = match previous {
                    Some(publication) if publication.model_sha256 == *sha => publication.model.clone(),
                    // The model in force, released again by a learner that
                    // did not publish it (after a restart), is encoded here
                    // once; a candidate was encoded when it was formed.
                    _ => match encoded {
                        Some(encoded) => encoded.clone(),
                        None => Arc::new(m.clone()).encoded()?,
                    },
                };
                let snapshot = match (snapshot, previous.and_then(|publication| publication.snapshot.as_ref())) {
                    (Some(snapshot), Some(published)) if snapshot == **published => Some(published.clone()),
                    (Some(snapshot), _) => {
                        let encoded = mm_core::engine::Encoded::of(Arc::new(snapshot))?;
                        let _ = encoded.value().sha256_cache.set(encoded.sha256());
                        Some(encoded)
                    }
                    (None, _) => None,
                };
                let publication = Publication {
                    model,
                    model_sha256: sha.clone(),
                    adapter_binding: adapter_binding.clone(),
                    snapshot_sha256: snapshot.as_ref().map(|snapshot| snapshot.value().sha256()).transpose()?,
                    snapshot,
                };
                last_publication = Some(Arc::new(publication));
            }
        }
        let correction_budget_bytes = current.position.as_ref().map_or(0, |(_, _, state)| {
            state.calibration_index_budget_bytes() as usize
        });
        publish(
            status_path,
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
                command_calibration: current.execution.commands.status(),
                decision_labels: current.execution.labels.status(&current.execution.queue_removal.forgetting),
                queue_removal_calibration: current.execution.queue_removal.status(correction_budget_bytes),
                queue_entry_feedback: current.execution.entry.status(correction_budget_bytes),
                amendments_terminated: current.execution.outcomes.amend_terminations,
                unresolved_attempts: current.execution.unresolved_attempts,
                interrupted_command_outcomes: current.execution.interrupted_command_outcomes,
                command_reconciliation: command_reconciliation.as_ref(),
                windows_completed: current.windows.completed_count,
                latest_completed_window: current.windows.latest_completed.as_ref(),
                exposure_comparison: &current.windows.comparison,
                constraints: current.constraints.as_ref(),
                funding_history: current.position.as_ref().and_then(|(_, _, state)| state.funding_history.as_ref()),
                funding_forecast_pairs: current.funding_forecast_calibration.matched,
                funding_forecasts_evicted_before_label: current.funding_forecast_calibration.skipped_unlabelled,
                latest_funding_forecast_pair: current.funding_forecast_calibration.latest.as_ref(),
                exit_depth_forgetting_rate: current.exit_depth.rate(),
                exit_depth_scores: current.exit_depth.score(),
                exit_depth_censored: current.exit_depth.censored(),
                touch_depth_censored: current.touch_depth.censored(),
                inventory_exits: &current.inventory_exits,
                latest_zero_time_observation: current.latest_zero_time_observation.as_ref(),
                terminal_disposal: current.terminal_disposal.as_ref()
                    .map(|observation| observation.status(current.position.as_ref())),
                terminal_disposal_realized_change_x: current.terminal_disposal.as_ref()
                    .zip(current.position.as_ref())
                    .and_then(|(observation, (_, _, state))| observation.realized_change_x(state)),
                published_model: last_publication.as_ref().map(|p| p.model_sha256.as_str()),
                published_snapshot: last_publication.as_ref().and_then(|p| p.snapshot_sha256.as_deref()),
                execution_law_withheld: withheld.as_ref().map(|(_, missing)| missing.as_str()),
                statistics_began_without_history: current.began_without_history.as_deref(),
                last_refusal: current.last_refusal.as_deref(),
            },
        )?;
        }
        Ok(())
        })();
        self.model = model;
        self.pending_memory_cut = pending_memory_cut;
        self.execution_evaluated_cut = execution_evaluated_cut;
        self.last_publication = last_publication.clone();
        self.awaits = if self.model.is_none() && incumbent.is_none() {
            Some(Awaits::MarketLaw)
        } else if config.core.mandate.operating.is_some() && official_mark.frozen_sha256().is_none() {
            Some(Awaits::OfficialMarkLaw)
        } else {
            None
        };
        result.map(|()| last_publication)
    }

    /// What the last solve's refusal waits for, if no later cut can change it.
    pub(super) fn awaits(&self) -> Option<Awaits> {
        self.awaits
    }

    /// The touch counts behind the touch laws of the model this solver
    /// holds: what later counts are tested against.
    pub(super) fn touch_evidence_evaluated(&self) -> Option<TouchEvidence> {
        self.model.as_ref().map(|(model, _)| TouchEvidence::of(&model.execution.evidence))
    }

    /// The model this solver holds when it is not the model of its latest
    /// release: a newer law that still has no control of its own.
    pub(super) fn unreleased_model(&self) -> Option<&str> {
        let (_, sha) = self.model.as_ref()?;
        self.last_publication.as_ref().is_none_or(|release| release.model_sha256 != *sha).then_some(sha.as_str())
    }
}

#[cfg(test)]
mod funding_step_tests {
    use super::{CommittedFundingForecast, FundingForecastCalibration, FundingForecastPair};
    use mm_core::control::model::Watermark;
    use mm_core::facts::{FundingForecast, FundingHistory, FundingSettlementObservation};

    const C: u64 = 28_800_000;

    fn mark(sequence: u64) -> Watermark {
        Watermark { sequence, chain_sha256: "ab".repeat(32) }
    }

    /// A forecast of 1e-4·f for settlement X and the settled 1e-4·a.
    fn pair(x: u64, f: i128, a: i128) -> FundingForecastPair {
        let forecast = CommittedFundingForecast {
            through: mark(x / C),
            forecast: FundingForecast { rate_atoms: f, rate_scale: 4, next_funding_ms: x, event_ms: x - 1_000_000, receive_ns: 0 },
            mark_price_18: None,
        };
        let actual = FundingSettlementObservation { settlement_ms: x, rate_atoms: a * 100_000_000_000_000, mark_price_18: None };
        FundingForecastPair {
            actual_less_forecast_rate: actual.rate_interval().unwrap().sub(forecast.forecast.rate_interval().unwrap()).unwrap(),
            forecast, actual_through: mark(x / C + 1), actual, settlement_lots: None,
        }
    }

    /// The k-step group pairs each forecast of the band with the settlement
    /// k regular settlements after its own target, newest first, over the
    /// consecutive run that ends k settlements before the latest; step 0
    /// is the forecast's own settlement.
    #[test]
    fn a_later_settlement_is_scored_against_the_forecast_k_settlements_before() {
        let history = FundingHistory {
            adjusted_interval_ms: None, adjusted_rate_bounds: None, since_ms: 0, requested_end_ms: 10 * C,
            complete: true, regular: None, special: None,
            latest_regular: Some(FundingSettlementObservation { settlement_ms: 3 * C, rate_atoms: 0, mark_price_18: None }),
        };
        let mut calibration = FundingForecastCalibration::default();
        // (forecast, settled) at C, 2C, 3C.
        calibration.scored.insert(5, [pair(C, 1, 2), pair(2 * C, 3, 5), pair(3 * C, 4, 9)].into_iter().collect());
        let through = mark(100);
        let near = |left: &[f64], right: &[f64]| left.len() == right.len()
            && left.iter().zip(right).all(|(l, r)| (l - r).abs() < 1e-15);
        let (signed, absolute, evidence) = calibration.group_errors(4 * C, 5, 0, &through, &history);
        assert!(near(&signed, &[5e-4, 2e-4, 1e-4]), "{signed:?}");
        assert!(near(&absolute, &[5e-4, 2e-4, 1e-4]));
        assert_eq!(evidence.len(), 3);
        let (signed, _, evidence) = calibration.group_errors(4 * C, 5, 1, &through, &history);
        // 9 − 3 and 5 − 1.
        assert!(near(&signed, &[6e-4, 4e-4]), "{signed:?}");
        assert_eq!(evidence.iter().map(|(forecast, pair)| (forecast.forecast.next_funding_ms, pair.actual.settlement_ms))
            .collect::<Vec<_>>(), vec![(2 * C, 3 * C), (C, 2 * C)]);
        let (signed, _, _) = calibration.group_errors(4 * C, 5, 2, &through, &history);
        assert!(near(&signed, &[8e-4]), "{signed:?}");
        assert!(calibration.group_errors(4 * C, 5, 3, &through, &history).0.is_empty());
        // A settlement the cut does not cover is no evidence.
        assert!(calibration.group_errors(4 * C, 5, 1, &mark(3), &history).0.is_empty());
    }
}

#[cfg(test)]
mod operating_window_tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    fn state_at(clock_ns: u64, model_epoch: u64) -> State {
        let mut state = State::new(crate::engine_rig::config_with(crate::engine_rig::mandate()).unwrap()).unwrap();
        state.position_confirmed = true;
        state.clock_ns = clock_ns;
        state.model_epoch = model_epoch;
        state
    }

    fn tick(receive_ns: u64) -> Event {
        Event::Ticker(mm_core::facts::Ticker { bid: 100, bid_quantity: 1, ask: 101, ask_quantity: 1, receive_ns })
    }

    /// The diagnostic window of #410 ends at the release boundary only (a
    /// model install here), never inside it, and its completed values
    /// follow their definitions: for a flat, confirmed book with no
    /// requests and no fills, zero fills, zero maker and request rates,
    /// zero mean capital and a zero wealth rate over exactly [start, end].
    /// The window keeps its own counters: it does not reattribute or cut
    /// the private calibration's labels, which live in `DecisionLabels` with
    /// their own frozen endpoints.
    #[test]
    fn a_window_closes_at_the_release_boundary_and_accumulates_by_definition() {
        let mut windows = OperatingWindows::default();
        let (opening, inside, install) = (state_at(SECOND, 1), state_at(5 * SECOND, 1), state_at(9 * SECOND, 2));
        windows.observe(&opening, &opening, &tick(SECOND), 1.0).unwrap();
        assert_eq!(windows.window_start_ns, Some(SECOND));
        windows.observe(&opening, &inside, &tick(5 * SECOND), 1.0).unwrap();
        assert_eq!(windows.completed_count, 0, "the same release: the window stays open");
        windows.observe(&inside, &install, &tick(9 * SECOND), 1.0).unwrap();
        assert_eq!(windows.completed_count, 1);
        let completed = windows.latest_completed.as_ref().unwrap();
        assert_eq!((completed.start_ns, completed.end_ns, completed.fills), (SECOND, 9 * SECOND, 0));
        assert_eq!((completed.maker_rate, completed.request_rate), (0.0, 0.0));
        assert_eq!(completed.capital_mean, Some(Interval::point(0.0)));
        assert_eq!(completed.profit_rate_x, Some(Interval::point(0.0)));
        // The next window opens at the boundary under the new release.
        assert_eq!(windows.window_start_ns, Some(9 * SECOND));
    }

    /// A window that holds inventory across one BBO jump (#410): its
    /// marked-to-X wealth rate is the position's revaluation over the
    /// window, q·ΔX per second, and its BBO risk proxy is Σ(u q)²ΔX² per
    /// second over the window — for a constant position, the one jump's
    /// squared revaluation. The paired diagnostics of the approved weights
    /// against realized wealth, on a real Core: one Post filled (fee booked),
    /// the other cancelled, the account reconciled, then the book ticker
    /// moves up two ticks on both sides.
    #[test]
    fn a_window_holding_inventory_across_a_jump_marks_its_wealth_and_risk() -> crate::engine_rig::RigResult {
        use crate::engine_rig::{MARKET_MS, SYMBOL, decide_and_attempt, quoting_rig};
        use mm_core::control::reward::{EconomicPrice, economic_quote_change};
        let (mut rig, _, now) = quoting_rig("window-jump")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(_, buy, _, buy_price, buy_lots) = posts.iter().find(|post| post.2 == "BUY").ok_or("no buy Post")?;
        let &(_, sell, _, sell_price, sell_lots) = posts.iter().find(|post| post.2 == "SELL").ok_or("no sell Post")?;
        let ms = MARKET_MS + 60;
        let (bp, bl, sp, sl) = (buy_price.to_string(), buy_lots.to_string(), sell_price.to_string(), sell_lots.to_string());
        rig.order_update(ms, buy, 9_101, "BUY", &bp, &bl, "0", "NEW", "NEW", None, now + 1_000_000)?;
        rig.order_update(ms + 1, sell, 9_102, "SELL", &sp, &sl, "0", "NEW", "NEW", None, now + 2_000_000)?;
        rig.order_update(ms + 2, buy, 9_101, "BUY", &bp, &bl, &bl, "TRADE", "FILLED",
            Some((88, &bl, &bp, Some("0"))), now + 3_000_000)?;
        rig.order_update(ms + 3, sell, 9_102, "SELL", &sp, &sl, "0", "CANCELED", "CANCELED", None, now + 4_000_000)?;
        let position = rig.engine.state().ledger.position;
        let cash = rig.engine.state().ledger.cash_product_atoms;
        rig.reconcile_private(now + 5_000_000, now + 6_000_000, position, cash)?;
        let ticker = |rig: &mut crate::engine_rig::Rig, u: u64, bid: &str, ask: &str, t: u64, receive_ns: u64| {
            rig.stream("testusdc@bookTicker", serde_json::json!({
                "e": "bookTicker", "u": u, "s": SYMBOL, "b": bid, "B": "6", "a": ask, "A": "4", "T": t, "E": t
            }), receive_ns)
        };
        ticker(&mut rig, 103, "100", "102", ms + 7, now + 7_000_000)?;
        let opening = rig.engine.shared_cut()?.0;
        ticker(&mut rig, 104, "102", "104", ms + 8, now + 8_000_000)?;
        let jumped = rig.engine.shared_cut()?.0;
        assert!(opening.position_confirmed && opening.execution_settled() && position == buy_lots, "{position}");
        // The release boundary (a model install) at the jump's clock.
        let mut installed = (*jumped).clone();
        installed.model_epoch += 1;

        let event = tick(opening.clock_ns);
        let mut windows = OperatingWindows::default();
        windows.observe(&opening, &opening, &event, 1.0).unwrap();
        windows.observe(&opening, &jumped, &event, 1.0).unwrap();
        assert_eq!(windows.completed_count, 0);
        windows.observe(&jumped, &installed, &event, 1.0).unwrap();
        let completed = windows.latest_completed.as_ref().ok_or("the window did not close")?;
        let duration = jumped.clock_ns - opening.clock_ns;
        assert_eq!((completed.start_ns, completed.end_ns, completed.fills), (opening.clock_ns, jumped.clock_ns, 0));

        let price = |state: &State| -> mm_core::Result<EconomicPrice> {
            let bbo = state.economic_bbo_at(state.clock_ns)?.ok_or("no economic BBO")?;
            EconomicPrice::from_bbo_atoms(bbo.bid, bbo.ask)
        };
        let (revaluation, squared) = economic_quote_change(
            &opening.config.contract, position, Some(price(&opening)?), Some(price(&jumped)?),
        )?;
        let rate = |total: Interval| -> mm_core::Result<Interval> {
            total.mul(Interval::point(1_000_000_000.0))?.div_positive(Interval::from_integer(i128::from(duration)))
        };
        assert!(revaluation.lower > 0.0, "a long position gains on an up-jump: {revaluation:?}");
        // q·ΔX per second: the wealth rate encloses the revaluation's rate
        // (the cash did not move inside the window).
        let profit = completed.profit_rate_x.ok_or("no wealth rate")?;
        let expected = rate(revaluation)?;
        assert!(profit.lower <= expected.upper && expected.lower <= profit.upper, "{profit:?} {expected:?}");
        // Σ(u q)²ΔX² per second: one jump at a constant position, summed
        // from zero as the window sums it.
        let risk = Interval::point(0.0).add(squared)?.max(Interval::point(0.0));
        assert_eq!(completed.risk_rate_x, Some(rate(risk)?));
        Ok(())
    }
}

#[cfg(test)]
mod public_layer_tests {
    use super::*;
    use mm_core::control::model::{PublicServiceCell, PublicServiceLaw};

    /// One touch cell of the bid at one ordinary lot. Fixture numbers only.
    fn layer(served: f64, ordinary: f64, blocks: f64) -> PublicServiceLaw {
        PublicServiceLaw {
            strength: Some(2.0),
            cells: vec![PublicServiceCell { side: 0, ordinary_lots: 1, served, ordinary, effective_blocks: blocks }],
        }
    }

    fn law_with(public: PublicServiceLaw) -> ExecutionLaw {
        let through = Watermark { sequence: 1, chain_sha256: "0".repeat(64) };
        let mut law = mm_core::control::model::Model::test_minimal("0".repeat(64), 1, 10_000_000_000, through)
            .unwrap()
            .execution;
        law.service.public = Some(public);
        law
    }

    /// #801 C1: blocks closing without refuting the installed layer (p̃ from
    /// .583 to .545 over 12–20 blocks, χ² ≈ .12 against 6.63 at .99) publish
    /// the installed layer, so the execution law compares equal and no
    /// model is rebuilt; a refuting layer (p̃ = 1 with no variance) is
    /// published and compares different.
    #[test]
    fn an_unrefuted_public_layer_rebuilds_nothing_and_a_refuted_one_is_published() {
        let installed = layer(5.0, 10.0, 10.0);
        let in_force = law_with(installed.clone());
        for (served, ordinary, blocks) in [(6.0, 12.0, 12.0), (8.0, 16.0, 16.0), (10.0, 20.0, 20.0)] {
            let published = public_layer(Some(&installed), layer(served, ordinary, blocks), 0.99).unwrap();
            assert!(in_force.same_command_parameters(&law_with(published)));
        }
        let refuting = layer(20.0, 20.0, 20.0);
        let published = public_layer(Some(&installed), refuting.clone(), 0.99).unwrap();
        assert_eq!(published, refuting);
        assert!(!in_force.same_command_parameters(&law_with(published)));
        // Nothing installed: the accumulated layer is published.
        assert_eq!(public_layer(None, installed.clone(), 0.99).unwrap(), installed);
    }

    /// #801 C2: L1 refuted the installed L0 and was published, the Core has
    /// not installed it yet. A later layer that does not refute L1 (though
    /// it still refutes L0) keeps L1: the next law compares equal to the
    /// published one and nothing is rebuilt while installation lags.
    #[test]
    fn the_base_is_the_last_published_layer_while_installation_lags() {
        let l0 = law_with(layer(5.0, 10.0, 10.0));
        let l1 = layer(20.0, 20.0, 20.0);
        let published = law_with(l1.clone());
        let base = public_base(Some(&published), Some(&l0));
        assert_eq!(base, Some(&l1));
        let later = layer(30.0, 30.0, 30.0);
        assert!(l0.service.public.as_ref().unwrap().refuted_by(&later, 0.99).unwrap());
        let kept = public_layer(base, later, 0.99).unwrap();
        assert!(published.same_command_parameters(&law_with(kept)));
        // Nothing published in this run: the installed layer is the base.
        assert_eq!(public_base(None, Some(&l0)), l0.service.public.as_ref());
    }
}

#[cfg(test)]
mod own_book_censoring_tests {
    use super::*;

    /// A level the venue may or may not show an own order at is censored
    /// in the public statistics (#816 two bounds): with a buy Post in flight
    /// (sent, unanswered), the venue's depth at its price grows by the
    /// Post's lots — own or external, nobody can tell. The public window
    /// ends its observation there, the touch law counts no move, and the
    /// disposal depth profile of the bids is not taken; the decision side
    /// is unchanged (the in-flight effect is the phase law's).
    #[test]
    fn a_level_with_a_post_in_flight_enters_no_public_statistic() -> crate::engine_rig::RigResult {
        use crate::engine_rig::{MARKET_MS, SYMBOL, decide_and_attempt, quoting_rig};
        let (mut rig, _, now) = quoting_rig("in-flight-level")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(_, _, _, price, lots) = posts.iter().find(|post| post.2 == "BUY").ok_or("no buy Post")?;
        let before = rig.engine.state().clone();
        assert!(before.own_display_ambiguous(1, price)?, "a Post in flight may or may not show");
        let ms = MARKET_MS + 60;
        rig.stream("testusdc@depth@0ms", serde_json::json!({
            "e": "depthUpdate", "E": ms, "T": ms, "s": SYMBOL, "U": 102, "u": 102, "pu": 101,
            "b": [[price.to_string(), lots.to_string()]], "a": []
        }), now + 1_000_000)?;
        let after = rig.engine.state().clone();
        assert_eq!(after.book.bids.get(&price), Some(&lots), "the venue shows the Post's lots at its price");
        assert!(after.own_display_ambiguous(1, price)?);
        // The public window: the receipt's observation ends at the ambiguous
        // touch, with that reason.
        assert!(crate::learning_window::own_ambiguous_within(&after, 1)?);
        let spec = crate::learning_window::Spec {
            time_origin_ns: 0,
            support: mm_core::control::model::MarketSupport {
                minimum_spread_ticks: 1, maximum_spread_ticks: 10, minimum_mark_ticks: 1, maximum_mark_ticks: 10,
                maximum_market_age_ns: 1_000_000_000, maximum_order_lots: 10, maximum_inventory_lots: 10,
            },
            maximum_market_age_ns: 1_000_000_000,
        };
        let mut window = crate::learning_window::Assembler::new(spec, 1)?;
        let frame = mm_core::input::Frame {
            run_id: "rig".into(),
            identity: mm_core::joint::controller::Identity {
                venue: "binance".into(), account: "rig".into(), instrument: SYMBOL.into(),
                settlement_currency: "USDC".into(), rules_version: 1, model_version: 1, mandate_version: 1,
            },
            source: "public/depth".into(), epoch: 1, sequence: 1, receive_ns: after.clock_ns, wall_time_ns: 0,
            exchange_time_ns: None, evidence_hash: "0".repeat(64), facts: Vec::new(),
        };
        let receipt = crate::session::LearningReceipt {
            applied_state: &after, frame: &frame, training_exclusion: None,
            apply_ns: after.clock_ns, causal_gap: None, record_sequence: 1,
        };
        assert!(window.push_public(&after, &receipt, false)?.is_none());
        assert_eq!(window.breaks().get(crate::learning_window::OWN_AMBIGUOUS), Some(&1));
        // The touch law: the move to the new best is censored, not counted.
        let old_best = before.book.bids.keys().next_back().copied().ok_or("no bid before")?;
        assert!(price > old_best, "the Post improves the bid ({price} over {old_best}): the best moves");
        let mut touch = touch_depth::TouchDepthStatistics::default();
        touch.observe(&before);
        touch.observe(&after);
        assert_eq!(touch.censored(), [1, 0]);
        let counted: u64 = touch.published().map_or(0, |law| law.observations.iter().flatten().sum());
        assert_eq!(counted, 0);
        // The disposal depth: the bids' profile is not taken, for ambiguity.
        let own = after.own_displayed_bounds()?;
        let ([bids, _], ambiguous) = exit_value::ExitDepthLaw::profiles(&after, own, 4);
        assert!(bids.is_none() && ambiguous[0]);
        Ok(())
    }
}
