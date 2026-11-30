//! Causal Maker labels from committed own orders, public arrivals and ledger identities.
use super::{Event, INVERSE_COVERAGE_MISSES, State, Watermark};
use mm_core::{
    control::{
        fill::{ConditionalFillForecast, FillCell, FillCellKey, FillContext, FillOutcome, OrderForecast, NATIVE_TRADE_EVIDENCE_VERSION, SATURATED_LOG_MULTIPLIER, calibrate_hazard_tail},
        interval::Interval,
        kernel::ARRIVAL_BOUNDARIES_NS,
        model::MarketSupport,
    },
    facts::PublicTrade,
    input::{Fact, PublicStream},
    joint::control::{Action, OrderKey},
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

const MAX_DIAGNOSTIC_EXPOSURES: usize = 4_096;
const MAX_CALIBRATION_TRACKS_PER_LAW: usize = 4_096;
const MAX_JOINT_SERVICE_FEATURES: usize = 4_096;

// Integer counts remain exact even after they exceed the binary64 mantissa.
fn count_interval(count: u64) -> Interval {
    let rounded = count as f64;
    let integer = rounded as u128;
    Interval {
        lower: if integer > u128::from(count) { rounded.next_down() } else { rounded },
        upper: if integer < u128::from(count) { rounded.next_up() } else { rounded },
    }
}

fn count_probability(exact: u64, possible: u64, samples: u64, radius: f64) -> mm_core::Result<Interval> {
    if exact > possible || possible > samples || samples == 0 {
        return Err("invalid conditional evidence counts".into());
    }
    Interval::new(count_interval(exact).lower, count_interval(possible).upper)?
        .div_positive(count_interval(samples))?
        .add(Interval::new(-radius, radius)?)?
        .probability()
}

fn confidence_radius(samples: u64, prefix: Option<u64>, estimates: f64) -> mm_core::Result<f64> {
    let inverse_weight = |count| {
        let count = count_interval(count);
        count.mul(count.add(Interval::point(1.0))?)
    };
    let family = Interval::point(estimates).scale(4.0 * INVERSE_COVERAGE_MISSES)?;
    let mut budget = family.mul(inverse_weight(samples)?)?;
    if let Some(count) = prefix {
        budget = budget.mul(inverse_weight(count)?)?;
    }
    Ok(budget.ln()?.div_positive(count_interval(samples).scale(2.0)?)?.sqrt()?.upper)
}

// Keep JSON object keys at the persistence boundary. Online observations
// compare the structured service key directly, without allocating a string.
mod calibration_tracks {
    use super::{BTreeMap, CalibrationTrack, FillCellKey};
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap};

    pub(super) fn serialize<S: Serializer>(
        tracks: &BTreeMap<String, BTreeMap<FillCellKey, CalibrationTrack>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        struct Tracks<'a>(&'a BTreeMap<FillCellKey, CalibrationTrack>);

        impl Serialize for Tracks<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(self.0.len()))?;
                for (key, track) in self.0 {
                    let key = serde_json::to_string(key).map_err(serde::ser::Error::custom)?;
                    map.serialize_entry(&key, track)?;
                }
                map.end()
            }
        }

        let mut map = serializer.serialize_map(Some(tracks.len()))?;
        for (law, cells) in tracks {
            map.serialize_entry(law, &Tracks(cells))?;
        }
        map.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, BTreeMap<FillCellKey, CalibrationTrack>>, D::Error> {
        let persisted = BTreeMap::<String, BTreeMap<String, CalibrationTrack>>::deserialize(deserializer)?;
        let mut tracks = BTreeMap::new();
        for (law, cells) in persisted {
            let mut structured = BTreeMap::new();
            for (key, track) in cells {
                let key = serde_json::from_str(&key).map_err(serde::de::Error::custom)?;
                if structured.insert(key, track).is_some() {
                    return Err(serde::de::Error::custom("duplicate structured fill calibration key"));
                }
            }
            tracks.insert(law, structured);
        }
        Ok(tracks)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Origin {
    forecast: OrderForecast,
    started_ns: u64,
    review_ns: u64,
    mark_ticks: i64,
    origin_filled_atoms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    early_private_trade: Option<(u64, u64)>,
    regime: u64,
    mark_max_age_ns: u64,
    market_parameters_sha256: String,
    model_sha256: String,
    decision_sha256: String,
    inventory_lots: i64,
    mark_support: Interval,
    through: Watermark,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingLabel {
    origin: Origin,
    key: FillCellKey,
    conditional_index: usize,
    trade: PublicTrade,
    mark_move_ticks: Option<i64>,
    price_match: bool,
    timing_known: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_transaction_ms: Option<u64>,
    terminal_at_arrival: bool,
}

impl PendingLabel {
    fn prediction(&self) -> Option<&ConditionalFillForecast> {
        self.origin.forecast.conditional.get(self.conditional_index)
            .filter(|row| row.key == self.key)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
    filled_lots: i64,
    mark_move_ticks: Option<f64>,
    fee_money_atoms: Option<i128>,
    fee_residual_atoms: Option<i128>,
    inventory_delta_lots: i64,
    net_edge_money_atoms: Option<i128>,
}

#[derive(Clone, Copy, Ord, PartialOrd, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExposureEnd {
    PublicArrival,
    Review,
    TouchChange,
    InterveningDecisionCut,
    OfficialMarkChange,
    CommandOrGenerationChange,
    OverlappingOrders,
    UnsupportedArrival,
    CoverageGap,
    ClockDiscontinuity,
    LabelExpired,
    // Historical crossing of the former pending-label capacity.
    Capacity,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Exposure {
    origin: Origin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_trade_evidence_version: Option<u32>,
    ended_ns: u64,
    exposure_ns: u64,
    reason: ExposureEnd,
    pending: Option<Pending>,
    observed_filled_atoms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arrival_mark_move_ticks: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conditional_index: Option<usize>,
    public_trade: Option<PublicTrade>,
    outcome: Option<Outcome>,
    through: Watermark,
}

#[derive(Default, Serialize)]
pub(super) struct KeptQueueObservations {
    exposures: usize,
    labelled_arrivals: usize,
    positive_fills: usize,
    filled_lots: i128,
    mark_labelled_filled_lots: i128,
    signed_lot_mark_ticks: f64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ForecastErrors {
    samples: u64,
    joint_samples: u64,
    fill_brier: f64,
    lots_squared_error: f64,
    lots_squared_moment_squared_error: f64,
    joint_squared_error: f64,
    fill_interval_misses: u64,
    lots_interval_misses: u64,
    lots_squared_moment_interval_misses: u64,
    joint_interval_misses: u64,
}

impl ForecastErrors {
    fn observe(&mut self, label: &PendingLabel, outcome: &Outcome) {
        let Some(prediction) = label.prediction() else {
            return;
        };
        self.score(prediction.moments, outcome);
    }

    fn score(&mut self, predicted: mm_core::control::fill::FillMoments, outcome: &Outcome) {
        let filled = f64::from(u8::from(outcome.filled_lots > 0));
        let lots = outcome.filled_lots as f64;
        self.samples += 1;
        self.fill_brier += (filled - predicted.probability.midpoint()).powi(2);
        self.lots_squared_error += (lots - predicted.lots.midpoint()).powi(2);
        self.lots_squared_moment_squared_error += (lots * lots - predicted.lots_squared.midpoint()).powi(2);
        self.fill_interval_misses += u64::from(!predicted.probability.contains(filled));
        self.lots_interval_misses += u64::from(!predicted.lots.contains(lots));
        self.lots_squared_moment_interval_misses += u64::from(!predicted.lots_squared.contains(lots * lots));
        if let Some(mark) = outcome.mark_move_ticks.or((lots == 0.0).then_some(0.0))
            && let Some(joint) = predicted.lot_mark_ticks
        {
            self.joint_samples += 1;
            self.joint_squared_error += (lots * mark - joint.midpoint()).powi(2);
            self.joint_interval_misses += u64::from(!joint.contains(lots * mark));
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FillLearning {
    watching: BTreeMap<u64, Origin>,
    awaiting: BTreeMap<u64, PendingLabel>,
    regime: u64,
    coverage_gap: bool,
    #[serde(with = "calibration_tracks")]
    tracks: BTreeMap<String, BTreeMap<FillCellKey, CalibrationTrack>>,
    #[serde(with = "calibration_tracks")]
    service_tracks: BTreeMap<String, BTreeMap<FillCellKey, CalibrationTrack>>,
    exposures: VecDeque<Exposure>,
    pub(super) forecast_errors: ForecastErrors,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) native_fill_forecast_errors: Option<ForecastErrors>,
    pub(super) interrupted_exposures: u64,
    pub(super) settled_labels: u64,
    pub(super) censored_labels: u64,
    pub(super) diagnostic_exposures_evicted: u64,
    pub(super) labels_untracked_at_capacity: u64,
}

/// Retained origins in (start, end], with labels available at the report watermark.
#[derive(Default, Serialize)]
pub(super) struct ArrivalCoverage {
    stops: BTreeMap<ExposureEnd, u64>,
    pending_origins: usize,
    singleton_prints: u64,
    multi_native_prints: u64,
    unknown_print_ids: u64,
    zero_mark: u64,
    nonzero_mark: u64,
    missing_arrival_mark: u64,
    censored_arrivals: u64,
    exact_quantity: u64,
    no_fill: u64,
    partial_fill: u64,
    positive_fill_missing_fee: u64,
    sum_f_lots: i128,
    sum_f_squared_lots: Option<i128>,
    forecast_errors: ForecastErrors,
    labelled_joint_count: u64,
    sum_f_arrival_mark_ticks: f64,
}

impl FillLearning {
    pub(super) fn arrival_coverage(&self, start: u64, end: u64) -> ArrivalCoverage {
        let in_window = |origin: &Origin| start < origin.started_ns && origin.started_ns <= end;
        let mut counts = ArrivalCoverage {
            pending_origins: self.watching.values().chain(self.awaiting.values().map(|l| &l.origin))
                .filter(|o| in_window(o)).count(),
            sum_f_squared_lots: Some(0),
            ..Default::default()
        };
        for exposure in self.exposures.iter().filter(|e| in_window(&e.origin)
            && e.native_trade_evidence_version == Some(NATIVE_TRADE_EVIDENCE_VERSION)) {
            *counts.stops.entry(exposure.reason).or_default() += 1;
            let Some(print) = &exposure.public_trade else { continue };
            match print.trade_ids {
                Some((a,b)) if a > 0 && a == b => counts.singleton_prints += 1,
                Some((a,b)) if a > 0 && a < b => counts.multi_native_prints += 1,
                _ => counts.unknown_print_ids += 1,
            }
            let mark = exposure.arrival_mark_move_ticks.map(|m| m as f64)
                .or_else(|| exposure.outcome.as_ref()?.mark_move_ticks);
            match mark {
                Some(0.0) => counts.zero_mark += 1,
                Some(_) => counts.nonzero_mark += 1,
                None => counts.missing_arrival_mark += 1,
            }
            let Some(outcome) = &exposure.outcome else { counts.censored_arrivals += 1; continue };
            if let Some(prediction) = exposure.conditional_index.and_then(|i| exposure.origin.forecast.conditional.get(i)) {
                counts.forecast_errors.score(prediction.moments, outcome);
            }
            let f = i128::from(outcome.filled_lots);
            counts.exact_quantity += 1;
            counts.no_fill += u64::from(f == 0);
            counts.partial_fill += u64::from(f > 0 && outcome.filled_lots < exposure.origin.forecast.context.quote.remaining_lots);
            counts.positive_fill_missing_fee += u64::from(f > 0 && outcome.fee_money_atoms.is_none());
            counts.sum_f_lots += f;
            counts.sum_f_squared_lots = counts.sum_f_squared_lots.and_then(|sum| sum.checked_add(f * f));
            if let Some(z) = mark {
                counts.labelled_joint_count += 1;
                counts.sum_f_arrival_mark_ticks += f as f64 * z;
            }
        }
        counts
    }

    pub(super) fn pending(&self) -> usize {
        self.watching.len() + self.awaiting.len()
    }

    /// Retained exposures by side, then zero versus positive queue-ahead upper bound.
    pub(super) fn kept_queue_observations(&self) -> [[KeptQueueObservations; 2]; 2] {
        let mut groups: [[KeptQueueObservations; 2]; 2] = Default::default();
        for exposure in &self.exposures {
            if exposure.native_trade_evidence_version != Some(NATIVE_TRADE_EVIDENCE_VERSION) {
                continue;
            }
            let context = exposure.origin.forecast.context;
            let side = match context.quote.side {
                1 => 0,
                -1 => 1,
                _ => continue,
            };
            let observations = &mut groups[side][usize::from(context.ahead_microlots > 0)];
            observations.exposures += 1;
            let Some(outcome) = &exposure.outcome else { continue };
            observations.labelled_arrivals += 1;
            if outcome.filled_lots <= 0 {
                continue;
            }
            observations.positive_fills += 1;
            observations.filled_lots += i128::from(outcome.filled_lots);
            if let Some(mark) = outcome.mark_move_ticks {
                observations.mark_labelled_filled_lots += i128::from(outcome.filled_lots);
                observations.signed_lot_mark_ticks += f64::from(context.quote.side)
                    * outcome.filled_lots as f64 * mark;
            }
        }
        groups
    }

    fn archive(&mut self, exposure: Exposure) {
        if self.exposures.len() >= MAX_DIAGNOSTIC_EXPOSURES {
            self.exposures.pop_front();
            self.diagnostic_exposures_evicted = self.diagnostic_exposures_evicted.saturating_add(1);
        }
        self.exposures.push_back(exposure);
    }

    fn end_exposure(&mut self, id: u64, origin: Origin, state: &State, reason: ExposureEnd, through: &Watermark) {
        self.interrupted_exposures = self.interrupted_exposures.saturating_add(1);
        let order = state.orders.get(&id).filter(|order| order.generation == origin.forecast.order.generation);
        let ended_ns = state.clock_ns.min(origin.review_ns);
        self.archive(Exposure {
            native_trade_evidence_version: Some(NATIVE_TRADE_EVIDENCE_VERSION),
            exposure_ns: ended_ns.saturating_sub(origin.started_ns),
            ended_ns,
            pending: order.map(|order| order.order.pending),
            observed_filled_atoms: order.and_then(|order| order.order.filled.checked_sub(origin.origin_filled_atoms)),
            origin,
            reason,
            arrival_mark_move_ticks: None,
            conditional_index: None,
            public_trade: None,
            outcome: None,
            through: through.clone(),
        });
    }

    fn retain(&mut self, label: PendingLabel, outcome: Option<Outcome>, state: &State, through: &Watermark, reason: ExposureEnd, age_ns: u64, minimum_fills: u64) {
        if let Some(outcome) = &outcome {
            self.settled_labels = self.settled_labels.saturating_add(1);
            self.native_fill_forecast_errors.get_or_insert_with(ForecastErrors::default)
                .observe(&label, outcome);
        } else {
            self.censored_labels = self.censored_labels.saturating_add(1);
        }
        let law = &label.origin.market_parameters_sha256;
        if !self.tracks.contains_key(law) && self.tracks.len() >= 4 {
            self.tracks.retain(|_, tracks| tracks.values().any(|track| !track.expired(state.clock_ns, age_ns)));
        }
        let mut tracked = false;
        // Local qualification shares quantity support while retaining every
        // price, queue and market condition needed by conditional Mark means.
        let mut shared_key = label.key;
        shared_key.context.quote.remaining_lots = 1;
        if self.tracks.contains_key(law) || self.tracks.len() < 4 {
            let tracks = self.tracks.entry(law.clone()).or_default();
            if !tracks.contains_key(&shared_key) && tracks.len() >= MAX_CALIBRATION_TRACKS_PER_LAW {
                tracks.retain(|_, track| !track.expired(state.clock_ns, age_ns));
            }
            if tracks.contains_key(&shared_key) || tracks.len() < MAX_CALIBRATION_TRACKS_PER_LAW {
                let track = tracks.entry(shared_key).or_insert_with(|| CalibrationTrack::new(&label, false));
                if track.native_trade_evidence_version != Some(NATIVE_TRADE_EVIDENCE_VERSION) {
                    *track = CalibrationTrack::new(&label, false);
                }
                track.observe(&label, outcome.as_ref(), through, state.clock_ns, age_ns, minimum_fills);
                tracked = true;
            }
        }
        if !self.service_tracks.contains_key(law) && self.service_tracks.len() >= 4 {
            self.service_tracks.retain(|_, tracks| tracks.values()
                .any(|track| !track.expired(state.clock_ns, age_ns)));
        }
        if self.service_tracks.contains_key(law) || self.service_tracks.len() < 4 {
            let tracks = self.service_tracks.entry(law.clone()).or_default();
            // The canonical service key has a finite number of arrival/side/
            // reference families and is independent of exact quote geometry.
            let track = tracks.entry(label.key.service_key())
                .or_insert_with(|| CalibrationTrack::new(&label, true));
            if track.native_trade_evidence_version != Some(NATIVE_TRADE_EVIDENCE_VERSION) {
                *track = CalibrationTrack::new(&label, true);
            }
            track.observe(&label, outcome.as_ref(), through, state.clock_ns, age_ns, minimum_fills);
            tracked = true;
        }
        if !tracked {
            self.labels_untracked_at_capacity = self.labels_untracked_at_capacity.saturating_add(1);
        }
        let order = state.orders.get(&label.origin.forecast.order.id)
            .filter(|order| order.generation == label.origin.forecast.order.generation);
        self.archive(Exposure {
            native_trade_evidence_version: Some(NATIVE_TRADE_EVIDENCE_VERSION),
            exposure_ns: label.trade.receive_ns.saturating_sub(label.origin.started_ns),
            ended_ns: label.trade.receive_ns,
            pending: order.map(|order| order.order.pending),
            observed_filled_atoms: order.and_then(|order| order.order.filled.checked_sub(label.origin.origin_filled_atoms)),
            origin: label.origin,
            reason,
            arrival_mark_move_ticks: label.mark_move_ticks,
            conditional_index: Some(label.conditional_index),
            public_trade: Some(label.trade),
            outcome,
            through: through.clone(),
        });
    }

    pub(super) fn observe(
        &mut self,
        sequence: u64,
        hash: [u8; 32],
        before: &State,
        event: &Event,
        after: &State,
        environment: crate::Environment,
    ) {
        let watermark = || Watermark {
            sequence,
            chain_sha256: mm_core::journal::hex(&hash),
        };
        let window = after
            .config
            .mandate
            .identification
            .as_ref()
            .map(|scope| (scope.evidence_window_ns, scope.minimum_fills))
            .or_else(|| {
                after
                    .config
                    .mandate
                    .operating
                    .as_ref()
                    .map(|scope| ((scope.evidence_window_seconds * 1e9) as u64, scope.minimum_window_fills))
            });
        let Some((age_ns, minimum_fills)) = window else { return };
        let discontinuity = matches!(event, Event::Restart | Event::ClockDiscontinuity { .. });
        let coverage_gap = [
            PublicStream::AggregateTrade,
            PublicStream::BookTicker,
            PublicStream::Mark,
        ]
        .into_iter()
        .any(|stream| {
            after
                .public_sources
                .get(stream.source())
                .is_none_or(|cursor| cursor.identified_gap())
        });
        if discontinuity || coverage_gap {
            let reason = if discontinuity { ExposureEnd::ClockDiscontinuity } else { ExposureEnd::CoverageGap };
            for (_, label) in std::mem::take(&mut self.awaiting) {
                self.retain(label, None, after, &watermark(), reason, age_ns, minimum_fills);
            }
            for (id, origin) in std::mem::take(&mut self.watching) {
                self.end_exposure(id, origin, after, reason, &watermark());
            }
            if discontinuity || !self.coverage_gap {
                self.regime = self.regime.saturating_add(1);
            }
        }
        self.coverage_gap = coverage_gap;

        let units = after.config.contract.units();
        if !self.awaiting.is_empty() {
            let ledger_changed = before.ledger != after.ledger;
            let mature: Vec<_> = self
                .awaiting
                .iter()
                .filter_map(|(&id, label)| {
                    if after.clock_ns.saturating_sub(label.origin.started_ns) >= age_ns {
                        return Some((id, None, ExposureEnd::LabelExpired));
                    }
                    let order_changed = before.orders.get(&id) != after.orders.get(&id);
                    if order_changed || ledger_changed {
                        return settle(after, &label.origin.forecast.order, label, units.lot)
                            .map(|outcome| (id, outcome, ExposureEnd::PublicArrival));
                    }
                    None
                })
                .collect();
            for (order, outcome, reason) in mature {
                if let Some(label) = self.awaiting.remove(&order) {
                    self.retain(label, outcome, after, &watermark(), reason, age_ns, minimum_fills);
                }
            }
        }

        if !self.watching.is_empty() {
            let trade = after
                .last_public_trade
                .as_ref()
                .filter(|trade| before.last_public_trade.as_ref() != Some(*trade));
            let touch_changed = before
                .last_ticker
                .as_ref()
                .zip(after.last_ticker.as_ref())
                .is_some_and(|(old, new)| (old.bid, old.ask) != (new.bid, new.ask));
            let transaction = trade.and_then(|trade| transaction_lower(before, event, trade, environment));
            let mark_cut = |state: &State| state.official_mark.as_ref().map(|m| (m.price_atoms, m.receive_ns));
            let official_mark_changed = mark_cut(before) != mark_cut(after);
            let intervening_cut = super::reference_inputs_except_trade_changed(before, after)
                || before.execution.orders != after.execution.orders;
            let mark = after.official_mark.as_ref();
            let mut arrivals = Vec::new();
            let mut interrupted = Vec::new();
            self.watching.retain(|&id, origin| {
                let key = origin.forecast.order.clone();
                let now = trade.map_or(after.clock_ns, |trade| trade.receive_ns);
                let old = before.orders.get(&id);
                let new = after.orders.get(&id);
                let matches_generation = |managed: &mm_core::engine::ManagedOrder| {
                    managed.generation == key.generation && managed.order.pending == Pending::None
                };
                let overlapping_order = before.execution.orders.values().any(|other| {
                    other.order_id != id && other.side == origin.forecast.context.quote.side
                });
                // The private report can precede its public print. The fill
                // itself invalidates account health, so preserve the frozen
                // exposure only for a private frame containing this one fill.
                if trade.is_none() && now < origin.review_ns && !overlapping_order
                    && old.is_some_and(matches_generation) && new.is_some_and(matches_generation)
                    && before.halted == after.halted
                    && let Some(early) = isolated_private_trade(event, &key, origin, before, after)
                {
                    origin.early_private_trade = Some(early);
                    return true;
                }
                if now >= origin.review_ns
                    || touch_changed
                    || overlapping_order
                    || !old.is_some_and(matches_generation)
                    || intervening_cut
                {
                    let reason = if now >= origin.review_ns { ExposureEnd::Review }
                        else if touch_changed { ExposureEnd::TouchChange }
                        else if overlapping_order { ExposureEnd::OverlappingOrders }
                        else if official_mark_changed { ExposureEnd::OfficialMarkChange }
                        else if intervening_cut { ExposureEnd::InterveningDecisionCut }
                        else { ExposureEnd::CommandOrGenerationChange };
                    interrupted.push((id, origin.clone(), reason));
                    return false;
                }
                if let Some(trade) = trade {
                    let Some(delay) = trade.receive_ns.checked_sub(origin.started_ns) else {
                        return true;
                    };
                    if trade.side != -origin.forecast.context.quote.side
                        || trade.quantity % units.lot != 0
                        || origin.early_private_trade.is_some_and(|(native, execution_ms)| {
                            trade.trade_ids != Some((native, native))
                                || transaction.is_none_or(|(_, public_ms)| execution_ms != public_ms)
                        })
                    {
                        interrupted.push((id, origin.clone(), ExposureEnd::UnsupportedArrival));
                        return false;
                    }
                    let arrival_band = ARRIVAL_BOUNDARIES_NS.partition_point(|&edge| edge <= delay);
                    let trade_lots = trade.quantity / units.lot;
                    let Some((conditional_index, cell)) = origin.forecast.conditional.iter().enumerate().find(|(_, row)| {
                        row.key.arrival_band == arrival_band
                            && delay < row.key.end_ns
                            && row.trade_lot_support.is_some_and(|(lower, upper)| {
                                lower <= trade_lots && upper.is_none_or(|upper| trade_lots <= upper)
                            })
                    }) else {
                        interrupted.push((id, origin.clone(), ExposureEnd::UnsupportedArrival));
                        return false;
                    };
                    let timing_known = transaction.is_some_and(|(start, _)| origin.started_ns <= start);
                    let mark_move_ticks = mark
                        .filter(|mark| {
                            mark.receive_ns <= trade.receive_ns
                                && trade.receive_ns - mark.receive_ns <= origin.mark_max_age_ns
                        })
                        .filter(|_| timing_known)
                        .map(|mark| mark.price_atoms / units.tick - origin.mark_ticks);
                    let price_match =
                        origin.forecast.price_ticks.checked_mul(units.tick) == Some(trade.price);
                    arrivals.push((
                        key,
                        PendingLabel {
                            origin: origin.clone(),
                            key: cell.key,
                            conditional_index,
                            trade: trade.clone(),
                            mark_move_ticks,
                            price_match,
                            timing_known,
                            public_transaction_ms: transaction.map(|(_, time)| time),
                            terminal_at_arrival: old.is_some_and(|order| order.order.terminal),
                        },
                    ));
                    return false;
                }
                let exposed = new.is_some_and(|order| {
                    matches_generation(order) && (!order.order.terminal || origin.early_private_trade.is_some())
                });
                if !exposed {
                    interrupted.push((id, origin.clone(), ExposureEnd::CommandOrGenerationChange));
                }
                exposed
            });
            for (id, origin, reason) in interrupted {
                self.end_exposure(id, origin, after, reason, &watermark());
            }
            for (order, label) in arrivals {
                if let Some(outcome) = settle(after, &order, &label, units.lot) {
                    self.retain(label, outcome, after, &watermark(), ExposureEnd::PublicArrival, age_ns, minimum_fills);
                } else {
                    self.awaiting.insert(order.id, label);
                }
            }
        }

        let Event::Decision { record, now_ns } = event else {
            return;
        };
        if discontinuity
            || coverage_gap
            || before.last_public_trade.is_none()
            || before.last_ticker.is_none()
        {
            return;
        }
        let Some(baseline) = record.decision.evaluated.get(record.decision.baseline) else {
            return;
        };
        let Some(mark) = before.official_mark.as_ref() else {
            return;
        };
        let Some(model) = &before.model else { return };
        if mark.receive_ns > *now_ns
            || *now_ns - mark.receive_ns > model.support.maximum_market_age_ns
        {
            return;
        }
        let Ok(decision_sha256) = record.sha256() else { return };
        for forecast in &baseline.resting_forecasts {
            let key = &forecast.order;
            let context = forecast.context;
            if record
                .plan
                .commands
                .iter()
                .any(|command| match &command.action {
                    Action::Cancel { key: target } | Action::Amend { key: target, .. } => {
                        target.id == key.id
                    }
                    Action::Post { side, .. } => *side == context.quote.side,
                    _ => true,
                })
                || context.quote.remaining_lots <= 0
                || context.quote.remaining_lots > model.support.maximum_order_lots
                || self.awaiting.contains_key(&key.id)
                || forecast.conditional.is_empty()
                || before
                    .execution
                    .orders
                    .values()
                    .filter(|order| order.side == context.quote.side)
                    .count()
                    != 1
                || !before.execution.orders.get(key).is_some_and(|order| {
                    order.generation == key.generation
                        && order.resting
                        && !order.command_pending
                        && !order.reduce_only
                })
            {
                continue;
            }
            let Some(order) = before.orders.get(&key.id) else {
                continue;
            };
            let regime = self.regime;
            self.watching.entry(key.id).or_insert_with(|| Origin {
                forecast: forecast.clone(),
                started_ns: *now_ns,
                review_ns: record.review_ns,
                mark_ticks: mark.price_atoms / units.tick,
                origin_filled_atoms: order.order.filled,
                early_private_trade: None,
                regime,
                mark_max_age_ns: model.support.maximum_market_age_ns,
                market_parameters_sha256: model.market.parameters_sha256.clone(),
                model_sha256: record.decision.model_sha256.clone(),
                decision_sha256: decision_sha256.clone(),
                inventory_lots: before.ledger.position / units.lot,
                mark_support: Interval {
                    lower: (model.support.minimum_mark_ticks - model.support.maximum_mark_ticks) as f64,
                    upper: (model.support.maximum_mark_ticks - model.support.minimum_mark_ticks) as f64,
                },
                through: watermark(),
            });
        }
    }

    pub(super) fn retention_floor(&self, now_ns: u64, age_ns: u64) -> Option<u64> {
        let active = self.watching.values().chain(self.awaiting.values().map(|label| &label.origin))
            .map(|origin| origin.through.sequence);
        let tracks = self.tracks.values().chain(self.service_tracks.values())
            .flat_map(|tracks| tracks.values())
            .filter(|track| track.regime == self.regime && !track.expired(now_ns, age_ns))
            .flat_map(|track| {
                [
                    track.training.through.as_ref(),
                    track.scoring.first_origin.as_ref(),
                    track.scoring.through.as_ref(),
                    track.published.as_ref().map(|cell| &cell.trained_through),
                ].into_iter().flatten().map(|cut| cut.sequence)
            });
        active.chain(tracks).min()
    }

    pub(super) fn qualify(
        &self,
        now_ns: u64,
        minimum_fills: u64,
        support: &MarketSupport,
        market_parameters_sha256: &str,
        expires_ns: u64,
    ) -> Vec<FillCell> {
        let mut cells = self.tracks.get(market_parameters_sha256).into_iter()
            .chain(self.service_tracks.get(market_parameters_sha256))
            .flat_map(|tracks| tracks.values()).filter_map(|track| {
            if track.regime != self.regime {
                return None;
            }
            let mut cell = track.publish(minimum_fills, support)?;
            cell.valid_until_ns = cell.valid_until_ns.min(expires_ns);
            (now_ns < cell.valid_until_ns).then_some(cell)
        }).collect::<Vec<_>>();
        cells.sort_unstable_by_key(|cell| (cell.shared_service, cell.key));
        cells
    }
}

fn isolated_private_trade(
    event: &Event, key: &OrderKey, origin: &Origin, before: &State, after: &State,
) -> Option<(u64, u64)> {
    let Event::EvidenceApplied { frame, .. } = event else { return None };
    if !matches!(frame.source.as_str(), "private/TRADE_LITE" | "private/ORDER_TRADE_UPDATE") {
        return None;
    }
    let [Fact::Fill { order_id, generation, trade }, rest @ ..] = frame.facts.as_slice() else {
        return None;
    };
    if *order_id != key.id || *generation != Some(key.generation)
        || !(rest.is_empty() || matches!(rest, [Fact::OrderTerminal { order, status, receipt: None, .. }]
            if order == key && status == "FILLED"))
        || trade.maker == Some(false) || trade.quantity <= 0
        || trade.side != i64::from(origin.forecast.context.quote.side)
        || origin.forecast.price_ticks.checked_mul(after.config.contract.units().tick) != Some(trade.price)
    {
        return None;
    }
    let identity = (trade.native_trade_id?, trade.execution_ms?);
    let previous = before.orders.get(order_id)?;
    let current = after.orders.get(order_id)?;
    if current.order.filled.checked_sub(origin.origin_filled_atoms)? != trade.quantity
        || !current.order.has_trade(trade.id)
        || match origin.early_private_trade {
            Some(early) => early != identity || previous.order.filled != current.order.filled,
            None => previous.order.filled != origin.origin_filled_atoms || previous.order.has_trade(trade.id),
        }
    {
        return None;
    }
    Some(identity)
}

fn transaction_lower(
    state: &State, event: &Event, trade: &PublicTrade, environment: crate::Environment,
) -> Option<(u64, u64)> {
    if !trade.trade_ids.is_some_and(|(first, last)| first == last) {
        return None;
    }
    let Event::EvidenceApplied { frame, .. } = event else {
        return None;
    };
    if frame.receive_ns != trade.receive_ns || state.authority_faults.contains_key("/fapi/v1/time")
    {
        return None;
    }
    let clock = state.authority_sources.get("/fapi/v1/time")?;
    let environment = environment.as_str();
    frame.facts.iter().find_map(|fact| match fact {
        Fact::PublicObservation(observation)
            if observation.stream == PublicStream::AggregateTrade
                && !observation.historical
                && observation.environment.as_deref() == Some(environment)
                && observation.native_sequence == Some(trade.trade_id) =>
        {
            let sampled_ns = observation.sampled_receive_ns?;
            if sampled_ns > trade.receive_ns {
                return None;
            }
            let transaction_ms = observation.transaction_ms?;
            clock.exchange_transaction_time_range(transaction_ms, sampled_ns)
                .map(|(lo, _)| (lo, transaction_ms))
        }
        _ => None,
    })
}

/// Outer Some denotes a mature exact or censored observation.
fn settle(
    state: &State,
    key: &OrderKey,
    label: &PendingLabel,
    lot: i64,
) -> Option<Option<Outcome>> {
    let Some(public_transaction_ms) = label.public_transaction_ms.filter(|_| label.timing_known) else {
        return Some(None);
    };
    let order = state.orders.get(&key.id)?;
    if order.generation != key.generation {
        return Some(None);
    }
    let (first, last) = label.trade.trade_ids?;
    if first == 0 || first != last {
        return Some(None);
    }
    if state.terminal_reports.get(&key.id).is_some_and(|report| {
        report.order == *key
            && (report.total != order.order.total || report.filled != order.order.filled)
    }) {
        return None;
    }
    if !label.price_match {
        // This print cannot execute this order at its resting price. An
        // observed execution or a racing command invalidates the exposure.
        if label.terminal_at_arrival || order.order.terminal || order.order.pending != Pending::None
            || order.order.filled != label.origin.origin_filled_atoms
        {
            return Some(None);
        }
        return Some(Some(Outcome {
            filled_lots: 0,
            mark_move_ticks: label.mark_move_ticks.map(|ticks| ticks as f64),
            fee_money_atoms: Some(0),
            fee_residual_atoms: Some(0),
            inventory_delta_lots: 0,
            net_edge_money_atoms: Some(0),
        }));
    }
    let mut before_arrival = 0i64;
    let mut matched_fill = None;
    for (id, quantity) in order.order.trades_in(0, u64::MAX) {
        let fill = state.ledger.recorded_trade(id)?;
        let Some(native_id) = fill.native_trade_id else {
            // A later authoritative duplicate can supply missing metadata.
            return None;
        };
        if fill.quantity != quantity || fill.side != order.order.side {
            return Some(None);
        }
        let execution_ms = fill.execution_ms?;
        if native_id == first {
            if execution_ms != public_transaction_ms || matched_fill.replace(fill).is_some() {
                return Some(None);
            }
        } else if execution_ms < public_transaction_ms {
            before_arrival = before_arrival.checked_add(quantity)?;
        } else if execution_ms == public_transaction_ms {
            // Distinct executions in one reported millisecond have no
            // independently established order at this observation cut.
            return Some(None);
        }
    }
    // A singleton whose own ledger quantity covers the entire public print
    // can settle before the rest of the order leaves the book.
    if matched_fill.is_none() && (!order.order.terminal || order.order.pending != Pending::None) {
        return None;
    }
    if before_arrival != label.origin.origin_filled_atoms {
        return Some(None);
    }
    let mut outcome = Outcome {
        filled_lots: 0,
        mark_move_ticks: label.mark_move_ticks.map(|ticks| ticks as f64),
        fee_money_atoms: Some(0),
        fee_residual_atoms: Some(0),
        inventory_delta_lots: 0,
        net_edge_money_atoms: None,
    };
    if let Some(fill) = matched_fill {
        if fill.quantity != label.trade.quantity || fill.quantity % lot != 0 {
            return Some(None);
        }
        if fill.maker == Some(false)
            || fill.price != label.trade.price
            || fill.side != i64::from(label.origin.forecast.context.quote.side)
        {
            return Some(None);
        }
        if fill.maker != Some(true) {
            return None;
        }
        outcome.filled_lots = fill.quantity / lot;
        outcome.fee_money_atoms = fill.fee;
        outcome.fee_residual_atoms = fill.fee.map(|_| fill.fee_residual);
    }
    if outcome.filled_lots > label.key.maximum_lots() || outcome.filled_lots > label.trade.quantity / lot {
        return Some(None);
    }
    if label.terminal_at_arrival && outcome.filled_lots == 0 {
        return Some(None);
    }
    outcome.inventory_delta_lots =
        outcome.filled_lots * i64::from(label.origin.forecast.context.quote.side);
    let units = state.config.contract.units();
    outcome.net_edge_money_atoms = label.mark_move_ticks.and_then(|movement| {
        let ticks = i128::from(label.origin.mark_ticks) + i128::from(movement)
            - i128::from(label.origin.forecast.price_ticks);
        state.config.contract.notional(units.tick, lot).ok()?
            .checked_mul(i128::from(outcome.inventory_delta_lots))?
            .checked_mul(ticks)?
            .checked_sub(outcome.fee_money_atoms?)
    });
    Some(Some(outcome))
}

// Historical scalar sums remain diagnostic evidence. A missing enclosure
// retains the full supported Mark sum until new prospectively scored evidence
// supplies an outward-rounded accumulator.
fn merged_mark_bounds(
    left: Option<Interval>, left_marks: u64, right: Option<Interval>, right_marks: u64,
) -> Option<Interval> {
    let left = left.or((left_marks == 0).then_some(Interval::point(0.0)))?;
    let right = right.or((right_marks == 0).then_some(Interval::point(0.0)))?;
    left.add(right).ok()
}

// Outcome Marks originate as integer tick differences. Their diagnostic
// binary64 conversion may round integers beyond the exact mantissa range.
fn observed_mark_bounds(mark: f64) -> Interval {
    if mark.abs() < (1u64 << f64::MANTISSA_DIGITS) as f64 {
        Interval::point(mark)
    } else {
        Interval { lower: mark.next_down(), upper: mark.next_up() }
    }
}

fn supported_mark_sum(bounds: Option<Interval>, marks: u64, support: Interval) -> mm_core::Result<Interval> {
    let supported = support.mul(count_interval(marks))?;
    match bounds {
        Some(bounds) => bounds.clamp(supported.lower, supported.upper),
        None => Ok(supported),
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutcomeStatistics {
    exact: u64,
    possible: u64,
    marks: u64,
    mark_sum: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    mark_sum_bounds: Option<Interval>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RightCensoredQuantity {
    samples: u64,
    marks: u64,
    mark_sum: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    mark_sum_bounds: Option<Interval>,
}

// IEEE exponent buckets bound storage independently of label history. Each
// bucket keeps the actual hazard range, including zero and infinite hazards.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HazardBucket {
    samples: u64,
    lower_probability: f64,
    upper_probability: f64,
}

impl HazardBucket {
    fn probability(&self, log_multiplier: f64) -> mm_core::Result<Interval> {
        calibrate_hazard_tail(
            Interval::new(self.lower_probability, self.upper_probability)?,
            Interval::point(log_multiplier),
        )
    }

}

// Prospective residual checks use a frozen training correction. The six
// feature projections have at most 129 dyadic signed-integer cells each.
// Quantity-tail checks add at most 64 cells, without a Cartesian product.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceCheck {
    samples: u64,
    positive: u64,
    unknown: u64,
    predicted_sum: Interval,
}

impl ServiceCheck {
    fn new() -> Self {
        Self { samples: 0, positive: 0, unknown: 0, predicted_sum: Interval::point(0.0) }
    }

    fn observe(&mut self, predicted: Interval, filled: Option<bool>) {
        self.samples += 1;
        self.positive += u64::from(filled == Some(true));
        self.unknown += u64::from(filled.is_none());
        self.predicted_sum = self.predicted_sum.add(predicted).unwrap_or(Interval {
            lower: 0.0, upper: count_interval(self.samples).upper,
        });
    }

    fn consistent(&self, training_samples: u64, checks: f64) -> bool {
        let Ok(radius) = confidence_radius(self.samples, Some(training_samples), checks) else {
            return false;
        };
        let observed = count_probability(self.positive, self.positive + self.unknown, self.samples, radius);
        let predicted = self.predicted_sum.div_positive(count_interval(self.samples))
            .and_then(Interval::probability);
        matches!((observed, predicted), (Ok(observed), Ok(predicted))
            if observed.lower <= predicted.upper && predicted.lower <= observed.upper)
    }

    fn merge(&mut self, other: &Self) {
        // These sums summarize the sequence of frozen prospective forecasts.
        // Each new scoring split starts fresh conditional checks.
        self.predicted_sum = self.predicted_sum.add(other.predicted_sum)
            .unwrap_or(Interval { lower: 0.0, upper: count_interval(self.samples + other.samples).upper });
        self.samples += other.samples;
        self.positive += other.positive;
        self.unknown += other.unknown;
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SufficientStatistics {
    samples: u64,
    positive: u64,
    censored: u64,
    price_matches: u64,
    oldest_ns: u64,
    first_origin: Option<Watermark>,
    through: Option<Watermark>,
    outcomes: Vec<OutcomeStatistics>,
    right_censored_quantities: BTreeMap<i64, RightCensoredQuantity>,
    scored_exact: u64,
    scored_joint: u64,
    fill_brier: f64,
    lots_squared_error: f64,
    joint_squared_error: f64,
    zero_joint_squared_error: f64,
    structural_hazard_sum: f64,
    structural_hazard_lower_sum: f64,
    structural_hazard_upper_sum: f64,
    structural_hazard_samples: u64,
    structural_positive: u64,
    structural_unknown: u64,
    service_checks: BTreeMap<u16, ServiceCheck>,
    joint_service_checks: BTreeMap<u64, ServiceCheck>,
    service_tail_checks: BTreeMap<i64, ServiceCheck>,
    structural_hazard_buckets: BTreeMap<u16, HazardBucket>,
}

impl SufficientStatistics {
    fn new(key: FillCellKey) -> Self {
        Self {
            samples: 0, positive: 0, censored: 0, price_matches: 0,
            oldest_ns: u64::MAX, first_origin: None, through: None,
            outcomes: vec![OutcomeStatistics::default(); key.quantity_bands().len()],
            right_censored_quantities: BTreeMap::new(),
            scored_exact: 0, scored_joint: 0, fill_brier: 0.0,
            lots_squared_error: 0.0, joint_squared_error: 0.0,
            zero_joint_squared_error: 0.0,
            structural_hazard_sum: 0.0, structural_hazard_lower_sum: 0.0,
            structural_hazard_upper_sum: 0.0, structural_hazard_samples: 0, structural_positive: 0,
            structural_unknown: 0,
            service_checks: BTreeMap::new(),
            joint_service_checks: BTreeMap::new(),
            service_tail_checks: BTreeMap::new(),
            structural_hazard_buckets: BTreeMap::new(),
        }
    }

    fn ready(&self, minimum_fills: u64, frozen_training_samples: Option<u64>) -> bool {
        self.positive >= minimum_fills
            && self.fill_given_price_bounds(frozen_training_samples).is_some_and(|bounds| bounds.lower > 0.0)
            && self.outcomes.iter().skip(1).any(|outcome| outcome.marks > 0)
    }

    fn extend_support(&mut self, previous: FillCellKey, expanded: FillCellKey) {
        let previous_bands = previous.quantity_bands();
        let expanded_bands = expanded.quantity_bands();
        if expanded_bands.len() <= self.outcomes.len() {
            return;
        }
        let mut outcomes = vec![OutcomeStatistics::default(); expanded_bands.len()];
        for (index, statistics) in self.outcomes.iter().enumerate() {
            let lower = previous_bands[index].0;
            let expanded_index = expanded_bands
                .partition_point(|&(_, upper)| upper < lower);
            if let Some(target) = outcomes.get_mut(expanded_index) {
                target.exact += statistics.exact;
                target.possible += statistics.possible;
                target.mark_sum_bounds = merged_mark_bounds(target.mark_sum_bounds, target.marks,
                    statistics.mark_sum_bounds, statistics.marks);
                target.marks += statistics.marks;
                target.mark_sum += statistics.mark_sum;
            }
        }
        self.outcomes = outcomes;
    }

    fn observe(
        &mut self,
        label: &PendingLabel,
        outcome: Option<&Outcome>,
        through: &Watermark,
        support_key: FillCellKey,
        shared_service: bool,
    ) {
        self.samples += 1;
        self.censored += u64::from(outcome.is_none());
        self.price_matches += u64::from(label.price_match);
        self.oldest_ns = self.oldest_ns.min(label.origin.started_ns);
        self.first_origin.get_or_insert_with(|| label.origin.through.clone());
        self.through = Some(through.clone());
        if shared_service && let Some(tail) = label.prediction()
            .and_then(|forecast| forecast.structural_fill_tails.first())
        {
            if tail.validate().is_ok() && tail.lower >= 0.0 && tail.upper <= 1.0 {
                // p = 1 has infinite cumulative hazard. Preserve that atom
                // instead of replacing it with an arbitrary finite cap.
                let upper_hazard = -(-tail.upper).ln_1p();
                let bucket_key = ((upper_hazard.to_bits() >> 52) & 0x7ff) as u16;
                let bucket = self.structural_hazard_buckets.entry(bucket_key)
                    .or_insert(HazardBucket {
                        samples: 0,
                        lower_probability: tail.lower,
                        upper_probability: tail.upper,
                    });
                bucket.samples += 1;
                bucket.lower_probability = bucket.lower_probability.min(tail.lower);
                bucket.upper_probability = bucket.upper_probability.max(tail.upper);
                // The historical sums remain persisted for evidence
                // continuity. Inversion consumes the bounded histogram.
                let historical_hazard = |p: f64| -(-p.min(1.0 - f64::EPSILON)).ln_1p();
                self.structural_hazard_sum += historical_hazard(tail.midpoint());
                self.structural_hazard_lower_sum += historical_hazard(tail.lower);
                self.structural_hazard_upper_sum += historical_hazard(tail.upper);
                self.structural_hazard_samples += 1;
                self.structural_positive += u64::from(outcome.is_some_and(|outcome| outcome.filled_lots > 0));
                self.structural_unknown += u64::from(outcome.is_none());
            }
        }
        if shared_service {
            return;
        }
        if let Some(outcome) = outcome {
            self.positive += u64::from(outcome.filled_lots > 0);

            let bands = support_key.quantity_bands();
            let band = bands.partition_point(|&(_, upper)| upper < outcome.filled_lots);
            if let Some(statistics) = self.outcomes.get_mut(band)
            {
                statistics.exact += 1;
                statistics.possible += 1;
                if let Some(mark) = outcome.mark_move_ticks {
                    statistics.mark_sum_bounds = merged_mark_bounds(statistics.mark_sum_bounds, statistics.marks,
                        Some(observed_mark_bounds(mark)), 1);
                    statistics.marks += 1;
                    statistics.mark_sum += mark;
                }
            }
            let order_lots = label.key.context.quote.remaining_lots;
            if outcome.filled_lots == order_lots && order_lots > 0 {
                let censored = self.right_censored_quantities.entry(order_lots).or_default();
                censored.samples += 1;
                if let Some(mark) = outcome.mark_move_ticks {
                    censored.mark_sum_bounds = merged_mark_bounds(censored.mark_sum_bounds, censored.marks,
                        Some(observed_mark_bounds(mark)), 1);
                    censored.marks += 1;
                    censored.mark_sum += mark;
                }
            }
        } else if label.price_match {
            for statistics in &mut self.outcomes {
                statistics.possible += 1;
            }
        } else if let Some(zero) = self.outcomes.first_mut() {
            zero.possible += 1;
        }
    }

    fn check_service_forecast(&mut self, label: &PendingLabel, outcome: Option<&Outcome>, rate: Interval) {
        let Some(forecast) = label.prediction() else { return; };
        let Some(&tail) = forecast.structural_fill_tails.first() else { return; };
        let Ok(predicted) = calibrate_hazard_tail(tail, rate) else { return; };
        let signature = label.key.context.service_feature_signature();
        if self.joint_service_checks.len() < MAX_JOINT_SERVICE_FEATURES
            || self.joint_service_checks.contains_key(&signature)
        {
            self.joint_service_checks.entry(signature).or_insert_with(ServiceCheck::new)
                .observe(predicted, outcome.map(|outcome| outcome.filled_lots > 0));
        }
        for (index, cell) in label.key.context.service_feature_cells().into_iter().enumerate() {
            let key = index as u16 * 256 + cell;
            let check = self.service_checks.entry(key).or_insert_with(ServiceCheck::new);
            check.observe(predicted, outcome.map(|outcome| outcome.filled_lots > 0));
        }
        for ((minimum, _), &tail) in label.key.quantity_bands().into_iter().skip(1)
            .zip(&forecast.structural_fill_tails)
        {
            let Ok(predicted) = calibrate_hazard_tail(tail, rate) else { continue; };
            let check = self.service_tail_checks.entry(minimum).or_insert_with(ServiceCheck::new);
            check.observe(predicted, outcome.map(|outcome| outcome.filled_lots >= minimum));
        }
    }

    fn estimates(&self, key: FillCellKey) -> (f64, f64, f64) {
        let mut fill = 0.0;
        let mut lots = 0.0;
        let mut joint = 0.0;
        let bands = key.quantity_bands();
        let mut censored_by_band = vec![RightCensoredQuantity::default(); bands.len()];
        let mut censored_quantity_sums = vec![0.0; bands.len()];
        for (&quantity, censored) in &self.right_censored_quantities {
            if quantity >= key.maximum_lots() {
                continue;
            }
            let band = bands.partition_point(|&(_, upper)| upper < quantity);
            if let Some(total) = censored_by_band.get_mut(band) {
                total.samples += censored.samples;
                total.marks += censored.marks;
                total.mark_sum += censored.mark_sum;
                censored_quantity_sums[band] += quantity as f64 * censored.samples as f64;
            }
        }
        for (index, ((lower, upper), outcome)) in bands.into_iter().zip(&self.outcomes).enumerate() {
            let quantity = lower as f64 + (upper - lower) as f64 / 2.0;
            let censored = &censored_by_band[index];
            let exact = outcome.exact.saturating_sub(censored.samples);
            let mass = exact as f64 / self.samples.max(1) as f64;
            if lower > 0 {
                fill += mass;
            }
            lots += mass * quantity;
            let marks = outcome.marks.saturating_sub(censored.marks);
            let mark_sum = outcome.mark_sum - censored.mark_sum;
            if marks > 0 {
                joint += mass * quantity * mark_sum / marks as f64;
            }
            if censored.samples > 0 {
                let censored_mass = censored.samples as f64 / self.samples.max(1) as f64;
                fill += censored_mass;
                let expected_lots = (censored_quantity_sums[index]
                    + key.maximum_lots() as f64 * censored.samples as f64)
                    / (2.0 * censored.samples as f64);
                lots += censored_mass * expected_lots;
                if censored.marks > 0 {
                    joint += censored_mass * expected_lots
                        * censored.mark_sum / censored.marks as f64;
                }
            }
        }
        (fill, lots, joint)
    }

    fn score(&mut self, outcome: &Outcome, forecast: (f64, f64, f64)) {
        self.scored_exact += 1;
        let lots = outcome.filled_lots as f64;
        self.fill_brier += (f64::from(u8::from(lots > 0.0)) - forecast.0).powi(2);
        self.lots_squared_error += (lots - forecast.1).powi(2);
        if let Some(mark) = outcome.mark_move_ticks.or((lots == 0.0).then_some(0.0)) {
            self.scored_joint += 1;
            self.joint_squared_error += (lots * mark - forecast.2).powi(2);
            self.zero_joint_squared_error += (lots * mark).powi(2);
        }
    }

    fn calibration_radius(&self, samples: u64, frozen_training_samples: Option<u64>) -> mm_core::Result<f64> {
        // Two tails and two splits for each quantity probability and Mark
        // numerator, plus price match and fill given price in this cell.
        let estimates = 3.0 * self.outcomes.len() as f64 + 2.0;
        // Spend a summable weight over sample counts and frozen prefixes.
        confidence_radius(samples, frozen_training_samples, estimates)
    }

    fn fill_rate_log_multiplier(&self, frozen_training_samples: u64) -> Option<Interval> {
        let samples = self.structural_hazard_samples;
        // A checkpoint containing only historical hazard sums cannot recover
        // the nonlinear mixture. Its original evidence remains persisted.
        if samples < 2 || self.structural_hazard_buckets.values()
            .map(|bucket| bucket.samples).sum::<u64>() != samples
        {
            return None;
        }
        let n = count_interval(samples);
        let radius = self.calibration_radius(samples, (frozen_training_samples > 0).then_some(frozen_training_samples)).ok()?;
        let target = count_probability(self.structural_positive,
            self.structural_positive + self.structural_unknown, samples, radius).ok()?;
        // Either endpoint at the probability boundary leaves an unbounded
        // log-rate confidence set. Finite publication then awaits evidence.
        if target.lower <= 0.0 || target.upper >= 1.0 {
            return None;
        }
        let mean_probability = |log_multiplier: f64| -> Option<Interval> {
            let total = self.structural_hazard_buckets.values()
                .try_fold(Interval::point(0.0), |sum, bucket| {
                    sum.add(bucket.probability(log_multiplier)?.mul(count_interval(bucket.samples))?)
                }).ok()?;
            total.div_positive(n).ok()?.probability().ok()
        };
        let inverse = |target: f64, upper_envelope: bool| -> Option<(f64, f64)> {
            let probability = |value| {
                mean_probability(value).map(|p| if upper_envelope { p.upper } else { p.lower })
            };
            // The hazard evaluator has reached its binary64 endpoint
            // enclosure by this magnitude for every interior probability.
            let mut lower = -SATURATED_LOG_MULTIPLIER;
            let mut upper = SATURATED_LOG_MULTIPLIER;
            if probability(lower)? >= target || probability(upper)? <= target {
                return None;
            }
            // Retaining the enclosing endpoints makes the numerical stopping
            // rule affect precision only, never confidence-set coverage.
            for _ in 0..f64::MANTISSA_DIGITS + 2 {
                let middle = lower + (upper - lower) * 0.5;
                if middle <= lower || middle >= upper {
                    break;
                }
                if probability(middle)? < target {
                    lower = middle;
                } else {
                    upper = middle;
                }
            }
            Some((lower, upper))
        };
        // E[1-exp(-k h)] is inverted as a mixture over predictable hazards.
        // Monotonicity reverses the hazard envelope used at each endpoint.
        let (lower, _) = inverse(target.lower, true)?;
        let (_, upper) = inverse(target.upper, false)?;
        Interval::new(lower.next_down(), upper.next_up()).ok()
    }

    fn bounds(
        &self, key: FillCellKey, bands: &[(i64, i64)], support: Interval,
        frozen_training_samples: Option<u64>,
    ) -> mm_core::Result<Vec<(Interval, Interval)>> {
        if self.outcomes.len() != bands.len() {
            return Err("fill statistics do not cover the quantity bands".into());
        }
        let radius = self.calibration_radius(self.samples, frozen_training_samples)?;
        let mut censored = self.right_censored_quantities.range(..key.maximum_lots()).peekable();
        let mut censored_from_lower_bands = 0;
        let mut bounds = Vec::with_capacity(bands.len());
        for (&(_, upper), statistics) in bands.iter().zip(&self.outcomes) {
            let mut in_band = RightCensoredQuantity::default();
            while let Some((_, source)) = censored.next_if(|entry| *entry.0 <= upper) {
                in_band.samples += source.samples;
                in_band.mark_sum_bounds = merged_mark_bounds(
                    in_band.mark_sum_bounds, in_band.marks, source.mark_sum_bounds, source.marks,
                );
                in_band.marks += source.marks;
            }
            bounds.push(self.band_bounds(
                statistics, &in_band, censored_from_lower_bands, support, radius,
            )?);
            censored_from_lower_bands += in_band.samples;
        }
        Ok(bounds)
    }

    fn band_bounds(
        &self, statistics: &OutcomeStatistics, censored_in_band: &RightCensoredQuantity,
        censored_from_lower_bands: u64, support: Interval, radius: f64,
    ) -> mm_core::Result<(Interval, Interval)> {
        let exact = statistics.exact.saturating_sub(censored_in_band.samples);
        let possible = statistics.possible.saturating_add(censored_from_lower_bands);
        let marks = statistics.marks.saturating_sub(censored_in_band.marks);
        let mark_sum = supported_mark_sum(statistics.mark_sum_bounds, statistics.marks, support)?
            .sub(supported_mark_sum(censored_in_band.mark_sum_bounds, censored_in_band.marks, support)?)?;
        let n = count_interval(self.samples);
        let probability = count_probability(exact, possible, self.samples, radius)?;
        let mark = if probability.lower == 0.0 {
            support
        } else {
            let product_support = support.hull(Interval::point(0.0));
            let missing = possible.checked_sub(marks)
                .ok_or("Mark observations exceed possible outcomes")?;
            // An unobserved product can be zero (a different fill amount)
            // or the Mark move at the corresponding fill amount.
            let sum = mark_sum.add(product_support.mul(count_interval(missing))?)?;
            let spread = (product_support.width().next_up() * radius).next_up();
            let numerator = sum.div_positive(n)?.add(Interval::new(-spread, spread)?)?;
            numerator.div_positive(probability)?.clamp(support.lower, support.upper)?
        };
        Ok((probability, mark))
    }

    fn fill_given_price_bounds(&self, frozen_training_samples: Option<u64>) -> Option<Interval> {
        if self.price_matches == 0 {
            return None;
        }
        // Each censored same-price print increments possible for every
        // positive lot count. Count that uncertainty once.
        let one_lot = self.outcomes.get(1)?;
        let possible = self.positive + one_lot.possible.checked_sub(one_lot.exact)?;
        if possible > self.price_matches {
            return None;
        }
        let radius = self.calibration_radius(self.price_matches, frozen_training_samples).ok()?;
        count_probability(self.positive, possible, self.price_matches, radius).ok()
    }

    fn fill_tail(
        &self,
        key: FillCellKey,
        minimum_lots: i64,
        frozen_training_samples: Option<u64>,
    ) -> Option<Interval> {
        let bands = key.quantity_bands();
        let index = bands.partition_point(|&(_, upper)| upper < minimum_lots);
        let observed_exact: u64 = self.outcomes.get(index..)?.iter().map(|outcome| outcome.exact).sum();
        let one_lot = self.outcomes.get(1)?;
        let censored_at_price = one_lot.possible.checked_sub(one_lot.exact)?;
        let right_censored: u64 = self.right_censored_quantities.iter()
            .filter(|(quantity, _)| **quantity < minimum_lots)
            .map(|(_, censored)| censored.samples)
            .sum();
        let threshold_band_lower = bands.get(index)?.0;
        let censored_in_threshold_band: u64 = self.right_censored_quantities.iter()
            .filter(|(quantity, _)| threshold_band_lower <= **quantity && **quantity < minimum_lots)
            .map(|(_, censored)| censored.samples)
            .sum();
        let exact = observed_exact.checked_sub(censored_in_threshold_band)?;
        let possible = exact.checked_add(censored_at_price)?
            .checked_add(right_censored)?;
        if possible > self.samples || self.samples == 0 {
            return None;
        }
        let margin = self.calibration_radius(self.samples, frozen_training_samples).ok()?;
        count_probability(exact, possible, self.samples, margin).ok()
    }

    fn merge(&mut self, other: &Self) {
        self.samples += other.samples;
        self.positive += other.positive;
        self.censored += other.censored;
        self.price_matches += other.price_matches;
        self.structural_hazard_sum += other.structural_hazard_sum;
        self.structural_hazard_lower_sum += other.structural_hazard_lower_sum;
        self.structural_hazard_upper_sum += other.structural_hazard_upper_sum;
        self.structural_hazard_samples += other.structural_hazard_samples;
        self.structural_positive += other.structural_positive;
        self.structural_unknown += other.structural_unknown;
        for (&key, source) in &other.service_checks {
            self.service_checks.entry(key).or_insert_with(ServiceCheck::new).merge(source);
        }
        for (&key, source) in &other.joint_service_checks {
            if self.joint_service_checks.len() < MAX_JOINT_SERVICE_FEATURES
                || self.joint_service_checks.contains_key(&key)
            {
                self.joint_service_checks.entry(key).or_insert_with(ServiceCheck::new).merge(source);
            }
        }
        for (&key, source) in &other.service_tail_checks {
            self.service_tail_checks.entry(key).or_insert_with(ServiceCheck::new).merge(source);
        }
        for (&key, source) in &other.structural_hazard_buckets {
            let target = self.structural_hazard_buckets.entry(key)
                .or_insert(HazardBucket {
                    samples: 0,
                    lower_probability: source.lower_probability,
                    upper_probability: source.upper_probability,
                });
            target.samples += source.samples;
            target.lower_probability = target.lower_probability.min(source.lower_probability);
            target.upper_probability = target.upper_probability.max(source.upper_probability);
        }
        self.oldest_ns = self.oldest_ns.min(other.oldest_ns);
        if let Some(through) = &other.through {
            self.through = Some(through.clone());
        }
        for (target, source) in self.outcomes.iter_mut().zip(&other.outcomes) {
            target.exact += source.exact;
            target.possible += source.possible;
            target.mark_sum_bounds = merged_mark_bounds(target.mark_sum_bounds, target.marks,
                source.mark_sum_bounds, source.marks);
            target.marks += source.marks;
            target.mark_sum += source.mark_sum;
        }
        for (&quantity, source) in &other.right_censored_quantities {
            let target = self.right_censored_quantities.entry(quantity).or_default();
            target.samples += source.samples;
            target.mark_sum_bounds = merged_mark_bounds(target.mark_sum_bounds, target.marks,
                source.mark_sum_bounds, source.marks);
            target.marks += source.marks;
            target.mark_sum += source.mark_sum;
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CalibrationTrack {
    key: FillCellKey,
    shared_service: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_trade_evidence_version: Option<u32>,
    #[serde(deserialize_with = "Option::deserialize")]
    conditional_context: Option<FillContext>,
    #[serde(deserialize_with = "Option::deserialize")]
    frozen_service_rate: Option<Interval>,
    service_fit_samples: u64,
    regime: u64,
    mark_support: Interval,
    training: SufficientStatistics,
    scoring: SufficientStatistics,
    published: Option<FillCell>,
}

impl CalibrationTrack {
    fn new(label: &PendingLabel, shared_service: bool) -> Self {
        let mut context = label.key.context;
        context.quote.remaining_lots = 1;
        let key = if shared_service { label.key.service_key() } else { label.key };
        Self {
            key,
            shared_service,
            native_trade_evidence_version: Some(NATIVE_TRADE_EVIDENCE_VERSION),
            conditional_context: Some(context),
            frozen_service_rate: None,
            service_fit_samples: 0,
            regime: label.origin.regime,
            mark_support: label.origin.mark_support,
            training: SufficientStatistics::new(key),
            scoring: SufficientStatistics::new(key),
            published: None,
        }
    }

    fn expired(&self, now_ns: u64, age_ns: u64) -> bool {
        self.training.samples > 0 && now_ns.saturating_sub(self.training.oldest_ns) >= age_ns
    }

    fn observe(&mut self, label: &PendingLabel, outcome: Option<&Outcome>, through: &Watermark, now_ns: u64, age_ns: u64, minimum_fills: u64) {
        if self.regime != label.origin.regime || self.expired(now_ns, age_ns) {
            *self = Self::new(label, self.shared_service);
        }
        let mut context = label.key.context;
        context.quote.remaining_lots = 1;
        if self.conditional_context != Some(context) {
            self.conditional_context = None;
        }
        if self.mark_support != label.origin.mark_support {
            return;
        }
        if outcome.and_then(|outcome| outcome.mark_move_ticks)
            .is_some_and(|movement| !self.mark_support.contains(movement))
        {
            self.published = None;
            return;
        }
        // An accepted label must mature before the next accepted origin.
        // The scoring cut is newer than training until it is merged.
        let previous = self.scoring.through.as_ref().or(self.training.through.as_ref());
        if previous.is_some_and(|cut| cut.sequence >= label.origin.through.sequence) {
            return;
        }
        if !self.shared_service && label.key.context.quote.remaining_lots > self.key.context.quote.remaining_lots {
            let previous = self.key;
            self.key.context.quote.remaining_lots = label.key.context.quote.remaining_lots;
            self.training.extend_support(previous, self.key);
            self.scoring.extend_support(previous, self.key);
        }
        let hazard_samples = self.training.structural_hazard_samples;
        if self.shared_service && self.frozen_service_rate.is_none()
            && self.training.structural_positive >= minimum_fills
            && hazard_samples >= 2
            && (self.service_fit_samples == 0 || hazard_samples >= self.service_fit_samples.saturating_mul(2))
        {
            self.service_fit_samples = hazard_samples;
            self.frozen_service_rate = self.training.fill_rate_log_multiplier(0);
        }
        let training_ready = if self.shared_service {
            self.frozen_service_rate.is_some()
        } else {
            self.training.ready(minimum_fills, None)
        };
        if self.scoring.samples == 0 && !training_ready {
            self.training.observe(label, outcome, through, self.key, self.shared_service);
            return;
        }
        let forecast = if self.shared_service {
            label.prediction().map(|prediction| (
                prediction.moments.probability.midpoint(), prediction.moments.lots.midpoint(),
                prediction.moments.lot_mark_ticks.map_or(0.0, |joint| joint.midpoint()),
            )).unwrap_or((0.0, 0.0, 0.0))
        } else {
            self.training.estimates(label.key)
        };
        self.scoring.observe(label, outcome, through, self.key, self.shared_service);
        if let Some(outcome) = outcome {
            self.scoring.score(outcome, forecast);
        }
        if let Some(rate) = self.frozen_service_rate {
            self.scoring.check_service_forecast(label, outcome, rate);
        }
        let scoring_ready = if self.shared_service {
            self.scoring.structural_hazard_samples.is_power_of_two()
                && self.scoring.fill_rate_log_multiplier(self.training.samples).is_some()
        } else {
            self.scoring.ready(0, Some(self.training.samples)) && self.scoring.scored_joint > 0
        };
        if scoring_ready {
            // A failed challenger removes stale operating evidence. All of
            // its observations still update the next incremental challenger.
            self.published = if training_ready {
                if self.shared_service { self.calibrated_service(age_ns, minimum_fills) }
                else { self.calibrated(age_ns) }
            } else {
                None
            };
            self.training.merge(&self.scoring);
            self.scoring = SufficientStatistics::new(self.key);
            self.frozen_service_rate = None;
            self.service_fit_samples = 0;
        }
    }

    fn calibrated(&self, age_ns: u64) -> Option<FillCell> {
        self.conditional_context?;
        let (training, scored) = (&self.training, &self.scoring);
        let frozen_training_samples = Some(training.samples);
        if scored.joint_squared_error > scored.zero_joint_squared_error {
            return None;
        }
        let bands = self.key.quantity_bands();
        let trained = training.bounds(self.key, &bands, self.mark_support, None).ok()?;
        let scored_bounds = scored.bounds(self.key, &bands, self.mark_support, frozen_training_samples).ok()?;
        let mut outcomes = Vec::with_capacity(bands.len());
        for (((lower, upper), (probability, mark)), (observed, observed_mark)) in
            bands.into_iter().zip(trained).zip(scored_bounds)
        {
            if probability.lower > observed.upper || observed.lower > probability.upper
                || mark.lower > observed_mark.upper || observed_mark.lower > mark.upper
            {
                return None;
            }
            outcomes.push(FillOutcome {
                probability: probability.hull(observed),
                // A mean Mark for a quantity interval cannot bound the
                // quantity-weighted Mark without its within-band covariance.
                mark_move_ticks: if lower == upper { mark.hull(observed_mark) } else { self.mark_support },
            });
        }
        let price_bounds = |statistics: &SufficientStatistics, training_samples| {
            let margin = statistics.calibration_radius(statistics.samples, training_samples).ok()?;
            count_probability(statistics.price_matches, statistics.price_matches,
                statistics.samples, margin).ok()
        };
        let trained_price = price_bounds(training, None)?;
        let scored_price = price_bounds(scored, frozen_training_samples)?;
        if trained_price.upper < scored_price.lower || scored_price.upper < trained_price.lower {
            return None;
        }
        let price_match = trained_price.hull(scored_price);
        let fill_rate_log_multiplier = None;
        let trained_fill_given_price = training.fill_given_price_bounds(None)?;
        let scored_fill_given_price = scored.fill_given_price_bounds(frozen_training_samples)?;
        if trained_fill_given_price.upper < scored_fill_given_price.lower
            || scored_fill_given_price.upper < trained_fill_given_price.lower
        {
            return None;
        }
        let fill_probability = price_match
            .mul(trained_fill_given_price.hull(scored_fill_given_price)).ok()?
            .probability().ok()?;
        outcomes[0].probability.lower = outcomes[0].probability.lower
            .max((1.0 - fill_probability.upper).next_down().max(0.0));
        outcomes[0].probability.upper = outcomes[0].probability.upper
            .min((1.0 - fill_probability.lower).next_up().min(1.0));
        let masses: Vec<_> = outcomes.iter().map(|outcome| outcome.probability).collect();
        mm_core::control::interval::nominal_probabilities(&masses).ok()?;
        let mut fill_tails = Vec::with_capacity(outcomes.len().saturating_sub(1));
        for &(minimum_lots, _) in self.key.quantity_bands().iter().skip(1) {
            let predicted = training.fill_tail(self.key, minimum_lots, None)?;
            let observed = scored.fill_tail(self.key, minimum_lots, frozen_training_samples)?;
            if predicted.lower > observed.upper || observed.lower > predicted.upper {
                return None;
            }
            let tail = predicted.hull(observed);
            fill_tails.push(if minimum_lots == 1 {
                tail.clamp(fill_probability.lower, fill_probability.upper).ok()?
            } else {
                tail
            });
        }
        Some(FillCell {
            key: self.key, shared_service: false,
            native_trade_evidence_version: self.native_trade_evidence_version,
            service_feature_cells: std::array::from_fn(|_| Vec::new()),
            joint_service_features: Vec::new(),
            outcomes, price_match, fill_tails,
            fill_rate_log_multiplier,
            trained_through: training.through.clone()?,
            first_scored_at: scored.first_origin.clone()?,
            scored_through: scored.through.clone()?,
            valid_until_ns: training.oldest_ns.min(scored.oldest_ns).checked_add(age_ns)?,
            training_samples: training.samples,
            scored_samples: scored.samples,
            censored_samples: training.censored + scored.censored,
            fill_brier: scored.fill_brier / scored.scored_exact as f64,
            lots_mse: scored.lots_squared_error / scored.scored_exact as f64,
            joint_mse: scored.joint_squared_error / scored.scored_joint as f64,
        })
    }

    fn calibrated_service(&self, age_ns: u64, minimum_fills: u64) -> Option<FillCell> {
        let (training, scored) = (&self.training, &self.scoring);
        let trained_rate = self.frozen_service_rate?;
        let checks = (MAX_JOINT_SERVICE_FEATURES + 6 * 256 + i64::BITS as usize) as f64;
        if scored.service_checks.is_empty() || scored.service_tail_checks.is_empty()
            || scored.service_checks.values().chain(scored.service_tail_checks.values())
                .any(|check| !check.consistent(training.samples, checks))
        {
            return None;
        }
        let joint_service_features = scored.joint_service_checks.iter()
            .filter_map(|(&signature, check)| {
                (training.joint_service_checks.contains_key(&signature)
                    && check.samples.saturating_sub(check.unknown) >= minimum_fills.max(2)
                    && check.consistent(training.samples, checks))
                    .then_some(signature)
            }).collect::<Vec<_>>();
        if joint_service_features.is_empty() {
            return None;
        }
        let scored_rate = scored.fill_rate_log_multiplier(training.samples)?;
        if trained_rate.lower > scored_rate.upper || scored_rate.lower > trained_rate.upper {
            return None;
        }
        let support = Interval { lower: 0.0, upper: 1.0 };
        let outcome = FillOutcome { probability: support, mark_move_ticks: self.mark_support };
        Some(FillCell {
            key: self.key.service_key(),
            shared_service: true,
            native_trade_evidence_version: self.native_trade_evidence_version,
            joint_service_features,
            service_feature_cells: std::array::from_fn(|index| {
                scored.service_checks.keys().filter_map(|&key| {
                    (usize::from(key / 256) == index).then_some(key % 256)
                }).collect()
            }),
            outcomes: vec![outcome; 2],
            price_match: Interval::point(1.0),
            fill_tails: vec![support],
            fill_rate_log_multiplier: Some(trained_rate.hull(scored_rate)),
            trained_through: training.through.clone()?,
            first_scored_at: scored.first_origin.clone()?,
            scored_through: scored.through.clone()?,
            valid_until_ns: training.oldest_ns.min(scored.oldest_ns).checked_add(age_ns)?,
            training_samples: training.structural_hazard_samples,
            scored_samples: scored.structural_hazard_samples,
            censored_samples: training.censored + scored.censored,
            fill_brier: scored.fill_brier / scored.scored_exact.max(1) as f64,
            lots_mse: scored.lots_squared_error / scored.scored_exact.max(1) as f64,
            joint_mse: scored.joint_squared_error / scored.scored_joint.max(1) as f64,
        })
    }

    fn publish(&self, minimum_fills: u64, support: &MarketSupport) -> Option<FillCell> {
        if self.native_trade_evidence_version != Some(NATIVE_TRADE_EVIDENCE_VERSION) {
            return None;
        }
        if !self.shared_service && self.conditional_context.is_none() {
            return None;
        }
        let width = (support.maximum_mark_ticks - support.minimum_mark_ticks) as f64;
        let cell = self.published.as_ref()?;
        (self.mark_support == (Interval { lower: -width, upper: width })
            && cell.training_samples >= minimum_fills.max(2)).then(|| cell.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_checkpoint_requires_complete_current_statistics() -> serde_json::Result<()> {
        let encoded = serde_json::to_value(FillLearning::default())?;
        let restored: FillLearning = serde_json::from_value(encoded.clone())?;
        assert_eq!(restored.pending(), 0);
        for field in ["service_tracks", "diagnostic_exposures_evicted", "labels_untracked_at_capacity"] {
            let mut incomplete = encoded.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<FillLearning>(incomplete).is_err(), "{field}");
        }
        let mut statistics = serde_json::to_value(OutcomeStatistics::default())?;
        serde_json::from_value::<OutcomeStatistics>(statistics.clone())?;
        statistics.as_object_mut().unwrap().remove("mark_sum_bounds");
        assert!(serde_json::from_value::<OutcomeStatistics>(statistics).is_err());
        let mut obsolete = serde_json::to_value(OutcomeStatistics::default())?;
        obsolete.as_object_mut().unwrap().insert("obsolete_field".into(), serde_json::Value::Null);
        assert!(serde_json::from_value::<OutcomeStatistics>(obsolete).is_err());
        Ok(())
    }
}
