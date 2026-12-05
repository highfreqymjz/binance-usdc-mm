//! Control learning inside the Trader. The event thread observes every
//! committed record (`LearnerState::observe`); the background solver
//! (`ControlSolver::solve`) builds the model and the local operating contract
//! from an immutable snapshot and hands the release back to the lifecycle.
mod exit_value;
mod private_calibration;
mod queue_entry;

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
        reward::{CAPITAL_SECONDS, OperatingConstraints, REQUESTS, RESOURCE_DIMENSIONS},
        snapshot::{ControlSnapshot, SNAPSHOT_SCHEMA_VERSION},
    },
    joint::controller::fingerprint,
    risk::OperatingAuthorization,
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
pub(crate) const MAX_PUBLICATION_BYTES: u64 = 256 << 20;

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
    fingerprint(&("control-learner-v58", policy, binding))
}

// ---------------------------------------------------------------- market statistics

/// Incremental public observations needed by the local execution kernel.
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct MarketStatistics {
    last_ticker: Option<mm_core::facts::Ticker>,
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
            *self = Self { removed_lots: self.removed_lots, lot_seconds: self.lot_seconds, ..Self::default() };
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
                self.lot_seconds[side] += (level.level_lots - level.own_lots).max(0) as f64
                    * after.clock_ns.saturating_sub(level.since_ns) as f64 / 1e9;
                level.since_ns = after.clock_ns;
                let own = own_at(level.price_atoms);
                let own_filled: i64 = facts.iter().filter_map(|fact| match fact {
                    mm_core::input::Fact::Fill { trade, .. }
                        if trade.price == level.price_atoms && (trade.side > 0) == (own_side > 0) => Some(trade.quantity / units.lot),
                    _ => None,
                }).sum();
                // Own lots that left without a fill: out of the fall already
                // counted, or of the next one.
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
                });
            }
        }
    }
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
            self.pending_shifts.clear();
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
                        if shift_ms < ms {
                            self.count_shift(sides);
                        }
                    }
                    if self.trade_ms.back() != Some(&ms) {
                        self.trade_ms.push_back(ms);
                    }
                }
                // A trade without its exchange time attributes nothing.
                None => {
                    self.pending_shifts.clear();
                    self.trade_ms.clear();
                }
            }
        }
        // Shifts no trade can still share are touch shifts.
        if let Some(through) = self.trade_through_ms() {
            while let Some((_, sides)) = self.pending_shifts.front().copied().filter(|shift| shift.0 <= through) {
                self.pending_shifts.pop_front();
                self.count_shift(sides);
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
                            self.count_shift(sides);
                        } else {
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

    fn count_shift(&mut self, sides: [Option<bool>; 2]) {
        for (side, improved) in sides.into_iter().enumerate() {
            if let Some(improved) = improved {
                self.touch_shifts[side] += 1;
                self.touch_shift_up[side] += u64::from(improved);
            }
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
    // Read legacy checkpoints, whose unvalidated terminal is not evidence.
    #[serde(default, rename = "terminal_ms", skip_serializing)]
    _legacy_terminal_ms: Option<u64>,
    #[serde(default, rename = "filled_terminal", skip_serializing)]
    _legacy_filled_terminal: bool,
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
    #[serde(default)]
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
        self.information.estimate(self.prior()).unwrap_or(0.0)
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
        let Some((_, innovation, variance_reduction)) = corrected else { return };
        let fisher = slope * slope / mean;
        let observed = fisher * (variance_reduction / mean).clamp(0.0, 1.0);
        let vector = log_odds * observed + slope * innovation / mean;
        if !(observed.is_finite() && vector.is_finite()) {
            return;
        }
        self.informative_generations = self.informative_generations.saturating_add(1);
        self.odds_score += vector;
        self.odds_information += observed;
        self.information.consume(now_ns, prior, slope * innovation / mean, fisher, observed, vector);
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
            information: self.information.published(self.prior()),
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
                        _legacy_terminal_ms: None,
                        _legacy_filled_terminal: false,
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
    /// Matured blocks of the fill price residual, per side.
    residual: [u64; 2],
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
    /// The latest frozen winner valued again under each newly installed
    /// model (the update's effect on the same input).
    revaluations: private_calibration::Revaluations,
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
            residual: self.labels.residual_inputs(),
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
    fn missing_from(&self, law: &ExecutionLaw) -> Option<String> {
        let labels = |reached: u64, unreached: u64| reached.saturating_add(unreached);
        let installed = law.queue_removal.as_ref()
            .map_or(0, |removal| labels(removal.evidence.reached_generations, removal.evidence.unreached_generations));
        [
            ("queue generations", labels(self.queue_removal.reached_generations, self.queue_removal.unreached_generations), installed),
            (
                "booked-fee observations",
                law.fee_residual.schedule.map_or(law.fee_residual.observations, |schedule| {
                    self.labels.fee_residual_observations_for(Some(schedule))
                }),
                law.fee_residual.observations,
            ),
        ].into_iter().find(|(_, held, installed)| held < installed)
            .map(|(name, held, installed)| format!("{name} {held} < {installed}"))
            .or_else(|| {
                let held = self.labels.fill_residual_information_labels();
                let installed = law.fill_price_residual.information.map(|information| information.labels);
                (0..2).find(|&side| held[side] < installed[side]).map(|side| {
                    format!("fewer matured fill-price residual blocks on side {side} than the law in force")
                })
            })
            .or_else(|| ["Post", "Cancel", "Amend"].into_iter().enumerate().find(|(operation, _)| {
                law.confirmation_latency.as_ref().is_some_and(|latency| {
                    self.commands.own_samples(*operation) < latency.basis[*operation].own_samples
                })
            }).map(|(_, name)| format!("fewer matured {name} commands than the law in force")))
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
                    reached_generations: self.queue_removal.reached_generations,
                    unreached_generations: self.queue_removal.unreached_generations,
                    informative_generations: self.queue_removal.informative_generations,
                    odds_score: self.queue_removal.odds_score,
                    odds_information: self.queue_removal.odds_information,
                    information: self.queue_removal.information.published(self.queue_removal.prior()),
                },
            }
        });
        let exposure = market.touch_exposure_seconds;
        if !exposure.is_finite() || exposure <= 0.0 {
            return Err("touch statistics lack covered BBO exposure".into());
        }
        Ok(ExecutionLaw {
            queue_removal,
            fill_price_residual: self.labels.fill_price_residual(),
            fee_residual: self.labels.fee_residual_law(fee_schedule)?,
            confirmation_latency: Some(self.commands.law()?),
            evidence: ExecutionEvidence {
                attempts: self.outcomes.posts,
                fills: self.fills,
                partial_fills: self.partial_fills,
                cancels: self.cancels,
                rejections: self.outcomes.post_rejections,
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
            if prior.is_none_or(|trade| trade.fee.is_none()) && let Some(fee) = trade.fee {
                fees = fees.and_then(|total| {
                    let amount = fee.checked_mul(factor)?.checked_add(trade.fee_residual)?;
                    total.checked_add(amount)
                });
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
            fees = fees.and_then(|total| {
                total.checked_add(trade.fee?.checked_mul(factor)?)?.checked_add(trade.fee_residual)
            });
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
                    .and_then(|flows| flows.advance(before, after, event));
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
    inventory_reference: Option<ZeroTimeInventoryReference>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct ZeroTimeInventoryReference {
    snapshot_sha256: String,
    /// V(after) − V(before) at the clock, as a score (`InventoryValues::same_time_difference`).
    inventory_value_delta: Interval,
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
        let wealth = |state: &State| state.marked_trading_wealth(clock_ns).and_then(|wealth| wealth.trading_wealth_18());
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
                    .add(delta).ok()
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
#[derive(Default, Serialize, Deserialize, Clone)]
struct OperatingWindows {
    window_start_ns: Option<u64>,
    start_wealth: Option<i128>,
    start_trades: usize,
    attempted_requests: u64,
    maker_notional_atoms: i128,
    quadratic_variation: f64,
    last_mark: Option<i128>,
    /// Some event of the current window saw the Official Mark older than
    /// the price-band gate's maximum Mark age: the window's quadratic
    /// variation may miss Mark changes and does not estimate its risk rate.
    mark_uncovered: bool,
    #[serde(default)]
    capital_uncovered: bool,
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

impl OperatingWindows {
    /// Records were not observed: the open window lacks their requests,
    /// Mark changes and held margin, so it is dropped unfinished and the
    /// next record opens a new one. Completed windows and the multipliers
    /// they moved stay.
    fn interrupt(&mut self) {
        self.window_start_ns = None;
        self.start_wealth = None;
        self.last_clock_ns = None;
        self.last_mark = None;
    }
}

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
    /// The normalising signal scale √(v + ε) and the saturation of each
    /// multiplier after this window, in `CONSTRAINTS` order. A zero scale
    /// marks a multiplier this window did not update: its violation was not
    /// observed.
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
        // The Mark's age at this event, judged by the price-band gate.
        let stale = after.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)
            .zip(now_ns.checked_sub(mark.receive_ns))
            .is_none_or(|(maximum, age)| age > maximum);
        if let Some(last) = self.last_clock_ns
            && now_ns > last
        {
            let dt = (now_ns - last) as f64 / 1e9;
            // The capital the constraint prices (`RESOURCE_DIMENSIONS`): the
            // margin of the position and the opening obligation of working
            // orders. Unresolved venue state leaves the observation uncovered.
            let held = before.official_mark.as_ref().map(|m| m.margin_atoms()).transpose()?;
            match held.map(|price| before.occupied_margin_at(price)).transpose()?.flatten() {
                Some(margin) => self.capital_seconds += margin as f64 / money_scale * dt,
                None => self.capital_uncovered = true,
            }
        }
        let exact_mark = mark.exact_atoms()?;
        if let Some(last_mark) = self.last_mark
            && exact_mark != last_mark
        {
            let change = exact_mark.checked_sub(last_mark).ok_or("Official Mark change overflow")?
                as f64 / 10_f64.powi(i32::from(mm_core::facts::MARK_EXACT_SCALE));
            let exposure = before.ledger.position as f64
                * after.config.contract.notional_multiplier()? as f64 / money_scale;
            self.quadratic_variation += (exposure * change).powi(2);
        }
        self.last_clock_ns = Some(now_ns);
        self.last_mark = Some(exact_mark);
        // The requests the constraint prices: economic commands as they are
        // sent. A protective reduction is outside the request authorization.
        if let Event::Attempt { command_id, .. } = event
            && before.is_economic_command(*command_id)?
        {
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
        self.mark_uncovered |= stale;
        let Some(start) = self.window_start_ns else {
            self.window_start_ns = Some(now_ns);
            self.start_wealth = Some(wealth);
            self.start_trades = after.ledger.trade_count();
            self.attempted_requests = 0;
            self.maker_notional_atoms = 0;
            self.quadratic_variation = 0.0;
            self.mark_uncovered = stale;
            self.capital_uncovered = false;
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
        // Each multiplier moves on every completed window that observes its
        // own violation: the economic request count and the margin held by
        // the position and the own orders are exact in every window; the
        // quadratic variation estimates the risk rate when the Official
        // Mark stayed fresh through the window.
        let observed = [!self.mark_uncovered, true, !self.capital_uncovered && !self.mark_uncovered];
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
        let mut values = [
            constraints.running_risk,
            constraints.resources[REQUESTS],
            constraints.resources[CAPITAL_SECONDS],
        ];
        let mut signal_scale = [0.0f64; 3];
        for k in (0..3).filter(|&k| observed[k]) {
            // The signal variance decays over the time since this
            // multiplier's previous update.
            let previous = self.completed.iter().rfind(|window| window.signal_scale[k] > 0.0);
            let weight = previous.map_or(1.0, |window| {
                let elapsed_seconds = now_ns.saturating_sub(window.end_ns) as f64 / 1e9;
                -(-elapsed_seconds / authorization.evidence_window_seconds).exp_m1()
            });
            self.signal_variance[k] = (1.0 - weight) * self.signal_variance[k] + weight * violations[k].powi(2);
            let scale = (self.signal_variance[k] + authorization.signal_noise_floor).sqrt();
            signal_scale[k] = scale;
            let step = (steps[k] * violations[k] / scale)
                .clamp(-authorization.maximum_multiplier_step, authorization.maximum_multiplier_step);
            values[k] = (values[k] + step).clamp(0.0, caps[k]);
            if values[k] >= caps[k] && violations[k] > 0.0 {
                self.saturated_violations[k] = self.saturated_violations[k].saturating_add(1);
            } else {
                self.saturated_violations[k] = 0;
            }
        }
        let saturated: [bool; 3] = std::array::from_fn(|k| values[k] >= caps[k]);
        constraints.running_risk = values[0];
        constraints.resources[REQUESTS] = values[1];
        constraints.resources[CAPITAL_SECONDS] = values[2];
        self.completed.push(CompletedWindow {
            start_ns: start,
            end_ns: now_ns,
            fills,
            maker_rate,
            profit_rate,
            risk_rate,
            request_rate,
            capital_mean,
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
        self.mark_uncovered = stale;
        self.capital_uncovered = false;
        self.capital_seconds = 0.0;
        Ok(())
    }
}

// ---------------------------------------------------------------- learner state

fn local_mark_risk(
    official_mark: &super::public_learner::official_mark::Learning,
    state: &State, model: &Model, through: &Watermark, end: u64, confidence: f64,
) -> Result<mm_core::control::mark_risk::OfficialMarkRiskEvidence> {
    use mm_core::control::mark_risk::{MarkClock, MarkVariation, OfficialMarkRiskEvidence};
    let (rate, law) = official_mark.local_rate(state, &model.market, through)?;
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
                return Ok((response, operator.defect, Some(format!(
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
                return Ok((response, operator.defect, Some(format!("conditional price response not numerically identified: {reason}"))));
            }
            Ok((response, operator.defect, None))
        });
    {
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if state.clock_ns.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) >= 60_000_000_000 {
            LAST.store(state.clock_ns, std::sync::atomic::Ordering::Relaxed);
            eprintln!("official mark: variance {rate:?} ticks²/s");
            match &formed {
                Ok((response, defect, rejected)) => {
                    if let Some(reason) = rejected {
                        eprintln!("conditional price response not applied: {reason}");
                    }
                    eprintln!("conditional price response (per law channel: weight, mean g, attributed weight, its effective trades, of it in shared millisecond nodes, mean mid jump ticks, its standard error: class law forecasts: weight, mean ln p conditional, mean ln p by frequency alone): {:?}; operator defect {defect:e} over {horizon_seconds} s",
                        response.impacts.iter().map(|impact| (impact.weight, impact.excitation_strength, impact.jump_weight,
                            impact.effective_jump_events, impact.shared_node_weight, impact.jump_ticks, impact.jump_standard_error(),
                            (impact.class_forecast_weight, impact.class_log_likelihood,
                            impact.class_frequency_log_likelihood))).collect::<Vec<_>>());
                    eprintln!("conditional price response by ordinary quantity class (per law channel: from lots, weight, mean lots, P(touch changes), mean g, attributed weight, its effective trades, mean mid jump ticks, its standard error, forecast weight, mean forecast error ticks, mean squared forecast error ticks², tilt θ per covariate): {:?}",
                        response.classes.iter().map(|classes| classes.iter().map(|class| (class.lower_lots, class.weight,
                            class.mean_lots, class.touch_change(), class.excitation_strength, class.jump_weight,
                            class.effective_jump_events, class.jump_ticks, class.jump_standard_error(),
                            (class.forecast_weight, class.forecast_error_ticks, class.forecast_error_ticks_squared), &class.tilt))
                            .collect::<Vec<_>>()).collect::<Vec<_>>());
                }
                Err(reason) => eprintln!("conditional price response unavailable: {reason}"),
            }
            eprintln!("conditional price response prospective scores by interval length (Official Mark receipts, weight, effective intervals, mean seconds, mean realized² ticks², mean squared error ticks², excess over zero forecast ticks², mean squared excess ticks⁴, mean M̃ increment ticks, mean squared M̃ increment ticks², slope of the M̃ increment on the starting potential): {:?}",
                scores.iter().map(|score| (score.receipts, score.weight, score.effective_intervals, score.seconds, score.realized_ticks_squared,
                    score.error_ticks_squared, score.excess_ticks_squared, score.excess_second_moment,
                    score.increment_ticks, score.increment_ticks_squared, score.increment_slope)).collect::<Vec<_>>());
        }
    }
    let (price_response, price_response_unavailable) = match formed {
        Ok((response, _, rejected)) => (Some(response), rejected),
        Err(reason) => (None, Some(reason)),
    };
    let receipt_pairs = official_mark.receipt_pairs_at(through.sequence, state.clock_ns)?;
    let depth_transitions = official_mark.depth_transitions_at(
        through.sequence, state.clock_ns, state.config.contract.units().tick,
    )?;
    let law = fingerprint(&(
        "local-conditional-price-response-v6", &law, &price_response,
        &price_response_unavailable, &receipt_pairs, &depth_transitions,
    ))?;
    Ok(OfficialMarkRiskEvidence {
        through: through.clone(),
        conditional_law_sha256: law,
        future_domain_evidence_sha256: fingerprint(&(
            "local-official-mark-renewal-estimate-v1", state.working_transition_cut()?, end,
        ))?,
        market_parameters_sha256: model.market.parameters_sha256.clone(),
        tick_atoms: state.config.contract.units().tick,
        valid_from_ns: state.clock_ns,
        operating_end_ns: end,
        variation: MarkVariation {
            clock: MarkClock::LocalRenewalEstimate { ticks_squared_per_second: rate },
            uncovered_mass: Interval::new(0.0, 1.0)?,
            uncovered_review_ticks_squared: None,
        },
        receipt_pairs,
        depth_transitions,
        price_response,
        price_response_unavailable,
    })
}

/// Compare forecasts already committed before a settlement to the public
/// settled rate, at every lead the forecast stream offers and for every
/// regular settlement that follows the one they forecast. For each target
/// settlement the latest forecast in each power-of-two band of its lead (ms
/// to the target) is kept. When a regular settlement S is published, every
/// kept forecast whose target is S or a regular settlement before it pairs
/// with S at its step j (S is the j-th regular settlement from its target,
/// j = 1 the target itself): the pair (j, band) measures how well the
/// venue's forecast of the next settlement predicts the j-th one. Special
/// settlements are not paired (final design §2.2: they are a separate
/// kind; the regular calendar refuses a history holding one).
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct FundingForecastCalibration {
    /// Private Funding updates, keyed by the exact exchange transaction time.
    /// Conflicting positions leave the label unresolved.
    #[serde(default)]
    positions: BTreeMap<u64, Option<i64>>,
    /// Forecasts by target settlement (ms), by lead band.
    pending: BTreeMap<u64, BTreeMap<u32, CommittedFundingForecast>>,
    matched: u64,
    /// Targets dropped without any settlement pairing them.
    skipped_unlabelled: u64,
    /// The most recent pair, any step and band.
    latest: Option<FundingForecastPair>,
    /// Pairs by (step j, lead band ⌊log₂ lead ms⌋), oldest first.
    scored: BTreeMap<u32, BTreeMap<u32, VecDeque<FundingForecastPair>>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommittedFundingForecast {
    through: Watermark,
    forecast: mm_core::facts::FundingForecast,
    #[serde(default)]
    mark_price_18: Option<i128>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FundingForecastPair {
    forecast: CommittedFundingForecast,
    actual_through: Watermark,
    actual: mm_core::facts::FundingSettlementObservation,
    actual_less_forecast_rate: Interval,
    #[serde(default)]
    settlement_lots: Option<i64>,
}

/// The point law of one settlement's rate (the j-th regular settlement
/// from the venue's next one), where it came from, and the pairs of its
/// (j, band) group that also give its support.
struct FundingPoint<'a> {
    steps: u32,
    target_ms: u64,
    rate: f64,
    /// w of the shrinkage: 0 is the venue's forecast alone (the prior).
    data_weight: f64,
    band: u32,
    samples: u64,
    within: Option<f64>,
    between: Option<f64>,
    absolute: Vec<f64>,
    evidence: Vec<&'a FundingForecastPair>,
}

/// The venue's current forecast and the regular calendar the points of a
/// solve stand on, with the venue's standard rate bounds for the contract.
struct FundingCalendar<'a> {
    forecast: &'a mm_core::facts::FundingForecast,
    history: &'a mm_core::facts::FundingHistory,
    cadence: u64,
    band: u32,
    standard_bounds: Option<Interval>,
}

impl FundingForecastCalibration {
    /// Signed and absolute errors (settled − forecast) of one (step, band)
    /// group over consecutive regular settlements ending at the latest one,
    /// newest first, with the pairs themselves.
    fn group_errors<'a>(
        &'a self, group: (u32, u32), through: &Watermark, history: &mm_core::facts::FundingHistory, cadence: u64,
    ) -> (Vec<f64>, Vec<f64>, Vec<&'a FundingForecastPair>) {
        let (mut signed, mut absolute, mut evidence) = (Vec::new(), Vec::new(), Vec::new());
        let Some(last) = history.latest_regular else { return (signed, absolute, evidence) };
        let Some(pairs) = self.scored.get(&group.0).and_then(|bands| bands.get(&group.1)) else { return (signed, absolute, evidence) };
        let mut expected = last.settlement_ms;
        for pair in pairs.iter().rev()
            .filter(|pair| through.covers(&pair.actual_through) && through.covers(&pair.forecast.through))
        {
            if pair.actual.settlement_ms != expected || expected < history.since_ms
                || expected > history.requested_end_ms { break; }
            // Both rates rounded to binary64, then subtracted.
            signed.push(pair.actual.rate() - pair.forecast.forecast.rate());
            absolute.push(pair.actual_less_forecast_rate.lower.abs().max(pair.actual_less_forecast_rate.upper.abs()));
            evidence.push(pair);
            expected = match expected.checked_sub(cadence) { Some(previous) => previous, None => break };
        }
        (signed, absolute, evidence)
    }

    fn calendar<'a>(state: &'a State) -> Option<FundingCalendar<'a>> {
        let forecast = state.funding_forecast.as_ref()?;
        let history = state.funding_history.as_ref()?;
        let following_ms = history.following_regular_settlement_ms(forecast.next_funding_ms)?;
        Some(FundingCalendar {
            forecast, history, cadence: following_ms - forecast.next_funding_ms,
            band: forecast.lead_ms()?.checked_ilog2()?,
            // The rule's bounds stand as a support only when the real Funding
            // confirms them (final design §2.2: the standard rule is
            // confirmed with the contract information and the real-time
            // Funding): every settled regular rate in the history and the
            // venue's current forecast lie inside them.
            standard_bounds: mm_core::facts::standard_funding_rate_bounds(&state.config.contract)
                .filter(|bounds| {
                    let scale = Interval::from_integer(10_i128.pow(u32::from(mm_core::facts::SETTLED_FUNDING_RATE_SCALE)));
                    let settled = history.regular.as_ref().is_none_or(|range| {
                        [range.minimum_rate_atoms, range.maximum_rate_atoms].into_iter().all(|atoms| {
                            Interval::from_integer(atoms).div_positive(scale)
                                .is_ok_and(|rate| bounds.lower <= rate.lower && rate.upper <= bounds.upper)
                        })
                    });
                    let forecast = forecast.rate_interval()
                        .is_ok_and(|rate| bounds.lower <= rate.lower && rate.upper <= bounds.upper);
                    settled && forecast
                }),
        })
    }

    /// The point law of the j-th regular settlement from the venue's next
    /// one (#407 K4/K6, final design §12/§16.2: the prior keeps its
    /// information). The venue's own current forecast is the prior center
    /// for every step, and the bias of that forecast as a predictor of the
    /// j-th settlement has prior mean 0 (declared structural assumption: the
    /// venue's forecast is an unbiased predictor of the settlements that
    /// follow). With the (j, band) group's matched signed errors (n of them,
    /// mean ē, sample variance σ², n ≥ 2) and the prior variance of a
    /// group's bias τ² estimated across the groups of the same step from
    /// E[ē_b²] = τ² + σ_b²/n_b (each group's own variance: the error's
    /// variance changes with the lead and the step), the posterior mean is
    ///   forecast + w·ē,   w = n / (n + σ²/τ²),
    /// the normal–normal shrinkage. w = 0 (the prior alone) with fewer than
    /// two samples in the group, without a group to estimate τ², or when τ²
    /// is estimated at zero.
    fn point<'a>(&'a self, calendar: &FundingCalendar<'_>, through: &Watermark, steps: u32) -> Option<FundingPoint<'a>> {
        let target_ms = calendar.forecast.next_funding_ms
            .checked_add(u64::from(steps.checked_sub(1)?).checked_mul(calendar.cadence)?)?;
        let mean = |errors: &[f64]| errors.iter().sum::<f64>() / errors.len() as f64;
        let variance = |errors: &[f64]| {
            let center = mean(errors);
            errors.iter().map(|error| (error - center).powi(2)).sum::<f64>() / (errors.len() - 1) as f64
        };
        let mut moments = Vec::new();
        let mut own = (Vec::new(), Vec::new(), Vec::new());
        for &band in self.scored.get(&steps).into_iter().flat_map(|bands| bands.keys()) {
            let group = (steps, band);
            let errors = self.group_errors(group, through, calendar.history, calendar.cadence);
            if errors.0.len() >= 2 {
                moments.push(mean(&errors.0).powi(2) - variance(&errors.0) / errors.0.len() as f64);
            }
            if group.1 == calendar.band {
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
        let rate = calendar.forecast.rate() + weight * bias;
        rate.is_finite().then_some(FundingPoint {
            steps, target_ms, rate, data_weight: weight, band: calendar.band, samples: own.0.len() as u64,
            within, between, absolute: own.1, evidence: own.2,
        })
    }

    /// The predictions of every regular settlement from the venue's next
    /// one up to the authorized operating end, in settlement order,
    /// stopping at the first without a support.
    fn predictions(&self, state: &State, through: &Watermark) -> Vec<mm_core::facts::LocalFundingPrediction> {
        let Some(calendar) = Self::calendar(state) else { return Vec::new() };
        // Settlements that can fall before the authorized end: the time to
        // it over the cadence, and one more for a boundary inside it.
        let left_ms = state.config.mandate.expires_ns.map_or(0, |end| end.saturating_sub(state.clock_ns) / 1_000_000);
        let steps = u32::try_from(left_ms / calendar.cadence.max(1) + 2).unwrap_or(u32::MAX);
        let mut predictions = Vec::new();
        for step in 1..=steps {
            let Some(prediction) = self.point(&calendar, through, step)
                .and_then(|point| Self::prediction(state, &calendar, through, &point)) else { break };
            predictions.push(prediction);
        }
        predictions
    }

    /// The first settlement `scope` leaves unvalued, for an exit remainder
    /// held through it: its point law (`point`, at its own step) times the
    /// cut's Official Mark, and the regular settlement after it.
    fn excluded_settlement(
        state: &State, scope: &mm_core::control::snapshot::HorizonFundingEvidence, point: &FundingPoint<'_>, cadence: u64,
    ) -> Option<exit_value::ExcludedSettlement> {
        Some(exit_value::ExcludedSettlement {
            cash: Self::settlement_cash(state, point)?,
            following_ns: scope.first_excluded_earliest_ns.checked_add(cadence.checked_mul(1_000_000)?),
        })
    }

    /// One settlement's prediction: the point law and its support. The
    /// support is the 95% split-conformal interval of the (step, band)
    /// group's absolute errors around the current forecast (exchangeable
    /// errors at the same step, lead band and regular cadence) once the
    /// group holds the samples its rank needs, otherwise the venue's rate
    /// floor and cap: the adjusted ones fundingInfo published for the
    /// symbol, or else the standard ones of the venue's rules
    /// (`facts::standard_funding_rate_bounds`), each hulled with the point.
    fn prediction(
        state: &State, calendar: &FundingCalendar<'_>, through: &Watermark, point: &FundingPoint<'_>,
    ) -> Option<mm_core::facts::LocalFundingPrediction> {
        let history = calendar.history;
        let forecast = calendar.forecast;
        let mut absolute = point.absolute.clone();
        let rank = ((absolute.len() + 1) * 95).div_ceil(100);
        let support = if !absolute.is_empty() && rank <= absolute.len() {
            absolute.sort_by(f64::total_cmp);
            let radius = absolute[rank - 1];
            forecast.rate_interval().ok()?.add(Interval::new(-radius, radius).ok()?).ok()?
        } else {
            match history.adjusted_rate_bounds {
                Some((floor, cap)) => {
                    let scale = Interval::from_integer(10_i128.pow(u32::from(mm_core::facts::SETTLED_FUNDING_RATE_SCALE)));
                    Interval::from_integer(floor).div_positive(scale).ok()?
                        .hull(Interval::from_integer(cap).div_positive(scale).ok()?)
                }
                None => calendar.standard_bounds?,
            }
        };
        let rate = support.hull(Interval::point(point.rate));
        let cash = Self::settlement_cash(state, point)?;
        Some(mm_core::facts::LocalFundingPrediction {
            target_ms: point.target_ms,
            rate, point_rate: point.rate, point_data_weight: point.data_weight,
            evidence_sha256: fingerprint(&("settled-mark-rate-position-v1", &cash,
                through, history, forecast, point.steps, point.band, point.samples, point.data_weight,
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
        for pair in &point.evidence {
            let (Some(at), Some(from)) = (pair.actual.mark_price_18, pair.forecast.mark_price_18) else { continue };
            if at <= 0 || from <= 0 { continue; }
            let delta = (at as f64 / from as f64) * pair.actual.rate() - pair.forecast.forecast.rate();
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
                    for pair in self.scored.values_mut().flat_map(|bands| bands.values_mut())
                        .flat_map(|pairs| pairs.iter_mut().rev().take_while(|p| p.actual.settlement_ms >= *transaction_ms))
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
        // The regular cadence from the venue's current calendar: its next
        // settlement less the latest settled one (the same source as
        // `calendar` and `group_errors`). Asking the calendar for the
        // settlement after the latest settled one measures that one against
        // itself and gives no interval.
        let Some(cadence) = after.funding_forecast.as_ref()
            .and_then(|forecast| history.following_regular_settlement_ms(forecast.next_funding_ms)
                .and_then(|following| following.checked_sub(forecast.next_funding_ms)))
            .filter(|cadence| *cadence > 0)
        else { return Ok(()) };
        // Steps the authorized horizon can use: the settlements from one
        // target to the authorized end, plus one past it.
        let horizon_steps = after.config.mandate.expires_ns
            .map_or(0, |end| end.saturating_sub(after.clock_ns) / 1_000_000 / cadence) + 2;
        let actual_rate = actual.rate_interval()?;
        self.positions.retain(|ms, _| *ms >= history.since_ms);
        let mut paired = false;
        let mut groups_paired = BTreeSet::new();
        for (&target, bands) in self.pending.range(..=actual.settlement_ms) {
            let offset = actual.settlement_ms - target;
            if offset % cadence != 0 {
                continue;
            }
            let Ok(step) = u32::try_from(offset / cadence + 1) else { continue };
            if u64::from(step) > horizon_steps {
                continue;
            }
            for (&band, forecast) in bands {
                if forecast.through.sequence >= sequence {
                    continue;
                }
                let pair = FundingForecastPair {
                    actual_less_forecast_rate: actual_rate.sub(forecast.forecast.rate_interval()?)?,
                    forecast: forecast.clone(), actual_through: watermark(), actual,
                    settlement_lots: self.positions.get(&actual.settlement_ms).copied().flatten(),
                };
                groups_paired.insert((step, band));
                self.scored.entry(step).or_default().entry(band).or_default().push_back(pair.clone());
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
        // A target can pair with the settlements of the horizon after it;
        // older targets (and any target that is not a regular settlement)
        // can pair no more.
        let oldest = actual.settlement_ms.saturating_sub(horizon_steps.saturating_mul(cadence));
        let stale: Vec<u64> = self.pending.range(..oldest).map(|(&target, _)| target).collect();
        for target in stale {
            if (actual.settlement_ms - target) % cadence != 0 {
                self.skipped_unlabelled = self.skipped_unlabelled.saturating_add(1);
            }
            self.pending.remove(&target);
        }
        // Retain only the pairs a prediction can still use (`group_errors`):
        // each group's consecutive regular settlements ending at this one,
        // inside the committed Funding history. A group without a pair at
        // this settlement can never start its run at the latest one again,
        // and a pair older than a gap in its run or than the history cannot
        // join it. The retained history is the venue history's own span.
        self.scored.retain(|&step, bands| {
            bands.retain(|&band, _| groups_paired.contains(&(step, band)));
            !bands.is_empty()
        });
        for pairs in self.scored.values_mut().flat_map(|bands| bands.values_mut()) {
            let mut expected = actual.settlement_ms;
            let mut keep = 0;
            for pair in pairs.iter().rev() {
                if pair.actual.settlement_ms != expected || expected < history.since_ms { break; }
                keep += 1;
                match expected.checked_sub(cadence) {
                    Some(previous) => expected = previous,
                    None => break,
                }
            }
            let drop = pairs.len() - keep;
            pairs.drain(..drop);
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone)]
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
    #[serde(deserialize_with = "Option::deserialize")]
    continuation_refresh: Option<ContinuationRefresh>,
    windows: OperatingWindows,
    inventory_exits: InventoryExitStatistics,
    funding_forecast_calibration: FundingForecastCalibration,
    /// The public displayed-depth law of the terminal disposal (#407 K4/K6).
    exit_depth: exit_value::ExitDepthLaw,
    #[serde(deserialize_with = "Option::deserialize")]
    terminal_disposal: Option<TerminalDisposalObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_zero_time_observation: Option<ZeroTimeObservation>,
    constraints: Option<OperatingConstraints>,
    #[serde(deserialize_with = "Option::deserialize")]
    last_refusal: Option<String>,
}

impl LearnerState {
    /// Bind restored statistics to the Core cut they were saved at and
    /// check what their encoding cannot carry.
    pub(super) fn resume_at(&mut self, sequence: u64, hash: [u8; 32], state: &Arc<State>) -> Result<()> {
        if let Some(request) = &self.continuation_refresh {
            request.through.validate()?;
            if request.through.sequence > sequence
                || (request.through.sequence == sequence && request.through.chain_sha256 != mm_core::journal::hex(&hash))
                || !state.control.as_deref().map(|snapshot| request.matches_snapshot(snapshot)).transpose()?.unwrap_or(false)
            {
                return Err("continuation refresh does not bind the checkpoint WAL cut and installed snapshot".into());
            }
        }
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
        self.continuation_refresh = None;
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
        self.execution.labels.resume_after_gap(state, &self.execution.entry)?;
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
            &mut self.terminal_disposal, cut.0, cut.1, Some(saved), state, state, &interruption,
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
        match self.execution.missing_from(&installed.execution) {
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

    /// The cut of a continuation refresh a Decision requested, if pending.
    pub(super) fn continuation_refresh_through(&self) -> Option<&Watermark> {
        self.continuation_refresh.as_ref().map(|request| &request.through)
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
        self.execution.law_inputs(fee_schedule)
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
        let execution = &mut self.execution;
        let cut = match event {
            Event::Decision { record, .. } if before.sequence == record.sequence => Some(before.as_ref()),
            Event::Decision { record, .. } => execution.revaluations.decision_cut(record.sequence),
            _ => None,
        };
        let (fills, repeated_history_fills) = queue_entry::booked_fills(before, event, after, |key| {
            execution.entry.needs_fill_history(key)
                || execution.queue_removal.pending_unreached.contains_key(key)
        })?;
        let zero_fill_terminals = after.settled_native_terminals().iter()
            .filter(|terminal| terminal.filled == 0)
            .map(|terminal| (&terminal.order, terminal.transaction_ms)).collect();
        execution.entry.observe(before, event, after, cut, &fills, &zero_fill_terminals);
        execution.entry.observe_censored_fills(after, &repeated_history_fills);
        let records = mm_core::learning::execution_increments(before, event, after)?;
        for record in &records {
            execution.consume(record);
        }
        execution.queue_removal.observe_pending_fills(&repeated_history_fills);
        execution.queue_removal.observe(
            before, event, after, &execution.entry, &fills, &zero_fill_terminals,
        );
        execution.labels.observe(sequence, before, event, after, cut, &execution.entry)?;
        execution.commands.observe_channel(event);
        execution.revaluations.observe(before, event, after);
        if matches!(event, Event::Restart) {
            execution.interrupt(after);
        }
        if let Some(request) = self.continuation_refresh.as_mut() {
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
                self.continuation_refresh = None;
            }
        }
        if let Event::Decision { record, .. } = event
            && record.decision.requests_learner_refresh()
            && self.continuation_refresh.is_none()
            && let Some(snapshot) = before.control.as_deref()
        {
            // Replay has already checked the economic Decision's snapshot identity.
            self.continuation_refresh = Some(ContinuationRefresh {
                source_sha256: ContinuationRefresh::source_identity(snapshot)?,
                through: Watermark { sequence, chain_sha256: mm_core::journal::hex(&hash) },
            });
        }
        self.inventory_exits.observe(before, after, event);
        self.funding_forecast_calibration.observe(sequence, &hash, before, after, event)?;
        self.exit_depth.observe(after);
        TerminalDisposalObservation::observe(&mut self.terminal_disposal, sequence, hash, previous, before, after, event);
        if let Some(observation) = ZeroTimeObservation::from_transition(previous, sequence, hash, before, event, after) {
            self.latest_zero_time_observation = Some(observation);
        }
        self.previous = Some((sequence, hash));
        self.statistics.observe(before, after, event);
        if let Some(authorization) = authorization {
            let m = self.constraints.get_or_insert_with(|| OperatingConstraints {
                running_risk: authorization.initial_risk_multiplier,
                resources: vec![0.0; RESOURCE_DIMENSIONS.len()],
            });
            if let Err(reason) = self.windows.observe(before, after, event, authorization, money_scale, m) {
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
    revaluations: &'a private_calibration::Revaluations,
    queue_removal_calibration: QueueRemovalStatus,
    queue_entry_feedback: queue_entry::EntryFeedbackStatus<'a>,
    amendments_terminated: u64,
    unresolved_attempts: u64,
    interrupted_command_outcomes: u64,
    /// The last reconciliation of the command outcome counts with the
    /// commands the Core state retains, by this solver.
    command_reconciliation: Option<&'a CommandReconciliation>,
    windows_completed: usize,
    latest_completed_window: Option<&'a CompletedWindow>,
    operating_profit_rate_target: Option<f64>,
    constraints: Option<&'a OperatingConstraints>,
    consecutive_saturated_violations: std::collections::BTreeMap<&'static str, u32>,
    funding_history: Option<&'a mm_core::facts::FundingHistory>,
    funding_forecast_pairs: u64,
    funding_forecasts_evicted_before_label: u64,
    latest_funding_forecast_pair: Option<&'a FundingForecastPair>,
    /// The disposal depth law's learned forgetting rate (1/s) and the
    /// prospective scores of its forecasts at the operating end, per
    /// reducing side [sell, buy] (#407 K4/K6).
    exit_depth_forgetting_rate: f64,
    exit_depth_scores: [exit_value::DepthScore; 2],
    inventory_exits: &'a InventoryExitStatistics,
    latest_zero_time_observation: Option<&'a ZeroTimeObservation>,
    terminal_disposal: Option<TerminalDisposalStatus<'a>>,
    terminal_disposal_realized_change_18: Option<i128>,
    published_model: Option<&'a str>,
    published_snapshot: Option<&'a str>,
    /// How the published reference's solve ended: its stop reason, scan and
    /// materialization coverage, conditioning, and the ordering check of an
    /// evaluation (`ReferenceSolveReport`).
    reference_solve: Option<&'a mm_core::control::inventory::ReferenceSolveReport>,
    /// Reference solves with no result at all, by kind, and the last reason.
    reference_solve_failures: &'a BTreeMap<&'static str, u64>,
    last_reference_solve_failure: Option<&'a str>,
    /// The own-order evidence the model in force holds and the statistics do
    /// not: while set, that model keeps its execution law.
    execution_law_withheld: Option<&'a str>,
    /// Why these statistics hold no history from before they were formed.
    statistics_began_without_history: Option<&'a str>,
    last_refusal: Option<&'a str>,
}

/// The execution law of the model the Core holds installed with verified
/// publication cuts, when a model on `market` would replace that model in
/// place (`MarketLaw::shares_memory_basis`: the lifecycle switches instead
/// of retiring it).
fn installed_law_in_force<'a>(state: &'a State, market: &MarketLaw) -> Option<&'a ExecutionLaw> {
    state.model.as_deref()
        .filter(|installed| state.model_cuts_verified() && market.shares_memory_basis(&installed.market))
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
    reference_cache: mm_core::control::smdp::ReferenceSolveCache,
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
    /// The last policy improvement was stopped by its own need (`deadline`)
    /// on these inputs (`SolveJob::inputs_epoch`) with this budget left
    /// (ns): it is not tried again until the inputs change or more budget
    /// is left. Cleared when an improvement completes.
    improvement_overran: Option<(u64, u64)>,
    /// The last evaluation of the published policy left a state whose
    /// ordering it could not prove (`ReferenceSolveReport::improvement_wanted`).
    ordering_unproven: bool,
    /// Reference solves that returned no result at all, by kind
    /// (`evaluation`, `improvement`), and the last one's reason.
    reference_failures: BTreeMap<&'static str, u64>,
    last_reference_failure: Option<String>,
    /// The last solve built a reference some stage of which ended at its
    /// time or at the solver's resources (`ReferenceSolveReport`): its CPU
    /// bounds a complete pass's need only from below.
    reference_stopped_by_budget: bool,
}

impl ControlSolver {
    /// Whether the last evaluation of the published policy could not prove
    /// its ordering: improvement has economic value (#407 K5).
    pub(super) fn ordering_unproven(&self) -> bool {
        self.ordering_unproven
    }

    /// Whether the last solve's reference was stopped by its budget.
    pub(super) fn take_reference_stopped_by_budget(&mut self) -> bool {
        std::mem::take(&mut self.reference_stopped_by_budget)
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
        memory_continuity_interrupted: bool,
        status_path: &Path,
        inputs_epoch: u64,
    ) -> Result<Option<Arc<Publication>>> {
        let mut improvement_overran = self.improvement_overran.take();
        let mut ordering_unproven = self.ordering_unproven;
        let mut reference_failures = std::mem::take(&mut self.reference_failures);
        let mut last_reference_failure = self.last_reference_failure.take();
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
        let candidate = incumbent.filter(|candidate| {
            if replacement.is_some() && !matches_replacement(&market_law(candidate, public.imbalance_levels)) {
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
        // The installed execution law this pass keeps, and what the
        // statistics lack of it.
        let withheld = market.zip(current.position.as_ref()).and_then(|(market, (_, _, state))| {
            let installed = installed_law_in_force(state, market)?;
            Some((installed.clone(), current.execution.missing_from(installed)?))
        });
        if let Some(market) = market
            && let Some(expires_ns) = expires_ns
            && let Some((seq, hash, state)) = &current.position
            && (revised_market.is_some() || execution_evaluated_cut != Some((*seq, *hash)))
        {
            let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
            // K0: a result from incomplete statistics does not replace the
            // law in force. The law in force is that of the model the Core
            // holds installed with its publication cuts verified, and it is
            // kept only in a model that replaces that one in place (the same
            // market memory basis: a switch): there the Core still
            // authenticates the kept evidence cut from the installed model.
            // A model that retires the installed one, or one formed with
            // none installed, takes the law of the present statistics at
            // this cut: once the old model is retired its evidence cut is
            // no longer authenticated, and a gap in evidence is reported as
            // it is (§16.1), not carried under an old cut.
            // (The outcome counts were reconciled above with every command
            // the Core state retains; this guards what that state cannot
            // give back: answer times, exposure and queue generations.)
            let execution = match &withheld {
                Some((installed, _)) => Ok(installed.clone()),
                None => {
                    let fee_schedule = mm_core::control::reward::MakerFee::new(
                        &state.config.contract,
                        state.clock_ns,
                    ).ok().map(|fee| fee.schedule_identity());
                    current.execution.law(&current.statistics, through.clone(), fee_schedule)
                }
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
                    let unchanged = revised_market.is_none() && match previous_model {
                        Some(previous) => {
                            let prior = &previous.execution;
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
                        let rebuilt = Model::new(contract_sha256.clone(), market.clone(), execution, public.support.clone(), expires_ns, through);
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
            // were solved at, transported or not); before that it solves the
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
                        && current.continuation_refresh.as_ref()
                            .is_none_or(|request| reference.evidence_through.covers(&request.through))
                        && !reference.renewal_due(now_ns)
                        && reference.covers(now_ns) && !reference.review_expired(now_ns)
                        && state.check_control_applicability(m, reference, now_ns).is_ok()
                });
            let continuation = authorization.zip(solve_cut.as_ref()).filter(|_| !serving).map(|(authorization, (seq, hash, state))| super::resource_pressure::with_solver_memory(|| {
                let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                // The next settlement's point law, once for the horizon and
                // for an exit remainder held through an unvalued settlement.
                // Every regular settlement to the authorized end with its
                // point law, once for the horizon and for an exit remainder
                // held through the first unvalued settlement.
                let funding_predictions = current.funding_forecast_calibration.predictions(state, &through);
                let funding = state.funding_horizon_from_facts(m, &through, &funding_predictions);
                let official_mark = funding.as_ref().map_err(Clone::clone).and_then(|scope|
                    local_mark_risk(official_mark, state, m, &through, scope.operating_end_ns, public.statistical_confidence));
                // The point variance rate of the Official Mark: the local
                // renewal estimate's own point (its interval encloses only
                // the numerical evaluation); the other clocks bound it.
                let mark_variance_point = official_mark.as_ref().ok().and_then(|evidence| match &evidence.variation.clock {
                    mm_core::control::mark_risk::MarkClock::LocalRenewalEstimate { ticks_squared_per_second } =>
                        Some(ticks_squared_per_second.midpoint().max(0.0)),
                    _ => None,
                });
                // The first settlement the continuation does not value, as an
                // exit remainder meets it: its point cash and the settlement
                // after it (#407 K4/K6).
                // The first settlement the horizon leaves unvalued is the
                // regular one after its last valued settlement.
                let excluded = funding.as_ref().ok().and_then(|scope| {
                    let calendar = FundingForecastCalibration::calendar(state)?;
                    let step = u32::try_from(scope.settlements.len() + 1).ok()?;
                    let point = current.funding_forecast_calibration.point(&calendar, &through, step)?;
                    FundingForecastCalibration::excluded_settlement(state, scope, &point, calendar.cadence)
                });
                let solver = mm_core::control::snapshot::ContinuationSolverSettings::for_review(
                    authorization, &state.config.contract, usize::try_from(MAX_PUBLICATION_BYTES)
                        .map_err(|_| "control publication exceeds address space")?,
                )?;
                let terminal = funding.as_ref().map_err(Clone::clone).and_then(|scope| {
                    // The disposal law's work, on the solve's own budget and
                    // the deadline of the publication it serves: the
                    // continuation applies until the next settlement or the
                    // clock proof's end, whichever is first (the engine's
                    // `valid_until_ns`), halved as for the reference solve.
                    let (_, clock, (next_settlement_ns, _)) = state.current_inventory_funding(m, state.clock_ns)?;
                    let applicable_until = scope.operating_end_ns.min(next_settlement_ns)
                        .min(clock.valid_until_ns.unwrap_or(state.clock_ns));
                    let mut work = mm_core::control::inventory::ResourceLimitedWork::new(
                        solver.maximum_solver_work, super::resource_pressure::check_solver_memory, solve_started,
                        mm_core::control::inventory::ResourceLimitedWork::budget(state.clock_ns, applicable_until),
                    )?;
                    exit_value::rows(
                        state, m, &through, scope, mark_variance_point,
                        // A response the evidence declares not applicable
                        // values nothing at the terminal cut either.
                        official_mark.as_ref().ok()
                            .filter(|evidence| evidence.price_response_unavailable.is_none())
                            .and_then(|evidence| evidence.price_response.as_ref()),
                        &current.exit_depth, excluded.as_ref(), &mut work,
                    )
                });
                let inputs = mm_core::control::snapshot::ContinuationInputs {
                    official_mark,
                    terminal: terminal.as_ref().map(|(scope, rows)| (scope.clone(), rows.as_slice())).map_err(Clone::clone),
                    funding,
                    solver,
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
            if serving {
                // `snapshot` is the reference in force, unchanged. The queue
                // positions the live decision found missing from its queue
                // law's held table are solved here, off the decision worker
                // (`State::solve_requested_queue_cover`), on the law in force,
                // as an evaluation unit when one is free: every round the
                // reference serves, so the next decision reads them. A round
                // that solves the reference publishes a new law that carries
                // the positions asked of the one it replaces from the start
                // (`State::solve_inventory_reference`, R3: background requests
                // merged, the coverage still applicable kept), so the old law
                // is not solved then, and the round's time is the reference's.
                if let Some(published) = last_snapshot
                    .filter(|reference| reference.authorization_sha256 == authorization_sha256)
                    .map(|reference| reference.continuation.as_ref())
                    .filter(|published| mm_core::engine::State::queue_cover_requested(published))
                    && let Some((_, _, state)) = solve_cut.as_ref()
                    && let Some((_slot, _unit)) = super::background::try_unit(super::background::Kind::ReferenceEvaluation, None)
                    && let Err(reason) = super::resource_pressure::with_solver_memory(|| state.solve_requested_queue_cover(
                        state.clock_ns, m, published, std::time::Instant::now(), super::resource_pressure::check_solver_memory,
                    ))
                {
                    eprintln!("queue cover requested by the live decision not solved: {reason}");
                }
            } else if let Some((authorization, (seq, hash, state), continuation)) = operating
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
                    {
                        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                        if now_ns.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) >= 60_000_000_000 {
                            LAST.store(now_ns, std::sync::atomic::Ordering::Relaxed);
                            let left = |until: u64| until as i128 - now_ns as i128;
                            eprintln!("control validity from cut: model {} continuation {} (from {}) refresh {} ms; cut age at publish {} ms",
                                left(m.expires_ns) / 1_000_000, left(continuation.valid_until_ns) / 1_000_000,
                                left(continuation.valid_from_ns) / 1_000_000, refresh_ns.saturating_mul(2) / 1_000_000,
                                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |wall| wall.as_nanos() as i128 - now_ns as i128) / 1_000_000);
                        }
                    }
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
                    // Policy improvement at this cut is due when the reference
                    // cannot be kept as it is, when a decision asked for
                    // evidence past its own, or at its renewal. A transported
                    // reference is not by itself a reason: it is the published
                    // policy evaluated under the newer law, which serves the
                    // fast path until the renewal of its source (K5).
                    let refresh = !incumbent_usable || last_snapshot.is_some_and(|previous| {
                        previous.renewal_due(now_ns)
                            || current.continuation_refresh.as_ref()
                                .is_some_and(|request| !previous.evidence_through.covers(&request.through))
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
                    let reuse_reference = |previous: &ControlSnapshot| -> Result<Option<ControlSnapshot>> {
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
                            // The published values keep their terminal disposal
                            // and Funding cash: a transport exists only where
                            // the fresh inputs have the same ones.
                            let Ok(transported) = previous.try_transport(
                                m, sha, &evidence_through, valuation_cut, Arc::clone(continuation),
                            ) else {
                                return Ok(None);
                            };
                            transported
                        };
                        if state.check_control_publication_order(&reused, now_ns).is_err()
                            || state.check_inventory_funding(m, &reused, now_ns).is_err()
                        {
                            return Ok(None);
                        }
                        Ok(Some(reused))
                    };
                    // The source reference a solve at this cut starts from: the
                    // published one under this authorization, on its own lattice
                    // (the engine checks the lattice). Its published policy is
                    // evaluated under this cut's laws first (K5: fixed-policy
                    // evaluation serves the next fast-path reference), and
                    // improvement, when it runs, starts from that policy.
                    let source = last_snapshot.filter(|previous| {
                        previous.authorization_sha256 == authorization_sha256
                            && matches!(&previous.continuation.approximation,
                                mm_core::control::snapshot::ContinuationApproximation::LocalReview { .. })
                    }).map(|previous| previous.continuation.as_ref());
                    // Improvement is due at the renewal, when the reference
                    // cannot be kept, when a decision asked for evidence past
                    // its own, or when the last evaluation could not prove the
                    // published ordering (`ReferenceSolveReport::improvement_wanted`:
                    // improvement has economic value there).
                    let improvement_due = (refresh || ordering_unproven) && m.evidence_covered_by(&evidence_through);
                    // Before that, a model, evidence or priced-domain change is
                    // answered by evaluating the published policy at this cut.
                    let evaluation_due = !improvement_due && source.is_some() && transport_source.is_some();
                    // Policy improvement is worth starting only if it can
                    // finish before the solver's own deadline: the CPU its
                    // last completed run took, at the rate the host delivers
                    // now, against what is left of the solver's budget (the
                    // same `ResourceLimitedWork::budget` its deadline is set
                    // from). When it cannot, the published policy is evaluated
                    // at this cut instead (or, without a source to evaluate,
                    // transported), within that reference's own validity. Only
                    // a pass left without any reference attempts the
                    // improvement anyway, inside its deadline, unless the last
                    // attempt was stopped for want of CPU and the host delivers
                    // no more now (`background::stopped_shortage`, in
                    // `try_unit`). An improvement its own need overran
                    // (`deadline`: the CPU it received was the whole budget) is
                    // not tried again on the same inputs unless more budget is
                    // left now: it would overrun again.
                    let improvement_budget = mm_core::control::inventory::ResourceLimitedWork::budget(now_ns, valid_until_ns);
                    let left_ns = u64::try_from(improvement_budget.saturating_sub(solve_started.elapsed()).as_nanos())
                        .unwrap_or(u64::MAX);
                    let overran_before = improvement_overran
                        .is_some_and(|(epoch, budget_ns)| epoch == inputs_epoch && left_ns <= budget_ns);
                    let improvement_refused = if !improvement_due {
                        None
                    } else if overran_before {
                        Some(super::background::Shortage::Deadline)
                    } else {
                        super::background::need(super::background::Kind::FullReference, left_ns)
                            .and_then(|need| super::background::shortage(Some(need)))
                    };
                    if let Some(cause) = improvement_refused {
                        super::background::note_deferred(super::background::Kind::FullReference, cause);
                    }
                    // The unit this pass solves in: improvement, or the
                    // evaluation of the published policy.
                    let solve_slot = if improvement_due && improvement_refused.is_none() {
                        super::background::try_unit(super::background::Kind::FullReference, None).map(|unit| (unit, true))
                    } else if (evaluation_due || improvement_due) && source.is_some() {
                        super::background::try_unit(super::background::Kind::ReferenceEvaluation, None).map(|unit| (unit, false))
                    } else {
                        None
                    };
                    let inventory_values = if let Some(((_slot, mut unit), improve)) = solve_slot {
                        let result = super::resource_pressure::with_solver_memory(|| state.solve_inventory_reference(
                            now_ns, m, continuation, &evidence_through, &constraints, authorization.review_seconds,
                            valid_until_ns, solve_started, super::resource_pressure::check_solver_memory, source, improve,
                            &mut self.reference_cache,
                        ));
                        let report = result.as_ref().ok()
                            .and_then(|(certified, _)| certified.as_ref())
                            .and_then(|certified| match &certified.approximation {
                                mm_core::control::snapshot::ContinuationApproximation::LocalReview { solve, .. } => Some(Arc::clone(solve)),
                                _ => None,
                            });
                        // A reference some stage of which its time or the
                        // solver's resources ended is published, and is an
                        // overrun all the same: the same inputs with no more
                        // budget would end there again.
                        let stopped_by_budget = report.as_ref().is_some_and(|solve| solve.stopped_by_budget());
                        self.reference_stopped_by_budget = stopped_by_budget;
                        // The CPU it took is not its need: the kind needs what
                        // the work its stages completed shows (R3 §16.3).
                        if stopped_by_budget {
                            unit.short_of_need(report.as_ref().and_then(|solve| solve.cpu_need_ns()));
                        }
                        // Only an evaluation sets the unproven ordering; an
                        // improvement that ran to its end answers it on these
                        // inputs, whichever result was kept (the evaluated one
                        // carries that evaluation's own check), so it is not
                        // asked again until a later evaluation finds one.
                        if improve {
                            if result.is_ok() && !stopped_by_budget {
                                ordering_unproven = false;
                            }
                        } else if let Some(solve) = &report {
                            ordering_unproven = solve.improvement_wanted();
                        }
                        if improve {
                            if stopped_by_budget {
                                improvement_overran = Some((inputs_epoch, left_ns));
                            } else if result.is_err() {
                                // The solver's own deadline, by its own budget.
                                if unit.overran(solve_started, improvement_budget) == Some(super::background::Shortage::Deadline) {
                                    improvement_overran = Some((inputs_epoch, left_ns));
                                }
                            } else {
                                improvement_overran = None;
                            }
                        } else if result.is_err() {
                            let _ = unit.overran(solve_started, improvement_budget);
                        }
                        match result {
                            Ok(solved) => Some(solved),
                            // A whole solve without a published result (a
                            // stage's deadline inside the SMDP, an evaluation
                            // refused): counted apart from the stages a
                            // published reference reports.
                            Err(reason) => {
                                let kind = if improve { "improvement" } else { "evaluation" };
                                *reference_failures.entry(kind).or_default() += 1;
                                last_reference_failure = Some(format!("{kind}: {reason}"));
                                current.last_refusal = Some(format!("inventory continuation: {reason}"));
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let mut published_at_cut = false;
                    if let Some((certified, inventory_values)) = inventory_values {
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
                                constraints: constraints.clone(),
                                transport: None,
                            };
                            snapshot = Some(next);
                            published_at_cut = true;
                        } else {
                            current.last_refusal = Some("Unknown: renewal continuation has no publication certificate".into());
                        }
                    }
                    // Without a published solve at this cut (no source to
                    // evaluate, no budget, or the solve refused) the published
                    // reference is transported to this cut where it still
                    // applies.
                    if !published_at_cut
                        && let Some(previous) = transport_source
                        && let Some(reused) = reuse_reference(previous)?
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
                decision_labels: current.execution.labels.status(),
                revaluations: &current.execution.revaluations,
                queue_removal_calibration: current.execution.queue_removal.status(correction_budget_bytes),
                queue_entry_feedback: current.execution.entry.status(correction_budget_bytes),
                amendments_terminated: current.execution.outcomes.amend_terminations,
                unresolved_attempts: current.execution.unresolved_attempts,
                interrupted_command_outcomes: current.execution.interrupted_command_outcomes,
                command_reconciliation: command_reconciliation.as_ref(),
                windows_completed: current.windows.completed.len(),
                latest_completed_window: current.windows.completed.last(),
                operating_profit_rate_target: authorization.map(|scope| scope.minimum_profit_rate),
                constraints: current.constraints.as_ref(),
                consecutive_saturated_violations: CONSTRAINTS.into_iter()
                    .zip(current.windows.saturated_violations).collect(),
                funding_history: current.position.as_ref().and_then(|(_, _, state)| state.funding_history.as_ref()),
                funding_forecast_pairs: current.funding_forecast_calibration.matched,
                funding_forecasts_evicted_before_label: current.funding_forecast_calibration.skipped_unlabelled,
                latest_funding_forecast_pair: current.funding_forecast_calibration.latest.as_ref(),
                exit_depth_forgetting_rate: current.exit_depth.rate(),
                exit_depth_scores: current.exit_depth.score(),
                inventory_exits: &current.inventory_exits,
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
                reference_solve_failures: &reference_failures,
                last_reference_solve_failure: last_reference_failure.as_deref(),
                reference_solve: last_publication.as_ref().and_then(|p| p.snapshot.as_deref())
                    .and_then(|snapshot| match &snapshot.continuation.approximation {
                        mm_core::control::snapshot::ContinuationApproximation::LocalReview { solve, .. } => Some(solve.as_ref()),
                        _ => None,
                    }),
                execution_law_withheld: withheld.as_ref().map(|(_, missing)| missing.as_str()),
                statistics_began_without_history: current.began_without_history.as_deref(),
                last_refusal: current.last_refusal.as_deref(),
            },
        )?;
        }
        Ok(())
        })();
        self.improvement_overran = improvement_overran;
        self.ordering_unproven = ordering_unproven;
        self.reference_failures = reference_failures;
        self.last_reference_failure = last_reference_failure;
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
