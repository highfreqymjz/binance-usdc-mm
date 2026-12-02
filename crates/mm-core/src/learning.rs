//! Execution statistics and pending markouts derived from committed Core events.
use crate::{
    engine::{Event, Intent, State},
    input::{Fact, PublicStream},
};
use imbl::ordmap::DiffItem;
use serde::{Deserialize, Serialize};

/// Horizons (s) of the official-mark maturity after a fill.
pub const MARKOUT_HORIZONS_S: [u64; 4] = [1, 10, 60, 300];
/// Diagnostic BBO horizons in milliseconds. These never set order lifetimes.
pub const BBO_MARKOUT_HORIZONS_MS: [u64; 5] = [10, 50, 100, 500, 1_000];
/// Diagnostic capacity. Overflow emits unavailable observations.
pub const MAX_PENDING_MARKOUTS: usize = 65_536;

/// A fill waiting for its markouts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingMarkout {
    pub order_id: u64,
    pub trade_id: u64,
    pub side: i64,
    pub price: i64,
    /// Latest possible physical execution time. Every horizon is counted
    /// from this bound so the entire fill-time interval precedes the markout.
    pub filled_ns: u64,
    /// Earliest the fill can have happened on the same clock, from the
    /// exchange's own transaction time and the verified clock-offset bounds.
    /// None: the notification's arrival is all that is known of the instant.
    pub filled_lower_ns: Option<u64>,
    /// Horizons not yet matured.
    pub remaining: Vec<u64>,
    /// Pending BBO horizons in milliseconds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    remaining_bbo: Vec<u64>,
}

#[derive(Clone)]
pub struct MarkoutSchedule {
    official_ns: u64,
    bbo_ns: u64,
    expiry_ns: u64,
}

/// Typed observations produced from an applied Core event and its adjacent
/// states. Command intents are borrowed from the committed after-state.
pub enum ExecutionIncrement<'a> {
    Command {
        id: u64,
        intent: &'a Intent,
        created: bool,
        timing_revision: bool,
        confirmation_receive_ns: Option<u64>,
        effect_delay_ns: Option<[u64; 2]>,
    },
    Order { id: u64, terminal: bool, total: i64, filled: i64 },
    Aggregate(&'a crate::facts::PublicTrade),
    Fill { order_id: u64, quantity: i64 },
    MakerFill(MakerFillIdentity),
    Markout(MarkoutIncrement),
}

/// A booked ordinary Maker fill that can be joined to a public native endpoint.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct MakerFillIdentity {
    pub order_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub ledger_trade_id: u64,
    pub native_id: u64,
    pub observed_at_sequence: u64,
    pub execution_ms: Option<u64>,
    pub side: i64,
    pub price_atoms: i64,
    pub quantity_atoms: i64,
}

/// Public mark of an aggregate with a positively identified Maker fill.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct AggregateServiceMark {
    aggregate_id: u64,
    observed_at_sequence: u64,
    receive_ns: u64,
    aggressor: i8,
    price_atoms: i64,
    total_atoms: i64,
    ordinary_atoms: Option<i64>,
}

/// Bounded join over real provider identities. The committed streams can
/// arrive in either order. Gaps, evictions and interior IDs are unlabeled.
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct MakerAggregateService {
    endpoints: imbl::OrdMap<u64, AggregateServiceMark>,
    pending: imbl::OrdMap<u64, MakerFillIdentity>,
    matched: imbl::OrdMap<u64, (MakerFillIdentity, AggregateServiceMark)>,
    summary: MakerAggregateSummary,
}

#[derive(Default, Clone, Copy, Serialize, Deserialize)]
pub struct MakerAggregateSummary {
    matched_fills: u64,
    with_ordinary_quantity: u64,
    inconsistent_endpoints: u64,
    pending_fills_evicted: u64,
}

impl MakerAggregateService {
    // Retention is an engineering limit, with omissions left unlabeled.
    const CAPACITY: usize = 16_384;

    pub fn aggregate(&mut self, trade: &crate::facts::PublicTrade, observed_at_sequence: u64) {
        let Ok((first, last)) = trade.native_range() else { return };
        let mark = AggregateServiceMark {
            aggregate_id: trade.trade_id,
            observed_at_sequence,
            receive_ns: trade.receive_ns,
            aggressor: trade.side,
            price_atoms: trade.price,
            total_atoms: trade.quantity,
            ordinary_atoms: trade.normal_quantity,
        };
        for endpoint in [Some(first), (last != first).then_some(last)].into_iter().flatten() {
            self.endpoints.insert(endpoint, mark);
            if let Some(fill) = self.pending.remove(&endpoint) {
                self.join(fill, mark);
            }
        }
        while self.endpoints.len() > Self::CAPACITY {
            if let Some((&oldest, _)) = self.endpoints.get_min() {
                self.endpoints.remove(&oldest);
            }
        }
    }

    pub fn maker_fill(&mut self, fill: MakerFillIdentity) {
        if let Some(&mark) = self.endpoints.get(&fill.native_id) {
            self.join(fill, mark);
        } else {
            let fill = Self::retain_generation(self.pending.get(&fill.native_id).copied(), fill);
            self.pending.insert(fill.native_id, fill);
            if self.pending.len() > Self::CAPACITY
                && let Some((&oldest, _)) = self.pending.get_min()
            {
                self.pending.remove(&oldest);
                self.summary.pending_fills_evicted = self.summary.pending_fills_evicted.saturating_add(1);
            }
        }
    }

    fn join(&mut self, fill: MakerFillIdentity, mark: AggregateServiceMark) {
        let upper = mark.ordinary_atoms.unwrap_or(mark.total_atoms);
        if fill.side != -i64::from(mark.aggressor) || fill.price_atoms != mark.price_atoms
            || !(1..=upper).contains(&fill.quantity_atoms)
        {
            self.summary.inconsistent_endpoints = self.summary.inconsistent_endpoints.saturating_add(1);
            return;
        }
        let previous = self.matched.get(&fill.native_id).copied();
        let fill = Self::retain_generation(previous.map(|(existing, _)| existing), fill);
        if self.matched.insert(fill.native_id, (fill, mark)).is_some() {
            return;
        }
        self.summary.matched_fills = self.summary.matched_fills.saturating_add(1);
        if mark.ordinary_atoms.is_some() {
            self.summary.with_ordinary_quantity = self.summary.with_ordinary_quantity.saturating_add(1);
        }
        if self.matched.len() > Self::CAPACITY
            && let Some((&oldest, _)) = self.matched.get_min()
        {
            self.matched.remove(&oldest);
        }
    }

    fn retain_generation(previous: Option<MakerFillIdentity>, mut fill: MakerFillIdentity) -> MakerFillIdentity {
        if let Some(previous) = previous.filter(|previous| {
            previous.order_id == fill.order_id && previous.ledger_trade_id == fill.ledger_trade_id
        }) {
            fill.generation = previous.generation.or(fill.generation);
        }
        fill
    }

    /// A native endpoint is usable only for the exact committed aggregate.
    /// An absent endpoint says nothing about the order's executed quantity.
    pub fn matched_endpoints<'a>(
        &'a self, trade: &'a crate::facts::PublicTrade,
    ) -> impl Iterator<Item = MakerFillIdentity> + 'a {
        trade.native_range().ok().into_iter().flat_map(move |(first, last)| {
            [Some(first), (first != last).then_some(last)].into_iter().flatten()
                .filter_map(move |id| {
                    let (fill, mark) = self.matched.get(&id)?;
                    (mark.aggregate_id == trade.trade_id
                        && mark.receive_ns == trade.receive_ns
                        && mark.aggressor == trade.side
                        && mark.price_atoms == trade.price
                        && mark.total_atoms == trade.quantity
                        && mark.ordinary_atoms == trade.normal_quantity).then_some(*fill)
                })
        })
    }

    pub fn summary(&self) -> MakerAggregateSummary {
        self.summary
    }

}

#[derive(Clone, Copy)]
pub struct MarkoutIncrement {
    pub trade_id: u64,
    pub fill_upper_ns: u64,
    pub horizon_ms: u64,
    pub official: bool,
    pub result: MarkoutResult,
}

#[derive(Clone, Copy)]
pub enum MarkoutResult {
    Observed {
        fill_price: i64,
        side: i64,
        mark_price: Option<i64>,
        mid_price: Option<f64>,
        displayed_exit: Option<i64>,
    },
    Unavailable(&'static str),
}

/// Emit the increments consumed by the control Learner at this Core cut.
pub fn observe_execution_increments<'a>(
    before: &State,
    event: &Event,
    after: &'a State,
    pending: &mut Vec<PendingMarkout>,
    schedule: &mut Option<MarkoutSchedule>,
    maximum_horizon_error_ns: u64,
    mut emit: impl FnMut(ExecutionIncrement<'a>),
) {
    let clock = after.clock_ns;
    if let Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) = event
        && before.last_public_trade != after.last_public_trade
        && let Ok(Some(trade)) = frame.joint_aggregate_trade()
        && let Some(accepted) = after.last_public_trade.as_ref().filter(|accepted| *accepted == trade)
    {
        emit(ExecutionIncrement::Aggregate(accepted));
    }
    let pending_before = pending.len();
    match event {
        Event::Restart | Event::ClockDiscontinuity { .. } | Event::ModelUnavailable { .. } => {
            let reason = match event {
                Event::Restart => "restart_without_certified_physical_time_and_market_continuity",
                Event::ClockDiscontinuity { .. } => "physical_clock_discontinuity",
                _ => "market_coverage_unavailable",
            };
            for p in pending.drain(..) {
                unavailable_markouts(p.trade_id, p.filled_ns,
                                     p.remaining, "official", reason, &mut emit);
                unavailable_markouts(p.trade_id, p.filled_ns,
                                     p.remaining_bbo, "bbo", reason, &mut emit);
            }
        }
        Event::Fill { order_id, generation, trade } => {
            fill_records(before, after, *order_id, *generation, trade.id, None, false, pending, &mut emit)
        }
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if before.source_sequences.get(&frame.source)
                != after.source_sequences.get(&frame.source) =>
        {
            let mut seen_trades = std::collections::BTreeSet::new();
            for fact in &frame.facts {
                match fact {
                    Fact::Fill { order_id, generation, trade } if seen_trades.insert(trade.id) => {
                        fill_records(
                            before,
                            after,
                            *order_id,
                            *generation,
                            trade.id,
                            Some(frame.receive_ns),
                            matches!(frame.source.as_str(), "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE"),
                            pending,
                            &mut emit,
                        );
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let interrupted_reference = |stream: PublicStream| {
        let source = stream.source();
        before.public_sources.get(source).is_some_and(|previous| {
            after.public_sources.get(source).is_none_or(|current| {
                current.epoch != previous.epoch
                    || (!previous.identified_gap() && current.identified_gap())
            })
        })
    };
    let official_interrupted = interrupted_reference(PublicStream::Mark);
    let bbo_interrupted = interrupted_reference(PublicStream::BookTicker);
    if official_interrupted || bbo_interrupted {
        for p in pending.iter_mut() {
            for (interrupted, reference, horizons) in [
                (official_interrupted, "official", &mut p.remaining),
                (bbo_interrupted, "bbo", &mut p.remaining_bbo),
            ] {
                if interrupted {
                    unavailable_markouts(p.trade_id, p.filled_ns,
                                         horizons.drain(..), reference, "reference_continuity_interrupted", &mut emit);
                }
            }
        }
        pending.retain(|p| !p.remaining.is_empty() || !p.remaining_bbo.is_empty());
    }
    let mut refreshed = pending_before != pending.len() || official_interrupted || bbo_interrupted;
    if refreshed {
        *schedule = None;
    }
    let current = schedule.get_or_insert_with(|| markout_schedule(pending, maximum_horizon_error_ns));
    let applied_reference = |stream: PublicStream, receive_ns| {
        let source = stream.source();
        let frame = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) if frame.source == source => frame,
            _ => return false,
        };
        let has_price = frame.facts.iter().any(|fact| match (stream, fact) {
            (PublicStream::Mark, Fact::OfficialMark(mark)) => mark.receive_ns == receive_ns,
            (PublicStream::BookTicker, Fact::Ticker(ticker)) => ticker.receive_ns == receive_ns,
            _ => false,
        });
        has_price && after.public_sources.get(source).is_some_and(|cursor| {
            !cursor.identified_gap()
                && cursor.last_receive_ns == receive_ns
                && before.public_sources.get(source).is_none_or(|previous| {
                    previous.accepted_sha256 != cursor.accepted_sha256
                })
        })
    };
    if let Some(mark) = after.official_mark.as_ref()
        && current.official_ns <= mark.receive_ns
        && applied_reference(PublicStream::Mark, mark.receive_ns)
    {
        markout_records(after, mark.receive_ns, pending, &mut emit, Some(mark.price_atoms), None,
                        maximum_horizon_error_ns);
        refreshed = true;
    }
    if let Some(ticker) = after.last_ticker.as_ref()
        && current.bbo_ns <= ticker.receive_ns
        && applied_reference(PublicStream::BookTicker, ticker.receive_ns)
    {
        markout_records(after, ticker.receive_ns, pending, &mut emit, None, Some(ticker),
                        maximum_horizon_error_ns);
        refreshed = true;
    }
    if clock > current.expiry_ns {
        expire_markouts(clock, pending, maximum_horizon_error_ns, &mut emit);
        refreshed = true;
    }
    if refreshed {
        *schedule = Some(markout_schedule(pending, maximum_horizon_error_ns));
    }
    // Emit the first receipt even if missing fills defer lifecycle resolution.
    // Keep receipt-only revisions separate from command status transitions.
    for change in before.commands.diff(&after.commands) {
        let (id, intent, created, timing_revision) = match change {
            DiffItem::Add(id, intent) => (id, intent, true, false),
            DiffItem::Update { old: (_, old), new: (id, intent) }
                if old.status != intent.status
                    || (old.receipt.is_none() && intent.receipt.is_some())
                    || (old.receipt.as_ref().and_then(|receipt| receipt.effective_ms).is_none()
                        && intent.receipt.as_ref().and_then(|receipt| receipt.effective_ms).is_some()) => {
                    (id, intent, false, old.status == intent.status)
                }
            _ => continue,
        };
        let confirmation_receive_ns = command_result_receive_ns(event, *id);
        let effect_delay_ns = intent.receipt.as_ref()
            .filter(|receipt| receipt.outcome.confirms_command())
            .zip(intent.attempted_ns.zip(confirmation_receive_ns))
            .and_then(|(receipt, (attempt, receive))| {
                command_effect_delay_ns(after, receipt, attempt, receive)
            });
        emit(ExecutionIncrement::Command {
            id: *id, intent, created, timing_revision, confirmation_receive_ns, effect_delay_ns,
        });
    }
    // Order records track changes to the order itself. A change confined to
    // managed metadata does not produce a lifecycle record.
    for change in before.orders.diff(&after.orders) {
        let (id, order) = match change {
            DiffItem::Add(id, order) => (id, order),
            DiffItem::Update { old: (_, old), new: (id, order) }
                if old.order != order.order || old.generation != order.generation => (id, order),
            _ => continue,
        };
        if !order.reduce_only {
            emit(ExecutionIncrement::Order {
                id: *id, total: order.order.total, filled: order.order.filled,
                terminal: order.order.terminal,
            });
        }
    }
}

/// The receive clock of a result matched to this command in the event.
pub fn command_result_receive_ns(event: &Event, id: u64) -> Option<u64> {
    match event {
        Event::ReceiptObserved { receipt, receive_ns } if receipt.command_id == id => Some(*receive_ns),
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if frame.source == "private/ORDER_TRADE_UPDATE"
                && frame.facts.iter().any(|fact| {
                    matches!(fact, Fact::Receipt(receipt) if receipt.command_id == id)
                        || matches!(fact, Fact::OrderTerminal { receipt: Some(receipt), .. }
                            if receipt.command_id == id)
                }) => Some(frame.receive_ns),
        _ => None,
    }
}

/// Exchange-proven effect time, relative to the durable command attempt.
pub fn command_effect_delay_ns(
    state: &State,
    receipt: &crate::engine::Receipt,
    attempt_ns: u64,
    receive_ns: u64,
) -> Option<[u64; 2]> {
    const ENDPOINT: &str = "/fapi/v1/time";
    if state.authority_faults.contains_key(ENDPOINT) {
        return None;
    }
    let (lower, upper) = state.authority_sources.get(ENDPOINT)?
        .exchange_transaction_time_range(receipt.effective_ms?, receive_ns)?;
    Some([lower.saturating_sub(attempt_ns), upper.checked_sub(attempt_ns)?])
}

/// Compare authoritative ledger identities, including late metadata completion.
/// A standalone Core fill has no receive timestamp in its event. Its Core
/// clock is retained for audit, but cannot establish a physical markout label.
fn fill_records<'a>(
    before: &State,
    after: &State,
    order_id: u64,
    generation: Option<u64>,
    trade_id: u64,
    receive_ns: Option<u64>,
    notification: bool,
    pending: &mut Vec<PendingMarkout>,
    emit: &mut dyn FnMut(ExecutionIncrement<'a>),
) {
    let Some(confirmed) = after.ledger.recorded_trade(trade_id) else {
        return;
    };
    let Ok(prior) = before.ledger.lookup_trade(trade_id) else {
        return;
    };
    let has_maker_identity = |trade: &crate::ledger::Trade| {
        trade.maker == Some(true) && trade.managed_order_id == Some(order_id)
            && trade.native_trade_id.is_some()
    };
    let current_order = after.orders.get(&order_id);
    let previous_order = before.orders.get(&order_id);
    let ordinary_order = current_order.or(previous_order).is_some_and(|order| !order.reduce_only);
    let newly_applied_to_order = current_order.is_some_and(|order| order.order.has_trade(trade_id))
        && !previous_order.is_some_and(|order| order.order.has_trade(trade_id));
    // Only the transition that books the fill to this order certifies its
    // generation. The ledger can also retain fills pending that transition.
    let generation = generation.filter(|_| newly_applied_to_order);
    if ordinary_order && has_maker_identity(&confirmed)
        && (generation.is_some() || !prior.as_deref().is_some_and(has_maker_identity))
        && let Some(native_id) = confirmed.native_trade_id
    {
        emit(ExecutionIncrement::MakerFill(MakerFillIdentity {
            order_id,
            generation,
            ledger_trade_id: trade_id,
            native_id,
            observed_at_sequence: after.sequence,
            execution_ms: confirmed.execution_ms,
            side: confirmed.side,
            price_atoms: confirmed.price,
            quantity_atoms: confirmed.quantity,
        }));
    }
    if prior.is_some() {
        return;
    }
    // Use a clock proof already committed before the private notification.
    // The transaction interval's upper end is capped by the actual receipt.
    const CLOCK_ENDPOINT: &str = "/fapi/v1/time";
    let execution_interval = (|| {
        if !notification || before.authority_faults.contains_key(CLOCK_ENDPOINT) {
            return None;
        }
        before.authority_sources.get(CLOCK_ENDPOINT)?
            .exchange_transaction_time_range(confirmed.execution_ms?, receive_ns?)
    })();
    if ordinary_order {
        emit(ExecutionIncrement::Fill { order_id, quantity: confirmed.quantity });
    }
    if after.model_unavailable.is_some() || after.market.as_ref().is_some_and(|market| market.degraded.is_some()) {
        unavailable_fill_markouts(trade_id, receive_ns.unwrap_or(after.clock_ns),
                                  "market_coverage_unavailable", emit);
        return;
    }
    let Some((filled_lower_ns, filled_ns)) = execution_interval else {
        unavailable_fill_markouts(trade_id, receive_ns.unwrap_or(after.clock_ns),
                                  "fill_time_unqualified", emit);
        return;
    };
    if pending.len() >= MAX_PENDING_MARKOUTS {
        unavailable_fill_markouts(trade_id, filled_ns,
                                  "pending_markout_capacity_exceeded", emit);
        return;
    }
    let covered_horizons = |stream: PublicStream, reference: &str, horizons: &[u64], emit: &mut dyn FnMut(ExecutionIncrement<'a>)| {
        if after.public_sources.get(stream.source()).is_some_and(|cursor| cursor.identified_gap()) {
            unavailable_markouts(trade_id, filled_ns,
                                 horizons.iter().copied(), reference, "reference_continuity_interrupted", emit);
            Vec::new()
        } else {
            horizons.to_vec()
        }
    };
    let remaining = covered_horizons(PublicStream::Mark, "official", &MARKOUT_HORIZONS_S, emit);
    let remaining_bbo = covered_horizons(PublicStream::BookTicker, "bbo", &BBO_MARKOUT_HORIZONS_MS, emit);
    if !remaining.is_empty() || !remaining_bbo.is_empty() {
        pending.push(PendingMarkout {
            order_id,
            trade_id,
            side: confirmed.side,
            price: confirmed.price,
            filled_ns,
            filled_lower_ns: Some(filled_lower_ns),
            remaining,
            remaining_bbo,
        });
    }
}

fn unavailable_fill_markouts<'a>(
    trade_id: u64, filled_ns: u64, reason: &'static str, emit: &mut dyn FnMut(ExecutionIncrement<'a>),
) {
    unavailable_markouts(trade_id, filled_ns, MARKOUT_HORIZONS_S,
                         "official", reason, emit);
    unavailable_markouts(trade_id, filled_ns, BBO_MARKOUT_HORIZONS_MS,
                         "bbo", reason, emit);
}

#[allow(clippy::too_many_arguments)]
fn unavailable_markouts<'a>(
    trade_id: u64, filled_ns: u64,
    horizons: impl IntoIterator<Item = u64>, reference: &str, reason: &'static str, emit: &mut dyn FnMut(ExecutionIncrement<'a>),
) {
    for horizon in horizons {
        emit(ExecutionIncrement::Markout(MarkoutIncrement {
            trade_id, fill_upper_ns: filled_ns, horizon_ms: markout_horizon_ms(reference, horizon),
            official: reference == "official", result: MarkoutResult::Unavailable(reason),
        }));
    }
}

fn markout_horizon_ms(reference: &str, horizon: u64) -> u64 {
    if reference == "bbo" { horizon } else { horizon.saturating_mul(1_000) }
}

fn markout_end(filled_ns: u64, filled_lower_ns: Option<u64>, horizon_ns: u64, tolerance_ns: u64) -> u64 {
    if filled_ns.checked_add(horizon_ns).is_none() {
        return 0;
    }
    filled_lower_ns.map_or(0, |lower| {
        lower.saturating_add(horizon_ns).saturating_add(tolerance_ns.min(horizon_ns))
    })
}

fn markout_schedule(pending: &[PendingMarkout], tolerance_ns: u64) -> MarkoutSchedule {
    let mut schedule = MarkoutSchedule { official_ns: u64::MAX, bbo_ns: u64::MAX, expiry_ns: u64::MAX };
    for p in pending {
        for (first, scale, due) in [
            (p.remaining.first(), 1_000_000_000, &mut schedule.official_ns),
            (p.remaining_bbo.first(), 1_000_000, &mut schedule.bbo_ns),
        ] {
            if let Some(horizon) = first {
                let horizon_ns = horizon.saturating_mul(scale);
                *due = (*due).min(p.filled_ns.checked_add(horizon_ns).unwrap_or(0));
                schedule.expiry_ns = schedule.expiry_ns.min(markout_end(
                    p.filled_ns, p.filled_lower_ns, horizon_ns, tolerance_ns,
                ));
            }
        }
    }
    schedule
}

fn expire_markouts<'a>(clock: u64, pending: &mut Vec<PendingMarkout>, tolerance_ns: u64, emit: &mut dyn FnMut(ExecutionIncrement<'a>)) {
    for p in pending.iter_mut() {
        let PendingMarkout { trade_id, filled_ns, filled_lower_ns, .. } = *p;
        for (reference, horizons) in [("official", &mut p.remaining), ("bbo", &mut p.remaining_bbo)] {
            horizons.retain(|&horizon| {
                let horizon_ns = markout_horizon_ms(reference, horizon).saturating_mul(1_000_000);
                if clock <= markout_end(filled_ns, filled_lower_ns, horizon_ns, tolerance_ns) {
                    return true;
                }
                unavailable_markouts(trade_id, filled_ns,
                                     [horizon], reference, "markout_cut_expired", emit);
                false
            });
        }
    }
    pending.retain(|p| !p.remaining.is_empty() || !p.remaining_bbo.is_empty());
}

fn markout_records<'a>(
    state: &State,
    observed_ns: u64,
    pending: &mut Vec<PendingMarkout>,
    emit: &mut dyn FnMut(ExecutionIncrement<'a>),
    official_mark: Option<i64>,
    ticker: Option<&crate::facts::Ticker>,
    maximum_horizon_error_ns: u64,
) {
    let reference = if ticker.is_some() { "bbo" } else { "official" };
    let own_display = ticker.and_then(|_| state.own_displayed_bounds().ok());
    for p in pending.iter_mut() {
        let PendingMarkout { trade_id, side, price, filled_ns, filled_lower_ns, .. } = *p;
        let horizons = if ticker.is_some() { &mut p.remaining_bbo } else { &mut p.remaining };
        horizons.retain(|&horizon| {
            let horizon_ms = markout_horizon_ms(reference, horizon);
            let horizon_ns = horizon_ms.saturating_mul(1_000_000);
            let Some(due) = filled_ns.checked_add(horizon_ns) else {
                unavailable_markouts(trade_id, filled_ns,
                                     [horizon], reference, "markout_clock_overflow", emit);
                return false;
            };
            let Some(observation_delay_ns) = observed_ns.checked_sub(due) else { return true };
            let horizon_excess_upper_ns = filled_lower_ns
                .and_then(|lower| filled_ns.checked_sub(lower))
                .and_then(|delay| delay.checked_add(observation_delay_ns));
            let Some(trade) = state.ledger.recorded_trade(trade_id) else {
                unavailable_markouts(trade_id, filled_ns,
                                     [horizon], reference, "trade_identity_unavailable", emit);
                return false;
            };
            if !horizon_excess_upper_ns.is_some_and(|delay| delay <= maximum_horizon_error_ns.min(horizon_ns)) {
                unavailable_markouts(trade_id, filled_ns,
                                     [horizon], reference, "horizon_timing_unqualified", emit);
                return false;
            }
            let (mid, exit) = ticker.filter(|t| t.bid > 0 && t.ask >= t.bid)
                .map_or((None, None), |t| {
                    let (price, quantity) = if side > 0 { (t.bid, t.bid_quantity) } else { (t.ask, t.ask_quantity) };
                    let exit = own_display.and_then(|own| {
                        let own_at_touch = own.get(&(side, price)).copied().unwrap_or(0);
                        let external = i128::from(quantity).checked_sub(own_at_touch)?;
                        (external >= i128::from(trade.quantity)).then_some(price)
                    });
                    (Some(0.5 * t.bid as f64 + 0.5 * t.ask as f64), exit)
                });
            emit(ExecutionIncrement::Markout(MarkoutIncrement {
                trade_id, fill_upper_ns: filled_ns, horizon_ms, official: ticker.is_none(),
                result: MarkoutResult::Observed {
                    fill_price: price, side, mark_price: official_mark, mid_price: mid, displayed_exit: exit,
                },
            }));
            false
        });
    }
    pending.retain(|p| !p.remaining.is_empty() || !p.remaining_bbo.is_empty());
}
