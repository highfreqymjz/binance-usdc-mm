//! Control learning inside the Trader. The event thread observes every
//! committed record (`LearnerState::observe`); the background solver
//! (`ControlSolver::solve`) builds the model and the local operating contract
//! from an immutable snapshot and hands the release back to the lifecycle.
mod exit_value;
mod touch_depth;
mod report_delay;
mod private_calibration;
pub(super) use private_calibration::PhaseProgress;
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
            MarketMemoryInitialization, PrehistoryCut, PrehistoryInitialization,
            Model, Watermark,
        },
        reward::EconomicPrice,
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

fn encode_status(data: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    serde_json::to_writer(
        super::evidence_checkpoint::LimitedWriter::new(&mut bytes, MAX_CONTROL_BYTES), data,
    ).map_err(|e| e.to_string())?;
    Ok(bytes)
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
    /// Only a fresh nonflat release measures propagation. Kept with
    /// this exact payload until Core commits its installation.
    pub solve_ns: Option<u64>,
    pub encoding_ns: u64,
    pub encoded_at: std::time::Instant,
}

pub(super) fn identity(policy: &Policy, binding: &Binding) -> Result<String> {
    fingerprint(&("control-learner-v72", policy, binding))
}

// ---------------------------------------------------------------- market statistics

/// Incremental public observations needed by the local execution kernel.
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct MarketStatistics {
    last_ticker: Option<mm_core::facts::Ticker>,
    condition_exposure: ConditionExposureStatistics,
    /// The same stay-time evidence under the public candidate's parameters
    /// while another parameter set is installed, formed on the same
    /// records in the background so a new fit can be published without
    /// waiting for the installed model to lapse.
    candidate_exposure: CandidateExposure,
    touch_shifts: [u64; 2],
    touch_shift_up: [u64; 2],
    touch_exposure_seconds: f64,
    /// Exchange ms and the signed bid/ask changes in price atoms.
    /// A trade in that millisecond owns this mark instead.
    pending_shifts: VecDeque<(u64, [i64; 2])>,
    touch_budget_interruptions: u64,
    /// The joint law of a touch shift's marks: per observed (bid change,
    /// ask change) in price atoms, the frames that shifted by it, sorted.
    touch_shift_marks: Vec<([i64; 2], u64)>,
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
    // Identity of the packet that can still receive simultaneous labels.
    #[serde(deserialize_with = "Option::deserialize")]
    endpoint_ns: Option<u64>,
    parameters_sha256: Option<String>,
    /// The most recent covered stay-time points under these parameters,
    /// oldest first. When the calibration memory budget is reached the
    /// oldest points leave (with their seconds and bytes): the publication
    /// is the real exposure of the retained recent window, never averaged
    /// memories (an average memory is not the average intensity, §4.2).
    points: std::collections::VecDeque<mm_core::control::model::ConditionExposurePoint>,
    covered_seconds: f64,
    retained_bytes: usize,
    /// Runtime turnover of this specific window. A restart begins a
    /// fresh turnover measurement, without losing any restored stays.
    #[serde(skip)]
    inserted: u64,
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
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.clock_ns < before.clock_ns
            || before.book.invalid.is_some()
            || after.book.invalid.is_some()
            || before.public_sources.values().any(|source| source.identified_gap())
            || after.public_sources.values().any(|source| source.identified_gap())
        {
            self.complete = false;
            self.endpoint_ns = None;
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
        if after.clock_ns == before.clock_ns {
            if self.complete && self.endpoint_ns == Some(after.clock_ns)
                && self.parameters_sha256.as_ref() == Some(parameters_sha256)
                && let Some(channel) = channel
            {
                self.count_same_instant(channel);
            }
            return;
        }
        // A failed interval closes this sample. Start a new contiguous
        // sample instead of mixing through a gap or poisoning the law forever.
        if !self.complete || self.parameters_sha256.as_deref() != Some(parameters_sha256) {
            *self = Self { parameters_sha256: Some(parameters_sha256.clone()), complete: true, ..Self::default() };
        }
        let mut memory = market.memory.clone();
        let Ok(time) = model.market.model_time(before.clock_ns) else {
            self.complete = false;
            return;
        };
        if time > memory.time && memory.advance(&model.market.parameters, time).is_err() {
            self.complete = false;
            return;
        }
        let features = market.features.clone();
        if features.iter().any(|value| !value.is_finite()) {
            self.complete = false;
            return;
        }
        let seconds = (after.clock_ns - before.clock_ns) as f64 / 1e9;
        self.add_stay(
            memory.h, features, seconds, model.market.parameters.channels.len(), channel,
            after.calibration_index_budget_bytes() as usize,
        );
        self.endpoint_ns = self.complete.then_some(after.clock_ns);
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
    /// end) or by none. Only uninterrupted zero-memory, event-free
    /// prefixes have identical compensators after concatenation. Never
    /// move an earlier packet to the end of a later interval.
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
        if self.resident_bytes() <= budget && let Some(last) = self.points.back_mut()
            && last.memory == memory && last.features == features
            && last.events.len() == events.len() && last.events.iter().all(|&n| n == 0)
            && memory.iter().flatten().all(|&h| h == 0.)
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
            // No retained point is usable after this gap.
            *self = Self::default();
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
        self.inserted = self.inserted.saturating_add(1);
        // Return obsolete deque storage after a budget contraction.
        if self.resident_bytes() > budget || self.points.capacity() > self.points.len().saturating_mul(2) {
            self.points.shrink_to_fit();
        }
    }

    fn resident_bytes(&self) -> usize {
        let spare = self.points.capacity().saturating_sub(self.points.len());
        self.retained_bytes.saturating_add(spare.saturating_mul(
            std::mem::size_of::<mm_core::control::model::ConditionExposurePoint>(),
        ))
    }

    fn restore_budget(&mut self, budget: usize) {
        self.retained_bytes = self.points.iter().map(Self::point_bytes).fold(0usize, usize::saturating_add);
        while self.retained_bytes > budget {
            let Some(old) = self.points.pop_front() else { break };
            self.retained_bytes = self.retained_bytes.saturating_sub(Self::point_bytes(&old));
        }
        self.points.shrink_to_fit();
        self.covered_seconds = self.points.iter().map(|p| p.seconds).sum();
        if self.points.is_empty() { self.endpoint_ns = None; }
    }

    fn point_bytes(point: &mm_core::control::model::ConditionExposurePoint) -> usize {
        std::mem::size_of::<mm_core::control::model::ConditionExposurePoint>()
            .saturating_add(point.memory.capacity().saturating_mul(std::mem::size_of::<Vec<f64>>()))
            .saturating_add(point.memory.iter().map(Vec::capacity).fold(point.features.capacity(), usize::saturating_add)
                .saturating_mul(std::mem::size_of::<f64>()))
            .saturating_add(point.events.capacity().saturating_mul(std::mem::size_of::<u64>()))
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
            partition: None,
            parameters_sha256: parameters_sha256.into(),
            through,
            // Recomputed from the retained points: the published total is
            // their exact sum (`ConditionalExposureEvidence::validate`).
            covered_seconds: self.points.iter().map(|point| point.seconds).sum(),
            complete: self.complete,
            points: std::sync::Arc::new(self.points.iter().cloned().collect()),
        }
    }
}

/// Stay-time evidence under parameters that are not installed: a market
/// memory under the candidate's own law, advanced and excited on the same
/// committed public trades the installed memory sees, and the stays it
/// spends at each memory and covariate point.
///
/// A WAL sequence can admit at most one public trade. Any evicted
/// observations within the current origin precede the retained suffix.
#[derive(Default, Serialize, Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
struct OmittedPrefix {
    marks_upper: u64,
    through_ns: u64,
}

impl OmittedPrefix {
    fn of(law: &MarketLaw, state: &State) -> Self {
        let bridge = &state.public_trade_bridge;
        // While a model is installed Core feeds its memory directly and
        // does not fill the cold bridge. Start a different basis at this
        // cut, with the whole previously observed prefix charged.
        if state.model.is_some() {
            return match state.last_public_trade.as_ref().filter(|t| t.receive_ns >= law.time_origin_ns) {
                Some(t) => Self { marks_upper: state.sequence.saturating_add(1), through_ns: t.receive_ns },
                None => Self::default(),
            };
        }
        match bridge.prior_receive_ns.filter(|&t| t >= law.time_origin_ns) {
            Some(through_ns) => Self { marks_upper: bridge.from_sequence, through_ns },
            None => Self::default(),
        }
    }

    fn covered(&self, law: &MarketLaw, now: u64) -> bool {
        if self.marks_upper == 0 { return true; }
        let Some(age) = now.checked_sub(self.through_ns) else { return false };
        let seconds = ((age as f64).next_down() / 1e9).next_down().max(0.);
        let (Ok(end), Ok(start)) = (law.model_time(now), law.model_time(self.through_ns)) else { return false };
        let elapsed = seconds.min((end - start).next_down().max(0.));
        law.parameters.history_error(self.marks_upper, elapsed).is_ok_and(|e| e.negligible())
    }
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct CandidateExposure {
    law: Option<MarketLaw>,
    memory: Option<mm_core::joint::hawkes::Memory>,
    prefix: OmittedPrefix,
    first_stay_ns: Option<u64>,
    exposure: ConditionExposureStatistics,
}

impl CandidateExposure {
    /// Follow `candidate` (None: nothing to follow). A different candidate
    /// starts over: its memory and stays are its own.
    ///
    /// A candidate on the installed memory basis needs nothing followed: the
    /// installed stays are its stays (`candidate_shares_basis`). One on the
    /// basis already followed keeps the formed memory and the recorded
    /// stays, now under its own identity: a new estimate of μ and A on the
    /// same basis does not restart the evidence. Only a new basis starts over.
    fn track(&mut self, candidate: Option<&super::public_learner::MarketCandidate>, installed: Option<&MarketLaw>) {
        let Some(candidate) = candidate.filter(|candidate| installed.is_none_or(|market|
            market.parameters_sha256 != candidate.parameters_sha256 && !candidate_shares_basis(market, candidate)))
        else {
            *self = Self::default();
            return;
        };
        let law = market_law(candidate, candidate.imbalance_levels,
            mm_core::control::model::ConditionalExposureEvidence::empty(
                candidate.parameters_sha256.clone(), Watermark { sequence: 0, chain_sha256: String::new() }));
        match &self.law {
            Some(followed) if followed.parameters_sha256 == candidate.parameters_sha256 => {}
            Some(followed) if candidate_shares_basis(followed, candidate) => {
                if self.first_stay_ns.is_some_and(|t| !self.prefix.covered(&law, t)) {
                    self.exposure = ConditionExposureStatistics::default();
                    self.first_stay_ns = None;
                }
                if self.exposure.parameters_sha256.is_some() {
                    self.exposure.parameters_sha256 = Some(candidate.parameters_sha256.clone());
                }
                self.law = Some(law);
            }
            _ => *self = Self { law: Some(law), ..Self::default() },
        }
    }

    /// Form the memory from the retained trades of `state`.
    fn form(law: &MarketLaw, state: &State) -> Option<mm_core::joint::hawkes::Memory> {
        if state.model.is_some() {
            return mm_core::joint::hawkes::Memory::empty(&law.parameters, law.model_time(state.clock_ns).ok()?).ok();
        }
        let lot = state.config.contract.units().lot;
        let mut trades = state.public_trade_bridge.trades.iter().map(|(_, trade)| trade)
            .filter(|trade| trade.receive_ns >= law.time_origin_ns).peekable();
        let first = law.model_time(trades.peek()?.receive_ns).ok()?;
        let mut memory = mm_core::joint::hawkes::Memory::empty(&law.parameters, first).ok()?;
        for trade in trades {
            if lot <= 0 || trade.quantity <= 0 || trade.quantity % lot != 0 { return None; }
            memory.advance(&law.parameters, law.model_time(trade.receive_ns).ok()?).ok()?;
            memory.excite(&law.parameters, law.channel_for_aggressor(trade.side).ok()?,
                &mm_core::joint::hawkes::Mark { quantity: trade.quantity / lot, offset: 0 }).ok()?;
        }
        Some(memory)
    }

    fn record(&mut self, before: &State, after: &State, event: &Event) {
        let Some(law) = &self.law else { return };
        let broken = matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.clock_ns < before.clock_ns
            || before.book.invalid.is_some() || after.book.invalid.is_some()
            || before.public_sources.values().any(|source| source.identified_gap())
            || after.public_sources.values().any(|source| source.identified_gap());
        if broken {
            // A trade may be missing: the memory is formed again from the
            // retained trades, and its stays restart a new sample.
            self.memory = None;
            self.first_stay_ns = None;
            self.exposure.complete = false;
            return;
        }
        if self.memory.is_none() {
            match Self::form(law, after) {
                Some(memory) => {
                    self.memory = Some(memory);
                    self.prefix = OmittedPrefix::of(law, after);
                    self.first_stay_ns = None;
                    self.exposure.complete = false;
                }
                None => return,
            }
            return;
        }
        let Some(memory) = &mut self.memory else { return };
        let covered = self.first_stay_ns.is_some() || self.prefix.covered(law, before.clock_ns);
        let (Ok(start), Ok(end)) = (law.model_time(before.clock_ns), law.model_time(after.clock_ns)) else {
            self.memory = None;
            return;
        };
        if start > memory.time && memory.advance(&law.parameters, start).is_err() {
            self.memory = None;
            return;
        }
        let channel = match event {
            Event::PublicTrade(trade) => law.channel_for_aggressor(trade.side).ok(),
            _ => None,
        };
        // The covariates are the installed market's when it reads the same
        // feature law; otherwise this candidate's stays cannot be read here.
        // The endpoint update cannot explain exposure that preceded it.
        // Use the same predictable features as the installed-law recorder.
        let features = before.market.as_deref().zip(before.model.as_deref())
            .filter(|(_, model)| model.market.features == law.features)
            .map(|(market, _)| market.features.clone())
            .filter(|features| features.iter().all(|value| value.is_finite()));
        if let Some(features) = features
            && covered
            && end > start
        {
            if !self.exposure.complete || self.exposure.parameters_sha256.as_deref() != Some(law.parameters_sha256.as_str()) {
                self.exposure = ConditionExposureStatistics {
                    parameters_sha256: Some(law.parameters_sha256.clone()), complete: true, ..Default::default()
                };
            }
            self.first_stay_ns.get_or_insert(before.clock_ns);
            self.exposure.add_stay(
                memory.h.clone(), features, (after.clock_ns - before.clock_ns) as f64 / 1e9,
                law.parameters.channels.len(), channel, after.calibration_index_budget_bytes() as usize,
            );
            self.exposure.endpoint_ns = self.exposure.complete.then_some(after.clock_ns);
        } else if let Some(channel) = channel
            && after.clock_ns == before.clock_ns
            && self.exposure.complete && self.exposure.endpoint_ns == Some(after.clock_ns)
            && covered
        {
            self.exposure.count_same_instant(channel);
        }
        if let Event::PublicTrade(trade) = event
            && let Some(channel) = channel
        {
            let lot = after.config.contract.units().lot;
            let excited = end >= memory.time
                && memory.advance(&law.parameters, end).is_ok()
                && lot > 0 && trade.quantity > 0 && trade.quantity % lot == 0
                && memory.excite(&law.parameters, channel,
                    &mm_core::joint::hawkes::Mark { quantity: trade.quantity / lot, offset: 0 }).is_ok();
            if !excited {
                self.memory = None;
                self.exposure.complete = false;
            }
        }
    }

    /// The evidence for `parameters_sha256` at `through`, if it is this candidate's.
    fn publication(&self, parameters_sha256: &str, through: Watermark) -> Option<mm_core::control::model::ConditionalExposureEvidence> {
        (self.exposure.parameters_sha256.as_deref() == Some(parameters_sha256))
            .then(|| self.exposure.publication(parameters_sha256, through))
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
                Some(level) if ms > level.depth_ms || (ms == level.depth_ms && !closes) => {
                    // Without the complete print set the next depth fall
                    // cannot certify removals. Restart at the next depth.
                    if reserve_observation(&mut level.pending_prints, after.calibration_index_budget_bytes() as usize) {
                        level.pending_prints.push((ms, lots));
                    } else {
                        self.forget(side);
                    }
                }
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
                let own = own_at(level.price_atoms);
                // Integrate each constant exposure once, at the same
                // observation as its count, or when its basis changes.
                // An intervening ticker is not a new queue sample.
                let closes_depth = matches!(depth, Some((Some(to), false)) if to > level.depth_ms);
                if closes_depth || own != level.own_lots || best != Some(level.price_atoms) {
                    let seconds = after.clock_ns.saturating_sub(level.since_ns) as f64 / 1e9;
                    self.lot_seconds[side] += (level.level_lots - level.own_lots).max(0) as f64 * seconds;
                    self.level_seconds[side] += seconds;
                    level.since_ns = after.clock_ns;
                }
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

/// Bound retained capacity, including the spare slots of a growing vector.
fn reserve_observation<T>(rows: &mut Vec<T>, budget: usize) -> bool {
    let limit = budget / size_of::<T>();
    if rows.len() >= limit { return false; }
    if rows.len() < rows.capacity() { return true; }
    let additional = rows.len().max(1).min(limit - rows.len());
    rows.try_reserve_exact(additional).is_ok()
}

fn push_observation<T>(rows: &mut VecDeque<T>, value: T, budget: usize) -> bool {
    let limit = budget / size_of::<T>();
    if rows.len() >= limit { return false; }
    if rows.len() == rows.capacity() {
        let additional = rows.len().max(1).min(limit - rows.len());
        if rows.try_reserve_exact(additional).is_err() { return false; }
    }
    rows.push_back(value);
    true
}

impl MarketStatistics {
    /// The stay-time evidence of `parameters_sha256` through `through`:
    /// the installed parameters' when they are these, else the followed
    /// candidate's, else empty.
    /// The installed parameters' stays also serve a candidate on their memory
    /// basis (`candidate_shares_basis`).
    fn condition_exposure_for(
        &self, candidate: &super::public_learner::MarketCandidate, installed: Option<&MarketLaw>, through: Watermark,
    ) -> mm_core::control::model::ConditionalExposureEvidence {
        let parameters_sha256 = candidate.parameters_sha256.as_str();
        if self.condition_exposure.parameters_sha256.as_deref() == Some(parameters_sha256) {
            return self.condition_exposure.publication(parameters_sha256, through);
        }
        if let Some(installed) = installed
            && self.condition_exposure.parameters_sha256.as_deref() == Some(installed.parameters_sha256.as_str())
            && candidate_shares_basis(installed, candidate)
        {
            return self.condition_exposure.publication(&installed.parameters_sha256, through)
                .reidentified(parameters_sha256);
        }
        self.candidate_exposure.publication(parameters_sha256, through.clone())
            .unwrap_or_else(|| mm_core::control::model::ConditionalExposureEvidence::empty(parameters_sha256.into(), through))
    }

    fn observe(&mut self, before: &State, after: &State, event: &Event) {
        self.condition_exposure.record(before, after, event);
        self.candidate_exposure.record(before, after, event);
        self.depth_levels.observe(before, after, event);
        self.level_removal.observe(before, after, event);
        let budget = after.calibration_index_budget_bytes() as usize;
        if budget == 0 {
            self.trim_market_indexes(0);
            return;
        }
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
            return;
        }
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
                    while let Some((shift_ms, changes)) = self.pending_shifts.front().copied().filter(|shift| shift.0 <= ms) {
                        self.pending_shifts.pop_front();
                        if shift_ms < ms && !self.count_shift(changes, budget) { return; }
                    }
                    if self.trade_ms.back() != Some(&ms) && !push_observation(&mut self.trade_ms, ms, budget) {
                        self.interrupt_touch();
                        return;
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
            while let Some((_, changes)) = self.pending_shifts.front().copied().filter(|shift| shift.0 <= through) {
                self.pending_shifts.pop_front();
                if !self.count_shift(changes, budget) { return; }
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
            let changes = [ticker.bid - last.bid, ticker.ask - last.ask];
            // The quote stream is at its own exchange time: trades before it
            // can no longer share a later change.
            if let Some(ms) = frame_ms {
                while self.trade_ms.front().is_some_and(|trade| *trade < ms) {
                    self.trade_ms.pop_front();
                }
            }
            if changes != [0, 0] {
                match frame_ms {
                    Some(ms) => {
                        if self.trade_ms.front() == Some(&ms) {
                            // The change of a trade's millisecond: its mark.
                        } else if self.trade_ms.front().is_some_and(|trade| *trade > ms)
                            || self.trade_through_ms().is_some_and(|through| ms <= through)
                        {
                            if !self.count_shift(changes, budget) { return; }
                        } else if !push_observation(&mut self.pending_shifts, (ms, changes), budget) {
                            self.interrupt_touch();
                            return;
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

    // A missing mark changes the denominator as well as the numerator.
    // Start a fresh cohort instead of treating a lost move as a quiet quote.
    fn interrupt_touch(&mut self) {
        self.touch_budget_interruptions = self.touch_budget_interruptions.saturating_add(1);
        self.last_ticker = None;
        self.pending_shifts = VecDeque::new();
        self.trade_ms = VecDeque::new();
        self.touch_shift_marks = Vec::new();
        self.touch_shifts = [0; 2];
        self.touch_shift_up = [0; 2];
        self.touch_exposure_seconds = 0.0;
        self.trade_event_ms = None;
        self.trade_connection = None;
    }

    fn trim_market_indexes(&mut self, budget: usize) {
        if self.pending_shifts.capacity() > budget / size_of::<(u64, [i64; 2])>()
            || self.trade_ms.capacity() > budget / size_of::<u64>()
            || self.touch_shift_marks.capacity() > budget / size_of::<([i64; 2], u64)>()
        {
            self.pending_shifts.shrink_to_fit();
            self.trade_ms.shrink_to_fit();
            self.touch_shift_marks.shrink_to_fit();
            if self.pending_shifts.len() > budget / size_of::<(u64, [i64; 2])>()
                || self.trade_ms.len() > budget / size_of::<u64>()
                || self.touch_shift_marks.len() > budget / size_of::<([i64; 2], u64)>()
            {
                self.interrupt_touch();
            }
        }
        if budget == 0 {
            self.last_ticker = None;
            self.trade_connection = None;
            self.trade_event_ms = None;
        }
        for side in 0..2 {
            if let Some(level) = &mut self.level_removal.followed[side]
                && level.pending_prints.capacity() > budget / size_of::<(u64, i64)>()
            {
                level.pending_prints.shrink_to_fit();
                if level.pending_prints.len() > budget / size_of::<(u64, i64)>() {
                    self.level_removal.forget(side);
                }
            }
        }
    }

    fn count_shift(&mut self, changes: [i64; 2], budget: usize) -> bool {
        match self.touch_shift_marks.binary_search_by_key(&changes, |entry| entry.0) {
            Ok(index) => self.touch_shift_marks[index].1 += 1,
            Err(index) => {
                if !reserve_observation(&mut self.touch_shift_marks, budget) {
                    self.interrupt_touch();
                    return false;
                }
                self.touch_shift_marks.insert(index, (changes, 1));
            }
        }
        for (side, delta) in changes.into_iter().enumerate() {
            if delta != 0 {
                self.touch_shifts[side] += 1;
                self.touch_shift_up[side] += u64::from((delta > 0) == (side == 0));
            }
        }
        true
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
    /// refutes the touch laws estimated from it: the score
    /// test of the published laws on the later counts alone, predicted
    /// before they were observed. Per side the shift count over the later
    /// exposure ΔE is Poisson with mean r ΔE, r = n/E, and its improving
    /// shifts are binomial with share u = up/n; the statistic
    /// Σ (Δn − r ΔE)²/(r ΔE) + Σ (Δup − u Δn)²/(Δn u (1 − u)) is
    /// a sum of squared standardized departures on the terms with data,
    /// refuting when it exceeds their number (the moment estimate of a
    /// positive between-law variance, `statistics::departure_identified`).
    /// A count the published
    /// laws give no probability (r = 0 or u ∈ {0, 1} contradicted), or
    /// counts that restarted below the published ones, refute them outright.
    pub(super) fn refuted_by(&self, current: &Self) -> Result<bool> {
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
        Ok(mm_core::joint::statistics::departure_identified(statistic, degrees))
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
            memory: vec![vec![h]], features: mm_core::control::model::MarketFeature::test_values(), seconds, events: vec![0],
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
    /// counts one on that stay's point. Equal starting memory must not
    /// move a packet into a later stay. A trade at an instant the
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
        assert_eq!(statistics.points.len(), 2);
        assert_eq!((statistics.points[0].seconds, statistics.points[0].events.clone()), (2.0, vec![0, 1]));
        assert!(statistics.count_same_instant(0));
        assert_eq!(statistics.points[0].events, vec![0, 1]);
        assert_eq!(statistics.points[1].events, vec![1, 0]);
        statistics.add_stay(vec![vec![0.9]], vec![1.0], 0.5, 2, Some(0), budget);
        statistics.add_stay(vec![vec![0.9]], vec![1.0], 0.0, 2, Some(0), budget);
        assert_eq!(statistics.points.len(), 3);
        assert_eq!((statistics.points[2].seconds, statistics.points[2].events.clone()), (0.5, vec![1, 0]));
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
        assert!(!published.refuted_by(&same).unwrap());
        assert!(!published.refuted_by(&published).unwrap());
        let faster = TouchEvidence { shifts: [400, 200], up: [200, 100], exposure_seconds: 200.0 };
        assert!(published.refuted_by(&faster).unwrap());
        let one_sided = TouchEvidence { shifts: [200, 200], up: [190, 100], exposure_seconds: 200.0 };
        assert!(published.refuted_by(&one_sided).unwrap());
        let silent = TouchEvidence { shifts: [0, 100], up: [0, 50], exposure_seconds: 100.0 };
        let first = TouchEvidence { shifts: [1, 100], up: [0, 50], exposure_seconds: 101.0 };
        assert!(silent.refuted_by(&first).unwrap());
        let restarted = TouchEvidence { shifts: [10, 10], up: [5, 5], exposure_seconds: 10.0 };
        assert!(published.refuted_by(&restarted).unwrap());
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
    #[serde(with = "queue_entry::generation_index")]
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
                    // A crossing refusal is the applied branch meeting a
                    // moved book (`private_calibration::crossing_refusal`).
                    outcomes.post_rejections += u64::from(!answered && !private_calibration::crossing_refusal(
                        intent.receipt.as_ref().and_then(|receipt| receipt.rejection_rule.as_deref())));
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
            "command" => {
                let status = record["status"].as_str().unwrap_or("");
                // The venue's answer to a sent command is its outcome whoever
                // receives it, and each command changes to an answered status
                // once: the same commands `CommandOutcomes::recount` reads.
                if matches!(status, "Confirmed" | "Rejected")
                    && record["attempted_ns"].as_u64().is_some()
                {
                    let action = &record["resolved_command"]["action"];
                    let rejected = status == "Rejected";
                    let outcomes = &mut self.outcomes;
                    if action.get("Post").is_some() {
                        let rejected = rejected && !private_calibration::crossing_refusal(
                            record["receipt"]["rejection_rule"].as_str());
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
                let id = record["command_id"].as_u64().unwrap_or(0);
                if self.interrupted_commands.contains(&id) {
                    if matches!(status, "Confirmed" | "Rejected" | "Abandoned") {
                        self.interrupted_commands.remove(&id);
                        self.attempts.remove(&id);
                        self.interrupted_command_outcomes = self.interrupted_command_outcomes.saturating_add(1);
                    }
                    return;
                }
                // A later effect-time revision is not a second answer.
                if matches!(status, "Confirmed" | "Rejected" | "Abandoned") {
                    let action = &record["resolved_command"]["action"];
                    if let Some(operation) = ["Post", "Cancel", "Amend"].iter()
                        .position(|name| action.get(*name).is_some())
                    {
                        self.commands.consume(operation, record);
                    }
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
                touch_shift_unresolved: 0,
                touch_exposure_seconds: exposure,
                tracked_orders: self.tracked_orders,
                through,
            },
        })
    }
}

// ---------------------------------------------------------------- operating windows

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct InventoryExitStatistics {
    open: Option<InventoryEpisode>,
    completed: u64,
    censored: u64,
    total_seconds: f64,
    censored_seconds: f64,
    total_trading_pnl_18: i128,
    pnl_observations: u64,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct InventoryEpisode {
    started_ns: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    start_cash_18: Option<i128>,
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
                start_cash_18: if before.ledger.missing_fees() == 0 {
                    before.ledger.exact_trading_cash_ratio(before.config.contract.money_decimals).ok().map(|v| v.0)
                } else {
                    None
                },
            });
        } else if current == 0 && let Some(episode) = self.open.take() {
            self.completed = self.completed.saturating_add(1);
            self.total_seconds += after.clock_ns.saturating_sub(episode.started_ns) as f64 / 1e9;
            if after.ledger.missing_fees() == 0
                && let Some(start) = episode.start_cash_18
                && let Ok((end, _)) = after.ledger.exact_trading_cash_ratio(after.config.contract.money_decimals)
                && let Some(pnl) = end.checked_sub(start)
                && let Some(total) = self.total_trading_pnl_18.checked_add(pnl)
            {
                self.total_trading_pnl_18 = total;
                self.pnl_observations = self.pnl_observations.saturating_add(1);
            }
        }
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
    mark_exact_atoms_18: (Option<i128>, Option<i128>),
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
        // Inside an open operating period only (continuous operation: from
        // its opening cut until its closing cut).
        if clock_ns != before.clock_ns || before.operating_opening.is_none()
            || before.operating_ledger.closing.is_some()
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || matches!(event, Event::AuthorityUnavailable { reason, .. } if reason == crate::daemon::CLOCK_JUMP)
        {
            return None;
        }
        let (previous_sequence, previous_hash) = previous?;
        if previous_sequence.checked_add(1) != Some(sequence) {
            return None;
        }
        let price = |state: &State| state.current_official_mark().and_then(|mark| mark.exact_atoms().ok());
        let mark = (price(before), price(after));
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
            mark_exact_atoms_18: mark,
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
    // The current Official Mark held over the whole interval.
    let Some(mark) = state.current_official_mark().filter(|mark| mark.receive_ns <= start_ns) else {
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
        self.record_quote_jump(after, time, from, to, bbo)
    }

    fn record_quote_jump(
        &mut self, after: &State, time: u64, from: EconomicPrice, to: EconomicPrice,
        bbo: [i64; 2],
    ) -> Result<()> {
        use mm_core::control::reward::economic_quote_change;
        let contract = &after.config.contract;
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
            } else if Self::reserve_row(after, &mut self.quotes, self.fills.capacity() * size_of::<WindowExecution>()) {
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
                && Self::reserve_row(after, &mut self.fills, self.quotes.capacity() * size_of::<QuoteRow>())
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

    fn reserve_row<T>(after: &State, rows: &mut Vec<T>, other_capacity_bytes: usize) -> bool {
        let budget = after.calibration_index_budget_bytes() as usize;
        reserve_observation(rows, budget.saturating_sub(other_capacity_bytes))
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
    state: &State, model: &Model, through: &Watermark, end: u64,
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
            if let Some(score) = scores.iter().find(|score| score.rejects()) {
                return Ok((response, Some(format!(
                    "prospective score prefers the zero forecast to the conditional price response over {} Official Mark receipts ({:.3} s): squared error exceeds it by {:e} ticks² (mean squared excess {:e}) over {:.1} effective intervals, {} lengths scored",
                    score.receipts, score.seconds, score.excess_ticks_squared, score.excess_second_moment,
                    score.effective_intervals, scores.len(),
                ))));
            }
            // The numerical value at this cut's memory, against its own
            // sampling error.
            let numerical = state.market.as_ref().filter(|market| market.degraded.is_none())
                .ok_or_else(|| -> String { "market coordinates unavailable".into() })
                .and_then(|market| {
                    if !state.model.as_ref().is_some_and(|installed| installed.market.shares_memory_basis(&model.market)) {
                        return Err("candidate needs its own market memory".into());
                    }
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
    let mark_updates = official_mark.mark_update_statistics(through.sequence)?;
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
    /// after it that the evidence supports (a lead band with samples), in
    /// order. Each settlement needs its own prediction: the list stops at
    /// the first one without, and that settlement bounds each release's
    /// internal disposal end T_g (`Engine::funding_horizon_from_facts`).
    fn predictions(&self, state: &State, through: &Watermark) -> Vec<mm_core::facts::LocalFundingPrediction> {
        let mut predictions = Vec::new();
        let (Some(forecast), Some(history)) = (
            state.funding_forecast.as_ref(),
            state.funding_history.as_ref().filter(|history| history.complete),
        ) else { return predictions };
        let Some(lead_band) = forecast.lead_ms().filter(|&lead| lead > 0).map(u64::ilog2) else { return predictions };
        for step in 0u64.. {
            let Some(point) = self.point(state, through, step, lead_band) else { break };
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
            cash: cash.into(),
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
            && after.model.is_some() && after.current_inventory_funding(after.clock_ns).is_ok()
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
        self.positions.retain(|ms, _| *ms >= history.since_ms);
        // Only the latest regular settlement can still be paired, even
        // when the next forecast or cadence is not yet available.
        if let Some(actual) = history.latest_regular {
            while self.pending.first_key_value().is_some_and(|(&ms, _)| ms < actual.settlement_ms) {
                self.pending.pop_first();
                self.skipped_unlabelled = self.skipped_unlabelled.saturating_add(1);
            }
        }
        let Some(actual) = history.latest_regular.filter(|actual| {
            self.latest.as_ref().is_none_or(|pair| pair.actual.settlement_ms < actual.settlement_ms)
        }) else { return Ok(()) };
        let Some(next_ms) = after.funding_forecast.as_ref().map(|forecast| forecast.next_funding_ms)
        else { return Ok(()) };
        let Some(cadence) = history.following_regular_settlement_ms(next_ms).map(|following| following - next_ms)
        else { return Ok(()) };
        // Pair the result only with earlier forecasts for this exact settlement.
        let actual_rate = actual.rate_interval()?;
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
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_zero_time_observation: Option<ZeroTimeObservation>,
    #[serde(deserialize_with = "Option::deserialize")]
    last_refusal: Option<String>,
}

impl LearnerState {
    pub(super) fn take_phase_progress(&mut self) -> Option<PhaseProgress> {
        self.execution.commands.take_phase_progress()
    }

    pub(super) fn apply_phase_progress(&mut self, progress: PhaseProgress) -> Result<()> {
        self.execution.commands.apply_phase_progress(progress)
    }

    /// Follow the public candidate's parameters in the background stay
    /// statistics while another parameter set is installed.
    pub(super) fn track_candidate(&mut self, candidate: Option<&super::public_learner::MarketCandidate>, state: &State) {
        self.statistics.candidate_exposure.track(candidate, state.model.as_deref().map(|model| &model.market));
    }
    /// The fill forecast counts of the decision labels (by cause and exact
    /// queue leaves), for the run log's per-window deltas.
    pub(super) fn forecast_counts(&self) -> ForecastCounts {
        self.execution.labels.forecast_counts()
    }
    pub(super) fn price_tilt_reading(&self) -> (mm_core::control::model::FillPriceResidualLaw, Option<[f64; 2]>) {
        self.execution.labels.price_tilt_reading()
    }
    fn restore_index_budgets(&mut self, state: &State) {
        let budget = state.calibration_index_budget_bytes() as usize;
        self.statistics.trim_market_indexes(budget);
        self.execution.commands.phase_budget(budget);
        self.statistics.condition_exposure.restore_budget(budget);
        self.statistics.candidate_exposure.exposure.restore_budget(budget);
    }

    /// Bind restored statistics to the Core cut they were saved at and
    /// check what their encoding cannot carry.
    pub(super) fn resume_at(&mut self, sequence: u64, hash: [u8; 32], state: &Arc<State>) -> Result<()> {
        self.restore_index_budgets(state);
        self.previous = Some((sequence, hash));
        Ok(())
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
        self.restore_index_budgets(state);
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
        self.execution.labels.resume_after_gap(state, cut, &self.execution.entry, &mut self.execution.queue_removal.forgetting)?;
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

    pub(super) fn has_stays(&self, state: &State) -> bool {
        let stats = &self.statistics.condition_exposure;
        stats.complete && !stats.points.is_empty() && state.model.as_deref().is_some_and(|model|
            stats.parameters_sha256.as_ref() == Some(&model.market.parameters_sha256))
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

        if after.calibration_index_budget_bytes() < before.calibration_index_budget_bytes() {
            self.restore_index_budgets(after);
        }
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
        execution.commands.phase_budget(after.calibration_index_budget_bytes() as usize);
        for record in &records {
            execution.consume(record);
        }
        execution.queue_removal.observe_pending_fills(&repeated_history_fills);
        execution.queue_removal.observe(
            before, event, after, &execution.entry, &fills, &zero_fill_terminals,
        );
        execution.labels.observe((sequence, hash), before, event, after, cut.as_deref(), &execution.entry, &mut execution.queue_removal.forgetting)?;
        execution.commands.observe_channel(event);
        let recent = &mut execution.decision_cuts;
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            recent.clear();
        } else if before.control.is_some() && recent.back().is_none_or(|last| last.sequence != before.sequence) {
            // The next observer already receives 'after' as 'before'.
            // Retain only departing cuts that could have supplied a decision.
            recent.push_back(Arc::clone(before));
        }
        // A decision's review ends within the Mark's continuity bound of its
        // cut (`State::market_applicable_until_ns`): older cuts bind none.
        let age = mm_core::facts::MARK_CONTINUITY_NS;
        while recent.len() > mm_core::engine::Engine::APPENDED_CUTS
            || recent.front().is_some_and(|state| state.clock_ns.saturating_add(age) <= after.clock_ns) {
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
        if let Some(observation) = ZeroTimeObservation::from_transition(previous, sequence, hash, before, event, after) {
            self.latest_zero_time_observation = Some(observation);
        }
        self.previous = Some((sequence, hash));
        self.statistics.observe(before, after, event);
        if authorization.is_some() {
            if let Err(reason) = self.windows.observe(before, after, event, money_scale) {
                self.windows.interrupt();
                self.last_refusal = Some(reason);
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- model and snapshot

/// Whether `candidate` reads the memory basis of `market`: the same time
/// origin, feature law, decays and channel kinds and mark scales. The memory
/// h_jk evolves by exp(−β_k·dt) and β_k·g(q) with g = q/(q+mark_scale) only
/// (`hawkes::Memory::excite`), and a stay point is (h, covariates, seconds,
/// channel events): all of it is the same under every μ and A on this basis.
/// So the stays recorded under one such parameter set are the stays of
/// another, observed, not borrowed.
fn candidate_shares_basis(market: &MarketLaw, candidate: &super::public_learner::MarketCandidate) -> bool {
    market.time_origin_ns == candidate.time_origin_ns
        && market.features == MarketFeature::law(candidate.imbalance_levels).to_vec()
        && market.parameters.beta == candidate.parameters.beta
        && market.parameters.channels.len() == candidate.parameters.channels.len()
        && market.parameters.channels.iter().zip(&candidate.parameters.channels)
            .all(|(old, new)| old.kind == new.kind && old.mark_scale == new.mark_scale)
}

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
        features: MarketFeature::law(imbalance_levels).to_vec(),
        trained_through: Watermark {
            sequence: candidate.trained_through.sequence,
            chain_sha256: candidate.trained_through.chain_hash.clone(),
        },
        qualification,
        memory_initialization: None,
        prehistory_cut: None,
    }
}

/// The cut before which public history is omitted: the memory's omitted
/// prehistory starts there at the law's stationary conditional mean
/// (`PrehistoryInitialization`), added when the epoch first observes its
/// covariates. No bound on the realized prehistory is claimed.
pub(crate) fn prehistory_cut(
    law: &MarketLaw,
    through: &Watermark,
    formed_ns: u64,
) -> Result<PrehistoryCut> {
    // The mean exists only for a subcritical law: refuse here rather than
    // at installation.
    let branching = law.parameters.integrated()?;
    mm_core::joint::numeric::stability_certificate(&branching, 0.0, 10_000)?;
    let through = through.clone();
    let evidence_sha256 = fingerprint(&(
        "market-prehistory-cut-v5",
        PrehistoryInitialization::StationaryConditionalMean,
        &law.parameters_sha256,
        &through,
        formed_ns,
        formed_ns,
    ))?;
    Ok(PrehistoryCut {
        evidence_sha256,
        assumption_parameters_sha256: law.parameters_sha256.clone(),
        through,
        formed_from_ns: formed_ns,
        formed_through_ns: formed_ns,
        method: PrehistoryInitialization::StationaryConditionalMean,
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
    if !OmittedPrefix::of(law, state).covered(law, state.clock_ns) {
        return Err("Unknown: omitted WAL memory, intensity or compensator exceeds absolute precision".into());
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

/// A speculative solve can be refused even when it priced Keep. Record
/// its coverage and first missing dependency together, at this WAL cut.
#[derive(Serialize)]
struct ReleaseAttempt {
    metrics: mm_core::engine::ReleaseMetrics,
    first_missing_ordinary_row: Option<(usize, String)>,
    unbuilt_ordinary_rows: usize,
    selected: bool,
}

#[derive(Serialize)]
struct Status<'a> {
    release_attempt: Option<ReleaseAttempt>,
    published_coverage: Option<mm_core::engine::ReleaseMetrics>,
    first_missing_ordinary_row: Option<&'a (usize, String)>,
    unbuilt_ordinary_rows: Option<usize>,
    contract: &'a str,
    wal_sequence: Option<u64>,
    execution_fills: u64,
    core_history_counts: Option<CoreHistoryCounts>,
    pending_touch_shifts: usize,
    pending_trade_times: usize,
    touch_budget_interruptions: u64,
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
/// this real cut (thread CPU time), then the budget from the measured
/// quantities (`resource_pressure::queue_filter_budget`). None while any is
/// missing (cold start): the Core then rejects every expansion and the
/// queue law is Unknown.
fn queue_filter_budget_at(
    state: &State, published: Option<mm_core::control::model::QueueFilterBudget>,
) -> Option<mm_core::control::model::QueueFilterBudget> {
    use mm_core::control::inventory::thread_cpu_ns;
    use super::resource_pressure;
    let other_apply_p99_ns = crate::runlog::apply_besides_queue_filter_p99_ns();
    // Both probes are bounded alike: by the live entries the memory admits
    // and by one event's share of the observed interval (admission ceiling before that
    // share is measured). The Core reads `stop` each time the entries formed
    // double, so the clock's own cost stays out of the cost per entry.
    let states = resource_pressure::unreserved_memory_headroom().and_then(|memory| {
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
    let counts = state.execution.filter_counts().map(|(key, refusals, evaluations)| (*key, refusals, evaluations));
    resource_pressure::queue_filter_budget(other_apply_p99_ns, published, counts)
}

/// The public service layer to publish (#801 C1): the installed layer while
/// `later`, the accumulated evidence, does not refute it
/// (`PublicServiceLaw::refuted_by`), else `later`. The evidence keeps
/// accumulating either way; only its publication waits for a refutation.
fn public_layer(
    installed: Option<&mm_core::control::model::PublicServiceLaw>,
    later: mm_core::control::model::PublicServiceLaw,
) -> Result<mm_core::control::model::PublicServiceLaw> {
    match installed {
        Some(installed) if !installed.refuted_by(&later)? => Ok(installed.clone()),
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
    /// The installed parameters still lack a complete observed interval.
    MarketStays,
    /// No usable market memory at this cut. A fresh print, an applicable
    /// model or actual memory recovery can make the next pass useful.
    MarketMemory,
    /// The public response requires new trade or Mark observations.
    PriceResponse,
    /// A channel's mean price jump has at most one effective event: only a
    /// newly attributed trade node (or a new observation basis, which
    /// restarts the sums) can give it a standard error. Market-law
    /// parameters, wealth and Mark receipts alone cannot.
    PriceResponseEvents,
}

/// Work the background solver keeps between solves: the model it last
/// built and the observations its operator status reports.
#[derive(Default)]
pub(super) struct ControlSolver {
    pub(super) pending_status: Option<Vec<u8>>,
    /// What the last solve's refusal waits for, if no later cut can change it.
    awaits: Option<Awaits>,
    /// The candidate model with its journal encoding and identity: it is
    /// serialized once, when it is formed (`Model::encoded`).
    model: Option<(mm_core::engine::Encoded<Model>, String)>,
    /// State sequence at which this solver formed the pending cold-start memory.
    pending_memory_cut: Option<u64>,
    cold_window: Option<(u64, u64)>,
    execution_evaluated_cut: Option<(u64, [u8; 32])>,
    last_publication: Option<Arc<Publication>>,
    /// The last reconciliation of command outcome counts, and whether the
    /// host has yet to apply it to the observing statistics.
    command_reconciliation: Option<CommandReconciliation>,
    reconciliation_unapplied: bool,
    /// The funded domain's largest |q| the last solve needed tracked.
    exit_depth_required: Option<usize>,
    /// The solve of the Value release this Learner last built (final design
    /// §6.2 evidence-driven refresh), keyed by its snapshot digest: offered
    /// to the next solve, which reuses the table unrecomputed when the new
    /// law provably changes no decision. Its rows stay resident while held.
    release_solve: Option<(String, mm_core::engine::ReleaseSolve)>,
    /// How the last solve refreshed the release in force (§6.2), for the
    /// host's run log (`take_release_refresh`).
    release_refresh: Option<mm_core::engine::RefreshOutcome>,
    /// Final release state-space, coverage, sparse size and resident bytes.
    release_metrics: Option<mm_core::engine::ReleaseMetrics>,
}

impl ControlSolver {
    /// Measurements from the final canonical release, once, for host status.
    pub(super) fn take_release_metrics(&mut self) -> Option<mm_core::engine::ReleaseMetrics> {
        self.release_metrics.take()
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
        review_at_ns: Option<u64>,
        official_mark: &super::public_learner::official_mark::Learning,
        public_service: mm_core::control::model::PublicServiceLaw,
        memory_continuity_interrupted: bool,
        solve_started: std::time::Instant,
        renewal_lead_ns: u64,
        publication_reserve_ns: u64,
    ) -> Result<Option<Arc<Publication>>> {
        let mut model = self.model.take();
        let mut pending_memory_cut = self.pending_memory_cut.take();
        let mut execution_evaluated_cut = self.execution_evaluated_cut.take();
        let mut last_publication = self.last_publication.take();
        let mut release_attempt = None;
        self.pending_status = None;
        self.release_metrics = None;
        self.release_refresh = None;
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
        config.public_learning.as_ref().ok_or("control learning requires the public policy")?;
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
        // Reaching a model's review time asks for a re-read of its evidence
        // (`needs_model` below); it does not withdraw the release in force,
        // which applies for its own H.
        let replacement = replay_state.and_then(|state| state.replacement_market.as_ref());
        let matches_replacement = |market: &MarketLaw| {
            replacement.is_none_or(|expected| expected.covers(market).unwrap_or(false))
        };
        if model.as_ref().is_some_and(|(model, _)| !matches_replacement(&model.market)) {
            model = None;
            pending_memory_cut = None;
            execution_evaluated_cut = None;
        }
        if model.is_none()
            && let Some(state) = replay_state
            && state.model_cuts_verified()
            && let Some(installed) = state.model.as_ref()
            && installed.contract_sha256 == contract_sha256
            && mm_core::control::model::MarketSupport::of_limits(&config.core.contract.limits).is_ok_and(|support| installed.support == support)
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
            if let Some(state) = replay_state
                && let Some(installed) = state.model.as_deref()
                && state.model_cuts_verified() && state.model_fault.is_none() && state.model_unavailable.is_none()
                && installed.market.parameters_sha256 != candidate.parameters_sha256
                && !(current.statistics.condition_exposure_for(candidate, Some(&installed.market), through.clone())
                    .covered_seconds > 0.0)
            {
                // A new fit replaces the installed parameters only with stays
                // observed on its memory basis: the installed ones when it
                // shares that basis, else its own (`CandidateExposure`,
                // formed in the background under its parameters).
                return false;
            }
            if replacement.is_some() && !matches_replacement(&market_law(candidate, candidate.imbalance_levels,
                current.statistics.condition_exposure_for(candidate,
                    replay_state.and_then(|state| state.model.as_deref()).map(|model| &model.market), through))) {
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
            let memory_watermark = market.prehistory_cut.as_ref().map(|bound| {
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
            market.prehistory_cut = Some(prehistory_cut(
                market, through, residual_ns,
            )?);
            Ok(())
        };
        // Separate clocks (final design §6.2): the forgetting rate and the
        // discounted exposure are statistics of the evidence; the review end
        // `review_at_ns` is when that evidence must be re-read, not a proof the
        // forecast holds until then; each release's H is its own
        // applicability; the solve budget is the measured time to deliver a
        // release. A model is renewed when its successor would otherwise
        // arrive after the review end: the last solve's measured duration
        // plus the measured encoding, queueing and installation.
        // One evolving model, not a series of replacements: before the first
        // value release a model is solved through to that release. A newer
        // parameter estimate on the same memory basis (same origin, features,
        // decays and channels: the memory carries over unchanged) waits for
        // it instead of restarting the solve; it is taken up by the next
        // release, paired with its own value (`Lifecycle` installs a model
        // without its control only while no control is in force). A changed
        // basis or loss of memory still requires reconstruction.
        let first_release_pending = replay_state.is_some_and(|state| state.control.is_none())
            && last_publication.as_ref().is_none_or(|release| release.snapshot.is_none());
        let parameter_only_update = |m: &Model, candidate: &super::public_learner::MarketCandidate| {
            m.market.parameters_sha256 != candidate.parameters_sha256 && candidate_shares_basis(&m.market, candidate)
        };
        if let Some(candidate) = candidate {
            let needs_model = model.as_ref().is_none_or(|(m, _)| {
                (m.market.parameters_sha256 != candidate.parameters_sha256
                    && !(first_release_pending && parameter_only_update(m, candidate)))
                    || m.market.time_origin_ns != candidate.time_origin_ns
                    || m.market.features != MarketFeature::law(candidate.imbalance_levels).to_vec()
                    // A review reads the public evidence. Restamping the
                    // same observations at a later WAL cut would invalidate
                    // useful generator rows without changing that evidence.
                    || (!first_release_pending && review_at_ns.is_some_and(|next| next > m.review_at_ns)
                        && replay_state.is_some_and(|state|
                            m.review_at_ns.saturating_sub(state.clock_ns) <= renewal_lead_ns
                                || state.control.as_ref().is_some_and(|control| control.renewal_due(state.clock_ns, renewal_lead_ns))))
                    || (!first_release_pending && m.market.qualification.is_some() != candidate.prospective.is_some())
                    || current.position.as_ref().is_some_and(|(sequence, _, state)| {
                        if let Some(installed) = &state.model {
                            state.model_unavailable.is_none()
                                && m.market.shares_memory_basis(&installed.market)
                                && state.model_since_ns.is_some_and(|formed_ns| {
                                    m.market.prehistory_cut.as_ref().is_none_or(|bound| {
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
                    review_at_ns.ok_or("public estimator lacks current scored coverage")?;
                    let (seq, hash, state) = current.position.as_ref()
                        .ok_or("market candidate lacks a verified Core cut")?;
                    let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                    let exposure_through = through.clone();
                    let mut market = market_law(candidate, candidate.imbalance_levels,
                        current.statistics.condition_exposure_for(
                            candidate, state.model.as_deref().map(|model| &model.market), exposure_through,
                        ));
                    market.conditional_exposure.fit_partition(&market.parameters)?;
                    let residual_from_ns = if let Some(installed) = &state.model {
                        if market.shares_memory_basis(&installed.market) {
                            let formed_ns = state.model_since_ns
                                .filter(|_| state.model_unavailable.is_none() && state.model_fault.is_none())
                                .ok_or("compatible market memory has no covered formation cut")?;
                            market.prehistory_cut = installed.market.prehistory_cut
                                .as_ref().filter(|bound| {
                                    (bound.formed_from_ns..=bound.formed_through_ns).contains(&formed_ns)
                                }).cloned();
                            market.prehistory_cut.is_none().then_some(formed_ns)
                        } else {
                            // This publication requests retirement. Its installation cut is still in the future.
                            None
                        }
                    } else {
                        initialize_market(&mut market, state, &through)?;
                        None
                    };
                    if let Some(formed_ns) = residual_from_ns {
                        market.prehistory_cut = Some(prehistory_cut(
                            &market,
                            &through,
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
        let refreshed_public_fit = revised_market.is_some();
        if candidate.is_none() && let Some((pending, _)) = &model
            && let Some((sequence, hash, state)) = current.position.as_ref()
            && state.model.is_none()
            && state.model_fault.is_none()
            && (pending.market.prehistory_cut.is_none() || pending_memory_cut.is_some()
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
        // The Trader's market memory was formed again (a recovery after a
        // model outage, a restart) on the held basis: the held model's
        // prehistory cut no longer covers that formation, so no decision can
        // read it (`MarketLaw::prehistory_cut_at`). Restate the held law with
        // the residual at that formation; this needs no new public fit.
        if revised_market.is_none()
            && let Some((held, _)) = &model
            && let Some((sequence, hash, state)) = current.position.as_ref()
            && let Some(installed) = state.model.as_deref()
            && state.model_unavailable.is_none() && state.model_fault.is_none()
            && held.market.shares_memory_basis(&installed.market)
            && let Some(formed_ns) = state.model_since_ns
            && held.market.prehistory_cut.as_ref().is_none_or(|bound|
                !(bound.formed_from_ns..=bound.formed_through_ns).contains(&formed_ns))
        {
            let through = Watermark { sequence: *sequence, chain_sha256: mm_core::journal::hex(hash) };
            let mut market = held.market.clone();
            match prehistory_cut(&market, &through, formed_ns) {
                Ok(cut) => {
                    market.prehistory_cut = Some(cut);
                    revised_market = Some(market);
                }
                Err(reason) => current.last_refusal = Some(format!("model: {reason}")),
            }
        }
        // A newly installed parameter set necessarily started without
        // stays. Promote its own first complete observations even when
        // the public fit has not changed, then refresh at renewal.
        if revised_market.is_none()
            && let Some((held, held_sha)) = &model
            && let Some(state) = replay_state
            && let Some(through) = exposure_through
        {
            let stats = &current.statistics.condition_exposure;
            let prior = &held.market.conditional_exposure;
            // A bounded window can rotate indefinitely without doubling
            // its duration. One full replacement supplies fresh evidence.
            let prior_inserted = self.cold_window
                .filter(|&(seq, n)| seq == prior.through.sequence && n <= stats.inserted)
                .map_or(stats.inserted, |(_, n)| n);
            self.cold_window = Some((prior.through.sequence, prior_inserted));
            let rotated = stats.inserted - prior_inserted >= stats.points.len() as u64;
            let due = state.control.as_ref().is_some_and(|control|
                control.renewal_due(state.clock_ns, renewal_lead_ns)
                    && control.model_sha256.as_str() == held_sha.as_str());
            if stats.complete && !stats.points.is_empty()
                && stats.parameters_sha256.as_ref() == Some(&held.market.parameters_sha256)
                && (prior.points.is_empty() || !prior.complete || due
                    || (state.applicable_installed_control(state.clock_ns).is_err() && (rotated || stats.covered_seconds >= 2.0 * prior.covered_seconds)))
                && through.sequence > prior.through.sequence
            {
                let mut market = held.market.clone();
                market.conditional_exposure = stats.publication(&market.parameters_sha256, through);
                market.conditional_exposure.fit_partition(&market.parameters)?;
                revised_market = Some(market);
            }
        }
        let previous_model = model.as_ref().map(|(model, _)| model);
        let market = revised_market.as_ref().or_else(|| previous_model.map(|model| &model.market));
        // The installed execution law this pass keeps, and what the
        // statistics lack of it.
        // The public FIFO service layer this pass publishes: the one last
        // published while the accumulated evidence does not refute it
        // (`PublicServiceLaw::refuted_by`), else the accumulated one. It
        // is the layer the rebuild decision below compares with (the last
        // published model, installed or not), so a closed block alone
        // rebuilds nothing, also while a publication awaits installation.
        let installed_law = market.zip(current.position.as_ref())
            .and_then(|(market, (_, _, state))| installed_law_in_force(state, market));
        let base_public = public_base(previous_model.map(|model| &model.execution), installed_law);
        let public_service = public_layer(base_public, public_service)?;
        let withheld = market.zip(current.position.as_ref()).and_then(|(market, (_, _, state))| {
            let installed = installed_law_in_force(state, market)?;
            Some((installed.clone(), current.execution.missing_from(installed, true)?))
        });
        if let Some(market) = market
            && let Some(review_at_ns) = if refreshed_public_fit {
                review_at_ns
            } else {
                previous_model.map(|model| model.review_at_ns)
            }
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
                        solve_started,
                        // The command phases are refreshed for the next
                        // release: they may take what is left before the
                        // release in force must be handed over. Without one,
                        // one measured renewal lead (solve + delivery); before
                        // any solve is measured, the memory rule alone. The
                        // review time bounds nothing here.
                        mm_core::control::inventory::ResourceLimitedWork::budget(
                            state.clock_ns,
                            match state.applicable_installed_control(state.clock_ns).ok() {
                                Some(control) => control.valid_until_ns.saturating_sub(publication_reserve_ns),
                                None if renewal_lead_ns > 0 => state.clock_ns.saturating_add(renewal_lead_ns),
                                // No time rule: a span no clock reaches and an
                                // Instant can still add (u64::MAX would overflow
                                // `ResourceLimitedWork::new`'s deadline).
                                None => state.clock_ns.saturating_add(u64::MAX >> 2),
                            },
                        ),
                    )?.with_scratch_release(super::resource_pressure::release_solver_scratch);
                    // Clock formation has already returned its scratch. The
                    // posterior sweeps below admit their own Poisson buffers.
                    let unscored = super::resource_pressure::with_solver_memory(|| {
                        current.execution.select_command_phases(&mut law, installed_law, &mut work)
                    });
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
                    // host measures now: the probe's CPU time per entry
                    // at this cut, the memory headroom and the rest of an
                    // event's application within its time share.
                    let queue_filter_budget = queue_filter_budget_at(
                        state, previous_model.and_then(|previous| previous.queue_filter_budget),
                    );
                    let unchanged = revised_market.is_none() && match previous_model {
                        Some(previous) => {
                            let prior = &previous.execution;
                            // The budget is kept until the measurements since
                            // its publication refute it (`queue_filter_budget`):
                            // only a refuted or first budget rebuilds.
                            previous.queue_filter_budget == queue_filter_budget &&
                            previous.schema_version == mm_core::control::model::MODEL_SCHEMA_VERSION
                                && (execution.same_execution_parameters(prior)
                                    || (execution.same_command_parameters(prior)
                                    && execution.queue_removal.is_some() == prior.queue_removal.is_some()
                                    && execution.queue_removal.as_ref().map(|law| law.ahead_odds)
                                        == prior.queue_removal.as_ref().map(|law| law.ahead_odds)
                                    && !TouchEvidence::of(&prior.evidence).refuted_by(
                                        &TouchEvidence::of(&execution.evidence),
                                    )?))
                        }
                        None => false,
                    };
                    if unchanged {
                        execution_evaluated_cut = Some((*seq, *hash));
                    } else {
                        let mut rebuilt = Model::new(contract_sha256.clone(), market.clone(), execution, mm_core::control::model::MarketSupport::of_limits(&config.core.contract.limits)?, review_at_ns, through);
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
                if let (Some(publication), Some(snapshot)) = (previous, published_snapshot)
                    && state.check_control_publication_order(snapshot, state.clock_ns).is_ok()
                    && state.check_control_memory(&publication.model, snapshot, state.clock_ns).is_ok()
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
                let sha = control.model_sha256.as_str();
                (sha != candidate_sha.as_str()
                    && model.sha256().is_ok_and(|model_sha| model_sha == sha)
                    && model.market.shares_memory_basis(&candidate.market))
                    .then(|| (model, sha.to_owned(), control.renewal_due(state.clock_ns, renewal_lead_ns)
                        && model.market.parameters_sha256 != candidate.market.parameters_sha256))
            });
            // `encoded`: the candidate comes with its journal encoding; the
            // model in force is the one already published or installed.
            let (m, sha, released_with_control, encoded) = match &in_force {
                Some((model, sha, true)) => (*model, sha, false, None),
                Some(_) => (&**candidate, candidate_sha, true, Some(candidate)),
                None => (&**candidate, candidate_sha, false, Some(candidate)),
            };
            let mut snapshot = last_snapshot.cloned();
            let mut selected = false;
            let mut refused_expansion = false;
            // Boundary construction precedes policy publication and uses the
            // current authoritative account and market cut independently.
            // The continuation, its model and the release all stand at the
            // snapshot's cut: the event thread hands over confirmed cuts only.
            let solve_cut = current.position.clone();
            // The disposal depth law tracks the inventories this funded
            // continuation can hold (#407 K4/K6), not the model's support.
            // This solve runs on a copy: the host applies the requirement to
            // the observing statistics (`take_exit_depth_required`).
            let funded = solve_cut.as_ref().and_then(|(_, _, state)| state.funded_continuation_domain(state.clock_ns).ok());
            if let Some((lattice, _)) = funded.as_ref()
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
            // An intentional prefix requests background expansion before
            // expiry. It never shortens the installed table's validity.
            let expanding = last_snapshot.and_then(|s| s.continuation.released.as_ref())
                .is_some_and(|table| table.needs_expansion());
            let still_applicable = authorization.is_some()
                && last_snapshot.zip(solve_cut.as_ref()).is_some_and(|(reference, (_, _, state))| {
                    let now_ns = state.clock_ns;
                    // Reuse depends on the release's own applicability, not
                    // on whether the account evidence is current at this cut:
                    // a lapse between account reads would otherwise rebuild
                    // a release that still applies, and a rebuild could not
                    // value that cut either. Each decision rechecks the
                    // reconciled wealth before anything is sent.
                    reference.model_sha256.as_str() == sha.as_str()
                        && reference.authorization_sha256 == authorization_sha256
                        && reference.covers(now_ns)
                        && state.check_control_applicability(m, reference, now_ns).is_ok()
                        && state.check_continuation_obligations(&reference.continuation, now_ns).is_ok()
                        // Expansion requests a successor without retiring the applicable release.
                        && funded.as_ref().is_none_or(|(lattice, gross)| {
                            *gross <= reference.continuation.maximum_gross_lots
                                && reference.continuation.inventory_boundary.require_lattice_coverage(lattice).is_ok()
                        })
                });
            // Measured lead time schedules work. It never retires a table
            // whose own time, obligations and market facts still apply.
            let renewal_due = last_snapshot.zip(solve_cut.as_ref()).is_some_and(|(reference, (_, _, state))|
                reference.renewal_due(state.clock_ns, renewal_lead_ns));
            // The release in force, offered for reuse (§6.2): its table, the
            // solve this Learner kept for it, and the model it was solved for.
            let incumbent_model = last_snapshot.and_then(|control| match (previous, published_snapshot) {
                (Some(publication), Some(published)) if std::ptr::eq(published, control) => Some(&*publication.model),
                _ => current.position.as_ref().and_then(|(_, _, state)| state.model.as_deref()),
            }.filter(|model| model.sha256().is_ok_and(|model_sha| model_sha == control.model_sha256.as_str())));
            let incumbent = last_snapshot.zip(incumbent_model).and_then(|(control, model)| {
                let table = control.continuation.released.as_ref()?;
                let (key, solve) = self.release_solve.as_ref()?;
                (control.sha256().ok()? == *key).then_some(mm_core::engine::IncumbentRelease { model, solve, table })
            });
            // Applicability certifies the domain, not the presence of this
            // cut's staged physical rows. Price the new touch and bookings
            // even when the preceding search finished its entire domain.
            // After restart an absent solve cannot prove an unchanged root.
            let reprice_root = last_snapshot.is_some_and(|s| s.continuation.released.is_some())
                && solve_cut.as_ref().is_some_and(|(_, _, state)|
                    incumbent.as_ref().is_none_or(|old| !old.solve.matches_root(state)));
            let successor_due = expanding || renewal_due || reprice_root;
            let serving = still_applicable && !successor_due;
            if serving { current.last_refusal = None; }
            // A cold basis has no calibrated stays yet. Publish the model
            // immediately so Trader can collect them before solving a table.
            let exposure = &m.market.conditional_exposure;
            let needs_stays = !exposure.complete || exposure.points.is_empty();
            if !serving && needs_stays {
                current.last_refusal = Some("Unknown: awaiting covered market stays for installed parameters".into());
            }
            let continuation = authorization.zip(solve_cut.as_ref()).filter(|_| !serving && !needs_stays).map(|(_, (seq, hash, state))| super::resource_pressure::with_solver_memory(|| {
                let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                let funding_predictions = current.funding_forecast_calibration.predictions(state, &through);
                let elapsed_ns = || u64::try_from(solve_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let funding = state.funding_horizon_from_facts(m, &through, &funding_predictions);
                let cover = funding.as_ref().ok().and_then(|scope| scope.operating_end_ns.checked_sub(state.clock_ns));
                let official_mark = funding.as_ref().map_err(Clone::clone).and_then(|scope|
                    local_mark_risk(official_mark, state, m, &through, scope.operating_end_ns));
                let inputs = mm_core::control::snapshot::ContinuationInputs {
                    official_mark,
                    funding,
                    solver: mm_core::control::snapshot::ContinuationSolverSettings::for_review()?,
                    publication_reserve_ns,
                    memory_headroom: Some(super::resource_pressure::unreserved_memory_headroom),
                };
                let result = state.local_continuation_from_facts(
                    m, state.clock_ns, &through, inputs, solve_started, super::resource_pressure::check_solver_memory,
                    super::resource_pressure::release_solver_scratch, incumbent,
                );
                let result = result.map_err(|reason| match cover {
                    Some(span) => format!("{reason} [economic horizon {} ms, attempt {} ms]",
                        span / 1_000_000, elapsed_ns().saturating_add(publication_reserve_ns) / 1_000_000),
                    None => reason,
                });
                let (continuation, solve, refresh) = result?;

                Ok((Arc::new(continuation), solve, refresh))
            })).transpose();
            let (continuation, fresh_solve, refresh) = match continuation {
                Ok(Some((continuation, solve, refresh))) => {
                    release_attempt = solve.as_ref().map(|solve| {
                        let (missing, unbuilt) = solve.row_diagnostics();
                        ReleaseAttempt {
                            metrics: solve.metrics(),
                            first_missing_ordinary_row: missing.cloned(),
                            unbuilt_ordinary_rows: unbuilt,
                            selected: false,
                        }
                    });
                    (Ok(Some(continuation)), solve, refresh)
                }
                Ok(None) => (Ok(None), None, None),
                Err(reason) => (Err(reason), None, None),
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
                {
                    // A rolling release serves past its table's T (it is read
                    // at its table time); an absolute one ends there.
                    let evidence_until_ns = if continuation.rolling() {
                        continuation.valid_until_ns
                    } else {
                        continuation.valid_until_ns.min(continuation.operating_end_ns)
                    };
                    let incumbent_usable = still_applicable && last_snapshot.is_some_and(|previous| {
                        previous.model_sha256.as_str() == sha.as_str()
                            && previous.authorization_sha256 == authorization_sha256
                            && previous.continuation.matches_solve_inputs(continuation)
                            && previous.covers(now_ns)
                            && previous.valid_until_ns <= evidence_until_ns
                            && state.check_control_memory(m, previous, now_ns).is_ok()
                            && state.check_inventory_funding(previous, now_ns).is_ok()
                    });
                    // A new Value release of this model at this cut when the one in force no longer applies or its
                    // renewal is due (remaining cover within the installed lead,
                    // `ControlSnapshot::renewal_due`): one compatible
                    // Model+Value whole from the continuation
                    // `local_continuation_from_facts` just solved for `m`.
                    // A refused construction publishes nothing new: the
                    // incumbent stays only while it still applies (a
                    // partial, defaulted or no longer applicable table is
                    // never published).
                    // A speculative extension with only Keep cannot displace
                    // a still applicable release covering a full alternative.
                    // The predecessor's coverage count is meaningful only
                    // on its original root. It cannot veto a reprice.
                    let lost_support = incumbent_usable && !reprice_root
                        && incumbent.is_some_and(|old| old.solve.metrics().candidates_valued > 0)
                        && fresh_solve.as_ref().is_some_and(|s| s.metrics().candidates_valued == 0);
                    refused_expansion = lost_support && expanding;
                    let (next, refusal) = mm_core::control::snapshot::next_publication(
                        snapshot.take(), incumbent_usable, successor_due,
                        || if lost_support {
                            Err("Unknown: successor lost all valued alternatives".into())
                        } else if m.evidence_covered_by(&evidence_through) {
                            state.check_continuation_obligations(continuation, now_ns)
                                .map_err(|reason| format!("inventory lattice: {reason}"))?;
                            state.control_snapshot(m, Arc::clone(continuation), evidence_through.clone())
                        } else {
                            Err("Unknown: the local operating evidence cut does not cover the model evidence".into())
                        },
                    );
                    snapshot = next;
                    match refusal {
                        mm_core::control::snapshot::RefusalUpdate::Keep => {}
                        mm_core::control::snapshot::RefusalUpdate::Clear => {
                            current.last_refusal = None;
                            // Commit the solve cache only after encoding its snapshot.
                            selected = true;
                        }
                        mm_core::control::snapshot::RefusalUpdate::Set(reason) => current.last_refusal = Some(reason),
                    }
                    if !m.evidence_covered_by(&evidence_through) {
                        current.last_refusal = Some("Unknown: the local operating evidence cut does not cover the model evidence".into());
                    }
                }
            } else if !serving {
                if !still_applicable {
                    snapshot = None;
                }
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
                let encoding_started = std::time::Instant::now();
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
                    solve_ns: (selected && fresh_solve.is_some()).then(|| u64::try_from(encoding_started.saturating_duration_since(solve_started).as_nanos()).unwrap_or(u64::MAX)),
                    encoding_ns: u64::try_from(encoding_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    encoded_at: std::time::Instant::now(),
                };
                last_publication = Some(Arc::new(publication));
            }
            if refused_expansion
                && let Some((_, old)) = &mut self.release_solve
                && let Some(attempt) = &fresh_solve
            {
                old.resume_after_refusal(attempt);
            }
            if selected {
                self.release_solve = last_publication.as_ref().and_then(|p| p.snapshot_sha256.clone())
                    .zip(fresh_solve);
                if let Some(attempt) = &mut release_attempt {
                    attempt.selected = true;
                }
                self.release_refresh = refresh;
            }
        }
        // Disk I/O runs after the release is handed to the observer.
        let correction_budget_bytes = current.position.as_ref().map_or(0, |(_, _, state)| {
            state.calibration_index_budget_bytes() as usize
        });
        let published_solve = self.release_solve.as_ref().filter(|(key, _)|
            last_publication.as_ref().and_then(|p| p.snapshot_sha256.as_ref()) == Some(key));
        let rows = published_solve.map(|(_, solve)| solve.row_diagnostics());
        self.release_metrics = published_solve.map(|(_, solve)| solve.metrics());
        self.pending_status = encode_status(
            &Status {
                release_attempt,
                published_coverage: self.release_metrics,
                first_missing_ordinary_row: rows.and_then(|r| r.0),
                unbuilt_ordinary_rows: rows.map(|r| r.1),
                contract: &learner_identity,
                wal_sequence: current.position.as_ref().map(|p| p.0),
                execution_fills: current.execution.fills,
                pending_touch_shifts: current.statistics.pending_shifts.len(),
                pending_trade_times: current.statistics.trade_ms.len(),
                touch_budget_interruptions: current.statistics.touch_budget_interruptions,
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
                unresolved_attempts: current.position.as_ref().map_or(0, |(_, _, state)|
                    state.outstanding_attempts().count() as u64),
                interrupted_command_outcomes: current.execution.interrupted_command_outcomes,
                command_reconciliation: command_reconciliation.as_ref(),
                windows_completed: current.windows.completed_count,
                latest_completed_window: current.windows.latest_completed.as_ref(),
                exposure_comparison: &current.windows.comparison,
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
                published_model: last_publication.as_ref().map(|p| p.model_sha256.as_str()),
                published_snapshot: last_publication.as_ref().and_then(|p| p.snapshot_sha256.as_deref()),
                execution_law_withheld: withheld.as_ref().map(|(_, missing)| missing.as_str()),
                statistics_began_without_history: current.began_without_history.as_deref(),
                last_refusal: current.last_refusal.as_deref(),
            },
        ).map_err(|error| eprintln!("learner status encoding failed: {error}")).ok();
        }
        Ok(())
        })();
        self.model = model;
        self.pending_memory_cut = pending_memory_cut;
        self.execution_evaluated_cut = execution_evaluated_cut;
        self.last_publication = last_publication.clone();
        self.awaits = if self.model.is_none() && incumbent.is_none() {
            Some(Awaits::MarketLaw)
        } else if current.last_refusal.as_deref().is_some_and(|reason|
            reason.starts_with("Unknown: the release lacks covered market memory")) {
            Some(Awaits::MarketMemory)
        } else if self.model.as_ref().is_some_and(|(m, _)| !m.market.conditional_exposure.complete
            || m.market.conditional_exposure.points.is_empty()) {
            Some(Awaits::MarketStays)
        } else if current.last_refusal.as_deref().is_some_and(|reason|
            reason.starts_with("Unknown: conditional price response:")) {
            if current.last_refusal.as_deref().is_some_and(|reason| reason.contains("at most one effective event")
                || reason.contains("trades lack positive attributed price-change evidence")) {
                Some(Awaits::PriceResponseEvents)
            } else {
                Some(Awaits::PriceResponse)
            }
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
        // The committed book at the state's clock (the ticker `tick` sends)
        // on one live connection of one ingress epoch, the same quote each
        // time: a window values its quotes at the economic BBO of a current,
        // continuous stream, and without one its quote history is
        // incomplete and it closes at once.
        let Event::Ticker(ticker) = tick(clock_ns) else { unreachable!() };
        state.last_ticker = Some(ticker);
        let stream = mm_core::input::PublicStream::BookTicker;
        let observation = mm_core::input::PublicObservation {
            stream, epoch: 1, connection: Some(1), sampled_receive_ns: None, environment: None, historical: false,
            event_id: format!("book-{clock_ns}"), native_sequence: Some(clock_ns), native_parent: None,
            first_sequence: None, event_ms: Some(clock_ns / 1_000_000), transaction_ms: Some(clock_ns / 1_000_000),
            payload_sha256: "ab".repeat(32),
        };
        state.public_sources.insert(
            stream.source().to_string(),
            mm_core::input::PublicCursor { epoch: 1, last_receive_ns: clock_ns, last: Some(observation), ..Default::default() },
        );
        state
    }

    /// A step of the book stream, inside its health TTL (1 s on the rig).
    const STEP: u64 = 400_000_000;

    fn tick(receive_ns: u64) -> Event {
        Event::Ticker(mm_core::facts::Ticker { bid: 100, bid_quantity: 1, ask: 101, ask_quantity: 1, receive_ns })
    }

    #[test]
    fn candidate_stay_uses_features_known_before_the_endpoint() -> crate::engine_rig::RigResult {
        let (mut rig, model, _) = crate::engine_rig::quoting_rig("candidate-left-limit")?;
        rig.engine.apply(Event::CalibrationIndexBudget { bytes_per_index: State::MAX_CALIBRATION_INDEX_BYTES })?;
        let before = rig.engine.state();
        let market = before.market.as_deref().ok_or("missing starting market")?;
        let mut candidate = CandidateExposure {
            law: Some(model.market.clone()), memory: Some(market.memory.clone()),
            ..Default::default()
        };
        let mut after = before.clone();
        after.clock_ns += STEP;
        let changed = std::sync::Arc::make_mut(after.market.as_mut().ok_or("missing ending market")?);
        changed.features[0] += 1.0;
        candidate.record(before, &after, &tick(after.clock_ns));
        let stay = candidate.exposure.points.back().ok_or("missing candidate stay")?;
        assert_eq!(stay.features, market.features);
        assert_eq!(stay.seconds, STEP as f64 / 1e9);
        Ok(())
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
        let (opening, inside, install) = (state_at(SECOND, 1), state_at(SECOND + STEP, 1), state_at(SECOND + 2 * STEP, 2));
        windows.observe(&opening, &opening, &tick(SECOND), 1.0).unwrap();
        assert_eq!(windows.window_start_ns, Some(SECOND));
        windows.observe(&opening, &inside, &tick(SECOND + STEP), 1.0).unwrap();
        assert_eq!(windows.completed_count, 0, "the same release: the window stays open");
        windows.observe(&inside, &install, &tick(SECOND + 2 * STEP), 1.0).unwrap();
        assert_eq!(windows.completed_count, 1);
        let completed = windows.latest_completed.as_ref().unwrap();
        assert_eq!((completed.start_ns, completed.end_ns, completed.fills), (SECOND, SECOND + 2 * STEP, 0));
        assert_eq!((completed.maker_rate, completed.request_rate), (0.0, 0.0));
        assert_eq!(completed.capital_mean, Some(Interval::point(0.0)));
        assert_eq!(completed.profit_rate_x, Some(Interval::point(0.0)));
        // The next window opens at the boundary under the new release.
        assert_eq!(windows.window_start_ns, Some(SECOND + 2 * STEP));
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
        use crate::engine_rig::{MARKET_MS, SYMBOL, decide_and_attempt, active_quoting_rig};
        use mm_core::control::reward::{EconomicPrice, economic_quote_change};
        let (mut rig, _, now) = active_quoting_rig("window-jump")?;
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
        // Reserve the one observed jump explicitly. The offline rig
        // has no Linux pressure sampler to authorize dynamic growth.
        windows.exposure.as_mut().ok_or("no exposure")?.quotes.try_reserve_exact(1)?;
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
        let mut law = mm_core::control::model::Model::test_minimal("0".repeat(64), "TEST", 1, 10_000_000_000, through)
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
            let published = public_layer(Some(&installed), layer(served, ordinary, blocks)).unwrap();
            assert!(in_force.same_command_parameters(&law_with(published)));
        }
        let refuting = layer(20.0, 20.0, 20.0);
        let published = public_layer(Some(&installed), refuting.clone()).unwrap();
        assert_eq!(published, refuting);
        assert!(!in_force.same_command_parameters(&law_with(published)));
        // Nothing installed: the accumulated layer is published.
        assert_eq!(public_layer(None, installed.clone()).unwrap(), installed);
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
        assert!(l0.service.public.as_ref().unwrap().refuted_by(&later).unwrap());
        let kept = public_layer(base, later).unwrap();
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
        use crate::engine_rig::{MARKET_MS, SYMBOL, decide_and_attempt, active_quoting_rig};
        let (mut rig, _, now) = active_quoting_rig("in-flight-level")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(_, _, _, price, lots) = posts.iter().find(|post| post.2 == "BUY").ok_or("no buy Post")?;
        // External depth at the order price vanishes while the Post
        // is pending. Its reappearance is an ambiguous best-price move.
        rig.stream("testusdc@depth@0ms", serde_json::json!({
            "e":"depthUpdate","E":MARKET_MS+59,"T":MARKET_MS+59,"s":SYMBOL,
            "U":102,"u":102,"pu":101,"b":[[price.to_string(),"0"]],"a":[]
        }), now + 500_000)?;
        let before = rig.engine.state().clone();
        assert!(before.own_display_ambiguous(1, price)?, "a Post in flight may or may not show");
        let ms = MARKET_MS + 60;
        rig.stream("testusdc@depth@0ms", serde_json::json!({
            "e": "depthUpdate", "E": ms, "T": ms, "s": SYMBOL, "U": 103, "u": 103, "pu": 102,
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
                minimum_mark_ticks: 1, maximum_mark_ticks: 10,
            },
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
