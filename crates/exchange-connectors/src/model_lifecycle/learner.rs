//! Control learning inside the Trader. The event thread observes every
//! committed record (`LearnerState::observe`); the background solver
//! (`ControlSolver::solve`) builds the model and the local operating contract
//! from an immutable snapshot and hands the release back to the lifecycle.
mod exit_value;
mod order_value;

use super::*;
use crate::daemon::ConfigFile;
use mm_core::{
    control::{
        fill::FillMoments,
        interval::Interval,
        model::{
            ExecutionEvidence, ExecutionLaw,
            MarketFeature, MarketLaw, MarketQualification,
            MarketMemoryInitialization, MemoryInitializationBound, MemoryResidualMethod,
            Model, Watermark,
        },
        reward::{CAPITAL_SECONDS, OperatingConstraints, REQUESTS, RESOURCE_DIMENSIONS},
        select::CommandForecastContext,
        snapshot::{ControlSnapshot, SNAPSHOT_SCHEMA_VERSION},
    },
    engine::{CommandStatus, ReceiptOutcome},
    input::PublicStream,
    joint::{control::Action, controller::fingerprint},
    learning::{ExecutionIncrement, MakerAggregateService, MakerAggregateSummary, MarkoutIncrement, MarkoutResult},
    risk::OperatingAuthorization,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    sync::Arc,
    time::Duration,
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
    pub model: Model,
    pub model_sha256: String,
    pub adapter_binding: String,
    pub snapshot: Option<ControlSnapshot>,
    pub snapshot_sha256: Option<String>,
}

pub(super) fn identity(policy: &Policy, binding: &Binding) -> Result<String> {
    fingerprint(&("control-learner-v53", policy, binding))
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

/// Two-sided Hoeffding enclosure of a binomial fraction at the touch-law
/// confidence threshold.
fn binomial_fraction(up: u64, total: u64) -> Result<Interval> {
    if up > total {
        return Err("binomial successes exceed trials".into());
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

#[derive(Clone, Copy, Serialize, Deserialize)]
enum DecisionCommandOutcome {
    Unresolved { receipt_seconds: Option<f64> },
    Accepted { confirmation_seconds: Option<f64> },
    Rejected,
    Terminated,
}

#[derive(Clone, Serialize, Deserialize)]
struct AttemptedCommandForecast {
    source_sequence: u64,
    source_ns: u64,
    attempted_ns: u64,
    attempt_through: Watermark,
    certificate: mm_core::engine::DecisionCertificate,
    context: CommandForecastContext,
    predicted: FillMoments,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_review: Option<CommandPublicReview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    horizon_mark: Option<mm_core::facts::OfficialMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    booked_atoms_at_attempt: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt_clock: Option<mm_core::input::AuthorityObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    realized: Option<CommandReviewLabel>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CommandReviewLabel {
    through: Watermark,
    fill_lots: i64,
    mark_change_atoms: Option<i128>,
    ledger_trade_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    second_ledger_trade_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filled_generation: Option<u64>,
    fee_atoms: i128,
    fee_residual: i128,
}

impl CommandReviewLabel {
    fn validate_booked_fills(&self, forecast: &AttemptedCommandForecast, state: &State) -> Result<()> {
        let first = self.ledger_trade_id;
        let second = self.second_ledger_trade_id;
        if (second.is_some() && (first.is_none() || first == second))
            || (self.fill_lots > 0) != first.is_some()
            || self.fill_lots < 0
        {
            return Err("command review label has invalid ledger trade identities".into());
        }
        let mut booked = (0_i64, 0_i128, 0_i128);
        if first.is_some() {
            let order = forecast.context.requested.as_ref().into_iter().chain(forecast.context.previous.as_ref())
                .find(|order| self.filled_generation.is_none_or(|generation| order.key.generation == generation))
                .ok_or("command review label has no matching order generation")?;
            let arrival = if self.filled_generation.is_some() {
                let Some(CommandPublicReview::Arrival {
                    event: mm_core::control::kernel::EventTag::AggregateTrade { aggressor },
                    aggregate: Some(aggregate), transaction_ms: Some(transaction_ms), mark: Some(mark), ..
                }) = forecast.public_review.as_ref() else {
                    return Err("command review fill has no aggregate or Official Mark endpoint".into());
                };
                let source = forecast.context.source_mark_atoms.ok_or("command review fill has no source Mark")?;
                if *aggressor != aggregate.side || self.mark_change_atoms != Some(i128::from(mark.price_atoms) - i128::from(source)) {
                    return Err("command review fill conflicts with its public endpoint".into());
                }
                Some((aggregate, *transaction_ms))
            } else {
                None
            };
            let mut previous_native_id = None;
            for id in [first, second].into_iter().flatten() {
                let trade = state.ledger.lookup_trade(id)?.ok_or("command review trade is absent from the ledger")?;
                let native_id = trade.native_trade_id.ok_or("command review trade has no native ID")?;
                if trade.managed_order_id != Some(order.key.id) || trade.side != i64::from(order.side)
                    || trade.maker != Some(true)
                    || (self.filled_generation.is_some()
                        && order.price_ticks.checked_mul(forecast.context.tick_atoms) != Some(trade.price))
                {
                    return Err("command review trade conflicts with the ledger".into());
                }
                if let Some((aggregate, transaction_ms)) = arrival
                    && (aggregate.trade_ids.is_none_or(|(first, last)| native_id != first && native_id != last)
                        || trade.price != aggregate.price || trade.side != -i64::from(aggregate.side)
                        || trade.execution_ms.is_none_or(|execution_ms| execution_ms > transaction_ms)
                        || previous_native_id == Some(native_id))
                {
                    return Err("command review trade conflicts with the recorded aggregate".into());
                }
                previous_native_id = Some(native_id);
                booked.0 = booked.0.checked_add(trade.quantity).ok_or("command review fill overflow")?;
                booked.1 = booked.1.checked_add(trade.fee.ok_or("command review trade has no fee")?)
                    .ok_or("command review fee overflow")?;
                booked.2 = booked.2.checked_add(trade.fee_residual).ok_or("command review fee residual overflow")?;
            }
            if arrival.is_some_and(|(aggregate, _)| booked.0 > aggregate.normal_quantity.unwrap_or(aggregate.quantity)) {
                return Err("command review fill exceeds the public aggregate".into());
            }
        }
        if self.fill_lots.checked_mul(forecast.context.lot_atoms) != Some(booked.0)
            || self.fee_atoms != booked.1 || self.fee_residual != booked.2
        {
            return Err("command review quantity or fee conflicts with the ledger".into());
        }
        Ok(())
    }
}

/// Committed evidence for the public stopping rule. Arrival receipts have
/// their own clock and a different WAL cut from the command attempt.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CommandPublicReview {
    Pending,
    Censored,
    Horizon {
        confirmed_through: Watermark,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark: Option<mm_core::facts::OfficialMark>,
    },
    Arrival {
        through: Watermark,
        receive_ns: u64,
        mark: Option<mm_core::facts::OfficialMark>,
        event: mm_core::control::kernel::EventTag,
        aggregate: Option<mm_core::facts::PublicTrade>,
        transaction_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmed_through: Option<Watermark>,
    },
}

const REVIEW_PUBLIC_STREAMS: [PublicStream; 4] = [
    PublicStream::AggregateTrade, PublicStream::BookTicker, PublicStream::Mark, PublicStream::DepthDelta,
];

fn command_review_stream_crossed(state: &State, stream: PublicStream, endpoint_ns: u64) -> bool {
    state.public_sources.get(stream.source()).is_some_and(|cursor| !cursor.identified_gap()
        && cursor.last.as_ref().is_some_and(|last| !last.historical
            && last.sampled_receive_ns == Some(cursor.last_receive_ns)
            && cursor.last_receive_ns > endpoint_ns))
}

fn command_review_crossed(state: &State, endpoint_ns: u64) -> bool {
    REVIEW_PUBLIC_STREAMS.iter()
        .all(|&stream| command_review_stream_crossed(state, stream, endpoint_ns))
}

fn command_review_mark_change(mark: Option<&mm_core::facts::OfficialMark>, source: Option<i64>) -> Option<i128> {
    Some(i128::from(mark?.price_atoms) - i128::from(source?))
}

fn command_review_interrupted(before: &State, event: &Event, after: &State) -> bool {
    matches!(event, Event::Restart | Event::ClockDiscontinuity { .. } | Event::ModelUnavailable { .. })
        || (before.book.invalid.is_none() && after.book.invalid.is_some())
        || REVIEW_PUBLIC_STREAMS.iter().any(|stream| {
            let prior = before.public_sources.get(stream.source());
            let current = after.public_sources.get(stream.source());
            prior.map(|cursor| cursor.epoch) != current.map(|cursor| cursor.epoch)
                || (!prior.is_some_and(|cursor| cursor.identified_gap())
                    && current.is_some_and(|cursor| cursor.identified_gap()))
        })
}

fn command_review_arrival(
    before: &State, event: &Event, after: &State, sequence: u64, hash: &[u8; 32],
    maximum_age_ns: u64,
) -> Option<CommandPublicReview> {
    use mm_core::{control::kernel::EventTag, input::Fact};
    let aggregate = after.last_public_trade.as_ref().filter(|trade| before.last_public_trade.as_ref() != Some(*trade));
    let shift = before.last_ticker.as_ref().zip(after.last_ticker.as_ref())
        .filter(|(old, new)| old.bid != new.bid || old.ask != new.ask);
    let (tag, stream) = match (aggregate, shift) {
        (Some(trade), None) => (EventTag::AggregateTrade { aggressor: trade.side }, PublicStream::AggregateTrade),
        (None, Some((old, new))) if old.bid != new.bid && old.ask == new.ask =>
            (EventTag::TouchShift { side: 1, up: new.bid > old.bid }, PublicStream::BookTicker),
        (None, Some((old, new))) if old.ask != new.ask && old.bid == new.bid =>
            (EventTag::TouchShift { side: -1, up: new.ask < old.ask }, PublicStream::BookTicker),
        (None, None) => return None,
        _ => return Some(CommandPublicReview::Censored),
    };
    let (Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)) = event else {
        return Some(CommandPublicReview::Censored);
    };
    let observation = frame.facts.iter().find_map(|fact| match fact {
        Fact::PublicObservation(observation) if observation.stream == stream => Some(observation),
        _ => None,
    });
    let Some(observation) = observation.filter(|observation| {
        !observation.historical && observation.sampled_receive_ns == Some(frame.receive_ns)
            && REVIEW_PUBLIC_STREAMS.iter().all(|stream| after.public_sources.get(stream.source())
                .is_some_and(|cursor| !cursor.identified_gap() && cursor.last_receive_ns <= frame.receive_ns))
    }) else {
        return Some(CommandPublicReview::Censored);
    };
    // The left-limit Mark must already be visible and strictly earlier in
    // physical time. Leave it missing on ties or stale evidence.
    let mark = before.official_mark.as_ref()
        .filter(|mark| mark.receive_ns < frame.receive_ns
            && frame.receive_ns - mark.receive_ns <= maximum_age_ns)
        .cloned();
    Some(CommandPublicReview::Arrival {
        through: Watermark { sequence, chain_sha256: mm_core::journal::hex(hash) },
        receive_ns: frame.receive_ns, mark, event: tag,
        aggregate: aggregate.cloned(), transaction_ms: observation.transaction_ms,
        confirmed_through: None,
    })
}

impl AttemptedCommandForecast {
    fn order_id(&self) -> Option<u64> {
        self.context.previous.as_ref().or(self.context.requested.as_ref()).map(|quote| quote.key.id)
    }

    fn confirmed_review(&self) -> Option<&Watermark> {
        match self.public_review.as_ref()? {
            CommandPublicReview::Horizon { confirmed_through, .. }
            | CommandPublicReview::Arrival { confirmed_through: Some(confirmed_through), .. } =>
                Some(confirmed_through),
            _ => None,
        }
    }

    fn capture(
        before: &State, intent: &mm_core::engine::Intent, sequence: u64, hash: &[u8; 32],
    ) -> Option<Self> {
        let record = before.last_decision.as_deref()?;
        let certificate = intent.decision_certificate.as_ref()?;
        let attempted_ns = intent.attempted_ns?;
        let [command] = record.plan.commands.as_slice() else { return None };
        let selected = record.decision.chosen()?;
        let context = selected.command_forecast_context.as_ref()?;
        let predicted = selected.command_fill_forecast?;
        if record.certificate.as_ref() != Some(certificate) || command != &intent.command
            || context.deadline_ns != record.decision.review_ns
            || attempted_ns < record.decision.now_ns || attempted_ns >= context.deadline_ns
        {
            return None;
        }
        Some(Self {
            source_sequence: record.sequence,
            source_ns: record.decision.now_ns,
            attempted_ns,
            attempt_through: Watermark { sequence, chain_sha256: mm_core::journal::hex(hash) },
            certificate: certificate.clone(),
            context: context.clone(),
            predicted,
            public_review: None,
            horizon_mark: None,
            booked_atoms_at_attempt: if let Some(previous) = &context.previous {
                let order = before.orders.get(&previous.key.id)?;
                // A prepared Amend may already carry the new local generation.
                // Its booked cumulative amount is still the old order's amount.
                previous.total_lots.checked_sub(previous.remaining_lots)
                    .and_then(|filled| filled.checked_mul(context.lot_atoms))
                    .filter(|&filled| filled == order.order.filled)
            } else {
                Some(0)
            },
            attempt_clock: before.authority_sources.get("/fapi/v1/time")
                .filter(|_| !before.authority_faults.contains_key("/fapi/v1/time")).cloned(),
            realized: None,
        })
    }

    fn realized_at(
        &self, command_id: u64, state: &State, service: &MakerAggregateService, through: &Watermark,
    ) -> Option<CommandReviewLabel> {
        use mm_core::control::kernel::EventTag;
        let confirmed = self.confirmed_review()?;
        let arrival = match self.public_review.as_ref()? {
            CommandPublicReview::Arrival { mark, event, aggregate, transaction_ms, receive_ns, .. } =>
                Some((mark.as_ref(), *event, aggregate.as_ref(), *transaction_ms, *receive_ns)),
            _ => None,
        };
        if through.sequence < confirmed.sequence {
            return None;
        }
        let intent = state.commands.get(&command_id)?;
        let receipt = intent.receipt.as_ref()?;
        let previous = self.context.previous.as_ref();
        let requested = self.context.requested.as_ref();
        let (terminal_quote, effective_ms, is_post) = match (&intent.command.action, receipt.outcome) {
            (Action::Post { key, .. }, _) => {
                let quote = requested.filter(|quote| &quote.key == key)?;
                (quote, receipt.effective_ms, true)
            }
            (Action::Cancel { key }, _) => {
                let quote = previous.filter(|quote| &quote.key == key)?;
                (quote, None, false)
            }
            (Action::Amend { key, new_generation, .. }, ReceiptOutcome::Accepted) => {
                previous.filter(|quote| &quote.key == key)?;
                let quote = requested.filter(|quote| quote.key.id == key.id
                    && quote.key.generation == *new_generation)?;
                (quote, Some(receipt.effective_ms?), false)
            }
            (Action::Amend { key, .. }, _) => {
                let quote = previous.filter(|quote| &quote.key == key)?;
                (quote, None, false)
            }
            _ => return None,
        };
        let order_key = &terminal_quote.key;
        // Explicit rejection of a new Post means there was no venue order.
        let rejected_post = matches!(&intent.command.action, Action::Post { .. })
            && intent.status == CommandStatus::Rejected && receipt.outcome == ReceiptOutcome::Rejected
            && receipt.filled == 0;
        let mark = match self.public_review.as_ref()? {
            CommandPublicReview::Arrival { mark, .. } | CommandPublicReview::Horizon { mark, .. } => mark,
            _ => return None,
        };
        let mark_change_atoms = command_review_mark_change(mark.as_ref(), self.context.source_mark_atoms);
        let mut label = CommandReviewLabel {
            through: through.clone(), fill_lots: 0, mark_change_atoms,
            ledger_trade_id: None, second_ledger_trade_id: None, filled_generation: None,
            fee_atoms: 0, fee_residual: 0,
        };
        if rejected_post {
            return Some(label);
        }
        let order = state.orders.get(&order_key.id)?;
        if !order.order.terminal || order.order.pending != mm_core::orders::Pending::None
            || order.reduce_only || order.generation != order_key.generation
        {
            return None;
        }
        let terminal = state.terminal_report(order_key.id).ok()??;
        if &terminal.order != order_key || terminal.total != order.order.total
            || terminal.filled != order.order.filled
        {
            return None;
        }
        let booked_at_attempt = self.booked_atoms_at_attempt?;
        // Zero across the entire remaining order lifetime proves zero at
        // either public endpoint, independently of the terminal receipt time.
        if terminal.filled == booked_at_attempt {
            return Some(label);
        }
        let incremental_atoms = terminal.filled.checked_sub(booked_at_attempt)?;
        if incremental_atoms <= 0 || self.context.lot_atoms <= 0 || mark_change_atoms.is_none()
            || (is_post && receipt.outcome != ReceiptOutcome::Accepted)
        {
            return None;
        }
        let (_, EventTag::AggregateTrade { .. }, Some(aggregate), Some(transaction_ms), receive_ns) = arrival? else {
            return None;
        };
        let mut quantity_atoms = 0_i64;
        let mut generation = None;
        for fill in service.matched_endpoints(aggregate).filter(|fill| fill.order_id == order_key.id) {
            let trade = state.ledger.recorded_trade(fill.ledger_trade_id)?;
            let execution_ms = trade.execution_ms?;
            let fill_generation = fill.generation?;
            if trade.native_trade_id != Some(fill.native_id) || execution_ms > transaction_ms
                || generation.is_some_and(|first| first != fill_generation)
            {
                return None;
            }
            let after_effect = match (is_post, effective_ms) {
                (true, Some(entry)) if execution_ms >= entry => true,
                (true, _) => return None,
                (false, Some(amended_at)) if execution_ms != amended_at => execution_ms > amended_at,
                (false, Some(_)) => return None,
                (false, None) => false,
            };
            let quote = if after_effect { requested? } else { previous? };
            if fill_generation != quote.key.generation
                || trade.price != quote.price_ticks.checked_mul(self.context.tick_atoms)?
            {
                return None;
            }
            if !is_post {
                // A resting order can have a delayed fill from before the
                // source cut. The aggregate's receive time alone cannot date it.
                let (lower, _) = self.attempt_clock.as_ref()?
                    .exchange_transaction_time_range(execution_ms, receive_ns)?;
                if lower <= self.source_ns {
                    return None;
                }
            }
            generation = Some(fill_generation);
            quantity_atoms = quantity_atoms.checked_add(fill.quantity_atoms)?;
            label.fee_atoms = label.fee_atoms.checked_add(trade.fee?)?;
            label.fee_residual = label.fee_residual.checked_add(trade.fee_residual)?;
            if label.ledger_trade_id.is_none() {
                label.ledger_trade_id = Some(trade.id);
            } else {
                label.second_ledger_trade_id = Some(trade.id);
            }
        }
        // The terminal report must account for the full increase. Interior
        // native IDs and fills of multiple generations remain unlabelled.
        if quantity_atoms != incremental_atoms
            || quantity_atoms > aggregate.normal_quantity.unwrap_or(aggregate.quantity)
            || quantity_atoms % self.context.lot_atoms != 0
        {
            return None;
        }
        label.filled_generation = generation;
        label.fill_lots = quantity_atoms / self.context.lot_atoms;
        Some(label)
    }
}

/// A bounded window indexed at durable attempt time. Receipt arrival order
/// never determines which attempts belong to the window.
#[derive(Default, Clone, Serialize, Deserialize)]
struct DecisionCommandAttempts {
    order: VecDeque<u64>,
    outcomes: BTreeMap<u64, DecisionCommandOutcome>,
    evicted: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    attempted_forecasts: BTreeMap<u64, Arc<AttemptedCommandForecast>>,
}

impl DecisionCommandAttempts {
    fn begin(&mut self, id: u64) -> Option<(u64, Option<u64>)> {
        if self.outcomes.contains_key(&id) {
            return None;
        }
        let mut evicted = None;
        if self.order.len() >= MAX_FILL_OUTCOMES
            && let Some(oldest) = self.order.pop_front()
        {
            self.outcomes.remove(&oldest);
            let order_id = self.attempted_forecasts.remove(&oldest).and_then(|forecast| forecast.order_id());
            self.evicted = self.evicted.saturating_add(1);
            evicted = Some((oldest, order_id));
        }
        self.order.push_back(id);
        self.outcomes.insert(id, DecisionCommandOutcome::Unresolved { receipt_seconds: None });
        evicted
    }

    fn band(&self) -> Result<f64> {
        let total = self.outcomes.len() as u64;
        if total == 0 {
            return Ok(1.0);
        }
        let start = i128::from(self.evicted);
        // Spend the command-family error over three CDFs, two terminal
        // shares, two tails, and every window start and length. Each
        // index uses the telescoping weight 1 / ((i + 1)(i + 2)).
        let threshold = touch_log_threshold(total)?
            .add(Interval::point(10.0 / 8.0).ln()?)?
            .add(Interval::from_integer(start + 1).ln()?)?
            .add(Interval::from_integer(start + 2).ln()?)?;
        Ok(threshold.div_positive(Interval::from_integer(i128::from(total)).scale(2.0)?)?
            .sqrt()?.upper)
    }

    fn share(&self, complete: usize, censored: usize, band: f64) -> Result<Interval> {
        if self.outcomes.is_empty() {
            return Interval::new(0.0, 1.0);
        }
        let counts = Interval::new(
            Interval::from_integer(complete as i128).lower,
            Interval::from_integer((complete + censored) as i128).upper,
        )?;
        counts.div_positive(Interval::from_integer(self.outcomes.len() as i128))?
            .add(Interval::new(-band, band)?)?.probability()
    }

    fn terminal_share(&self, outcome: fn(&DecisionCommandOutcome) -> bool) -> Result<Interval> {
        let complete = self.outcomes.values().filter(|status| outcome(status)).count();
        let censored = self.outcomes.values()
            .filter(|status| matches!(status, DecisionCommandOutcome::Unresolved { .. })).count();
        self.share(complete, censored, self.band()?)
    }
}

/// Bound the complete-data empirical CDF before applying a uniform band.
/// Unresolved and untimed observations can contribute to the upper end only.
fn confirmation_latency_law(
    samples: &[DecisionCommandAttempts; 3],
) -> Result<mm_core::control::model::ConfirmationLatencyLaw> {
    use mm_core::control::model::{ConfirmationLatencyLaw, ConfirmationLatencyPoint};
    let mut law = ConfirmationLatencyLaw::default();
    law.amend_termination = Some(samples[2].terminal_share(
        |status| matches!(status, DecisionCommandOutcome::Terminated),
    )?);
    for (operation, observations) in samples.iter().enumerate() {
        use DecisionCommandOutcome::{Accepted, Unresolved};
        let mut confirmed: Vec<f64> = observations.outcomes.values().filter_map(|status| match status {
            Accepted { confirmation_seconds } => *confirmation_seconds,
            _ => None,
        }).collect();
        if confirmed.is_empty() {
            continue;
        }
        let censored = observations.outcomes.values().filter(|status| {
            matches!(status, Unresolved { .. } | Accepted { confirmation_seconds: None })
        }).count();
        confirmed.sort_by(f64::total_cmp);
        let band = observations.band()?;
        let levels = (1.0 / band).ceil().min(confirmed.len() as f64).max(1.0) as usize;
        let mut points: Vec<ConfirmationLatencyPoint> = Vec::with_capacity(levels);
        for level in 1..=levels {
            let rank = (level * confirmed.len()).div_ceil(levels);
            let seconds = confirmed[rank - 1];
            if points.last().is_some_and(|point| point.seconds >= seconds) {
                continue;
            }
            let at_or_below = confirmed.partition_point(|sample| *sample <= seconds);
            points.push(ConfirmationLatencyPoint {
                seconds,
                confirmed: observations.share(at_or_below, censored, band)?,
            });
        }
        law.operations[operation] = points;
    }
    law.validate()?;
    Ok(law)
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

#[derive(Default, Serialize, Deserialize, Clone)]
struct CommandEffectObservations {
    rejected: u64,
    /// One timing observation per command, including later exchange-time evidence.
    accepted_by_command: BTreeMap<u64, Option<[u64; 2]>>,
    terminated_by_command: BTreeMap<u64, Option<[u64; 2]>>,
}

impl CommandEffectObservations {
    fn consume(
        &mut self, id: u64, status: CommandStatus, outcome: Option<ReceiptOutcome>,
        bound: Option<[u64; 2]>,
    ) {
        if status == CommandStatus::Rejected {
            self.rejected = self.rejected.saturating_add(1);
            return;
        }
        let samples = match outcome {
            Some(ReceiptOutcome::Accepted) => &mut self.accepted_by_command,
            Some(ReceiptOutcome::AmendCancelled) => &mut self.terminated_by_command,
            _ => return,
        };
        let bound = bound.filter(|&[lower, upper]| lower <= upper);
        let sample = samples.entry(id).or_default();
        if let Some(bound) = bound {
            *sample = Some(bound);
        }
        while samples.len() > MAX_FILL_OUTCOMES {
            samples.pop_first();
        }
    }
}

#[derive(Default, Serialize, Deserialize, Clone)]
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
    /// Historical completion-ordered samples retained for checkpoint recovery.
    #[serde(default, rename = "decision_confirmations")]
    _legacy_decision_confirmations: [VecDeque<(Option<f64>, bool)>; 3],
    /// Post, Cancel, Amend, indexed at the durable send attempt.
    #[serde(default)]
    decision_command_attempts: [DecisionCommandAttempts; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_public_review_change: Option<u64>,
    #[serde(skip)]
    pending_public_reviews: BTreeSet<(usize, u64)>,
    #[serde(skip)]
    // The order index is rebuilt from retained confirmed forecasts, so
    // unrelated execution increments never visit unresolved labels.
    pending_command_labels: BTreeMap<u64, BTreeSet<(usize, u64)>>,
    #[serde(default)]
    maker_aggregate_service: MakerAggregateService,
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
#[derive(Default, Serialize, Deserialize, Clone)]
struct MarkoutWindow {
    started_ns: Option<u64>,
    evicted_fill_through_ns: Option<u64>,
    rows: VecDeque<WindowMarkout>,
}

#[derive(Serialize, Deserialize, Clone)]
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
    fn observe(&mut self, markout: MarkoutIncrement) {
        let MarkoutIncrement { trade_id, fill_upper_ns, horizon_ms, official, result } = markout;
        let (price, displayed_exit, reason) = match result {
            MarkoutResult::Observed { mark_price, mid_price, displayed_exit, .. } => (
                if official { mark_price.map(|price| price as f64) } else { mid_price },
                displayed_exit.map(|price| price as f64),
                None,
            ),
            MarkoutResult::Unavailable(reason) => (None, None, Some(reason.to_owned())),
        };
        if self.rows.len() >= MAX_FILL_OUTCOMES && let Some(row) = self.rows.pop_front() {
            self.evicted_fill_through_ns = Some(self.evicted_fill_through_ns.unwrap_or(0).max(row.fill_upper_ns));
        }
        self.rows.push_back(WindowMarkout {
            trade_id, fill_upper_ns, horizon_ms, official, price, displayed_exit, reason,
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

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct MarkoutStatistics {
    mature: u64,
    unavailable: u64,
    signed_price_delta_atoms: i128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    official_bps: Option<MarkoutBps>,
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct BboMarkoutStatistics {
    mid_bps: MarkoutBps,
    displayed_exit_bps: MarkoutBps,
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct MarkoutBps {
    observed: u64,
    unavailable: u64,
    gross_bps_sum: f64,
    fee_observed: u64,
    after_fill_fee_bps_sum: f64,
}

impl MarkoutBps {
    fn observe(&mut self, price: Option<f64>, execution: Option<(i64, i64)>) -> Option<f64> {
        let observation = price.zip(execution)
            .filter(|&(_, (fill, side))| fill > 0 && matches!(side, -1 | 1));
        let Some((price, (fill, side))) = observation else {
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
    fn observe_command_review(
        &mut self, before: &State, event: &Event, after: &State, sequence: u64,
        hash: &[u8; 32], maximum_age_ns: u64, changed_orders: &mut BTreeSet<u64>,
    ) {
        self.last_public_review_change.get_or_insert(before.sequence);
        let interrupted = command_review_interrupted(before, event, after);
        let observed = if interrupted {
            Some(CommandPublicReview::Censored)
        } else {
            command_review_arrival(before, event, after, sequence, hash, maximum_age_ns)
        };
        if observed.is_some() {
            self.last_public_review_change = Some(after.sequence);
        }
        let public_receipt = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
                if REVIEW_PUBLIC_STREAMS.iter().any(|stream| stream.source() == frame.source)
                    && before.source_sequences.get(&frame.source) != after.source_sequences.get(&frame.source)
                => Some(after.public_sources.get(&frame.source)
                    .and_then(|cursor| cursor.last.as_ref())
                    .and_then(|observation| observation.sampled_receive_ns)
                    .unwrap_or(frame.receive_ns).min(frame.receive_ns)),
            _ => None,
        };
        let attempts = &mut self.decision_command_attempts;
        let pending_labels = &mut self.pending_command_labels;
        let mut confirmation = None;
        self.pending_public_reviews.retain(|&(operation, id)| {
            let Some(forecast) = attempts[operation].attempted_forecasts.get_mut(&id) else {
                return false;
            };
            let mut enqueue_label = |forecast: &AttemptedCommandForecast| {
                if let Some(order_id) = forecast.order_id() {
                    pending_labels.entry(order_id).or_default().insert((operation, id));
                    changed_orders.insert(order_id);
                }
            };
            match forecast.public_review.as_ref() {
                Some(CommandPublicReview::Pending) => {
                    let deadline_ns = forecast.context.deadline_ns;
                    if interrupted || after.clock_ns > deadline_ns.saturating_add(maximum_age_ns) {
                        Arc::make_mut(forecast).public_review = Some(CommandPublicReview::Censored);
                        return false;
                    }
                    match &observed {
                        Some(arrival @ CommandPublicReview::Arrival { receive_ns, .. })
                            if *receive_ns > forecast.attempted_ns && *receive_ns < deadline_ns =>
                        {
                            Arc::make_mut(forecast).public_review = Some(arrival.clone());
                            return true;
                        }
                        Some(CommandPublicReview::Arrival { receive_ns, .. }) if *receive_ns > deadline_ns => {}
                        Some(_) => {
                            Arc::make_mut(forecast).public_review = Some(CommandPublicReview::Censored);
                            return false;
                        }
                        None => {}
                    }
                    // Freeze the deadline's left-limit observation when the
                    // Mark stream first advances beyond it. The other streams
                    // can confirm the horizon after several more Mark updates.
                    if !command_review_stream_crossed(before, PublicStream::Mark, deadline_ns)
                        && command_review_stream_crossed(after, PublicStream::Mark, deadline_ns)
                    {
                        let mark = before.official_mark.as_ref().filter(|mark| {
                            mark.receive_ns < deadline_ns && deadline_ns - mark.receive_ns <= maximum_age_ns
                                && before.public_sources.get(PublicStream::Mark.source())
                                    .is_some_and(|cursor| !cursor.identified_gap()
                                        && cursor.last_receive_ns == mark.receive_ns
                                        && cursor.last.as_ref().is_some_and(|last| !last.historical
                                            && last.sampled_receive_ns == Some(mark.receive_ns)))
                        });
                        if let Some(mark) = mark {
                            Arc::make_mut(forecast).horizon_mark = Some(mark.clone());
                        }
                    }
                    if public_receipt.is_none() || !command_review_crossed(after, deadline_ns) {
                        return true;
                    }
                    let forecast = Arc::make_mut(forecast);
                    forecast.public_review = Some(CommandPublicReview::Horizon {
                        mark: forecast.horizon_mark.take(),
                        confirmed_through: confirmation.get_or_insert_with(|| Watermark {
                            sequence, chain_sha256: mm_core::journal::hex(hash),
                        }).clone(),
                    });
                    enqueue_label(forecast);
                    false
                }
                Some(CommandPublicReview::Arrival { receive_ns, confirmed_through: None, .. }) => {
                    if interrupted
                        || after.clock_ns > receive_ns.saturating_add(maximum_age_ns)
                        || public_receipt.is_some_and(|received| received <= *receive_ns)
                    {
                        Arc::make_mut(forecast).public_review = Some(CommandPublicReview::Censored);
                        return false;
                    }
                    if public_receipt.is_none() || !command_review_crossed(after, *receive_ns) {
                        return true;
                    }
                    if let Some(CommandPublicReview::Arrival { confirmed_through, .. }) =
                        Arc::make_mut(forecast).public_review.as_mut()
                    {
                        *confirmed_through = Some(confirmation.get_or_insert_with(|| Watermark {
                            sequence, chain_sha256: mm_core::journal::hex(hash),
                        }).clone());
                        enqueue_label(forecast);
                    }
                    false
                }
                _ => false,
            }
        });
    }

    fn mature_command_labels(
        &mut self, after: &State, sequence: u64, hash: &[u8; 32], changed_orders: BTreeSet<u64>,
    ) {
        let attempts = &mut self.decision_command_attempts;
        let service = &self.maker_aggregate_service;
        let mut through = None;
        for order_id in changed_orders {
            let std::collections::btree_map::Entry::Occupied(mut entry) = self.pending_command_labels.entry(order_id) else {
                continue;
            };
            let pending = entry.get_mut();
            pending.retain(|&(operation, id)| {
                let Some(forecast) = attempts[operation].attempted_forecasts.get_mut(&id) else {
                    return false;
                };
                let cut = through.get_or_insert_with(|| Watermark {
                    sequence, chain_sha256: mm_core::journal::hex(hash),
                });
                if let Some(label) = forecast.realized_at(id, after, service, cut) {
                    Arc::make_mut(forecast).realized = Some(label);
                    return false;
                }
                true
            });
            if pending.is_empty() {
                entry.remove();
            }
        }
    }

    fn markout_series(&mut self, series: MarkoutSeries) -> Option<&mut MarkoutBps> {
        match series {
            MarkoutSeries::Official(i) => Some(self.markouts.get_mut(i)?.official_bps.get_or_insert_with(Default::default)),
            MarkoutSeries::Mid(i) => Some(&mut self.bbo_markouts.get_or_insert_with(Default::default).get_mut(i)?.mid_bps),
            MarkoutSeries::DisplayedExit(i) => Some(&mut self.bbo_markouts.get_or_insert_with(Default::default).get_mut(i)?.displayed_exit_bps),
        }
    }

    fn observe_markout(
        &mut self, series: MarkoutSeries, price: Option<f64>, markout: MarkoutIncrement, state: &State,
    ) {
        let execution = match markout.result {
            MarkoutResult::Observed { fill_price, side, .. } => Some((fill_price, side)),
            MarkoutResult::Unavailable(_) => None,
        };
        let Some(gross_bps) = self.markout_series(series).and_then(|stats| stats.observe(price, execution)) else {
            return;
        };
        let Some(trade) = state.ledger.recorded_trade(markout.trade_id) else {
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

    fn consume(
        &mut self, increment: ExecutionIncrement<'_>, before: &State, state: &State,
        sequence: u64, hash: &[u8; 32],
    ) {
        let clock_ns = state.clock_ns;
        match increment {
            ExecutionIncrement::Command {
                id, intent, created, timing_revision, confirmation_receive_ns, effect_delay_ns,
            } => {
                use CommandStatus::{Abandoned, Attempted, Confirmed, Rejected, Unknown};
                let status = intent.status;
                let operation = match &intent.command.action {
                    Action::Post { .. } => Some(0),
                    Action::Cancel { .. } => Some(1),
                    Action::Amend { .. } => Some(2),
                    Action::Reduce { .. } => None,
                };
                let outcome = intent.receipt.as_ref().map(|receipt| receipt.outcome);
                let attempted = intent.attempted_ns;
                if (status == Confirmed || (!timing_revision && status == Rejected))
                    && attempted.is_some() && let Some(operation) = operation
                {
                    self.command_races[operation].consume(id, status, outcome, effect_delay_ns);
                }
                if let Some(operation) = operation
                    && let Some(certificate) = &intent.decision_certificate
                {
                    let attempts = &mut self.decision_command_attempts[operation];
                    if status == Attempted {
                        if let Some((evicted, order_id)) = attempts.begin(id) {
                            self.pending_public_reviews.remove(&(operation, evicted));
                            if let Some(order_id) = order_id
                                && let std::collections::btree_map::Entry::Occupied(mut entry) =
                                    self.pending_command_labels.entry(order_id)
                            {
                                entry.get_mut().remove(&(operation, evicted));
                                if entry.get().is_empty() {
                                    entry.remove();
                                }
                            }
                        }
                        if let Some(mut forecast) = AttemptedCommandForecast::capture(before, intent, sequence, hash) {
                            if self.last_public_review_change.is_some_and(|cut| cut <= forecast.source_sequence) {
                                forecast.public_review = Some(CommandPublicReview::Pending);
                                self.pending_public_reviews.insert((operation, id));
                            } else {
                                forecast.public_review = Some(CommandPublicReview::Censored);
                            }
                            attempts.attempted_forecasts.insert(id, Arc::new(forecast));
                        }
                    }
                    if let Some(sample) = attempts.outcomes.get_mut(&id)
                        && let DecisionCommandOutcome::Unresolved { receipt_seconds } = sample
                    {
                        // Retain the acquisition time of a deferred receipt,
                        // but use its result only after Core resolves it.
                        if outcome == Some(ReceiptOutcome::Accepted) && receipt_seconds.is_none() {
                            *receipt_seconds = confirmation_receive_ns
                                .filter(|&received| attempted.is_some_and(|sent| sent <= received))
                                .and_then(|received| received.checked_sub(certificate.checked_ns))
                                .map(|elapsed| elapsed as f64 / 1e9);
                        }
                        let resolved = match (status, outcome) {
                            (Confirmed, Some(ReceiptOutcome::Accepted)) => {
                                DecisionCommandOutcome::Accepted { confirmation_seconds: *receipt_seconds }
                            }
                            (Confirmed, Some(ReceiptOutcome::AmendCancelled)) => DecisionCommandOutcome::Terminated,
                            (Rejected, Some(ReceiptOutcome::Rejected)) => DecisionCommandOutcome::Rejected,
                            _ => *sample,
                        };
                        *sample = resolved;
                    }
                }
                if timing_revision {
                    return;
                }
                let terminated = outcome == Some(ReceiptOutcome::AmendCancelled);
                if status == Confirmed && let Some(attempted) = attempted {
                    let samples = match operation {
                        Some(0) => Some(&mut self.timed_post_confirmations),
                        Some(1) => Some(&mut self.timed_cancel_confirmations),
                        Some(2) if terminated => {
                            self.amendments_terminated = self.amendments_terminated.saturating_add(1);
                            None
                        }
                        Some(2) => Some(&mut self.timed_amend_confirmations),
                        _ => None,
                    };
                    if let Some(samples) = samples {
                        match confirmation_receive_ns.and_then(|received| received.checked_sub(attempted)) {
                            Some(elapsed) => retain_execution_sample(samples, elapsed as f64 / 1e9),
                            None => self.confirmations_without_acquisition_time =
                                self.confirmations_without_acquisition_time.saturating_add(1),
                        }
                    }
                }
                if status == Unknown {
                    self.unresolved_attempts = self.unresolved_attempts.saturating_add(1);
                }
                if created && let Action::Post { key, .. } = &intent.command.action {
                    self.attempts.insert(id, (key.id, 0));
                }
                match status {
                    Attempted => {
                        if let Some(entry) = self.attempts.get_mut(&id) {
                            entry.1 = attempted.unwrap_or(clock_ns);
                            self.attempts_total += 1;
                        }
                    }
                    Confirmed => {
                        if let Some((order_id, attempted_ns)) = self.attempts.remove(&id)
                            && attempted_ns > 0 && clock_ns >= attempted_ns
                            && let Some(track) = self.tracks.get_mut(&order_id)
                        {
                            track.resting_ns.get_or_insert(clock_ns);
                        }
                    }
                    Rejected | Abandoned => {
                        if self.attempts.remove(&id).is_some() && status == Rejected {
                            self.rejections += 1;
                        }
                    }
                    _ => {}
                }
            }
            ExecutionIncrement::Order { id, terminal, total, filled } => {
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
            ExecutionIncrement::Fill { order_id, quantity } => {
                self.fills = self.fills.saturating_add(1);
                if self.tracks.get(&order_id).is_some_and(|track| quantity < track.total_atoms) {
                    self.partial_fills = self.partial_fills.saturating_add(1);
                }
            }
            ExecutionIncrement::Aggregate(trade) => self.maker_aggregate_service.aggregate(trade, state.sequence),
            ExecutionIncrement::MakerFill(fill) => self.maker_aggregate_service.maker_fill(fill),
            ExecutionIncrement::Markout(markout) => {
                self.markout_window.observe(markout);
                let (mark, mid, exit) = match markout.result {
                    MarkoutResult::Observed { mark_price, mid_price, displayed_exit, .. } => {
                        (mark_price, mid_price, displayed_exit.map(|price| price as f64))
                    }
                    MarkoutResult::Unavailable(_) => (None, None, None),
                };
                if !markout.official {
                    let Some(index) = mm_core::learning::BBO_MARKOUT_HORIZONS_MS.iter()
                        .position(|&horizon| markout.horizon_ms == horizon)
                    else { return };
                    self.observe_markout(MarkoutSeries::Mid(index), mid, markout, state);
                    self.observe_markout(MarkoutSeries::DisplayedExit(index), exit, markout, state);
                    return;
                }
                let Some(index) = mm_core::learning::MARKOUT_HORIZONS_S.iter()
                    .position(|&horizon| markout.horizon_ms == horizon * 1_000)
                else { return };
                self.observe_markout(MarkoutSeries::Official(index), mark.map(|price| price as f64), markout, state);
                let statistics = &mut self.markouts[index];
                if let Some(mark) = mark
                    && let MarkoutResult::Observed { fill_price, side, .. } = markout.result
                {
                    statistics.mature = statistics.mature.saturating_add(1);
                    let delta = (i128::from(mark) - i128::from(fill_price)) * i128::from(side.signum());
                    statistics.signed_price_delta_atoms =
                        statistics.signed_price_delta_atoms.saturating_add(delta);
                } else {
                    statistics.unavailable = statistics.unavailable.saturating_add(1);
                }
            }
        }
    }
    fn law(&self, market: &MarketStatistics, through: Watermark) -> Result<ExecutionLaw> {
        let exposure = market.touch_exposure_seconds;
        if !exposure.is_finite() || exposure <= 0.0 {
            return Err("touch statistics lack covered BBO exposure".into());
        }
        Ok(ExecutionLaw {
            historical_service_fraction: None,
            touch_shift_rates: [
                touch_rate(market.touch_shifts[0], exposure)?,
                touch_rate(market.touch_shifts[1], exposure)?,
            ],
            touch_shift_up_fraction: [
                binomial_fraction(market.touch_shift_up[0], market.touch_shifts[0])?,
                binomial_fraction(market.touch_shift_up[1], market.touch_shifts[1])?,
            ],
            post_rejection: Some(self.decision_command_attempts[0].terminal_share(
                |status| matches!(status, DecisionCommandOutcome::Rejected),
            )?),
            confirmation_latency: Some(confirmation_latency_law(&self.decision_command_attempts)?),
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
#[derive(Default, Serialize, Deserialize, Clone)]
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

fn local_mark_risk(
    official_mark: &super::public_learner::official_mark::Learning,
    state: &State, model: &Model, through: &Watermark, end: u64,
) -> Result<mm_core::control::mark_risk::OfficialMarkRiskEvidence> {
    use mm_core::control::mark_risk::{MarkClock, MarkVariation, OfficialMarkRiskEvidence};
    let (rate, law) = official_mark.local_rate(state, &model.market, through)?;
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
            drift_ticks_per_second: None,
            fill_markout_ticks: None,
        },
    })
}

/// Compare a forecast already committed before settlement to the public
/// settled rate. A late history refresh can label the immediately prior
/// schedule after the stream has advanced to the next one.
#[derive(Default, Serialize, Deserialize, Clone)]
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
    fn prediction(
        &self, state: &State, through: &Watermark, minimum: u64,
    ) -> Option<mm_core::facts::LocalFundingPrediction> {
        let forecast = state.funding_forecast.as_ref()?;
        let history = state.funding_history.as_ref()?;
        let last = history.latest_regular?;
        let mut covered = self.latest.iter().chain(self.scored.iter().rev())
            .filter(|pair| through.covers(&pair.actual_through) && through.covers(&pair.forecast.through))
            .peekable();
        if covered.peek()?.actual != last {
            return None;
        }
        let following_ms = history.following_regular_settlement_ms(forecast.next_funding_ms)?;
        let cadence = following_ms - forecast.next_funding_ms;
        let lead = forecast.next_funding_ms.checked_sub(forecast.event_ms)?;
        let mut errors = Vec::new();
        let mut evidence = Vec::new();
        let mut expected = last.settlement_ms;
        for pair in covered {
            if pair.actual.settlement_ms != expected || expected < history.since_ms
                || expected > history.requested_end_ms { break; }
            let old = &pair.forecast.forecast;
            let old_lead = old.next_funding_ms.checked_sub(old.event_ms)?;
            if old_lead.checked_ilog2() == lead.checked_ilog2() {
                errors.push(pair.actual_less_forecast_rate.lower.abs().max(pair.actual_less_forecast_rate.upper.abs()));
                evidence.push(pair);
            }
            expected = match expected.checked_sub(cadence) { Some(previous) => previous, None => break };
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
            rate, evidence_sha256: fingerprint(&("regular-cadence-lead-band-conformal-95-v2",
                through, history, forecast, evidence, rate)).ok()?,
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
    statistics: MarketStatistics,
    execution: ExecutionStatistics,
    #[serde(deserialize_with = "Option::deserialize")]
    continuation_refresh: Option<ContinuationRefresh>,
    pending_markouts: Vec<mm_core::learning::PendingMarkout>,
    #[serde(skip)]
    markout_schedule: Option<mm_core::learning::MarkoutSchedule>,
    windows: OperatingWindows,
    inventory_exits: InventoryExitStatistics,
    #[serde(default)]
    funding_forecast_calibration: FundingForecastCalibration,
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
        let checkpoint_hash = mm_core::journal::hex(&hash);
        if self.execution.last_public_review_change.is_some_and(|cut| cut > state.sequence) {
            return Err("public review boundary lies outside the restored learning cut".into());
        }
        self.execution.pending_command_labels.clear();
        self.execution.pending_public_reviews.clear();
        for (operation, attempts) in self.execution.decision_command_attempts.iter().enumerate() {
            for (id, forecast) in &attempts.attempted_forecasts {
                forecast.attempt_through.validate()?;
                if !attempts.outcomes.contains_key(id)
                    || forecast.attempt_through.sequence > sequence
                    || (forecast.attempt_through.sequence == sequence
                        && forecast.attempt_through.chain_sha256 != checkpoint_hash)
                    || forecast.source_sequence > state.sequence
                {
                    return Err("command forecast attempt lies outside the restored learning cut".into());
                }
                match forecast.public_review.as_ref() {
                    Some(CommandPublicReview::Pending) => {
                        if forecast.horizon_mark.as_ref().is_some_and(|mark| {
                            mark.receive_ns >= forecast.context.deadline_ns || mark.price_atoms <= 0
                        }) {
                            return Err("pending command forecast has an invalid horizon Mark".into());
                        }
                        self.execution.pending_public_reviews.insert((operation, *id));
                    }
                    Some(CommandPublicReview::Arrival { through, receive_ns, mark, confirmed_through, .. }) => {
                        through.validate()?;
                        if through.sequence <= forecast.attempt_through.sequence
                            || through.sequence > sequence
                            || (through.sequence == sequence && through.chain_sha256 != checkpoint_hash)
                            || *receive_ns <= forecast.attempted_ns
                            || *receive_ns >= forecast.context.deadline_ns
                            || mark.as_ref().is_some_and(|mark| mark.receive_ns >= *receive_ns || mark.price_atoms <= 0)
                        {
                            return Err("command forecast review lies outside its attempted review cut".into());
                        }
                        if let Some(confirmation) = confirmed_through {
                            confirmation.validate()?;
                            if confirmation.sequence <= through.sequence || confirmation.sequence > sequence
                                || (confirmation.sequence == sequence
                                    && confirmation.chain_sha256 != checkpoint_hash)
                            {
                                return Err("command forecast confirmation lies outside the restored learning cut".into());
                            }
                        } else {
                            self.execution.pending_public_reviews.insert((operation, *id));
                        }
                    }
                    Some(CommandPublicReview::Horizon { confirmed_through, mark }) => {
                        confirmed_through.validate()?;
                        if confirmed_through.sequence <= forecast.attempt_through.sequence
                            || confirmed_through.sequence > sequence
                            || (confirmed_through.sequence == sequence && confirmed_through.chain_sha256 != checkpoint_hash)
                            || forecast.context.deadline_ns > state.clock_ns
                            || mark.as_ref().is_some_and(|mark| {
                                mark.receive_ns >= forecast.context.deadline_ns || mark.price_atoms <= 0
                            })
                        {
                            return Err("command forecast horizon lies outside the restored learning cut".into());
                        }
                    }
                    Some(CommandPublicReview::Censored) | None => {}
                }
                match (&forecast.realized, forecast.confirmed_review()) {
                    (Some(label), Some(confirmed)) => {
                        label.through.validate()?;
                        if label.through.sequence < confirmed.sequence
                            || (label.through.sequence == confirmed.sequence
                                && label.through.chain_sha256 != confirmed.chain_sha256)
                            || label.through.sequence > sequence
                            || (label.through.sequence == sequence && label.through.chain_sha256 != checkpoint_hash)
                        {
                            return Err("command review label lies outside the restored learning cut".into());
                        }
                        if let Some(CommandPublicReview::Horizon { mark, .. }) = forecast.public_review.as_ref()
                            && label.mark_change_atoms != command_review_mark_change(
                                mark.as_ref(), forecast.context.source_mark_atoms,
                            )
                        {
                            return Err("command review label conflicts with its horizon Mark".into());
                        }
                        label.validate_booked_fills(forecast, state)?;
                    }
                    (Some(_), None) => return Err("command review label has no confirmed endpoint".into()),
                    (None, Some(_)) => {
                        let order_id = forecast.order_id().ok_or("pending command review label has no order")?;
                        self.execution.pending_command_labels.entry(order_id).or_default().insert((operation, *id));
                    }
                    (None, None) => {}
                }
            }
        }
        if let Some(request) = &self.continuation_refresh {
            request.through.validate()?;
            if request.through.sequence > sequence
                || (request.through.sequence == sequence && request.through.chain_sha256 != mm_core::journal::hex(&hash))
                || !state.control.as_deref().map(|snapshot| request.matches_snapshot(snapshot)).transpose()?.unwrap_or(false)
            {
                return Err("continuation refresh does not bind the checkpoint WAL cut and installed snapshot".into());
            }
        }
        if let Some(record) = self.terminal_disposal.as_mut() {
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
        self.previous = Some((sequence, hash));
        Ok(())
    }

    /// The cut of a continuation refresh a Decision requested, if pending.
    pub(super) fn continuation_refresh_through(&self) -> Option<&Watermark> {
        self.continuation_refresh.as_ref().map(|request| &request.through)
    }

    /// The latest observed record.
    pub(super) fn observed(&self) -> Option<(u64, [u8; 32])> {
        self.previous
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
        let maximum_horizon_error_ns = config.public_learning.as_ref()
            .ok_or("execution learning requires a public policy")?.maximum_market_age_ns;
        let authorization = config.core.mandate.operating.as_ref();
        let money_scale = 10_f64.powi(i32::from(config.binding.contract.money_decimals));
        let previous = self.previous;
        self.memory_continuity_interrupted |= matches!(event, Event::Restart | Event::ClockDiscontinuity { .. });
        let execution = &mut self.execution;
        execution.markout_window.started_ns.get_or_insert(before.clock_ns);
        let mut changed_orders = BTreeSet::new();
        execution.observe_command_review(
            before, event, after, sequence, &hash, maximum_horizon_error_ns, &mut changed_orders,
        );
        mm_core::learning::observe_execution_increments(
            before, event, after, &mut self.pending_markouts, &mut self.markout_schedule,
            maximum_horizon_error_ns, |increment| {
                let order_id = match &increment {
                    ExecutionIncrement::Command { intent, .. } => match &intent.command.action {
                        Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => Some(key.id),
                        Action::Reduce { .. } => None,
                    },
                    ExecutionIncrement::Order { id, .. } => Some(*id),
                    ExecutionIncrement::MakerFill(fill) => Some(fill.order_id),
                    _ => None,
                };
                if let Some(order_id) = order_id.filter(|id| execution.pending_command_labels.contains_key(id)) {
                    changed_orders.insert(order_id);
                }
                execution.consume(increment, before, after, sequence, &hash);
            },
        );
        if !execution.pending_command_labels.is_empty() {
            // A terminal report can arrive after Core has already closed the
            // order locally. A later trade revision can supply the missing fee.
            if let Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) = event
                && before.source_sequences.get(&frame.source) != after.source_sequences.get(&frame.source)
            {
                for fact in &frame.facts {
                    if let mm_core::input::Fact::OrderTerminal { order, .. } = fact
                        && execution.pending_command_labels.contains_key(&order.id)
                    {
                        changed_orders.insert(order.id);
                    }
                }
            }
            changed_orders.extend(before.ledger.trade_changes(&after.ledger)
                .filter_map(|(_, trade)| trade.managed_order_id)
                .filter(|id| execution.pending_command_labels.contains_key(id)));
            execution.mature_command_labels(after, sequence, &hash, changed_orders);
        }
        execution.settle_markout_fees(before, after);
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
        self.funding_forecast_calibration.observe(sequence, &hash, before, after)?;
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
    maker_aggregate_service: MakerAggregateSummary,
    attempted_command_forecasts: [usize; 3],
    command_forecasts_with_public_horizon: [usize; 3],
    command_forecasts_with_confirmed_public_arrival: [usize; 3],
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
    amendments_terminated: u64,
    unresolved_attempts: u64,
    windows_completed: usize,
    markout_window_started_ns: Option<u64>,
    markout_evicted_fill_through_ns: Option<u64>,
    retained_window_markouts: Option<BTreeMap<String, WindowMarkoutSummary>>,
    latest_completed_window: Option<&'a CompletedWindow>,
    operating_profit_rate_target: Option<f64>,
    constraints: Option<&'a OperatingConstraints>,
    consecutive_saturated_violations: std::collections::BTreeMap<&'static str, u32>,
    funding_history: Option<&'a mm_core::facts::FundingHistory>,
    funding_forecast_pairs: u64,
    funding_forecasts_evicted_before_label: u64,
    latest_funding_forecast_pair: Option<&'a FundingForecastPair>,
    inventory_exits: &'a InventoryExitStatistics,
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
    model: Option<(Model, String)>,
    /// State sequence at which this solver formed the pending cold-start memory.
    pending_memory_cut: Option<u64>,
    execution_evaluated_cut: Option<(u64, [u8; 32])>,
    renewal_residual: Option<RenewalResidualObservation>,
    inventory_replacement: Option<InventoryReplacementObservation>,
    last_inventory_solve_ns: Option<u64>,
    last_publication: Option<Arc<Publication>>,
}

impl ControlSolver {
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
    ) -> Result<Option<Arc<Publication>>> {
        let mut model = self.model.take();
        let mut pending_memory_cut = self.pending_memory_cut.take();
        let mut execution_evaluated_cut = self.execution_evaluated_cut.take();
        let mut renewal_residual = self.renewal_residual.take();
        let mut inventory_replacement = self.inventory_replacement.take();
        let mut last_inventory_solve_ns = self.last_inventory_solve_ns.take();
        let mut last_publication = self.last_publication.take();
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
            && let Some(installed) = state.model.as_deref()
            && installed.contract_sha256 == contract_sha256
            && Some(installed.expires_ns) == expires_ns
            && state.clock_ns < installed.expires_ns
            && installed.support == public.support
            && last_publication.as_ref().is_none_or(|release| installed.covers_model_evidence(&release.model))
        {
            model = Some((installed.clone(), installed.sha256()?));
        }
        let candidate = incumbent.filter(|candidate| {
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
        if let Some(market) = market
            && let Some(expires_ns) = expires_ns
            && let Some((seq, hash, state)) = &current.position
            && (revised_market.is_some() || execution_evaluated_cut != Some((*seq, *hash)))
        {
            let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
            match current.execution.law(&current.statistics, through.clone()) {
                Ok(execution) => {
                    // Every touch law is an anytime enclosure (its threshold
                    // spends the coverage over all counts at once), so an
                    // earlier law stays a valid enclosure and a refreshed one
                    // only tightens it. The command law (rejection, timing)
                    // changes only with own commands and is taken at once;
                    // the touch laws, which move with every ticker, are
                    // re-estimated at the public publication cadence of
                    // `public_learner::cadence_due` in touch shifts.
                    let unchanged = revised_market.is_none() && previous_model.is_some_and(|previous| {
                        let prior = &previous.execution;
                        execution.same_execution_parameters(prior)
                            || (execution.post_rejection == prior.post_rejection
                                && execution.confirmation_latency == prior.confirmation_latency
                                && !super::public_learner::cadence_due(
                                    execution.evidence.touch_shifts.iter().sum(),
                                    prior.evidence.touch_shifts.iter().sum(),
                                    public.minimum_records,
                                ))
                    });
                    if unchanged {
                        execution_evaluated_cut = Some((*seq, *hash));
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
            // The continuation, its model and the release all stand at the
            // snapshot's cut: the event thread hands over confirmed cuts only.
            let solve_cut = current.position.clone();
            let continuation = authorization.zip(solve_cut.as_ref()).map(|(authorization, (seq, hash, state))| super::resource_pressure::with_solver_memory(|| {
                let through = Watermark { sequence: *seq, chain_sha256: mm_core::journal::hex(hash) };
                let funding_prediction = current.funding_forecast_calibration.prediction(
                    state, &through, authorization.minimum_window_fills,
                );
                let funding = state.funding_horizon_from_facts(m, &through, funding_prediction.as_ref());
                let official_mark = funding.as_ref().map_err(Clone::clone).and_then(|scope|
                    local_mark_risk(official_mark, state, m, &through, scope.operating_end_ns));
                let mark_variation = official_mark.as_ref().ok().and_then(|evidence| match &evidence.variation.clock {
                    mm_core::control::mark_risk::MarkClock::Continuous { ticks_squared_per_second }
                    | mm_core::control::mark_risk::MarkClock::LocalRenewalEstimate { ticks_squared_per_second } =>
                        Some(ticks_squared_per_second.upper),
                    _ => None,
                });
                let terminal = funding.as_ref().map_err(Clone::clone).and_then(|scope|
                    exit_value::rows(state, m, &through, scope, authorization, mark_variation));
                let orders = terminal.as_ref().map_err(Clone::clone).and_then(|(_, rows)| {
                    let funding = funding.as_ref().map_err(Clone::clone)?;
                    order_value::structural_evidence(state, m, &through, funding, rows, authorization, mark_variation)
                });
                let inputs = mm_core::control::snapshot::ContinuationInputs {
                    official_mark,
                    terminal: terminal.as_ref().map(|(scope, rows)| (scope.clone(), rows.as_slice())).map_err(Clone::clone),
                    orders,
                    funding,
                    solver: mm_core::control::snapshot::ContinuationSolverSettings::for_review(
                        authorization, &state.config.contract, usize::try_from(MAX_PUBLICATION_BYTES)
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
                                && let Some(_slot) = super::try_background_work()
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
                        super::try_background_work()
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
                                && let Some(_slot) = super::try_background_work()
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
                last_publication = Some(Arc::new(publication));
            }
        }
        publish(
            status_path,
            &Status {
                contract: &learner_identity,
                wal_sequence: current.position.as_ref().map(|p| p.0),
                execution_fills: current.execution.fills,
                maker_aggregate_service: current.execution.maker_aggregate_service.summary(),
                attempted_command_forecasts: std::array::from_fn(|operation| {
                    current.execution.decision_command_attempts[operation].attempted_forecasts.len()
                }),
                command_forecasts_with_public_horizon: std::array::from_fn(|operation| {
                    current.execution.decision_command_attempts[operation].attempted_forecasts.values()
                        .filter(|forecast| matches!(forecast.public_review, Some(CommandPublicReview::Horizon { .. })))
                        .count()
                }),
                command_forecasts_with_confirmed_public_arrival: std::array::from_fn(|operation| {
                    current.execution.decision_command_attempts[operation].attempted_forecasts.values()
                        .filter(|forecast| matches!(forecast.public_review.as_ref(),
                            Some(CommandPublicReview::Arrival { confirmed_through: Some(_), .. })))
                        .count()
                }),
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
                constraints: current.constraints.as_ref(),
                consecutive_saturated_violations: CONSTRAINTS.into_iter()
                    .zip(current.windows.saturated_violations).collect(),
                funding_history: current.position.as_ref().and_then(|(_, _, state)| state.funding_history.as_ref()),
                funding_forecast_pairs: current.funding_forecast_calibration.matched,
                funding_forecasts_evicted_before_label: current.funding_forecast_calibration.skipped_unlabelled,
                latest_funding_forecast_pair: current.funding_forecast_calibration.latest.as_ref(),
                inventory_exits: &current.inventory_exits,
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
        }
        Ok(())
        })();
        self.model = model;
        self.pending_memory_cut = pending_memory_cut;
        self.execution_evaluated_cut = execution_evaluated_cut;
        self.renewal_residual = renewal_residual;
        self.inventory_replacement = inventory_replacement;
        self.last_inventory_solve_ns = last_inventory_solve_ns;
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
}
