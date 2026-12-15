//! `ExecutionBelief::condition` (final design §6, K2): the low-dimensional
//! conditional execution state of each own passive order — its actual
//! remaining quantity and generation, the belief over the external ordinary
//! quantity A ahead of it in the same-price FIFO, and whether a command is
//! unresolved. Queue position is never an exchange fact. The belief is a
//! discrete distribution conditioned on the committed messages:
//!
//! - a generation joins the back of its level at its exchange effect time E
//!   (the transaction time of its private order event). The level is
//!   recorded from the first sight of its command; A at E is the others'
//!   displayed quantity of the depth update before E, less the prints
//!   before E, with the unattributed change of the update that contains E
//!   split at E's position in it (binomial, the base law's even spread).
//!   Prints after E serve it; prints before E never do. Without E, or
//!   without a recorded level before E, the generation has no queue law;
//! - an ordinary same-price print against it serves the queue from the
//!   front, A' = max(A − V, 0) (`ExecutionBelief::observe_trade`);
//! - a fall of the others' displayed quantity that no print accounts for is
//!   an identifiable removal of c lots among the L others: the number ahead
//!   follows the hypergeometric allocation of the design, tilted by the
//!   privately calibrated odds (`QueueBelief::remove`);
//! - a rise of the level joins behind and leaves A unchanged;
//! - an own fill means nothing external is left ahead: A = 0;
//! - A never exceeds the others' displayed quantity.
//!
//! Order of application (final design §6: removals first and service first
//! are different nodes). A print and the depth update that reflects it
//! arrive on different connections in no common order, but both carry the
//! exchange transaction time. The belief is therefore settled one depth
//! update at a time: the prints whose exchange time lies in the update's
//! window (after the previous update, up to this one) account for their
//! lots of the level's fall, and only the rest is a removal. Inside one
//! window the removals have no individual times: under the base law they
//! are spread evenly over it, so the number before the prints is binomial
//! in the prints' position in the window, and the belief is the mixture
//! over that latent split (removal, service, removal). A print that
//! arrives after its window was settled reopens it from the belief before
//! that window. Prints newer than the last depth update are served at once
//! and settled with the next update. A print or depth update without an
//! exchange time, or a print without its ordinary quantity, leaves no
//! identifiable node: the belief of the orders it touches is dropped
//! (Unknown), never replaced by a guess.
use super::interval::Interval;
use crate::Result;
use crate::facts::Book;
use crate::joint::control::OrderKey;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// One own order as the kernel sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderBelief {
    pub order_id: u64,
    pub generation: u64,
    /// +1 a bid, −1 an ask.
    pub side: i8,
    pub price_ticks: i64,
    pub remaining_lots: i64,
    /// External lots ahead of the order at its price: an enclosure.
    pub queue_ahead_lots: Option<Interval>,
    /// Upper bound on the external lots ahead of this generation at its own
    /// price. Later arrivals at the price join behind it under price-time
    /// priority, so the bound only falls: the running minimum of the level.
    #[serde(deserialize_with = "Option::deserialize")]
    pub same_level_ahead_lots: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditioned_effect_ms: Option<u64>,
    /// The belief over the external lots ahead of this resting generation
    /// (final design §6). None until the generation is seen resting on a
    /// covered level.
#[serde(deserialize_with = "Option::deserialize")]
    pub queue_ahead: Option<QueueBelief>,
    /// What the belief was conditioned on, kept for the next message and
    /// for the generation's matured label.
#[serde(deserialize_with = "Option::deserialize")]
    pub queue_track: Option<QueueTrack>,
    /// The level this generation is entering, recorded from the first sight
    /// of its command until its effect time places it (final design §6).
    #[serde(deserialize_with = "Option::deserialize")]
    pub queue_entry: Option<QueueEntry>,
    /// The same record for the generation an unresolved amendment of this
    /// one requests: (generation, price ticks, record).
    #[serde(deserialize_with = "Option::deserialize")]
    pub amend_entry: Option<(u64, i64, QueueEntry)>,
    /// The generation rests without a queue law yet, but its entry is being
    /// recorded: its effect time (the private order event's, or the book
    /// entry its order record states) or the depth update after it has not
    /// arrived. The effect time comes on the private stream, whose gap halts
    /// the account until its recovery has read the order record again; the
    /// depth update comes on the depth stream, whose gap or rebuild ends the
    /// record. A resting generation with no law and no entry has lost it for
    /// good.
    pub queue_entering: bool,
    /// Events whose shared filter budget refused one of this order's
    /// expansions (its queue law then Unknown): a runtime count for the
    /// status, not state; a replay counts again.
    #[serde(skip)]
    pub filter_refusals: RuntimeCount,
    /// Events whose shared filter budget evaluated this order (the
    /// denominator of the refusal rate, #408 §9): a runtime count like
    /// `filter_refusals`.
    #[serde(skip)]
    pub filter_evaluations: RuntimeCount,
    pub filled_lots: i64,
    /// The order is confirmed resting at the venue (a placement that is
    /// still pending or unknown is reachable exposure, not a resting quote).
    pub resting: bool,
    /// A cancel or amendment of this order is unresolved.
    pub command_pending: bool,
    pub reduce_only: bool,
}

/// Maximum private execution endpoints per active generation. A native
/// range straddling the endpoint cannot be split into individual quantities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ReportCut {
    key: OrderKey,
    /// Newly identified executions of this generation since the last
    /// resting FIFO update. The order's cumulative quantity spans amendments.
    pending_atoms: i64,
    native: Option<u64>,
    ms: Option<u64>,
}

impl ReportCut {
    fn subsequent(&self, ids: Option<(u64, u64)>, ms: Option<u64>) -> Option<bool> {
        if let (Some(id), Some((first, last))) = (self.native, ids) {
            if first > last { return None; }
            if last <= id { return Some(false); }
            return (first > id).then_some(true);
        }
        let (print, report) = ms.zip(self.ms)?;
        (print != report).then_some(print > report)
    }
}

/// The execution belief over all own active orders.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionBelief {
    report_cuts: Vec<ReportCut>,
    #[serde(with = "order_beliefs")]
    pub orders: Arc<BTreeMap<OrderKey, OrderBelief>>,
    /// Exchange transaction time (ms) of the latest committed depth update;
    /// None when it carried none.
#[serde(deserialize_with = "Option::deserialize")]
    pub depth_ms: Option<u64>,
    /// The latest depth frame was a snapshot: level changes across it are
    /// not falls of one continuous book.
    pub depth_rebased: bool,
    /// Exchange transaction time (ms) of the latest aggregate trade frame.
#[serde(deserialize_with = "Option::deserialize")]
    pub print_ms: Option<u64>,
    /// Exchange-time span covered by one uninterrupted native trade sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuous_prints: Option<(u64, u64)>,
    /// (exchange ms of a depth update, best bid and ask in ticks after it)
    /// of the depth updates a later print may still precede: the resting
    /// best a print's allocation condition reads is that of the last depth
    /// update no later than the print (`observe_trade`), not a book that
    /// already holds updates after it. Bounded by the published budget's
    /// live entries; the oldest leaves first.
    best_by_depth: imbl::Vector<(u64, [Option<i64>; 2])>,
    /// Work units (`QueueFilterBudget::work`'s unit) the filter has formed
    /// since this belief was built: a runtime count, not state. A replay
    /// forms the same expansions and counts them again.
    #[serde(skip)]
    units_total: RuntimeCount,
}

/// A runtime counter carried with a state that compares equal whatever its
/// value: it is not part of what the state is.
#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeCount(pub u64);

impl PartialEq for RuntimeCount {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

mod order_beliefs {
    use super::{Arc, OrderBelief, OrderKey};
    use serde::{Deserialize, Deserializer, Serializer};
    use std::collections::BTreeMap;

    pub(super) fn serialize<S>(orders: &BTreeMap<OrderKey, OrderBelief>, serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        serializer.collect_seq(orders.values())
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Arc<BTreeMap<OrderKey, OrderBelief>>, D::Error>
    where D: Deserializer<'de> {
        let values = Vec::<OrderBelief>::deserialize(deserializer)?;
        let mut orders = BTreeMap::new();
        for order in values {
            let key = OrderKey { id: order.order_id, generation: order.generation };
            if orders.insert(key, order).is_some() {
                return Err(serde::de::Error::custom("duplicate execution order generation"));
            }
        }
        Ok(Arc::new(orders))
    }
}

/// The authoritative order facts the belief is conditioned on, read from
/// the Core's order and command tables by the engine.
pub struct OrderFact {
    pub order_id: u64,
    pub generation: u64,
    pub side: i8,
    pub price_atoms: i64,
    pub remaining_atoms: i64,
    pub filled_atoms: i64,
    pub resting: bool,
    pub command_pending: bool,
    pub reduce_only: bool,
    /// Exchange transaction time (ms) at which this generation became
    /// effective at the venue, once its private order event has given it.
    pub effective_ms: Option<u64>,
    pub effect_confirmed: bool,
    /// An unresolved amendment of this generation: the generation it
    /// requests and its price.
    pub pending_amend: Option<(u64, i64)>,
}

impl ExecutionBelief {
    pub(crate) fn reached(&mut self, key: OrderKey, fill: &crate::ledger::Trade) -> Result<()> {
        if fill.quantity <= 0 {
            return Err("invalid FIFO report quantity".into());
        }
        let ms = fill.execution_ms.filter(|&t| t != 0);
        if let Some(cut) = self.report_cuts.iter_mut().find(|c| c.key == key) {
            cut.pending_atoms = cut.pending_atoms.checked_add(fill.quantity)
                .ok_or("FIFO report quantity overflow")?;
            // If any report lacks an endpoint, that coordinate alone cannot
            // establish order for the whole generation.
            cut.native = cut.native.zip(fill.native_trade_id).map(|(a,b)| a.max(b));
            cut.ms = cut.ms.zip(ms).map(|(a,b)| a.max(b));
        } else {
            self.report_cuts.push(ReportCut { key, pending_atoms: fill.quantity, native: fill.native_trade_id, ms });
        }
        Ok(())
    }

    pub(crate) fn invalidate_public_queues(&mut self) {
        for order in Arc::make_mut(&mut self.orders).values_mut() {
            order.queue_entry = None;
            order.amend_entry = None;
            order.queue_entering = false;
            if let Some(track) = order.queue_track.as_mut().filter(|track| track.reached) {
                track.entry_belief = None;
                order.queue_ahead = None;
            } else {
                order.queue_ahead = None;
                order.queue_track = None;
            }
        }
    }

    /// Bring the belief in step with the authoritative orders: orders that
    /// left (terminal) are dropped. Covered depth bounds the displayed queue
    /// without asserting exact priority. Uncovered depth remains unknown.
    pub fn condition(
        &mut self,
        facts: impl IntoIterator<Item = OrderFact>,
        book: &Book,
        tick: i64,
        lot: i64,
        removal_ahead_odds: f64,
        budget: Option<super::model::QueueFilterBudget>,
    ) -> Result<()> {
        let mut work = FilterWork::of(budget);
        if tick <= 0 || lot <= 0 {
            return Err("invalid units".into());
        }
        // The best of this depth update, for prints that precede later ones.
        if let Some(ms) = self.depth_ms
            && self.best_by_depth.back().is_none_or(|entry| entry.0 < ms)
        {
            let ticks = |price: Option<&i64>| price.filter(|price| *price % tick == 0).map(|price| price / tick);
            let best = [ticks(book.bids.last_key_value().map(|entry| entry.0)), ticks(book.asks.first_key_value().map(|entry| entry.0))];
            while !self.best_by_depth.is_empty() && !work.has_room(self.best_by_depth.len()) {
                self.best_by_depth.pop_front();
            }
            // One retained entry, charged to the event that records it.
            if work.has_room(self.best_by_depth.len()) && work.admit(1).is_some() {
                self.best_by_depth.push_back((ms, best));
            }
        }
        if !(removal_ahead_odds.is_finite() && removal_ahead_odds > 0.0) {
            return Err("invalid queue removal odds".into());
        }
        let facts: Vec<OrderFact> = facts.into_iter().collect();
        for fact in &facts {
            if fact.price_atoms <= 0
                || fact.price_atoms % tick != 0
                || fact.remaining_atoms < 0
                || fact.remaining_atoms % lot != 0
                || fact.filled_atoms < 0
                || fact.filled_atoms % lot != 0
                || ![-1, 1].contains(&fact.side)
            {
                return Err("order fact off tick or lot".into());
            }
        }
        // Own confirmed quantity at a price is part of its displayed level.
        let own_resting_lots = |side: i8, price_atoms: i64| -> i64 {
            facts.iter().filter(|fact| fact.resting && fact.side == side && fact.price_atoms == price_atoms)
                .map(|fact| fact.remaining_atoms / lot).sum()
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut unresolved_ids = std::collections::BTreeSet::new();
        for fact in &facts {
            let refusals_before = work.refusals;
            let key = OrderKey { id: fact.order_id, generation: fact.generation };
            seen.insert(key.clone());
            if fact.command_pending {
                unresolved_ids.insert(fact.order_id);
            }
            let price_ticks = fact.price_atoms / tick;
            let remaining_lots = fact.remaining_atoms / lot;
            let filled_lots = fact.filled_atoms / lot;
            let level = covered_depth_lots(book, fact.side, fact.price_atoms, lot);
            let prior = self.orders.get(&key);
            let prior_refusals = prior.map_or(0, |prior| prior.filter_refusals.0);
            let prior_evaluations = prior.map_or(0, |prior| prior.filter_evaluations.0);
            // At the order's own price the level bounds the external queue
            // ahead from above, and that bound never rises for one
            // generation: later arrivals join behind it.
            // Exchange timestamps have millisecond resolution. A depth frame
            // in the effect millisecond may precede this generation.
            let after_entry = fact.resting && self.depth_ms.zip(fact.effective_ms)
                .is_some_and(|(depth, effect)| depth > effect);
            let report = self.report_cuts.iter_mut().find(|cut| cut.key == key);
            let reached = report.is_some();
            let revised = prior.is_some_and(|p| p.conditioned_effect_ms != fact.effective_ms);
            let prior_same = prior.filter(|p| p.resting && !revised).and_then(|p| p.same_level_ahead_lots);
            let same_level_ahead_lots = if reached {
                Some(0)
            } else {
                match (prior_same, level.filter(|_| after_entry)) {
                    (Some(prior), Some(level)) => Some(prior.min(level)),
                    (prior, level) => prior.or(level),
                }
            };
            let ahead = same_level_ahead_lots.map(|same| {
                Interval::point(0.0).hull(Interval::from_integer(i128::from(same)))
            });
            let others = level.map(|level| (level - own_resting_lots(fact.side, fact.price_atoms)).max(0));
            let mut queue_ahead = prior.and_then(|prior| prior.queue_ahead.clone());
            let mut queue_entering = false;
            let mut queue_track = prior.filter(|_| !revised).and_then(|prior| prior.queue_track.clone());
            // A window whose conditional expansion is refused memory leaves
            // the queue law Unknown, never truncated.
            let mut expansion_refused = false;
            // The entry record: this generation's own, or the one kept for
            // it under the generation whose amendment requested it.
            let mut queue_entry = match prior {
                Some(prior) => prior.queue_entry.clone(),
                None => self.orders.values().find_map(|order| order.amend_entry.as_ref()
                    .filter(|(generation, price, _)| order.order_id == fact.order_id
                        && *generation == fact.generation && *price == price_ticks)
                    .map(|(_, _, entry)| entry.clone()))
                    .or_else(|| QueueEntry::begin(self.depth_ms, self.continuous_prints, self.depth_rebased, level,
                        own_resting_lots(fact.side, fact.price_atoms), removal_ahead_odds, &work)),
            };
            {
                let had_history = queue_entry.is_some();
                QueueEntry::follow(&mut queue_entry, self.depth_ms, self.depth_rebased, level,
                    own_resting_lots(fact.side, fact.price_atoms) - if fact.resting { remaining_lots } else { 0 }, removal_ahead_odds, &work);
                if had_history && queue_entry.is_none() {
                    queue_track = None;
                }
            }
            // The record of the generation a pending amendment requests.
            let amend_entry = fact.pending_amend.and_then(|(generation, amend_price_atoms)| {
                if amend_price_atoms <= 0 || amend_price_atoms % tick != 0 {
                    return None;
                }
                let amend_ticks = amend_price_atoms / tick;
                let amend_level = covered_depth_lots(book, fact.side, amend_price_atoms, lot);
                // The old generation's own lots leave that price at the effect.
                let own_before = own_resting_lots(fact.side, amend_price_atoms);
                let mut entry = match prior.and_then(|prior| prior.amend_entry.as_ref())
                    .filter(|(held, price, _)| *held == generation && *price == amend_ticks)
                {
                    Some((_, _, entry)) => Some(entry.clone()),
                    None => return QueueEntry::begin(self.depth_ms, self.continuous_prints, self.depth_rebased, amend_level, own_before, removal_ahead_odds, &work)
                        .map(|entry| (generation, amend_ticks, entry)),
                };
                QueueEntry::follow(&mut entry, self.depth_ms, self.depth_rebased, amend_level, own_before, removal_ahead_odds, &work);
                entry.map(|entry| (generation, amend_ticks, entry))
            });
            if !fact.resting {
                // A placement not yet confirmed has no queue position.
                queue_ahead = None;
                queue_track = None;
            } else if let Some(report) = report {
                // Price-time priority: the order was reached, so no external
                // lot is ahead of it, and later arrivals join behind. The
                // service past the front the filter carried (U given A = 0)
                // loses the lots this report states; what is left is still
                // matched and unreported.
                if report.pending_atoms < 0 || report.pending_atoms % lot != 0 || report.pending_atoms > fact.filled_atoms {
                    return Err("FIFO report conflicts with booked order quantity".into());
                }
                let reported = std::mem::take(&mut report.pending_atoms) / lot;
                let held = QueueBelief::reached_after_report(prior.and_then(|prior| prior.queue_ahead.as_ref()), reported);
                // A confirmed front is not evidence of zero hidden fills
                // after an ambiguous print or a gap in the public stream.
                let lost = prior.is_some_and(|p| p.queue_ahead.is_none()
                    && p.queue_track.as_ref().is_some_and(|t| t.reached));
                queue_ahead = (!lost).then(|| held.clone());
                queue_entry = None;
                let track = queue_track.get_or_insert_with(|| QueueTrack::reached(self.depth_ms));
                track.reached = true;
                track.others_level_lots = others;
                track.depth_ms = self.depth_ms;
                track.settled = held;
                track.pending_prints.clear();
                track.reset_windows();
            } else if self.depth_rebased || level.is_none() {
                queue_track = None;
                queue_ahead = None;
            } else if let Some(track) = queue_track.as_mut() {
                if track.first_depth_after_effect.is_none() && after_entry {
                    track.first_depth_after_effect = self.depth_ms.zip(level);
                }
                match (track.others_level_lots, others, track.depth_ms, self.depth_ms) {
                    (Some(before), Some(now), Some(from), Some(to)) if !self.depth_rebased && to >= from => {
                        if to > from {
                            // One depth update: its window's prints, then
                            // the rest of the fall as removals.
                            let fall = (before - now).max(0);
                            track.pending_prints.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
                            let mut printed = 0_i64;
                            let mut prints = Vec::new();
                            track.pending_prints.retain(|&(ms, lots, allocation)| {
                                // A print at the update's own time belongs to
                                // it as far as the fall accounts for its lots.
                                let inside = ms < to || (ms == to && printed.saturating_add(lots) <= fall);
                                if inside {
                                    printed = printed.saturating_add(lots);
                                    prints.push((ms, lots, allocation));
                                }
                                !inside
                            });
                            let window = QueueWindow {
                                frozen_odds: Some(removal_ahead_odds),
                                before: track.settled.clone(), removals_before: track.ahead_removals,
                                level_before_lots: before, fall_lots: fall, from_ms: from, to_ms: to, prints,
                            };
                            match window.settle(removal_ahead_odds, &mut work)? {
                                Some((settled, removals)) => {
                                    track.settled = settled;
                                    track.ahead_removals = window.removals_before.plus(removals);
                                    if !track.advance_window(window, self.continuous_prints, &work) {
                                        expansion_refused = true;
                                    }
                                    track.depth_ms = Some(to);
                                }
                                // The expansion was refused memory.
                                None => expansion_refused = true,
                            }
                        }
                        track.others_level_lots = Some(now);
                        track.settled.cap(now);
                        queue_ahead = track.view(Some(now), &mut work);
                    }
                    (_, Some(now), _, Some(to)) => {
                        // Coverage returns or the book was rebuilt: no fall
                        // is identified across the gap.
                        track.others_level_lots = Some(now);
                        track.depth_ms = Some(to);
                        track.reset_windows();
                        track.pending_prints.retain(|&(ms, ..)| ms > to);
                        track.settled.cap(now);
                        queue_ahead = track.view(Some(now), &mut work);
                    }
                    (_, None, ..) => {
                        // The level is not covered: nothing is conditioned.
                        track.others_level_lots = None;
                        track.reset_windows();
                    }
                    (_, Some(_), _, None) => {
                        // A depth update without an exchange time orders
                        // nothing against the prints.
                        queue_ahead = None;
                        queue_track = None;
                    }
                }
            } else if queue_entry.is_some() && fact.effective_ms.is_none() {
                // Acknowledged before any evidence stated its effect time:
                // its order record had none (a fill after the amendment) and
                // its private order event is still to come. That event comes
                // on the private stream; a gap there halts the account and
                // its recovery reads the order record again. The decision
                // waits for it (entering), keeping the entry.
                queue_ahead = None;
                queue_entering = true;
            } else if let (Some(entry), Some(effective_ms)) = (queue_entry.as_ref(), fact.effective_ms) {
                // Resting, its effect time known: place it once a depth
                // update at or after that time has closed its entry window.
                match entry.rest(effective_ms, remaining_lots, self.continuous_prints, &mut work)? {
                    QueueRest::Placed(track) => {
                        queue_ahead = track.view(track.others_level_lots, &mut work);
                        queue_track = Some(*track);
                    }
                    QueueRest::Waiting => {
                        queue_ahead = None;
                        queue_entering = true;
                    }
                    // No level was recorded before it took effect: there is
                    // no entry depth and so no queue law (Unknown).
                    QueueRest::Unknown => {
                        queue_ahead = None;
                        queue_entry = None;
                    }
                }
            } else {
                queue_ahead = None;
            }
            if expansion_refused {
                queue_ahead = None;
                queue_track = None;
            }
            // Once both feeds have observations beyond the entry cut,
            // ordinary settlement can release the detailed entry history.
            if fact.effect_confirmed && queue_track.as_ref().is_some_and(|track|
                track.entry_covered(self.continuous_prints)) {
                queue_entry = None;
            }
            Arc::make_mut(&mut self.orders).insert(
                key,
                OrderBelief {
                    order_id: fact.order_id,
                    generation: fact.generation,
                    side: fact.side,
                    price_ticks,
                    remaining_lots,
                    queue_ahead_lots: ahead,
                    same_level_ahead_lots,
                    conditioned_effect_ms: fact.effective_ms,
                    queue_ahead,
                    queue_track,
                    queue_entry,
                    amend_entry,
                    queue_entering,
                    filter_refusals: RuntimeCount(prior_refusals.saturating_add(u64::from(work.refusals > refusals_before))),
                    filter_evaluations: RuntimeCount(prior_evaluations.saturating_add(1)),
                    filled_lots,
                    resting: fact.resting,
                    command_pending: fact.command_pending,
                    reduce_only: fact.reduce_only,
                },
            );
        }
        if !self.orders.is_empty() {
            Arc::make_mut(&mut self.orders)
                .retain(|key, _| seen.contains(key) || unresolved_ids.contains(&key.id));
        }
        self.report_cuts.retain(|cut| seen.contains(&cut.key) || facts.iter().any(|fact|
            fact.order_id == cut.key.id && fact.generation <= cut.key.generation));
        self.depth_rebased = false;
        self.units_total.0 = self.units_total.0.saturating_add(work.charged);
        Ok(())
    }

    /// Per order, the events whose filter budget refused its expansions.
    pub fn filter_refusals(&self) -> impl Iterator<Item = (&OrderKey, u64)> {
        self.orders.iter().map(|(key, order)| (key, order.filter_refusals.0))
    }

    /// Per tracked order: (refusals, evaluations) of the shared filter
    /// budget, runtime counts since this process formed the order.
    pub fn filter_counts(&self) -> impl Iterator<Item = (&OrderKey, u64, u64)> {
        self.orders.iter().map(|(key, order)| (key, order.filter_refusals.0, order.filter_evaluations.0))
    }

    /// The work units formed so far (`units_total`): read before and after
    /// an event, their difference is the event's.
    pub fn queue_filter_units_total(&self) -> u64 {
        self.units_total.0
    }

    /// One committed aggregate trade print (final design §6): of its
    /// ordinary (non-RPI) lots V at one price, S ~ Binomial(V, p_c) serve the
    /// same-price queue of an own resting order on the passive side from the
    /// front, A' = max(A − S, 0), in the window its exchange time
    /// (`print_ms`) puts it in. `service` is the allocation law of the model
    /// installed when the print is observed and `resting_best_ticks` the
    /// resting side's best price then: the print records p_c
    /// (`ConditionalServiceLaw::allocation_probability` of its condition) for
    /// every own order it reaches, so a later model never re-weighs it.
    /// Without an ordinary quantity, an exchange time or the resting best the
    /// print is no identifiable service node (the total quantity q is market
    /// activity, not V) and the queue belief of the orders it could have
    /// served is dropped. The order's own fill arrives on the private stream
    /// and sets A = 0 there; a print never fills an order here.
    pub fn observe_trade(
        &mut self, aggressor: i8, price_ticks: i64, ordinary_lots: Option<i64>, native_ids: Option<(u64, u64)>,
        service: &super::model::ConditionalServiceLaw, resting_best_ticks: Option<i64>,
        budget: Option<super::model::QueueFilterBudget>,
    ) -> Result<()> {
        let mut work = FilterWork::of(budget);
        let resting_best_ticks = self.resting_best_before_print(aggressor, resting_best_ticks);
        let allocation = |order: &OrderBelief, lots: i64| -> Option<f64> {
            let best = resting_best_ticks?;
            let side = if order.side > 0 { 0 } else { 1 };
            Some(service.allocation_probability(super::model::ServiceCondition {
                side,
                distance_ticks: if side == 0 { best - price_ticks } else { price_ticks - best },
                order_lots: u64::try_from(order.remaining_lots).ok()?,
                ordinary_lots: u64::try_from(lots).ok()?,
            }))
        };
        let touched = |order: &OrderBelief| order.resting && order.side == -aggressor
            && order.price_ticks == price_ticks && order.queue_track.is_some();
        let entering = |order: &OrderBelief| order.side == -aggressor
            && ((order.price_ticks == price_ticks && order.queue_entry.is_some())
                || order.amend_entry.as_ref().is_some_and(|(_, price, _)| *price == price_ticks));
        let print_ms = self.print_ms;
        // The prints at a level a generation is entering are placed against
        // its effect time when that is known.
        if self.orders.values().any(entering) {
            for order in Arc::make_mut(&mut self.orders).values_mut().filter(|order| entering(order)) {
                let print = ordinary_lots.zip(print_ms)
                    .and_then(|(lots, ms)| allocation(order, lots).map(|p| (lots, ms, p)));
                if order.price_ticks == price_ticks && order.queue_entry.is_some() {
                    match (order.queue_entry.as_mut(), print) {
                        (Some(entry), Some((lots, ms, p))) if entry.has_room(&work, false) => entry.prints.push_back((ms, lots, p)),
                        _ => {
                            order.queue_entry = None;
                            if !order.queue_track.as_ref().is_some_and(|track| track.reached) {
                                order.queue_ahead = None;
                                order.queue_track = None;
                            }
                        }
                    }
                }
                if order.amend_entry.as_ref().is_some_and(|(_, price, _)| *price == price_ticks) {
                    match (order.amend_entry.as_mut(), print) {
                        (Some((_, _, entry)), Some((lots, ms, p))) if entry.has_room(&work, false) => entry.prints.push_back((ms, lots, p)),
                        _ => order.amend_entry = None,
                    }
                }
            }
        }
        if !self.orders.values().any(touched) {
            self.units_total.0 = self.units_total.0.saturating_add(work.charged);
            return Ok(());
        }
        for order in Arc::make_mut(&mut self.orders).values_mut().filter(|order| touched(order)) {
            let refusals_before = work.refusals;
            'order: {
                if order.queue_track.as_ref().is_some_and(|track| track.reached) {
                    // Reached orders remain at risk up to the remaining size.
                    // Already reported executions must not serve them twice.
                    if ordinary_lots == Some(0) { break 'order; }
                    let key = OrderKey { id: order.order_id, generation: order.generation };
                    let subsequent = self.report_cuts.iter().find(|cut| cut.key == key)
                        .and_then(|cut| cut.subsequent(native_ids, print_ms));
                    if subsequent == Some(false) { break 'order; }
                    let service = ordinary_lots.filter(|_| subsequent == Some(true))
                        .and_then(|lots| allocation(order, lots).map(|p| (lots,p)));
                    order.queue_ahead = order.queue_ahead.take().zip(service).and_then(|(mut belief,(lots,p))| {
                        belief.serve(lots, p, &mut work)?;
                        belief.cap_unreported(order.remaining_lots);
                        Some(belief)
                    });
                    if let (Some(track), Some(held)) = (&mut order.queue_track, &order.queue_ahead) {
                        track.settled.clone_from(held);
                    }
                    break 'order;
                }
                let p = ordinary_lots.and_then(|lots| allocation(order, lots));
                let (Some(lots), Some(ms), Some(p), Some(track)) = (ordinary_lots, print_ms, p, order.queue_track.as_mut()) else {
                    order.queue_ahead = None;
                    order.queue_track = None;
                    break 'order;
                };
                if lots <= 0 {
                    break 'order;
                }
                let Some(depth_ms) = track.depth_ms else { break 'order };
                if !track.history_has_room(&work) {
                    order.queue_ahead = None;
                    order.queue_track = None;
                    break 'order;
                }
                if ms <= depth_ms && track.open_windows.front().or(track.last_window.as_ref()).is_none_or(|window| ms <= window.from_ms)
                    && let (Some(entry), Some(effect)) = (&order.queue_entry, track.effective_ms) {
                    match entry.rest(effect, order.remaining_lots, self.continuous_prints, &mut work)? {
                        QueueRest::Placed(replayed) => {
                            *track = *replayed;
                            order.queue_ahead = track.view(track.others_level_lots, &mut work);
                        }
                        _ => {
                            order.queue_ahead = None;
                            order.queue_track = None;
                        }
                    }
                    break 'order;
                }
                // Whether the last settled window still has a fall these lots
                // can account for at its closing time.
                let closes = track.last_window.as_ref().is_some_and(|window| ms == window.to_ms
                    && window.covers(lots));
                if ms > depth_ms || (ms == depth_ms && !closes) {
                    // After the last depth update: served now, settled with the next.
                    track.pending_prints.push((ms, lots, p));
                    track.printed_lots = track.printed_lots.saturating_add(lots);
                } else if track.replay_print((ms, lots, p), &mut work)? {
                    track.printed_lots = track.printed_lots.saturating_add(lots);
                } else {
                    // Missing history or a refused expansion invalidates only this posterior.
                    order.queue_ahead = None;
                    order.queue_track = None;
                    break 'order;
                }
                order.queue_ahead = track.view(track.others_level_lots, &mut work);
            }
            order.filter_evaluations.0 = order.filter_evaluations.0.saturating_add(1);
            if work.refusals > refusals_before {
                order.filter_refusals.0 = order.filter_refusals.0.saturating_add(1);
            }
        }
        self.units_total.0 = self.units_total.0.saturating_add(work.charged);
        Ok(())
    }

    /// The cold-start throughput probe of the published budget, independent
    /// of any own order: a probe position at the tail of each best level of
    /// `book` (everything displayed ahead of it) is served by `prints`
    /// ((exchange or receipt ms, ordinary lots, resting side 0 bid / 1 ask),
    /// the real prints since the book's last depth update) as the hot path
    /// does — each print served on arrival (`view`), then the window settled
    /// as the next depth update would with the level's fall equal to the
    /// prints — at allocation `allocation`. It expands until done, until its
    /// live entries would pass `states` (the caller's measured memory share
    /// over `QueueFilterBudget::bytes_per_state`), or until `stop` says the
    /// caller's time slice is spent (read each time the entries formed
    /// double), whichever is first. Returns the entries
    /// formed and whether the expansion completed; writes nothing. Entries
    /// over the measured time give the throughput, complete or not.
    pub fn queue_filter_probe(
        book: &Book, lot: i64, prints: &[(u64, i64, usize)], allocation: f64,
        states: u64, stop: &mut dyn FnMut() -> bool,
    ) -> Result<(u64, bool)> {
        if lot <= 0 || !(0.0..=1.0).contains(&allocation) {
            return Err("invalid queue filter probe".into());
        }
        let mut work = FilterWork { states, work: u64::MAX, charged: 0, refusals: 0, stop: Some(stop), next_stop_check: 0 };
        for side in 0..2 {
            let best = if side == 0 { book.bids.last_key_value() } else { book.asks.first_key_value() };
            let Some((_, &quantity)) = best else { continue };
            let level = quantity / lot;
            let side_prints: Vec<Print> = prints.iter().filter(|print| print.2 == side && print.1 > 0)
                .map(|&(ms, lots, _)| (ms, lots, allocation)).collect();
            if level <= 0 || side_prints.is_empty() {
                continue;
            }
            let mut served = QueueBelief::point(level);
            for &(_, lots, allocation) in &side_prints {
                if served.serve(lots, allocation, &mut work).is_none() {
                    return Ok((work.charged, false));
                }
            }
            let from = side_prints.first().map_or(0, |print| print.0.saturating_sub(1));
            let to = side_prints.last().map_or(0, |print| print.0);
            let window = QueueWindow {
                frozen_odds: Some(1.0), before: QueueBelief::point(level), removals_before: AheadRemovals::default(),
                level_before_lots: level, fall_lots: side_prints.iter().map(|print| print.1).sum::<i64>().min(level),
                from_ms: from, to_ms: to, prints: side_prints,
            };
            if window.settle(1.0, &mut work)?.is_none() {
                return Ok((work.charged, false));
            }
        }
        Ok((work.charged, work.refusals == 0))
    }

    /// The resting best before the current print (`print_ms`): `current`,
    /// the book's, when its last depth update is no later than the print,
    /// else the last recorded update no later than it; none retained, the
    /// condition is unknown. Updates older than that one are dropped: later
    /// prints are no earlier.
    fn resting_best_before_print(&mut self, aggressor: i8, current: Option<i64>) -> Option<i64> {
        let resting = usize::from(aggressor > 0);
        let best = match (self.depth_ms, self.print_ms) {
            (Some(depth), Some(print)) if depth > print => self.best_by_depth.iter().rev()
                .find(|entry| entry.0 <= print).and_then(|entry| entry.1[resting]),
            _ => current,
        };
        if let Some(print) = self.print_ms {
            while self.best_by_depth.len() > 1 && self.best_by_depth.get(1).is_some_and(|entry| entry.0 <= print) {
                self.best_by_depth.pop_front();
            }
        }
        best
    }

    /// The throughput probe of the published budget (the host times it on the
    /// Learner thread at a real cut): the entries the hot path's expansions
    /// form for every tracked order — serving its pending prints and
    /// settling its last window again — bounded like `queue_filter_probe`
    /// by the caller's `states` and `stop` (a track formed under a larger
    /// earlier budget is not replayed without a bound). Returns the entries
    /// formed and whether every expansion completed.
    pub fn queue_filter_work(&self, states: u64, stop: &mut dyn FnMut() -> bool) -> Result<(u64, bool)> {
        let mut work = FilterWork { states, work: u64::MAX, charged: 0, refusals: 0, stop: Some(stop), next_stop_check: 0 };
        for order in self.orders.values() {
            let Some(track) = &order.queue_track else { continue };
            if track.view(track.others_level_lots, &mut work).is_none() {
                return Ok((work.charged, false));
            }
            if let Some(window) = &track.last_window {
                let Some(odds) = window.frozen_odds else { return Ok((work.charged, false)) };
                if window.settle(odds, &mut work)?.is_none() { return Ok((work.charged, false)); }
            }
        }
        Ok((work.charged, work.refusals == 0))
    }
}

/// What one resting generation's queue belief was conditioned on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueTrack {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_window_start_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_ms: Option<u64>,
    /// Others' displayed lots at the price at the last conditioning cut;
    /// None while the depth there is not covered.
    pub others_level_lots: Option<i64>,
    /// Exchange time (ms) of the depth update `settled` is conditioned through.
    pub depth_ms: Option<u64>,
    /// E[A] at the generation's effect time.
    pub ahead_at_rest_lots: f64,
    /// Entry distribution under the declared L2 bridge, prior to service
    /// after E. Absent for a generation first identified through its fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_belief: Option<QueueBelief>,
    /// First raw L2 bound strictly after effect, including frames already
    /// buffered when the private timestamp arrives. A at this frame is in
    /// [0, displayed]. The bound describes this frame only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_depth_after_effect: Option<(u64, i64)>,
    /// Ordinary lots printed at the price after the effect time and before
    /// the order was first reached.
    pub printed_lots: i64,
    /// The removals ahead the belief expects over the identifiable removals
    /// before the order was first reached (`AheadRemovals`).
    pub ahead_removals: AheadRemovals,
    /// An own fill reached the order: nothing external is ahead since.
    pub reached: bool,
    /// The belief conditioned through `depth_ms`.
    pub settled: QueueBelief,
    /// (exchange ms, ordinary lots) of the prints after `depth_ms`.
    pub pending_prints: Vec<Print>,
    /// Earlier depth windows still open on the continuous trade stream.
    /// Old snapshots have no such history and cannot replay past their cut.
    #[serde(default, skip_serializing_if = "imbl::Vector::is_empty")]
    open_windows: imbl::Vector<Arc<QueueWindow>>,
    /// The last settled window, for a print of it that arrives late.
    pub last_window: Option<Arc<QueueWindow>>,
}

impl QueueTrack {
    fn reset_windows(&mut self) {
        self.open_windows = Default::default();
        self.last_window = None;
    }

    fn history_has_room(&self, work: &FilterWork) -> bool {
        let mut records = self.pending_prints.len();
        for window in self.open_windows.iter().chain(&self.last_window) {
            records = records.saturating_add(1).saturating_add(window.prints.len())
                .saturating_add(window.before.atoms.len()).saturating_add(window.before.beyond.len());
        }
        work.has_room(records)
    }

    fn advance_window(&mut self, window: QueueWindow, span: Option<(u64, u64)>, work: &FilterWork) -> bool {
        if let Some(previous) = self.last_window.replace(Arc::new(window)) {
            self.open_windows.push_back(previous);
        }
        // engine::apply checks consecutive native IDs and nondecreasing
        // transaction time. A tie does not seal the closing millisecond.
        while self.open_windows.front().is_some_and(|w|
            span.is_some_and(|(first, last)| first < w.from_ms && last > w.to_ms))
        {
            self.open_windows.pop_front();
        }
        self.history_has_room(work)
    }

    /// Recompute only the affected suffix, keeping each cut's original odds.
    fn replay_print(&mut self, print: Print, work: &mut FilterWork) -> Result<bool> {
        let Some(last) = self.last_window.as_mut() else { return Ok(false) };
        // Locate the affected suffix before mutably accessing persistent
        // windows. A print in the latest cut need not detach older ones.
        let first = if print.0 > last.from_ms {
            self.open_windows.len()
        } else {
            let Some(index) = self.open_windows.iter().position(|w| print.0 <= w.to_ms)
                else { return Ok(false) };
            index
        };
        let mut carry: Option<(u64, QueueBelief, AheadRemovals)> = None;
        for window in (first..self.open_windows.len()).map(Some).chain(std::iter::once(None)) {
            let window = match window {
                Some(i) => Arc::make_mut(&mut self.open_windows[i]),
                None => Arc::make_mut(last),
            };
            if let Some((end, mut belief, removals)) = carry.take() {
                if end != window.from_ms { return Ok(false); }
                belief.cap(window.level_before_lots);
                window.before = belief;
                window.removals_before = removals;
            } else if print.0 > window.from_ms && print.0 <= window.to_ms {
                // A print tied to a past depth cut may belong to either
                // window. Do not invent an order if the fall cannot cover it.
                if print.0 == window.to_ms && !window.covers(print.1) {
                    return Ok(false);
                }
                window.prints.push(print);
            } else {
                return Ok(false);
            }
            let Some(odds) = window.frozen_odds else { return Ok(false) };
            let Some((belief, added)) = window.settle(odds, work)?
                else { return Ok(false) };
            carry = Some((window.to_ms, belief, window.removals_before.plus(added)));
        }
        let Some((end, mut belief, removals)) = carry else { return Ok(false) };
        if Some(end) != self.depth_ms { return Ok(false); }
        if let Some(now) = self.others_level_lots { belief.cap(now); }
        self.settled = belief;
        self.ahead_removals = removals;
        Ok(self.history_has_room(work))
    }

    pub fn entry_covered(&self, span: Option<(u64, u64)>) -> bool {
        span.zip(self.entry_window_start_ms.zip(self.first_depth_after_effect))
            .is_some_and(|((first, last), (start, (end, _)))| first < start && last > end)
    }

    /// A generation an own fill has reached.
    fn reached(depth_ms: Option<u64>) -> Self {
        Self {
            entry_window_start_ms: None, effective_ms: None, others_level_lots: None, depth_ms, ahead_at_rest_lots: 0.0, first_depth_after_effect: None,
            printed_lots: 0, ahead_removals: AheadRemovals::default(),
            entry_belief: None, reached: true, settled: QueueBelief::point(0), pending_prints: Vec::new(), open_windows: Default::default(), last_window: None,
        }
    }

    /// The belief at the cut: the settled one served by the prints after
    /// its depth update, within the others' displayed level.
    /// None when serving the pending prints is not admitted.
    fn view(&self, others: Option<i64>, work: &mut FilterWork) -> Option<QueueBelief> {
        let mut belief = self.settled.clone();
        for &(_, lots, allocation) in &self.pending_prints {
            belief.serve(lots, allocation, work)?;
        }
        if let Some(others) = others {
            belief.cap(others);
        }
        Some(belief)
    }
}

/// The level a generation is entering (final design §6): the displayed
/// lots at its price at each depth update since the first sight of its
/// command, and the ordinary prints there, by exchange time. Its effect
/// time places it among them (`QueueEntry::rest`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collecting_since: Option<u64>,
    /// (exchange ms of the depth update, displayed lots, own lots among
    /// them that leave when the generation takes effect).
    updates: imbl::Vector<(u64, i64, i64)>,
    /// The prints at the price (`Print`).
    prints: imbl::Vector<Print>,
    // Allocation law in force at each closing cut where the odds changed.
    odds_by_cut: imbl::OrdMap<u64, f64>,
}

enum QueueRest {
    Placed(Box<QueueTrack>),
    /// No depth update at or after the effect time yet.
    Waiting,
    Unknown,
}

impl QueueEntry {
    /// The record holds at most the published budget's live entries.
    fn has_room(&self, work: &FilterWork, additional_odds: bool) -> bool {
        let records = self.updates.len().saturating_add(self.prints.len())
            .saturating_add(self.odds_by_cut.len());
        work.has_room(records.saturating_add(usize::from(additional_odds)))
    }

    fn begin(depth_ms: Option<u64>, prints: Option<(u64, u64)>, rebased: bool, level: Option<i64>, own_before: i64, odds: f64, work: &FilterWork) -> Option<Self> {
        if !work.has_room(1) { return None; }
        let (ms, level) = depth_ms.filter(|_| !rebased).zip(level)?;
        Some(Self {
            collecting_since: prints.map(|(_, last)| last),
            updates: imbl::vector![(ms, level, own_before)],
            prints: imbl::Vector::new(),
            odds_by_cut: imbl::ordmap! { ms => odds },
        })
    }

    /// Record the latest depth update; a level that is not covered, an
    /// update without its exchange time or a rebuilt book ends the record.
    fn follow(entry: &mut Option<Self>, depth_ms: Option<u64>, rebased: bool, level: Option<i64>, own_before: i64, odds: f64, work: &FilterWork) {
        let Some(held) = entry.as_mut() else { return };
        match (depth_ms.filter(|_| !rebased), level, held.updates.back().map(|update| update.0)) {
            (Some(ms), Some(level), Some(last)) if ms > last => {
                let changed = held.odds_by_cut.get_max().is_none_or(|(_, old)| *old != odds);
                if !held.has_room(work, changed) {
                    *entry = None;
                    return;
                }
                if changed {
                    held.odds_by_cut.insert(ms, odds);
                }
                held.updates.push_back((ms, level, own_before));
            }
            (Some(ms), Some(level), Some(last)) if ms == last => {
                // Two different depth cuts can share an exchange millisecond.
                // A changed level at the same timestamp has ambiguous ordering.
                if held.updates.back().is_some_and(|update| update.1 != level) {
                    *entry = None;
                }
            }
            _ => *entry = None,
        }
    }

    /// Conditional L2 bridge for a net addition in the entry window. Given
    /// the observed addition count, its unobserved times are uniform. Process
    /// each print and the effect in time order. Retain the number of joins
    /// still to come jointly with the depth seen by the entering generation.
    /// A path cannot consume liquidity before it arrives. The prints before
    /// and after the effect serve S_i ~ Binomial(V_i, p_i) (`Print`),
    /// conditional on their group totals `totals` (the caller enumerates
    /// them); the queue after the window is the entry depth less the service
    /// after the effect on the same path.
    #[allow(clippy::too_many_arguments)]
    fn entry_with_joins(
        from: u64, to: u64, effect: u64, initial: i64, joins: i64,
        groups: [&PrintService<'_>; 2], totals: (i64, i64), work: &mut FilterWork,
    ) -> Option<Option<(QueueBelief, QueueBelief)>> {
        // The two sorted slices bracket the effect, so their concatenation
        // already has the required (time, kind, index) order.
        let nodes = groups[0].prints.iter().enumerate().map(|(i, p)| (p.0, 0, i))
            .chain(std::iter::once((effect, 1, 0)))
            .chain(groups[1].prints.iter().enumerate().map(|(i, p)| (p.0, 2, i)));
        // (joins to come, entry depth, consumed, service left in the group,
        // service after the effect) and mass, sorted by key.
        type Key = (i64, Option<i64>, i64, i64, i64);
        let mut states: Vec<(Key, f64)> = vec![((joins, None, 0, totals.0, 0), 1.0)];
        let mut previous = from;
        for (ms, kind, index) in nodes {
            let elapsed = ms - previous;
            let share = if previous == to { 0.0 } else { elapsed as f64 / (to - previous) as f64 };
            let mut next: Vec<(Key, f64)> = Vec::new();
            for ((remaining, entry, consumed, service_left, served_after), mass) in states {
                let draws = match kind {
                    1 => vec![(0, 1.0)],
                    0 => groups[0].conditional(index, service_left),
                    _ => groups[1].conditional(index, service_left),
                };
                let arrivals = binomial(remaining, share, work)?;
                // Admit the memory of this state's successors before
                // forming them.
                let additional = arrivals.len().checked_mul(draws.len().max(1))?;
                work.admit(additional)?;
                next.try_reserve(additional).ok()?;
                for (added, probability) in arrivals {
                    let remaining = remaining - added;
                    let available = initial.checked_add(joins - remaining)?.checked_sub(consumed)?;
                    if kind == 1 {
                        if service_left != 0 { continue; }
                        next.push(((remaining, Some(available), consumed, totals.1, served_after), mass * probability));
                        continue;
                    }
                    for &(served, weight) in &draws {
                        if served > available { continue; }
                        let after = served_after + if kind == 2 { served } else { 0 };
                        next.push(((remaining, entry, consumed + served, service_left - served, after), mass * probability * weight));
                    }
                }
            }
            next.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            next.dedup_by(|later, earlier| {
                let same = later.0 == earlier.0;
                if same { earlier.1 += later.1; }
                same
            });
            previous = ms;
            states = next;
        }
        // The entry and queue laws copy every final state twice.
        work.admit(states.len().checked_mul(2)?)?;
        let (mut entry_atoms, mut settled_atoms) = (Vec::new(), Vec::new());
        for ((_, entry, _, service_left, served_after), mass) in states {
            let (Some(ahead), 0) = (entry, service_left) else { continue };
            if mass > 0.0 {
                entry_atoms.push((ahead, mass));
                settled_atoms.push(((ahead - served_after).max(0), mass));
            }
        }
        // No path can serve these totals: zero likelihood, not a refusal.
        if entry_atoms.is_empty() { return Some(None); }
        let mut entry = QueueBelief { atoms: entry_atoms, beyond: Vec::new() };
        entry.settle();
        let mut settled = QueueBelief { atoms: settled_atoms, beyond: Vec::new() };
        settled.settle();
        Some(Some((entry, settled)))
    }

    /// Place the generation at its effect time E, with `own_lots` resting.
    /// The update that contains E closes the window (t₀, t₁], t₀ < E ≤ t₁:
    /// L₀ others before it, L₁ after it (the own lots are displayed from E
    /// on). Its prints before E took V_b lots that never served the order;
    /// those from E on serve it. The change the prints do not account for
    /// is c removed lots (or joined lots when the level rose), spread
    /// evenly over the window under the base law: the part before E is
    /// Binomial(·, (E − t₀)/(t₁ − t₀)), and
    ///   A_E = L₀ − V_b − C_b   (removals)   or   L₀ − V_b + J_b   (joins).
    /// Everyone displayed at E is ahead, so the rest of the window is
    /// settled on a population of A_E; later updates are whole windows.
    fn rest(&self, effective_ms: u64, own_lots: i64, span: Option<(u64, u64)>, work: &mut FilterWork) -> Result<QueueRest> {
        let others = |&(ms, level, own_before): &(u64, i64, i64)| (level - if ms >= effective_ms { own_lots } else { own_before }).max(0);
        let Some(index) = self.updates.iter().position(|update| update.0 >= effective_ms) else { return Ok(QueueRest::Waiting) };
        if index == 0 {
            return Ok(QueueRest::Unknown);
        }
        let (from, to) = (self.updates[index - 1].0, self.updates[index].0);
        if self.collecting_since.is_none_or(|start| start > from) || to == effective_ms || self.prints.iter().any(|p| p.0 == effective_ms) {
            return Ok(QueueRest::Unknown);
        }
        let Some((first, last)) = span else { return Ok(QueueRest::Unknown) };
        if first >= from { return Ok(QueueRest::Unknown); }
        if last <= to { return Ok(QueueRest::Waiting); }
        let (before_level, after_level) = (others(&self.updates[index - 1]), others(&self.updates[index]));
        let mut prints: Vec<Print> = self.prints.iter().copied().collect();
        prints.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        // No current model parameter can stand in for a missing historical cut.
        let Some((_, &entry_odds)) = self.odds_by_cut.range(..=to).next_back() else {
            return Ok(QueueRest::Unknown);
        };
        let odds_at = |cut| self.odds_by_cut.range(to..=cut).next_back().map_or(entry_odds, |(_, v)| *v);
        let lots_in = |low: u64, high: u64| {
            let begin = prints.partition_point(|p| p.0 <= low);
            let end = prints.partition_point(|p| p.0 <= high);
            &prints[begin..end]
        };
        // A print at E's own millisecond is not known to follow it: it does not serve.
        let earlier = lots_in(from, effective_ms);
        let later = lots_in(effective_ms, to);
        let position = ((effective_ms - from) as f64 / (to - from) as f64).clamp(0.0, 1.0);
        // The prints' service is random (`Print`): the window's net change
        // is decomposed for each pair of totals served before and after E.
        let (Some(early), Some(late)) = (PrintService::new(earlier, work), PrintService::new(later, work))
            else { return Ok(QueueRest::Unknown) };
        let (early_totals, late_totals) = (early.total(), late.total());
        let Some(pairs) = early_totals.len().checked_mul(late_totals.len()) else { return Ok(QueueRest::Unknown) };
        if work.admit(pairs).is_none() {
            return Ok(QueueRest::Unknown);
        }
        let (mut atoms, mut removals) = (Vec::new(), AheadRemovals::default());
        let mut entry = QueueBelief { atoms: Vec::new(), beyond: Vec::new() };
        for &(early_served, early_mass) in &early_totals {
            for &(late_served, late_mass) in &late_totals {
                let pair = early_mass * late_mass;
                let unattributed = before_level - after_level - early_served - late_served;
                if unattributed < 0 {
                    let (placed, final_queue) = match Self::entry_with_joins(from, to, effective_ms, before_level,
                        -unattributed, [&early, &late], (early_served, late_served), work) {
                        // Refused its resources: the queue law is Unknown.
                        None => return Ok(QueueRest::Unknown),
                        // These totals cannot be served on any path: the pair
                        // has zero likelihood and leaves the mixture.
                        Some(None) => continue,
                        Some(Some(laws)) => laws,
                    };
                    // The mixture keeps copies of both laws to the end.
                    if work.admit(placed.atoms.len() + final_queue.atoms.len()).is_none() {
                        return Ok(QueueRest::Unknown);
                    }
                    entry.atoms.extend(placed.atoms.iter().map(|&(lots, mass)| (lots, pair * mass)));
                    atoms.extend(final_queue.atoms.iter().map(|&(lots, mass)| (lots, pair * mass)));
                } else {
                    let Some(splits) = binomial(unattributed, position, work) else { return Ok(QueueRest::Unknown) };
                    for (split, weight) in splits {
                        let split = split.clamp(0, unattributed.abs());
                        let at_effect = before_level - early_served - split;
                        let removed_after = unattributed - split;
                        let Some((belief, added)) = late.settle(
                            &QueueBelief::point(at_effect), at_effect, late_served + removed_after,
                            (effective_ms, to), odds_at(to), [(late_served, 1.0)], work,
                        )?
                        else { return Ok(QueueRest::Unknown) };
                        let weight = pair * weight;
                        if work.admit(belief.atoms.len() + 1).is_none() {
                            return Ok(QueueRest::Unknown);
                        }
                        entry.atoms.push((at_effect, weight));
                        removals = removals.plus(added.scaled(weight));
                        atoms.extend(belief.atoms.iter().map(|&(lots, mass)| (lots, weight * mass)));
                    }
                }
            }
        }
        if entry.atoms.is_empty() {
            // No pair of totals is feasible: the facts have zero likelihood
            // under the allocation law.
            return Ok(QueueRest::Unknown);
        }
        entry.settle();
        let mut settled = QueueBelief { atoms, beyond: Vec::new() };
        settled.settle();
        settled.cap(after_level);
        let mut track = QueueTrack {
            entry_window_start_ms: Some(from),
            effective_ms: Some(effective_ms),
            first_depth_after_effect: self.updates.iter().find(|(ms, _, _)| *ms > effective_ms)
                .map(|&(ms, lots, _)| (ms, lots)),
            others_level_lots: Some(after_level), depth_ms: Some(to), ahead_at_rest_lots: entry.mean(),
            entry_belief: Some(entry),
            printed_lots: self.prints.iter().filter(|print| print.0 > effective_ms).map(|print| print.1).sum(),
            ahead_removals: removals, reached: false, settled, pending_prints: Vec::new(), open_windows: Default::default(), last_window: None,
        };
        for (before, after) in self.updates.iter().skip(index).zip(self.updates.iter().skip(index + 1)) {
            let (level_before, level_now) = (others(before), others(after));
            let window = QueueWindow {
                frozen_odds: Some(odds_at(after.0)),
                before: track.settled.clone(), removals_before: track.ahead_removals,
                level_before_lots: level_before, fall_lots: (level_before - level_now).max(0),
                from_ms: before.0, to_ms: after.0, prints: lots_in(before.0, after.0).to_vec(),
            };
            let Some((settled, added)) = window.settle(odds_at(after.0), work)? else { return Ok(QueueRest::Unknown) };
            track.settled = settled;
            track.settled.cap(level_now);
            track.ahead_removals = window.removals_before.plus(added);
            track.others_level_lots = Some(level_now);
            track.depth_ms = Some(after.0);
            if !track.advance_window(window, span, work) { return Ok(QueueRest::Unknown); }
        }
        let last = track.depth_ms.unwrap_or(to);
        track.pending_prints = self.prints.iter().copied().filter(|print| print.0 > last).collect();
        Ok(QueueRest::Placed(Box::new(track)))
    }
}

/// One depth update of an own order's level as the belief is settled over
/// it: the belief before it, the others' displayed lots before it, their
/// fall, the window of exchange time it closes and the prints in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frozen_odds: Option<f64>,
    before: QueueBelief,
    removals_before: AheadRemovals,
    level_before_lots: i64,
    fall_lots: i64,
    from_ms: u64,
    to_ms: u64,
    prints: Vec<Print>,
}

impl QueueWindow {
    fn covers(&self, additional: i64) -> bool {
        self.prints.iter().try_fold(additional, |lots, p| lots.checked_add(p.1))
            .is_some_and(|lots| lots <= self.fall_lots)
    }

    fn settle(&self, odds: f64, work: &mut FilterWork) -> Result<Option<(QueueBelief, AheadRemovals)>> {
        let mut prints = std::borrow::Cow::Borrowed(self.prints.as_slice());
        if !prints.is_sorted_by_key(|p| (p.0, p.1)) {
            prints.to_mut().sort_by_key(|p| (p.0, p.1));
        }
        let Some(service) = PrintService::new(&prints, work) else { return Ok(None) };
        service.settle(&self.before, self.level_before_lots, self.fall_lots,
            (self.from_ms, self.to_ms), odds, service.total(), work)
    }
}

impl PrintService<'_> {
    /// The belief after the window and the removals ahead it expects; None
    /// when the memory of the expansion is not admitted.
    /// Print i serves S_i ~ Binomial(V_i, p_i) lots of the level (`Print`);
    /// the fall the prints do not account for, C = max(fall − ΣS, 0), is c
    /// removed lots among the L others, spread evenly over the window under
    /// the base law, so the removal counts between successive prints are
    /// multinomial (factored into conditional binomials). The joint law is
    /// enumerated exactly on (removals to come, service to come, others
    /// left): the total ΣS first (the convolution of the prints' laws, or
    /// its known total when the caller has conditioned on it), then each S_i
    /// conditional on the service still to come. With every p = 1 this is the
    /// deterministic decomposition C = max(fall − ΣV, 0). Probability mass is
    /// conserved: every branch is kept or the whole window is Unknown.
    #[allow(clippy::too_many_arguments)]
    fn settle(
        &self, before: &QueueBelief, level_before_lots: i64, fall_lots: i64, (from_ms, to_ms): (u64, u64),
        odds: f64, totals: impl IntoIterator<Item = (i64, f64)>, work: &mut FilterWork,
    ) -> Result<Option<(QueueBelief, AheadRemovals)>> {
        let prints = self.prints;
        let log_odds = odds.ln();
        let remove = |belief: &mut QueueBelief, lots: i64, population: i64| -> Result<AheadRemovals> {
            if lots <= 0 || population <= 0 {
                return Ok(AheadRemovals::default());
            }
            let (expected, slope) = belief.remove(lots, population, odds)?;
            Ok(AheadRemovals { expected_lots: expected, slope_lots: slope, slope_log_odds_lots: slope * log_odds })
        };
        // (removals to come, service to come, others left) → (mass, belief).
        let mut states: BTreeMap<(i64, i64, i64), (f64, QueueBelief)> = BTreeMap::new();
        for (total, mass) in totals {
            let removed = (fall_lots - total).max(0);
            if work.admit(before.atoms.len()).is_none() {
                return Ok(None);
            }
            merge_state(&mut states, (removed, total, level_before_lots), mass, before);
        }
        let mut exposure = AheadRemovals::default();
        let mut previous = from_ms;
        for index in 0..=prints.len() {
            let last = index == prints.len();
            let ms = if last { to_ms } else { prints[index].0 }.clamp(previous, to_ms);
            let fraction = if ms == to_ms { 1.0 } else {
                (ms - previous) as f64 / (to_ms - previous) as f64
            };
            // (state, queue ahead, mass) of every successor atom.
            let mut next: Vec<((i64, i64, i64), i64, i64, f64)> = Vec::new();
            for ((remaining, service_left, population), (mass, belief)) in states {
                let draws = if last { vec![(0, 1.0)] } else { self.conditional(index, service_left) };
                let Some(counts) = binomial(remaining, fraction, work) else { return Ok(None) };
                for (count, probability) in counts {
                    let branch = mass * probability;
                    if branch == 0.0 { continue; }
                    // The copy, and the removal's allocation over its k ≤
                    // count for every atom, before either is done.
                    // The removal also fills a dense vector over the
                    // belief's span widened by the count.
                    let count_lots = usize::try_from(count).unwrap_or(usize::MAX);
                    let span = belief.atoms.last().zip(belief.atoms.first())
                        .map_or(0, |(high, low)| usize::try_from(high.0 - low.0).unwrap_or(usize::MAX));
                    let Some(removal) = belief.atoms.len().checked_mul(count_lots.saturating_add(2))
                        .map(|allocation| allocation.max(span.saturating_add(count_lots).saturating_add(1)))
                        else { return Ok(None) };
                    if work.admit(removal).is_none() {
                        return Ok(None);
                    }
                    let mut after = belief.clone();
                    exposure = exposure.plus(remove(&mut after, count, population)?.scaled(branch));
                    // The joint (A, U) support: a service of others past
                    // the lots ahead reached lots behind the order, so the
                    // order was wholly served (U saturates at REACHED_PAST).
                    let support = after.joint_atoms().count();
                    // Admit the memory of these successors before forming them.
                    let Some(additional) = support.checked_mul(draws.len()) else { return Ok(None) };
                    if work.admit(additional).is_none() || next.try_reserve(additional).is_err() {
                        return Ok(None);
                    }
                    for &(served, weight) in &draws {
                        let key = (remaining - count, service_left - served, population - count - served);
                        next.extend(after.joint_atoms().map(|(ahead, u, w)| {
                            let u = if served > ahead { REACHED_PAST } else { u };
                            (key, (ahead - served).max(0), u, branch * weight * w)
                        }));
                    }
                }
            }
            next.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            // The regrouping copies every entry into the next states.
            if work.admit(next.len()).is_none() {
                return Ok(None);
            }
            states = BTreeMap::new();
            for group in next.chunk_by(|a, b| a.0 == b.0) {
                let mass = group.iter().map(|entry| entry.3).sum::<f64>();
                let belief = QueueBelief::from_joint(group.iter().map(|entry| (entry.1, entry.2, entry.3)))?;
                states.insert(group[0].0, (mass, belief));
            }
            previous = ms;
        }
        if work.admit(states.values().map(|(_, belief)| belief.joint_atoms().count()).sum()).is_none() {
            return Ok(None);
        }
        let mut joint = states.iter()
            .filter(|((remaining, service_left, _), _)| *remaining == 0 && *service_left == 0)
            .flat_map(|(_, (mass, belief))| belief.joint_atoms().map(move |(ahead, u, w)| (ahead, u, mass * w)))
            .peekable();
        if joint.peek().is_none() {
            return Err("queue window lost its conditional mass".into());
        }
        Ok(Some((QueueBelief::from_joint(joint)?, exposure)))
    }
}

/// Add `mass` of `belief` to the state `key`, mixing beliefs by mass.
fn merge_state(states: &mut BTreeMap<(i64, i64, i64), (f64, QueueBelief)>, key: (i64, i64, i64), mass: f64, belief: &QueueBelief) {
    match states.get_mut(&key) {
        Some((held, existing)) => {
            let total = *held + mass;
            let joint = existing.joint_atoms().map(|(a, u, w)| (a, u, w * *held / total))
                .chain(belief.joint_atoms().map(|(a, u, w)| (a, u, w * mass / total)));
            if let Ok(mixed) = QueueBelief::from_joint(joint) {
                *existing = mixed;
            }
            *held = total;
        }
        None => {
            states.insert(key, (mass, belief.clone()));
        }
    }
}

/// The removals ahead of one own generation that its queue belief expects
/// (final design §6, §12), the label's model side. One law of removal
/// allocation holds everywhere: every external lot leaves at its own rate,
/// a lot ahead of the order at ω times the rate of one behind it
/// (`QueueRemovalLaw`). Of c identifiable removals among L others, a of them
/// ahead, the number C ahead is then Fisher's noncentral hypergeometric law
/// with odds ω, the exponential family p_θ(k) ∝ C(a,k)C(L−a,c−k)e^{θk},
/// θ = ln ω (`QueueBelief::remove`), so ∂E[C]/∂θ = Var[C]. Over the
/// generation the belief gives Σ E[C] and Σ Var[C], each window at the ω it
/// was conditioned under, and Σ θ·Var[C]: the linearization
/// E[K](θ) ≈ Σ E[C] + θ Σ Var[C] − Σ θ_w Var[C] of the removals ahead the
/// label K counts (`QueueRemovalCalibration` in the Learner). The belief of
/// each window is held fixed: the change of earlier windows' allocation
/// with θ is left out of the slope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AheadRemovals {
    /// Σ E[C], lots.
    pub expected_lots: f64,
    /// Σ ∂E[C]/∂θ = Σ E_A Var[C | A], lots.
    pub slope_lots: f64,
    /// Σ θ_w ∂E[C]/∂θ, each window's slope at the log odds it was taken at.
    pub slope_log_odds_lots: f64,
}

impl AheadRemovals {
    /// Exposure after the first observed bound used by a private label.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            expected_lots: self.expected_lots - earlier.expected_lots,
            slope_lots: self.slope_lots - earlier.slope_lots,
            slope_log_odds_lots: self.slope_log_odds_lots - earlier.slope_log_odds_lots,
        }
    }
    fn plus(self, other: Self) -> Self {
        Self {
            expected_lots: self.expected_lots + other.expected_lots,
            slope_lots: self.slope_lots + other.slope_lots,
            slope_log_odds_lots: self.slope_log_odds_lots + other.slope_log_odds_lots,
        }
    }

    fn scaled(self, weight: f64) -> Self {
        Self {
            expected_lots: self.expected_lots * weight,
            slope_lots: self.slope_lots * weight,
            slope_log_odds_lots: self.slope_log_odds_lots * weight,
        }
    }
}

/// The belief over the external lots A ahead of one own resting order: a
/// probability mass on whole lots (final design §3 FIFO, §6), the one
/// FIFO primitive of the Trader's filter and of the kernel (maintainer
/// decision 2026-12-09, scheme (a)): the kernel applies the same laws to
/// one concrete latent queue (`QueueBelief::point`). No probability mass is
/// dropped: a term leaves the support only when it underflows binary64, so
/// the support is as wide as the allocation noise of the removals observed.
/// The belief is never read at its mean for a prediction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueBelief {
    /// (lots, probability), lots strictly increasing, probabilities summing to 1.
    atoms: Vec<(i64, f64)>,
    /// The joint coordinate of own fills matched but not yet reported
    /// (final design "信念与可估覆盖"). Under FIFO an order with external
    /// lots ahead (A > 0) cannot have been reached, so its unreported fill
    /// is 0; only at A = 0 can service have run past the front. This is
    /// the conditional law, given A = 0, of the lots served past the front
    /// since the last private report, U = Σ max(S − A, 0): (lots,
    /// probability), lots strictly increasing, summing to 1. Empty: the
    /// point U = 0 (no service past the front). The own fill is min(Q, U),
    /// Q the order's remaining lots, applied where it is read
    /// (`pipeline::StageCut`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    beyond: Vec<(i64, f64)>,
}

/// U at which the order is wholly filled whatever its size: a window's
/// service of others behind the order (`QueueWindow::settle`) consumed it.
pub const REACHED_PAST: i64 = i64::MAX / 4;

impl QueueBelief {
    pub fn point(lots: i64) -> Self {
        Self { atoms: vec![(lots.max(0), 1.0)], beyond: Vec::new() }
    }

    /// Visit the conditional FIFO law without copying the hidden-service
    /// distribution or allocating its expansion before solver admission.
    pub(crate) fn joint_atoms(&self) -> impl Iterator<Item = (i64, i64, f64)> + '_ {
        self.atoms.iter().flat_map(|&(ahead, mass)| {
            let past = if ahead == 0 && !self.beyond.is_empty() {
                self.beyond.as_slice()
            } else {
                &[(0, 1.0)]
            };
            past.iter().map(move |&(u, m)| (ahead, u, mass * m))
        })
    }

    /// The belief of a joint (A, U, mass) support, normalized; U at A > 0
    /// must be 0 (FIFO: an order not reached has no fill).
    pub fn from_joint(joint: impl IntoIterator<Item = (i64, i64, f64)>) -> Result<Self> {
        let mut atoms: BTreeMap<i64, f64> = BTreeMap::new();
        let mut past: BTreeMap<i64, f64> = BTreeMap::new();
        for (ahead, u, mass) in joint {
            if ahead < 0 || u < 0 || (ahead > 0 && u != 0) || !(mass.is_finite() && mass >= 0.0) {
                return Err("invalid joint queue atom".into());
            }
            if mass == 0.0 { continue; }
            *atoms.entry(ahead).or_insert(0.0) += mass;
            if ahead == 0 {
                *past.entry(u).or_insert(0.0) += mass;
            }
        }
        if atoms.is_empty() {
            return Err("joint queue belief has no mass".into());
        }
        let mut belief = Self { atoms: atoms.into_iter().collect(), beyond: past.into_iter().collect() };
        belief.settle();
        belief.normalize_beyond();
        Ok(belief)
    }

    fn zero_mass(&self) -> f64 {
        self.atoms.first().filter(|atom| atom.0 == 0).map_or(0.0, |atom| atom.1)
    }

    /// After a change of the queue atoms that serves nothing past the front
    /// (a removal ahead, a cap), the mass that newly reached A = 0 carries
    /// U = 0: mix it into the conditional law in proportion.
    fn rebalance_beyond(&mut self, zero_before: f64) {
        let zero_after = self.zero_mass();
        if self.beyond.is_empty() {
            return;
        }
        if !(zero_after > 0.0) {
            self.beyond.clear();
            return;
        }
        if zero_after > zero_before {
            let kept = zero_before / zero_after;
            for atom in &mut self.beyond {
                atom.1 *= kept;
            }
            match self.beyond.first_mut() {
                Some(first) if first.0 == 0 => first.1 += 1.0 - kept,
                _ => self.beyond.insert(0, (0, 1.0 - kept)),
            }
        }
        self.normalize_beyond();
    }

    fn normalize_beyond(&mut self) {
        self.beyond.retain(|atom| atom.1 > 0.0);
        let total: f64 = self.beyond.iter().map(|atom| atom.1).sum();
        if !(total > 0.0) || (self.beyond.len() == 1 && self.beyond[0].0 == 0) {
            self.beyond.clear();
            return;
        }
        for atom in &mut self.beyond {
            atom.1 /= total;
        }
    }

    /// A = 0 after a private report of `reported` more own lots, with the
    /// unreported service carried from the belief before the report
    /// conditioned on A = 0 (the point U = 0 without one).
    pub fn reached_after_report(prior: Option<&QueueBelief>, reported: i64) -> Self {
        let mut held = Self::point(0);
        if let Some(prior) = prior.filter(|prior| prior.zero_mass() > 0.0) {
            held.beyond = prior.beyond.clone();
        }
        held.after_report(reported);
        held
    }

    /// A private report of `reported` more own lots: the unreported lots
    /// are conditioned on U ≥ reported and lose them (U' = U − reported).
    /// A report beyond every supported U leaves U' = 0 (the report itself
    /// is the authority; the filter's service then under-counted).
    pub fn after_report(&mut self, reported: i64) {
        if reported <= 0 || self.beyond.is_empty() {
            return;
        }
        let first = self.beyond.partition_point(|a| a.0 < reported);
        self.beyond.drain(..first);
        for atom in &mut self.beyond { atom.0 -= reported; }
        self.normalize_beyond();
    }

    // Service past the remaining order cannot increase own fills.
    fn cap_unreported(&mut self, remaining: i64) {
        let first = self.beyond.partition_point(|a| a.0 < remaining);
        if first == self.beyond.len() { return; }
        let tail = self.beyond[first..].iter().map(|a| a.1).sum();
        self.beyond.truncate(first);
        self.beyond.push((remaining, tail));
        self.normalize_beyond();
    }

    pub fn validate(&self) -> Result<()> {
        let mass: f64 = self.atoms.iter().map(|atom| atom.1).sum();
        if self.atoms.is_empty()
            || self.atoms.iter().any(|&(lots, mass)| lots < 0 || !(mass.is_finite() && mass > 0.0))
            || self.atoms.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || (mass - 1.0).abs() > self.atoms.len() as f64 * f64::EPSILON
        {
            return Err("invalid queue belief".into());
        }
        if !self.beyond.is_empty() {
            let total: f64 = self.beyond.iter().map(|atom| atom.1).sum();
            if self.zero_mass() <= 0.0
                || self.beyond.iter().any(|&(lots, mass)| lots < 0 || !(mass.is_finite() && mass > 0.0))
                || self.beyond.windows(2).any(|pair| pair[0].0 >= pair[1].0)
                || (total - 1.0).abs() > self.beyond.len() as f64 * f64::EPSILON
            {
                return Err("invalid unreported fill belief".into());
            }
        }
        Ok(())
    }

    pub fn atoms(&self) -> &[(i64, f64)] {
        &self.atoms
    }

    pub fn mean(&self) -> f64 {
        self.atoms.iter().map(|&(lots, mass)| lots as f64 * mass).sum()
    }

    /// Merge equal lots, drop zero masses and normalize.
    fn settle(&mut self) {
        self.atoms.sort_by_key(|atom| atom.0);
        self.atoms.dedup_by(|next, prior| {
            if next.0 != prior.0 { return false; }
            prior.1 += next.1;
            true
        });
        let merged = &mut self.atoms;
        merged.retain(|atom| atom.1 > 0.0);
        let total: f64 = merged.iter().map(|atom| atom.1).sum();
        for atom in merged {
            atom.1 /= total;
        }
    }

    /// Exact FIFO displacement and service beyond the front.
    pub(crate) fn displace(ahead: i64, served: i64) -> (i64, i64) {
        ((ahead - served).max(0), (served - ahead).max(0))
    }

    /// One removal is a Bernoulli draw from the tilted population.
    pub(crate) fn removal_probability(ahead: i64, behind: i64, odds: f64) -> Result<(f64, f64)> {
        if ahead < 0 || behind < 0 || (ahead == 0 && behind == 0) || !odds.is_finite() || odds <= 0. {
            return Err("invalid queue removal".into());
        }
        if ahead == 0 { return Ok((0., 1.)); }
        if behind == 0 { return Ok((1., 0.)); }
        // Divide by the larger weight to avoid overflow and retain small tails.
        let (a,b) = if odds >= 1. { (ahead as f64, behind as f64 / odds) }
            else { (ahead as f64 * odds, behind as f64) };
        Ok((a / (a+b), b / (a+b)))
    }

    /// A print of `lots` ordinary lots at the price with allocation
    /// probability `allocation`: S ~ Binomial(lots, allocation) of them reach
    /// the queue from the front, A' = max(A − S, 0), mixed over S on its
    /// whole support (allocation 1: the shift by `lots`). None, the belief
    /// unchanged, when the memory of the expansion is not admitted.
    pub fn serve(&mut self, lots: i64, allocation: f64, work: &mut FilterWork) -> Option<()> {
        if lots <= 0 {
            return Some(());
        }
        let law = binomial(lots, allocation, work)?;
        // The joint (A, U) support: U only at A = 0. A print of S lots
        // reaching the queue moves (a, u) to (a − S, u) while S ≤ a, else
        // to (0, u + S − a): the service past the front is the own order's
        // (unreported until its private report).
        let branches = self.joint_atoms().count().checked_mul(law.len())?;
        work.admit(branches)?;
        let next = self.joint_atoms().flat_map(|(ahead, u, mass)| {
            law.iter().map(move |&(served, probability)| {
                let (left, past) = Self::displace(ahead, served);
                (left, u.saturating_add(past).min(REACHED_PAST), mass * probability)
            })
        });
        let updated = Self::from_joint(next).ok()?;
        *self = updated;
        Some(())
    }


    /// Everything ahead is displayed: A ≤ the others' level.
    pub fn cap(&mut self, level: i64) {
        let level = level.max(0);
        if self.atoms.last().is_some_and(|atom| atom.0 > level) {
            let zero_before = self.zero_mass();
            for atom in &mut self.atoms {
                atom.0 = atom.0.min(level);
            }
            self.settle();
            self.rebalance_beyond(zero_before);
        }
    }

    /// An identifiable removal of `removed` lots among the `population`
    /// others displayed at the price (final design §6): with A = a ahead,
    /// the number C removed ahead has
    ///   P(C = k) ∝ C(a, k) C(L − a, c − k) ω^k,
    /// the hypergeometric allocation of uniform cancellation at ω = 1 and
    /// its support-preserving exponential tilt otherwise (final design §12:
    /// p_θ ∝ p_0 e^{θk}, ω = e^θ): the allocation of the c removals when a
    /// lot ahead leaves at ω times the rate of a lot behind
    /// (`AheadRemovals`). Each atom moves to a − k with that mass. Returns
    /// E[C] and E_A Var[C | A] under the belief before the removal.
    pub fn remove(&mut self, removed: i64, population: i64, odds: f64) -> Result<(f64, f64)> {
        if removed <= 0 {
            return Ok((0.0, 0.0));
        }
        if population <= 0 || !(odds.is_finite() && odds > 0.0) {
            return Err("invalid queue removal".into());
        }
        let removed = removed.min(population);
        let highest = self.atoms.last().map_or(0, |atom| atom.0.min(population));
        let lowest = (self.atoms.first().map_or(0, |atom| atom.0.min(population)) - removed).max(0);
        // A pair of distant queue atoms need not allocate the gap between
        // them. Use a dense accumulator only when its storage fits within
        // the size of the input (lots, mass) pairs.
        let width = usize::try_from(highest - lowest).ok().and_then(|v| v.checked_add(1));
        let dense = width.filter(|&w| w <= self.atoms.len().saturating_mul(2));
        let mut mass = vec![0.0_f64; dense.unwrap_or(0)];
        let mut sparse = BTreeMap::<i64, f64>::new();
        let mut accumulate = |lots: i64, weight: f64| {
            if dense.is_some() { mass[(lots - lowest) as usize] += weight; }
            else { *sparse.entry(lots).or_default() += weight; }
        };
        let mut weights = Vec::<(i64, f64)>::new();
        let (mut expected, mut variance) = (0.0, 0.0);
        for &(lots, weight) in &self.atoms {
            let ahead = lots.min(population);
            let behind = population - ahead;
            if removed == 1 {
                let (p, q) = Self::removal_probability(ahead, behind, odds)?;
                expected += weight * p;
                variance += weight * p * q;
                if p > 0. { accumulate(ahead - 1, weight * p); }
                if q > 0. { accumulate(ahead, weight * q); }
                continue;
            }
            let least = (removed - behind).max(0);
            let most = ahead.min(removed);
            // w(k + 1) / w(k), decreasing in k.
            let ratio = |k: i64| odds * (ahead - k) as f64 * (removed - k) as f64
                / ((k + 1) as f64 * (behind - removed + k + 1) as f64);
            // The mode: the least k whose next weight is smaller.
            let (mut low, mut high) = (least, most);
            while low < high {
                let middle = low + (high - low) / 2;
                if ratio(middle) < 1.0 { high = middle; } else { low = middle + 1; }
            }
            let mode = low;
            weights.clear();
            weights.push((mode, 1.0));
            let mut value = 1.0;
            let mut k = mode;
            while k < most {
                value *= ratio(k);
                k += 1;
                if value == 0.0 { break; }
                weights.push((k, value));
            }
            value = 1.0;
            k = mode;
            while k > least {
                value /= ratio(k - 1);
                k -= 1;
                if value == 0.0 { break; }
                weights.push((k, value));
            }
            let total: f64 = weights.iter().map(|entry| entry.1).sum();
            let mean = weights.iter().map(|&(k, value)| k as f64 * value).sum::<f64>() / total;
            let spread = weights.iter().map(|&(k, value)| (k as f64 - mean).powi(2) * value).sum::<f64>() / total;
            expected += weight * mean;
            variance += weight * spread;
            for &(k, value) in &weights {
                accumulate(ahead - k, weight * value / total);
            }
        }
        let zero_before = self.zero_mass();
        self.atoms.clear();
        if dense.is_some() {
            self.atoms.extend(mass.into_iter().enumerate().filter(|entry| entry.1 > 0.0)
                .map(|(offset, mass)| (lowest + offset as i64, mass)));
        } else {
            self.atoms.extend(sparse);
        }
        self.settle();
        self.rebalance_beyond(zero_before);
        Ok((expected, variance))
    }

    #[cfg(test)]
    /// T_k = Σ_a π(a) Pr(V ≥ a + k | A = a, z) of the k-th own lot (k ≥ 1)
    /// in one conditional service episode; `tail(a, k)` is that conditional
    /// service tail. The belief is mixed, never replaced by its mean.
    pub fn lot_probability(&self, k: i64, tail: impl Fn(i64, i64) -> f64) -> Result<f64> {
        if k < 1 {
            return Err("own lots are counted from 1".into());
        }
        let mut total = 0.0;
        for &(ahead, mass) in &self.atoms {
            let q = tail(ahead, k);
            if !(q.is_finite() && (0.0..=1.0).contains(&q)) {
                return Err("service tail is not a probability".into());
            }
            total += mass * q;
        }
        Ok(total)
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    /// A service law over whole lots must already be normalized: a
    /// truncated law is refused, never renormalized over its kept support.
    fn checked_service(service: &[(i64, f64)]) -> Result<()> {
        let total: f64 = service.iter().map(|entry| entry.1).sum();
        if service.is_empty()
            || service.iter().any(|&(lots, p)| lots < 0 || !(p.is_finite() && p >= 0.0))
            || (total - 1.0).abs() > 4.0 * f64::EPSILON * service.len() as f64
        {
            return Err("service law is not a normalized law over whole lots".into());
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    /// The joint law of the own fill f = min(Q, max(V − A, 0)) and the
    /// queue A' = max(A − V, 0) after one service episode of law `service`
    /// against an order with `remaining` lots: (f, P(f), belief of A' given
    /// f), the point 0 whenever f > 0. A law of infinite support (Poisson)
    /// is passed with its tail merged into one point v* ≥ max(A) + Q: f and
    /// A' saturate there, so the merge is exact, whereas a truncated law is
    /// refused.
    pub fn serve_outcomes(&self, service: &[(i64, f64)], remaining: i64) -> Result<Vec<(i64, f64, QueueBelief)>> {
        Self::checked_service(service)?;
        let mut filled: BTreeMap<i64, f64> = BTreeMap::new();
        let mut unfilled = Vec::new();
        for &(ahead, pa) in &self.atoms {
            for &(served, pv) in service {
                let (left, past) = Self::displace(ahead, served);
                let fill = past.min(remaining.max(0));
                if fill > 0 {
                    *filled.entry(fill).or_insert(0.0) += pa * pv;
                } else if pa * pv > 0.0 {
                    unfilled.push((left, pa * pv));
                }
            }
        }
        let mut out = Vec::with_capacity(filled.len() + 1);
        let unfilled_mass: f64 = unfilled.iter().map(|entry: &(i64, f64)| entry.1).sum();
        if unfilled_mass > 0.0 {
            let mut belief = Self { atoms: unfilled, beyond: Vec::new() };
            belief.settle();
            out.push((0, unfilled_mass, belief));
        }
        out.extend(filled.into_iter().map(|(fill, mass)| (fill, mass, Self::point(0))));
        Ok(out)
    }

    #[cfg(test)]
    /// A private fill of `fill` lots (0 < f ≤ remaining) reported late
    /// conditions the belief at its real match time, not at the report:
    /// π(a | f) ∝ π(a) Pr(min(Q, max(V − a, 0)) = f) under the service law
    /// of the episode up to the match. Returns the posterior of A just
    /// before the match (A = 0 after it) and the fill's likelihood; a zero
    /// likelihood is a law that does not support the fact. The caller
    /// replays the events after the match time on the posterior.
    pub fn condition_on_fill(&self, service: &[(i64, f64)], remaining: i64, fill: i64) -> Result<(QueueBelief, f64)> {
        if fill < 1 || fill > remaining {
            return Err("a private fill must be positive and at most the remaining lots".into());
        }
        Self::checked_service(service)?;
        let mut atoms = Vec::new();
        let mut likelihood = 0.0;
        for &(ahead, pa) in &self.atoms {
            let p: f64 = service.iter()
                .filter(|&&(served, _)| (served - ahead).max(0).min(remaining) == fill)
                .map(|entry| entry.1)
                .sum();
            if p > 0.0 {
                atoms.push((ahead, pa * p));
                likelihood += pa * p;
            }
        }
        if !(likelihood > 0.0) {
            return Err("the private fill has zero probability under the queue belief".into());
        }
        let mut belief = Self { atoms, beyond: Vec::new() };
        belief.settle();
        Ok((belief, likelihood))
    }
}

/// Binomial(n, p) on whole lots: (k, P(K = k)), from its mode outward
/// until a term underflows binary64, normalized. The
/// terms follow P(k + 1)/P(k) = (n − k)p / ((k + 1)(1 − p)).
fn binomial(n: i64, p: f64, work: &mut FilterWork) -> Option<Vec<(i64, f64)>> {
    let n = n.max(0);
    let p = p.clamp(0.0, 1.0);
    work.admit(1)?;
    if n == 0 || p <= 0.0 {
        return Some(vec![(0, 1.0)]);
    }
    if p >= 1.0 {
        return Some(vec![(n, 1.0)]);
    }
    if !p.is_finite() { return None; }
    let odds = p / (1.0 - p);
    let ratio = |k: i64| (n - k) as f64 * odds / (k + 1) as f64;
    let mode = ((((n as u64) + 1) as f64 * p).floor() as i64).clamp(0, n);
    let mut terms = vec![(mode, 1.0)];
    // Charge only representable terms, before growing the buffer. The
    // lower tail reversed followed by the upper tail is already sorted.
    let (mut value, mut k) = (1.0, mode);
    while k > 0 {
        value /= ratio(k - 1);
        k -= 1;
        if value == 0.0 { break; }
        work.admit(1)?;
        terms.try_reserve(1).ok()?;
        terms.push((k, value));
    }
    terms.reverse();
    (value, k) = (1.0, mode);
    while k < n {
        value *= ratio(k);
        k += 1;
        if value == 0.0 { break; }
        work.admit(1)?;
        terms.try_reserve(1).ok()?;
        terms.push((k, value));
    }
    let total: f64 = terms.iter().map(|term| term.1).sum();
    for term in &mut terms {
        term.1 /= total;
    }
    Some(terms)
}

/// One ordinary print at an own order's price: (exchange ms, ordinary lots
/// V, allocation probability p_c). Of its V lots, S ~ Binomial(V, p_c)
/// reach the displayed FIFO queue at the price; p_c is the
/// `ConditionalServiceLaw::allocation_probability` of the model installed
/// when the print was observed (`ExecutionBelief::observe_trade`), never
/// recomputed under a later law.
pub type Print = (u64, i64, f64);

/// The admission of one event's conditional FIFO expansions against the
/// published `QueueFilterBudget` (final design §7). Every expansion states
/// the entries it would form, copy or touch before it does so; the event's
/// cumulative count bounds both its live memory (`states`, an upper bound
/// of the peak: nothing is credited back) and its work (`work`). Past
/// either the expansion is refused and the order's queue law is Unknown. The count is deterministic, so a WAL replay under
/// the same model expands the same way; `try_reserve` remains only the
/// second guard against the allocator.
pub struct FilterWork<'a> {
    states: u64,
    work: u64,
    charged: u64,
    /// Admissions refused in the event.
    refusals: u64,
    /// The probe's caller-side stop (a CPU-time slice), never set on the
    /// hot path. It is read when the entries formed reach `next_stop_check`,
    /// which then doubles: O(log n) reads for n entries, and an overshoot of
    /// the slice of at most the work done before the last read.
    stop: Option<&'a mut dyn FnMut() -> bool>,
    next_stop_check: u64,
}

impl<'a> FilterWork<'a> {
    /// The budget of the installed model; without one nothing is admitted.
    pub fn of(budget: Option<super::model::QueueFilterBudget>) -> Self {
        let (states, work) = budget.map_or((0, 0), |budget| (budget.states, budget.work));
        Self { states, work, charged: 0, refusals: 0, stop: None, next_stop_check: 0 }
    }

    #[cfg(test)]
    fn unlimited() -> Self {
        Self { states: u64::MAX, work: u64::MAX, charged: 0, refusals: 0, stop: None, next_stop_check: 0 }
    }

    /// Admit `additional` entries (formed, copied or touched). Every entry
    /// the event forms is counted as live until the event ends — an upper
    /// bound of its peak memory, whatever is dropped before — and as work.
    fn admit(&mut self, additional: usize) -> Option<()> {
        let stopped = self.charged >= self.next_stop_check && self.stop.as_mut().is_some_and(|stop| {
            self.next_stop_check = self.charged.saturating_mul(2).max(1);
            stop()
        });
        let admitted = u64::try_from(additional).ok().filter(|_| !stopped).and_then(|additional| {
            let total = self.charged.checked_add(additional)?;
            let left = self.work.checked_sub(additional)?;
            (total <= self.states).then_some((total, left))
        });
        let Some((total, left)) = admitted else {
            self.refusals = self.refusals.saturating_add(1);
            return None;
        };
        self.work = left;
        self.charged = total;
        Some(())
    }

    /// Whether a record of `records` entries may take one more.
    fn has_room(&self, records: usize) -> bool {
        u64::try_from(records).is_ok_and(|records| records < self.states)
    }
}

/// The service laws of a sequence of prints, S_i ~ Binomial(V_i, p_i)
/// independent, and the laws of their suffix sums, for drawing each S_i
/// conditional on the service still to come.
struct PrintService<'a> {
    prints: &'a [Print],
    laws: Vec<Vec<(i64, f64)>>,
    /// Each suffix stores its first represented total and the consecutive
    /// probabilities from there. Deterministic service shifts the origin
    /// without allocating a zero prefix proportional to the trade size.
    suffix: Vec<(i64, Vec<f64>)>,
}

impl<'a> PrintService<'a> {
    /// None when the memory of the convolutions is not admitted.
    fn new(prints: &'a [Print], work: &mut FilterWork) -> Option<Self> {
        let laws = prints.iter().map(|print| binomial(print.1, print.2, work)).collect::<Option<Vec<_>>>()?;
        let mut suffix = vec![(0_i64, vec![1.0])];
        for law in laws.iter().rev() {
            let (origin, last) = suffix.last()?;
            let first = law.first()?.0;
            let start = origin.checked_add(first)?;
            let span = usize::try_from(law.last()?.0.checked_sub(first)?).ok()?;
            let width = last.len().checked_add(span)?;
            start.checked_add(i64::try_from(width - 1).ok()?)?;
            // The convolution forms |last|·|law| terms into `width` cells, all
            // kept to the end of the expansion.
            work.admit(last.len().checked_mul(law.len())?.max(width))?;
            let mut next = Vec::new();
            next.try_reserve_exact(width).ok()?;
            next.resize(width, 0.0);
            for &(served, probability) in law {
                let served = usize::try_from(served - first).ok()?;
                for (rest, mass) in last.iter().enumerate() {
                    next[served + rest] += probability * mass;
                }
            }
            suffix.push((start, next));
        }
        suffix.reverse();
        Some(Self { prints, laws, suffix })
    }

    /// The law of Σ S_i over its support.
    fn total(&self) -> Vec<(i64, f64)> {
        let (start, values) = &self.suffix[0];
        values.iter().enumerate().filter(|entry| *entry.1 > 0.0)
            .map(|(offset, mass)| (*start + offset as i64, *mass)).collect()
    }

    /// P(S_i = s | Σ_{j≥i} S_j = remaining).
    fn conditional(&self, index: usize, remaining: i64) -> Vec<(i64, f64)> {
        let at = |(start, values): &(i64, Vec<f64>), r: i64| {
            r.checked_sub(*start).and_then(|offset| usize::try_from(offset).ok())
                .and_then(|offset| values.get(offset).copied()).unwrap_or(0.0)
        };
        let here = at(&self.suffix[index], remaining);
        if !(here > 0.0) {
            return Vec::new();
        }
        self.laws[index].iter().filter_map(|&(served, probability)| {
            let mass = probability * at(&self.suffix[index + 1], remaining - served);
            (mass > 0.0).then_some((served, mass / here))
        }).collect()
    }
}

/// Displayed size at the order's own price. A Binance aggregate trade is
/// one price; it serves only that level, so better levels are not queue
/// ahead of a same-price print. The public level bounds displayed external
/// size from above. The private resting quantity is an upper bound on our
/// visible size, and its presence in this particular public update is not
/// established.
pub fn covered_depth_lots(
    book: &Book,
    side: i8,
    price_atoms: i64,
    lot: i64,
) -> Option<i64> {
    if book.invalid.is_some() {
        return None;
    }
    let coverage = book.coverage.as_ref()?;
    let level = if side > 0 {
        if price_atoms < coverage.bid_floor {
            return None;
        }
        book.bids.get(&price_atoms).copied().unwrap_or(0)
    } else {
        if price_atoms > coverage.ask_ceiling {
            return None;
        }
        book.asks.get(&price_atoms).copied().unwrap_or(0)
    };
    Some(level / lot)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pr(V ≥ n), V ~ Poisson(mean), from the production tail recursion.
    fn poisson_at_least(mean: f64, n: i64) -> f64 {
        if n <= 0 {
            return 1.0;
        }
        let mut tails = crate::control::value::PoissonTails::new(mean).unwrap();
        let mut tail = tails.advance().unwrap();
        for _ in 1..n {
            tail = tails.advance().unwrap();
        }
        tail.survival
    }

    /// §8: a queue ahead of 0 or 20 lots with probability ½ each and
    /// Poisson(5) service fills the first lot with probability
    /// ½(1 − e⁻⁵) + ½P(V ≥ 21) ≈ .4966; the mean queue 10 gives .0137.
    #[test]
    fn mixed_queue_first_lot_is_not_the_mean_queue() {
        let belief = QueueBelief { atoms: vec![(0, 0.5), (20, 0.5)], beyond: Vec::new() };
        let mixed = belief.lot_probability(1, |a, k| poisson_at_least(5.0, a + k)).unwrap();
        assert!((mixed - 0.49663).abs() < 5e-6, "{mixed}");
        let mean = QueueBelief::point(belief.mean() as i64)
            .lot_probability(1, |a, k| poisson_at_least(5.0, a + k)).unwrap();
        assert!((mean - 0.013695).abs() < 5e-7, "{mean}");
    }

    /// The removal reads the others behind per support point, L − a: with
    /// π = {0: ½, 20: ½}, L = 20 and a fall of 5, a = 0 leaves 0 and a = 20
    /// (nothing behind) loses all 5, so the posterior is {0: ½, 15: ½}.
    #[test]
    fn removal_takes_the_others_behind_per_atom() {
        let mut belief = QueueBelief { atoms: vec![(0, 0.5), (20, 0.5)], beyond: Vec::new() };
        let (expected, variance) = belief.remove(5, 20, 1.0).unwrap();
        assert_eq!(belief.atoms(), &[(0, 0.5), (15, 0.5)]);
        assert!((expected - 2.5).abs() < 1e-15 && variance == 0.0);
    }

    /// Allocation 1 is the deterministic shift; allocation ½ of 2 lots
    /// against A = 2 is S ∈ {0, 1, 2} with ¼, ½, ¼, so A' = {0: ¼, 1: ½, 2: ¼}.
    #[test]
    fn serve_mixes_the_allocated_service() {
        let mut shifted = QueueBelief::point(5);
        shifted.serve(3, 1.0, &mut FilterWork::unlimited()).unwrap();
        assert_eq!(shifted, QueueBelief::point(2));
        let mut mixed = QueueBelief::point(2);
        mixed.serve(2, 0.5, &mut FilterWork::unlimited()).unwrap();
        let expected = [(0, 0.25), (1, 0.5), (2, 0.25)];
        for (atom, want) in mixed.atoms().iter().zip(expected) {
            assert_eq!(atom.0, want.0);
            assert!((atom.1 - want.1).abs() < 1e-15);
        }
    }

    /// The window decomposition against an independent enumeration: A = 4
    /// of 6 others, fall 3, one print of 2 lots with allocation ½ at the
    /// window's close (so the removals precede it). For each S ∈ {0, 1, 2}
    /// (¼, ½, ¼) the removals are C = 3 − S among 6, then S is served; the
    /// mixture is the window's belief and its mass is one.
    #[test]
    fn the_window_decomposition_matches_an_independent_enumeration() {
        let window = QueueWindow {
            frozen_odds: Some(1.0), before: QueueBelief::point(4), removals_before: AheadRemovals::default(),
            level_before_lots: 6, fall_lots: 3, from_ms: 0, to_ms: 10, prints: vec![(10, 2, 0.5)],
        };
        let (belief, _) = window.settle(1.0, &mut FilterWork::unlimited()).unwrap().unwrap();
        let mut atoms = Vec::new();
        for (served, mass) in [(0, 0.25), (1, 0.5), (2, 0.25)] {
            let mut path = QueueBelief::point(4);
            path.remove(3 - served, 6, 1.0).unwrap();
            path.serve(served, 1.0, &mut FilterWork::unlimited()).unwrap();
            atoms.extend(path.atoms.iter().map(|&(ahead, w)| (ahead, mass * w)));
        }
        let mut expected = QueueBelief { atoms, beyond: Vec::new() };
        expected.settle();
        assert_eq!(belief.atoms().len(), expected.atoms().len());
        for (got, want) in belief.atoms().iter().zip(expected.atoms()) {
            assert_eq!(got.0, want.0);
            assert!((got.1 - want.1).abs() < 1e-14);
        }
        assert!((belief.atoms().iter().map(|atom| atom.1).sum::<f64>() - 1.0).abs() < 1e-14);
        // With allocation 1 it is the deterministic decomposition: C = 1.
        let deterministic = QueueWindow { prints: vec![(10, 2, 1.0)], ..window };
        let (belief, _) = deterministic.settle(1.0, &mut FilterWork::unlimited()).unwrap().unwrap();
        let mut path = QueueBelief::point(4);
        path.remove(1, 6, 1.0).unwrap();
        path.serve(2, 1.0, &mut FilterWork::unlimited()).unwrap();
        assert_eq!(belief.atoms().len(), path.atoms().len());
        for (got, want) in belief.atoms().iter().zip(path.atoms()) {
            assert_eq!(got.0, want.0);
            assert!((got.1 - want.1).abs() < 1e-14);
        }
    }

    /// Two prints of one lot each, allocation ½, with removals spread over
    /// the window around them, against an independent enumeration: for each
    /// (S₁, S₂) the removals C = max(fall − ΣS, 0) split into the three
    /// intervals multinomially (conditional binomials), applied in time
    /// order with the population each interval sees.
    #[test]
    fn interleaved_removals_and_allocated_prints_match_an_enumeration() {
        let window = QueueWindow {
            frozen_odds: Some(1.0), before: QueueBelief::point(3), removals_before: AheadRemovals::default(),
            level_before_lots: 6, fall_lots: 3, from_ms: 0, to_ms: 10, prints: vec![(4, 1, 0.5), (8, 1, 0.5)],
        };
        let (belief, _) = window.settle(1.0, &mut FilterWork::unlimited()).unwrap().unwrap();
        let remove = |belief: &mut QueueBelief, lots: i64, population: i64| {
            if lots > 0 && population > 0 {
                belief.remove(lots, population, 1.0).unwrap();
            }
        };
        let mut atoms = Vec::new();
        for (first, p1) in [(0, 0.5), (1, 0.5)] {
            for (second, p2) in [(0, 0.5), (1, 0.5)] {
                let removed = (3 - first - second).max(0);
                for (c1, q1) in binomial(removed, 0.4, &mut FilterWork::unlimited()).unwrap() {
                    for (c2, q2) in binomial(removed - c1, 4.0 / 6.0, &mut FilterWork::unlimited()).unwrap() {
                        let c3 = removed - c1 - c2;
                        let mut path = QueueBelief::point(3);
                        remove(&mut path, c1, 6);
                        path.serve(first, 1.0, &mut FilterWork::unlimited()).unwrap();
                        remove(&mut path, c2, 6 - c1 - first);
                        path.serve(second, 1.0, &mut FilterWork::unlimited()).unwrap();
                        remove(&mut path, c3, 6 - c1 - first - c2 - second);
                        let mass = p1 * p2 * q1 * q2;
                        atoms.extend(path.atoms.iter().map(|&(ahead, w)| (ahead, mass * w)));
                    }
                }
            }
        }
        let mut expected = QueueBelief { atoms, beyond: Vec::new() };
        expected.settle();
        assert_eq!(belief.atoms().len(), expected.atoms().len());
        for (got, want) in belief.atoms().iter().zip(expected.atoms()) {
            assert_eq!(got.0, want.0);
            assert!((got.1 - want.1).abs() < 1e-13, "{got:?} {want:?}");
        }
    }

    /// The entry bridge with an allocated print: 2 lots before, one join
    /// uniform over (0, 10], a one-lot print at 2 (allocation ½) conditioned
    /// to serve 1, the effect at 5. The join arrives before the print with
    /// 0.2, between print and effect with 0.8·3/8: the entry depth is 2 with
    /// ½ and 1 with ½. A total the print cannot serve has zero likelihood
    /// (`Some(None)`), not a refusal (`None`).
    #[test]
    fn the_entry_bridge_conditions_allocated_prints_on_their_totals() {
        let early = PrintService::new(&[(2, 1, 0.5)], &mut FilterWork::unlimited()).unwrap();
        let late = PrintService::new(&[], &mut FilterWork::unlimited()).unwrap();
        let (entry, settled) = QueueEntry::entry_with_joins(0, 10, 5, 2, 1, [&early, &late], (1, 0), &mut FilterWork::unlimited())
            .unwrap().unwrap();
        assert_eq!(entry.atoms().len(), 2);
        assert!((entry.atoms()[0].1 - 0.5).abs() < 1e-15 && entry.atoms()[0].0 == 1);
        assert_eq!(settled, entry);
        assert_eq!(QueueEntry::entry_with_joins(0, 10, 5, 2, 1, [&early, &late], (2, 0), &mut FilterWork::unlimited()), Some(None));
    }

    /// F1: a depth update that arrived before the print but is later in
    /// exchange time (the print emptied the best bid at 100) is not read:
    /// the seller's print at 100 is conditioned on the bid 100 before it.
    #[test]
    fn the_print_reads_the_best_before_it() {
        let mut belief = ExecutionBelief { depth_ms: Some(5), print_ms: Some(4), ..ExecutionBelief::default() };
        belief.best_by_depth.extend([(2, [Some(100), Some(102)]), (3, [Some(100), Some(102)]), (5, [Some(99), Some(102)])]);
        assert_eq!(belief.resting_best_before_print(-1, Some(99)), Some(100));
        // Only the last update no later than the print is kept for later prints.
        assert_eq!(belief.best_by_depth.front().map(|entry| entry.0), Some(3));
        // Depth no later than the print: the book itself.
        belief.depth_ms = Some(4);
        assert_eq!(belief.resting_best_before_print(-1, Some(99)), Some(99));
    }

    /// An expansion past the published budget is refused before it is
    /// formed: the window and the service are Unknown, never truncated;
    /// without a budget nothing is admitted.
    #[test]
    fn expansions_past_the_budget_are_refused() {
        let window = QueueWindow {
            frozen_odds: Some(1.0), before: QueueBelief::point(3), removals_before: AheadRemovals::default(),
            level_before_lots: 6, fall_lots: 3, from_ms: 0, to_ms: 10, prints: vec![(4, 1, 0.5), (8, 1, 0.5)],
        };
        let small = crate::control::model::QueueFilterBudget { states: 2, work: 2 };
        assert!(window.settle(1.0, &mut FilterWork::of(Some(small))).unwrap().is_none());
        assert!(QueueBelief::point(2).serve(2, 0.5, &mut FilterWork::of(None)).is_none());
        assert!(QueueBelief::point(2).serve(2, 0.5, &mut FilterWork::unlimited()).is_some());
    }

    /// B2: a window with 30 removals and no print charges the removal's
    /// allocation over every k ≤ 30 before it runs: inside the memory bound
    /// but past the work bound it is refused; with the work it is admitted.
    #[test]
    fn the_removal_is_charged_before_it_runs() {
        let window = QueueWindow {
            frozen_odds: Some(1.0), before: QueueBelief::point(20), removals_before: AheadRemovals::default(),
            level_before_lots: 40, fall_lots: 30, from_ms: 0, to_ms: 10, prints: Vec::new(),
        };
        let budget = |work| Some(crate::control::model::QueueFilterBudget { states: 10_000, work });
        assert!(window.settle(1.0, &mut FilterWork::of(budget(20))).unwrap().is_none());
        assert!(window.settle(1.0, &mut FilterWork::of(budget(10_000))).unwrap().is_some());
    }

    /// B3: entries count as live for the whole event: two admissions that
    /// each fit but together exceed `states` are refused, as the mixture of
    /// `rest` accumulating pairs is.
    #[test]
    fn live_entries_accumulate_over_the_event() {
        let mut work = FilterWork::of(Some(crate::control::model::QueueFilterBudget { states: 10, work: 100 }));
        assert!(work.admit(6).is_some());
        assert!(work.admit(5).is_none());
        assert!(work.admit(4).is_some());
        // The refusal is counted for the order whose expansion it was.
        assert_eq!(work.refusals, 1);
    }

    /// The cold-start probe needs no own order: a 10-lot best bid and two
    /// sellers' prints at allocation ½ form entries; no print, none; a bound
    /// below the full expansion stops it early.
    #[test]
    fn the_probe_expands_without_an_own_order() {
        let units = crate::rules::Units { price_decimals: 2, quantity_decimals: 0, tick: 1, lot: 1 };
        let mut book = Book::new(units).unwrap();
        book.bids.insert(100, 10);
        book.asks.insert(102, 10);
        let prints = [(5, 2, 0), (6, 1, 0)];
        let (units, complete) = ExecutionBelief::queue_filter_probe(&book, 1, &prints, 0.5, u64::MAX, &mut || false).unwrap();
        assert!(units > 0 && complete);
        assert_eq!(ExecutionBelief::queue_filter_probe(&book, 1, &[], 0.5, u64::MAX, &mut || false).unwrap(), (0, true));
        // A memory share below the full expansion stops it early, and so
        // does a spent time slice; both report what was formed.
        let (partial, complete) = ExecutionBelief::queue_filter_probe(&book, 1, &prints, 0.5, units - 1, &mut || false).unwrap();
        assert!(!complete && partial < units);
        let (_, complete) = ExecutionBelief::queue_filter_probe(&book, 1, &prints, 0.5, u64::MAX, &mut || true).unwrap();
        assert!(!complete);
    }

    /// A tail far below binary64 precision of the mode is kept.
    #[test]
    fn small_tails_are_kept() {
        let terms = binomial(60, 0.5, &mut FilterWork::unlimited()).unwrap();
        assert_eq!(terms.len(), 61);
        assert!(terms[0].1 > 0.0 && terms[0].1 < 1e-17);
    }

    #[test]
    fn service_outcomes_split_fill_and_queue() {
        let belief = QueueBelief { atoms: vec![(1, 0.5), (3, 0.5)], beyond: Vec::new() };
        let out = belief.serve_outcomes(&[(2, 1.0)], 2).unwrap();
        assert_eq!(out[0].0, 0);
        assert_eq!(out[0].2.atoms(), &[(1, 1.0)]);
        assert_eq!((out[1].0, out[1].2.atoms()), (1, &[(0, 1.0)][..]));
        // A truncated service law is refused, not renormalized.
        assert!(belief.serve_outcomes(&[(2, 0.9)], 2).is_err());
    }

    /// A ∈ {0, 4}, V ∈ {1, 5}: a fill of 1 of 1 has likelihood ½·1 + ½·½,
    /// and A = 0 has posterior 2/3 at the match time.
    #[test]
    fn a_late_fill_conditions_at_its_match_time() {
        let belief = QueueBelief { atoms: vec![(0, 0.5), (4, 0.5)], beyond: Vec::new() };
        let (posterior, likelihood) = belief.condition_on_fill(&[(1, 0.5), (5, 0.5)], 1, 1).unwrap();
        assert!((likelihood - 0.75).abs() < 1e-15);
        assert!((posterior.atoms()[0].1 - 2.0 / 3.0).abs() < 1e-15);
        assert!(belief.condition_on_fill(&[(0, 1.0)], 1, 1).is_err());
    }
}
