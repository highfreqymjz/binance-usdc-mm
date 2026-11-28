//! Causal Maker labels from committed own orders, public arrivals and ledger identities.
use super::{COVERAGE_MISSES, Event, State, Watermark};
use mm_core::{
    control::{
        fill::{FillCell, FillCellKey, FillOutcome, MAX_CALIBRATED_FILL_LOTS, OrderForecast},
        interval::Interval,
        kernel::{ARRIVAL_BOUNDARIES_NS, TRADE_LOT_BOUNDARIES},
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

#[derive(Clone, Serialize, Deserialize)]
struct Origin {
    forecast: OrderForecast,
    started_ns: u64,
    review_ns: u64,
    mark_ticks: i64,
    origin_filled_atoms: i64,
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
struct PendingLabel {
    origin: Origin,
    key: FillCellKey,
    trade: PublicTrade,
    mark_move_ticks: Option<i64>,
    price_match: bool,
    timing_known: bool,
    terminal_at_arrival: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Outcome {
    filled_lots: i64,
    mark_move_ticks: Option<f64>,
    fee_money_atoms: i128,
    fee_residual_atoms: i128,
    inventory_delta_lots: i64,
    net_edge_money_atoms: Option<i128>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExposureEnd {
    PublicArrival,
    Review,
    TouchChange,
    InterveningDecisionCut,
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
struct Exposure {
    origin: Origin,
    ended_ns: u64,
    exposure_ns: u64,
    reason: ExposureEnd,
    pending: Option<Pending>,
    observed_filled_atoms: Option<i64>,
    public_trade: Option<PublicTrade>,
    outcome: Option<Outcome>,
    through: Watermark,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ForecastErrors {
    samples: u64,
    joint_samples: u64,
    fill_brier: f64,
    lots_squared_error: f64,
    joint_squared_error: f64,
    fill_interval_misses: u64,
    lots_interval_misses: u64,
    joint_interval_misses: u64,
}

impl ForecastErrors {
    fn observe(&mut self, origin: &Origin, key: FillCellKey, outcome: &Outcome) {
        let Some(prediction) = origin.forecast.conditional.iter().find(|row| row.key == key) else {
            return;
        };
        let predicted = prediction.moments;
        let filled = f64::from(u8::from(outcome.filled_lots > 0));
        let lots = outcome.filled_lots as f64;
        self.samples += 1;
        self.fill_brier += (filled - predicted.probability.midpoint()).powi(2);
        self.lots_squared_error += (lots - predicted.lots.midpoint()).powi(2);
        self.fill_interval_misses += u64::from(!predicted.probability.contains(filled));
        self.lots_interval_misses += u64::from(!predicted.lots.contains(lots));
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
    tracks: BTreeMap<String, BTreeMap<String, CalibrationTrack>>,
    exposures: VecDeque<Exposure>,
    pub(super) forecast_errors: ForecastErrors,
    pub(super) interrupted_exposures: u64,
    pub(super) settled_labels: u64,
    pub(super) censored_labels: u64,
    #[serde(default)]
    pub(super) diagnostic_exposures_evicted: u64,
    #[serde(default)]
    pub(super) labels_untracked_at_capacity: u64,
}

impl FillLearning {
    pub(super) fn pending(&self) -> usize {
        self.watching.len() + self.awaiting.len()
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
            exposure_ns: ended_ns.saturating_sub(origin.started_ns),
            ended_ns,
            pending: order.map(|order| order.order.pending),
            observed_filled_atoms: order.and_then(|order| order.order.filled.checked_sub(origin.origin_filled_atoms)),
            origin,
            reason,
            public_trade: None,
            outcome: None,
            through: through.clone(),
        });
    }

    fn retain(&mut self, label: PendingLabel, outcome: Option<Outcome>, state: &State, through: &Watermark, reason: ExposureEnd, age_ns: u64) {
        if let Some(outcome) = &outcome {
            self.settled_labels = self.settled_labels.saturating_add(1);
            self.forecast_errors.observe(&label.origin, label.key, outcome);
        } else {
            self.censored_labels = self.censored_labels.saturating_add(1);
        }
        let law = &label.origin.market_parameters_sha256;
        if !self.tracks.contains_key(law) && self.tracks.len() >= 4 {
            self.tracks.retain(|_, tracks| tracks.values().any(|track| !track.expired(state.clock_ns, age_ns)));
        }
        let mut tracked = false;
        if (self.tracks.contains_key(law) || self.tracks.len() < 4)
            && let Ok(key) = serde_json::to_string(&label.key)
        {
            let tracks = self.tracks.entry(law.clone()).or_default();
            if !tracks.contains_key(&key) && tracks.len() >= MAX_CALIBRATION_TRACKS_PER_LAW {
                tracks.retain(|_, track| !track.expired(state.clock_ns, age_ns));
            }
            if tracks.contains_key(&key) || tracks.len() < MAX_CALIBRATION_TRACKS_PER_LAW {
                let track = tracks.entry(key).or_insert_with(|| CalibrationTrack::new(&label));
                let minimum_fills = state.config.mandate.identification.as_ref()
                    .map_or(2, |scope| scope.minimum_fills);
                track.observe(&label, outcome.as_ref(), through, state.clock_ns, age_ns, minimum_fills);
                tracked = true;
            }
        }
        if !tracked {
            self.labels_untracked_at_capacity = self.labels_untracked_at_capacity.saturating_add(1);
        }
        let order = state.orders.get(&label.origin.forecast.order.id)
            .filter(|order| order.generation == label.origin.forecast.order.generation);
        self.archive(Exposure {
            exposure_ns: label.trade.receive_ns.saturating_sub(label.origin.started_ns),
            ended_ns: label.trade.receive_ns,
            pending: order.map(|order| order.order.pending),
            observed_filled_atoms: order.and_then(|order| order.order.filled.checked_sub(label.origin.origin_filled_atoms)),
            origin: label.origin,
            reason,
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
    ) {
        let watermark = || Watermark {
            sequence,
            chain_sha256: mm_core::journal::hex(&hash),
        };
        let age_ns = after
            .config
            .mandate
            .identification
            .as_ref()
            .map(|scope| scope.evidence_window_ns)
            .or_else(|| {
                after
                    .config
                    .mandate
                    .operating
                    .as_ref()
                    .map(|scope| (scope.evidence_window_seconds * 1e9) as u64)
            });
        let Some(age_ns) = age_ns else { return };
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
                self.retain(label, None, after, &watermark(), reason, age_ns);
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
                    self.retain(label, outcome, after, &watermark(), reason, age_ns);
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
            let gap_start = trade.and_then(|trade| transaction_lower(before, event, trade));
            let intervening_cut = super::reference_inputs_except_trade_changed(before, after)
                || before.execution.orders != after.execution.orders;
            let mark = after.official_mark.as_ref();
            let mut arrivals = Vec::new();
            let mut interrupted = Vec::new();
            self.watching.retain(|&id, origin| {
                let key = &origin.forecast.order;
                let now = trade.map_or(after.clock_ns, |trade| trade.receive_ns);
                let old = before.orders.get(&id);
                let new = after.orders.get(&id);
                let matches_generation = |managed: &mm_core::engine::ManagedOrder| {
                    managed.generation == key.generation && managed.order.pending == Pending::None
                };
                let overlapping_order = before.execution.orders.values().any(|other| {
                    other.order_id != id && other.side == origin.forecast.context.quote.side
                });
                if now >= origin.review_ns
                    || touch_changed
                    || overlapping_order
                    || !old.is_some_and(matches_generation)
                    || intervening_cut
                {
                    let reason = if now >= origin.review_ns { ExposureEnd::Review }
                        else if touch_changed { ExposureEnd::TouchChange }
                        else if overlapping_order { ExposureEnd::OverlappingOrders }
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
                    {
                        interrupted.push((id, origin.clone(), ExposureEnd::UnsupportedArrival));
                        return false;
                    }
                    let Some(trade_lot_band) = TRADE_LOT_BOUNDARIES
                        .partition_point(|&edge| edge <= trade.quantity / units.lot)
                        .checked_sub(1)
                    else {
                        interrupted.push((id, origin.clone(), ExposureEnd::UnsupportedArrival));
                        return false;
                    };
                    let arrival_band = ARRIVAL_BOUNDARIES_NS.partition_point(|&edge| edge <= delay);
                    let Some(cell) = origin.forecast.conditional.iter().find(|row| {
                        row.key.arrival_band == arrival_band
                            && row.key.trade_lot_band == trade_lot_band
                            && delay < row.key.end_ns
                    }) else {
                        interrupted.push((id, origin.clone(), ExposureEnd::UnsupportedArrival));
                        return false;
                    };
                    let timing_known = gap_start.is_some_and(|start| origin.started_ns <= start);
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
                        key.clone(),
                        PendingLabel {
                            origin: origin.clone(),
                            key: cell.key,
                            trade: trade.clone(),
                            mark_move_ticks,
                            price_match,
                            timing_known,
                            terminal_at_arrival: old.is_some_and(|order| order.order.terminal),
                        },
                    ));
                    return false;
                }
                let exposed = new.is_some_and(|order| {
                    matches_generation(order) && !order.order.terminal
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
                    self.retain(label, outcome, after, &watermark(), ExposureEnd::PublicArrival, age_ns);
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
                || !(1..=MAX_CALIBRATED_FILL_LOTS).contains(&context.quote.remaining_lots)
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

    pub(super) fn qualify(
        &self,
        now_ns: u64,
        minimum_fills: u64,
        support: &MarketSupport,
        market_parameters_sha256: &str,
        expires_ns: u64,
    ) -> Vec<FillCell> {
        let mut cells = self.tracks.get(market_parameters_sha256).into_iter().flat_map(|tracks| tracks.values()).filter_map(|track| {
            if track.regime != self.regime {
                return None;
            }
            let mut cell = track.publish(minimum_fills, support)?;
            cell.valid_until_ns = cell.valid_until_ns.min(expires_ns);
            (now_ns < cell.valid_until_ns).then_some(cell)
        }).collect::<Vec<_>>();
        cells.sort_unstable_by_key(|cell| cell.key);
        cells
    }
}

fn transaction_lower(state: &State, event: &Event, trade: &PublicTrade) -> Option<u64> {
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
    frame.facts.iter().find_map(|fact| match fact {
        Fact::PublicObservation(observation)
            if observation.stream == PublicStream::AggregateTrade
                && !observation.historical
                && observation.native_sequence == Some(trade.trade_id) =>
        {
            let sampled_ns = observation.sampled_receive_ns?;
            if sampled_ns > trade.receive_ns {
                return None;
            }
            clock
                .exchange_transaction_time_range(observation.transaction_ms?, sampled_ns)
                .map(|(lo, _)| lo)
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
    if !label.timing_known {
        return Some(None);
    }
    let order = state.orders.get(&key.id)?;
    if order.generation != key.generation {
        return Some(None);
    }
    let (first, last) = label.trade.trade_ids?;
    if first == 0 || first > last {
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
            fee_money_atoms: 0,
            fee_residual_atoms: 0,
            inventory_delta_lots: 0,
            net_edge_money_atoms: Some(0),
        }));
    }
    // A singleton whose own ledger quantity covers the entire public print
    // can settle before the rest of the order leaves the book.
    let identified_full_print = first == last && order.order.trades_in(first, last)
        .any(|(_, quantity)| quantity == label.trade.quantity);
    if !identified_full_print && (!order.order.terminal || order.order.pending != Pending::None) {
        return None;
    }
    let before_arrival = order.order.trades_in(0, first.saturating_sub(1))
        .try_fold(0i64, |total, (_, quantity)| total.checked_add(quantity))?;
    if before_arrival != label.origin.origin_filled_atoms {
        return Some(None);
    }
    let mut outcome = Outcome {
        filled_lots: 0,
        mark_move_ticks: label.mark_move_ticks.map(|ticks| ticks as f64),
        fee_money_atoms: 0,
        fee_residual_atoms: 0,
        inventory_delta_lots: 0,
        net_edge_money_atoms: None,
    };
    for (id, quantity) in order.order.trades_in(first, last) {
        // Native aggregate endpoints establish membership. An interior ID
        // needs additional exchange evidence to be attributed.
        if (id != first && id != last) || quantity % lot != 0 {
            return Some(None);
        }
        let fill = state.ledger.recorded_trade(id)?;
        if fill.maker == Some(false)
            || fill.quantity != quantity
            || fill.price != label.trade.price
            || fill.side != i64::from(label.origin.forecast.context.quote.side)
        {
            return Some(None);
        }
        if fill.maker != Some(true) {
            return None;
        }
        outcome.filled_lots = outcome.filled_lots.checked_add(quantity / lot)?;
        outcome.fee_money_atoms = outcome.fee_money_atoms.checked_add(fill.fee?)?;
        outcome.fee_residual_atoms = outcome.fee_residual_atoms.checked_add(fill.fee_residual)?;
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
            .checked_sub(outcome.fee_money_atoms)
    });
    Some(Some(outcome))
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct OutcomeStatistics {
    exact: u64,
    possible: u64,
    marks: u64,
    mark_sum: f64,
}

#[derive(Clone, Serialize, Deserialize)]
struct SufficientStatistics {
    samples: u64,
    positive: u64,
    censored: u64,
    price_matches: u64,
    oldest_ns: u64,
    first_origin: Option<Watermark>,
    through: Option<Watermark>,
    outcomes: Vec<OutcomeStatistics>,
    scored_exact: u64,
    scored_joint: u64,
    fill_brier: f64,
    lots_squared_error: f64,
    joint_squared_error: f64,
    zero_joint_squared_error: f64,
}

impl SufficientStatistics {
    fn new(key: FillCellKey) -> Self {
        Self {
            samples: 0, positive: 0, censored: 0, price_matches: 0,
            oldest_ns: u64::MAX, first_origin: None, through: None,
            outcomes: vec![OutcomeStatistics::default(); (key.maximum_lots() + 1) as usize],
            scored_exact: 0, scored_joint: 0, fill_brier: 0.0,
            lots_squared_error: 0.0, joint_squared_error: 0.0,
            zero_joint_squared_error: 0.0,
        }
    }

    fn ready(&self, minimum_fills: u64, frozen_training_samples: Option<u64>) -> bool {
        self.positive >= minimum_fills
            && self.fill_given_price_bounds(frozen_training_samples).is_some_and(|bounds| bounds.lower > 0.0)
            && self.outcomes.iter().skip(1).any(|outcome| outcome.marks > 0)
    }

    fn observe(&mut self, label: &PendingLabel, outcome: Option<&Outcome>, through: &Watermark) {
        self.samples += 1;
        self.censored += u64::from(outcome.is_none());
        self.price_matches += u64::from(label.price_match);
        self.oldest_ns = self.oldest_ns.min(label.origin.started_ns);
        self.first_origin.get_or_insert_with(|| label.origin.through.clone());
        self.through = Some(through.clone());
        if let Some(outcome) = outcome {
            self.positive += u64::from(outcome.filled_lots > 0);
            if let Some(statistics) = usize::try_from(outcome.filled_lots).ok()
                .and_then(|lots| self.outcomes.get_mut(lots))
            {
                statistics.exact += 1;
                statistics.possible += 1;
                if let Some(mark) = outcome.mark_move_ticks {
                    statistics.marks += 1;
                    statistics.mark_sum += mark;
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

    fn estimates(&self) -> (f64, f64, f64) {
        let mut fill = 0.0;
        let mut lots = 0.0;
        let mut joint = 0.0;
        for (quantity, outcome) in self.outcomes.iter().enumerate() {
            let mass = outcome.exact as f64 / self.samples.max(1) as f64;
            if quantity > 0 {
                fill += mass;
            }
            lots += mass * quantity as f64;
            if outcome.marks > 0 {
                joint += mass * quantity as f64 * outcome.mark_sum / outcome.marks as f64;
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

    fn calibration_radius(&self, samples: u64, frozen_training_samples: Option<u64>) -> f64 {
        // Two tails and two splits for each quantity probability and Mark
        // numerator, plus price match and fill given price in this cell.
        let estimates = 3.0 * self.outcomes.len() as f64 + 2.0;
        // The inverse weights telescope over positive sample counts. Each
        // scoring series also spends its share indexed by its frozen prefix.
        let log_inverse_weight = |count: u64| {
            let n = count as f64;
            n.ln() + (n + 1.0).ln()
        };
        let log = (4.0 * estimates / COVERAGE_MISSES).ln()
            + log_inverse_weight(samples)
            + frozen_training_samples.map_or(0.0, log_inverse_weight);
        (log / (2.0 * samples as f64)).sqrt()
    }

    fn bounds(&self, lots: usize, support: Interval, frozen_training_samples: Option<u64>) -> mm_core::Result<(Interval, Interval)> {
        let statistics = &self.outcomes[lots];
        let n = self.samples as f64;
        let radius = self.calibration_radius(self.samples, frozen_training_samples);
        let probability = Interval {
            lower: (statistics.exact as f64 / n - radius).next_down().max(0.0),
            upper: (statistics.possible as f64 / n + radius).next_up().min(1.0),
        };
        let mark = if probability.lower == 0.0 {
            support
        } else {
            let product_support = support.hull(Interval::point(0.0));
            let missing = statistics.possible.checked_sub(statistics.marks)
                .ok_or("Mark observations exceed possible outcomes")?;
            // An unobserved product can be zero (a different fill amount)
            // or the Mark move at the corresponding fill amount.
            let sum = Interval::point(statistics.mark_sum)
                .add(product_support.scale(missing as f64)?)?;
            let spread = product_support.width() * radius;
            let numerator = sum.scale(1.0 / n)?.add(Interval::new(-spread, spread)?)?;
            numerator.div_positive(probability)?.clamp(support.lower, support.upper)?
        };
        Ok((probability, mark))
    }

    fn fill_given_price_bounds(&self, frozen_training_samples: Option<u64>) -> Option<Interval> {
        if self.price_matches == 0 {
            return None;
        }
        let n = self.price_matches as f64;
        // Each censored same-price print increments possible for every
        // positive lot count. Count that uncertainty once.
        let one_lot = self.outcomes.get(1)?;
        let possible = self.positive + one_lot.possible.checked_sub(one_lot.exact)?;
        if possible > self.price_matches {
            return None;
        }
        let radius = self.calibration_radius(self.price_matches, frozen_training_samples);
        Some(Interval {
            lower: (self.positive as f64 / n - radius).next_down().max(0.0),
            upper: (possible as f64 / n + radius).next_up().min(1.0),
        })
    }

    fn fill_tail(&self, lots: usize, frozen_training_samples: Option<u64>) -> Option<Interval> {
        let exact: u64 = self.outcomes.get(lots..)?.iter().map(|outcome| outcome.exact).sum();
        let one_lot = self.outcomes.get(1)?;
        let censored_at_price = one_lot.possible.checked_sub(one_lot.exact)?;
        let possible = exact.checked_add(censored_at_price)?;
        if possible > self.samples || self.samples == 0 {
            return None;
        }
        let n = self.samples as f64;
        let margin = self.calibration_radius(self.samples, frozen_training_samples);
        Some(Interval {
            lower: (exact as f64 / n - margin).next_down().max(0.0),
            upper: (possible as f64 / n + margin).next_up().min(1.0),
        })
    }

    fn merge(&mut self, other: &Self) {
        self.samples += other.samples;
        self.positive += other.positive;
        self.censored += other.censored;
        self.price_matches += other.price_matches;
        self.oldest_ns = self.oldest_ns.min(other.oldest_ns);
        if let Some(through) = &other.through {
            self.through = Some(through.clone());
        }
        for (target, source) in self.outcomes.iter_mut().zip(&other.outcomes) {
            target.exact += source.exact;
            target.possible += source.possible;
            target.marks += source.marks;
            target.mark_sum += source.mark_sum;
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CalibrationTrack {
    key: FillCellKey,
    regime: u64,
    mark_support: Interval,
    training: SufficientStatistics,
    scoring: SufficientStatistics,
    published: Option<FillCell>,
}

impl CalibrationTrack {
    fn new(label: &PendingLabel) -> Self {
        Self {
            key: label.key,
            regime: label.origin.regime,
            mark_support: label.origin.mark_support,
            training: SufficientStatistics::new(label.key),
            scoring: SufficientStatistics::new(label.key),
            published: None,
        }
    }

    fn expired(&self, now_ns: u64, age_ns: u64) -> bool {
        self.training.samples > 0 && now_ns.saturating_sub(self.training.oldest_ns) >= age_ns
    }

    fn observe(&mut self, label: &PendingLabel, outcome: Option<&Outcome>, through: &Watermark, now_ns: u64, age_ns: u64, minimum_fills: u64) {
        if self.regime != label.origin.regime || self.expired(now_ns, age_ns) {
            *self = Self::new(label);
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
        if self.scoring.samples == 0 && !self.training.ready(minimum_fills, None) {
            self.training.observe(label, outcome, through);
            return;
        }
        let forecast = self.training.estimates();
        self.scoring.observe(label, outcome, through);
        if let Some(outcome) = outcome {
            self.scoring.score(outcome, forecast);
        }
        if self.scoring.ready(0, Some(self.training.samples)) && self.scoring.scored_joint > 0 {
            // A failed challenger removes stale operating evidence. All of
            // its observations still update the next incremental challenger.
            self.published = if self.training.ready(minimum_fills, None) {
                self.calibrated(age_ns)
            } else {
                None
            };
            self.training.merge(&self.scoring);
            self.scoring = SufficientStatistics::new(self.key);
        }
    }

    fn calibrated(&self, age_ns: u64) -> Option<FillCell> {
        let (training, scored) = (&self.training, &self.scoring);
        let frozen_training_samples = Some(training.samples);
        if scored.joint_squared_error > scored.zero_joint_squared_error {
            return None;
        }
        let mut outcomes = Vec::with_capacity(training.outcomes.len());
        for lots in 0..training.outcomes.len() {
            let (probability, mark) = training.bounds(lots, self.mark_support, None).ok()?;
            let (observed, observed_mark) = scored.bounds(lots, self.mark_support, frozen_training_samples).ok()?;
            if probability.lower > observed.upper || observed.lower > probability.upper
                || mark.lower > observed_mark.upper || observed_mark.lower > mark.upper
            {
                return None;
            }
            outcomes.push(FillOutcome {
                probability: probability.hull(observed),
                mark_move_ticks: mark.hull(observed_mark),
            });
        }
        let price_bounds = |statistics: &SufficientStatistics, training_samples| {
            let n = statistics.samples as f64;
            let mean = statistics.price_matches as f64 / n;
            let margin = statistics.calibration_radius(statistics.samples, training_samples);
            Interval { lower: (mean - margin).next_down().max(0.0), upper: (mean + margin).next_up().min(1.0) }
        };
        let trained_price = price_bounds(training, None);
        let scored_price = price_bounds(scored, frozen_training_samples);
        if trained_price.upper < scored_price.lower || scored_price.upper < trained_price.lower {
            return None;
        }
        let price_match = trained_price.hull(scored_price);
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
        for lots in 1..outcomes.len() {
            let predicted = training.fill_tail(lots, None)?;
            let observed = scored.fill_tail(lots, frozen_training_samples)?;
            if predicted.lower > observed.upper || observed.lower > predicted.upper {
                return None;
            }
            let tail = predicted.hull(observed);
            fill_tails.push(if lots == 1 {
                tail.clamp(fill_probability.lower, fill_probability.upper).ok()?
            } else {
                tail
            });
        }
        Some(FillCell {
            key: self.key, outcomes, price_match, fill_tails,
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

    fn publish(&self, minimum_fills: u64, support: &MarketSupport) -> Option<FillCell> {
        let width = (support.maximum_mark_ticks - support.minimum_mark_ticks) as f64;
        let cell = self.published.as_ref()?;
        (self.mark_support == (Interval { lower: -width, upper: width })
            && cell.training_samples >= minimum_fills.max(2)).then(|| cell.clone())
    }
}
