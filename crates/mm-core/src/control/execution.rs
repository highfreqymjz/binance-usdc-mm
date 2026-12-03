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
    #[serde(default)]
    pub same_level_ahead_lots: Option<i64>,
    /// The belief over the external lots ahead of this resting generation
    /// (final design §6). None until the generation is seen resting on a
    /// covered level, and in a state written before the belief existed.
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
    pub filled_lots: i64,
    /// The order is confirmed resting at the venue (a placement that is
    /// still pending or unknown is reachable exposure, not a resting quote).
    pub resting: bool,
    /// A cancel or amendment of this order is unresolved.
    pub command_pending: bool,
    pub reduce_only: bool,
}

/// The execution belief over all own active orders.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionBelief {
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
}

mod order_beliefs {
    use super::{Arc, OrderBelief, OrderKey};
    use serde::{Deserialize, Deserializer, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S>(orders: &BTreeMap<OrderKey, OrderBelief>, serializer: S) -> Result<S::Ok, S::Error>
    where S: Serializer {
        serializer.collect_seq(orders.values())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Arc<BTreeMap<OrderKey, OrderBelief>>, D::Error>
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
    /// An unresolved amendment of this generation: the generation it
    /// requests and its price.
    pub pending_amend: Option<(u64, i64)>,
}

impl ExecutionBelief {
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
    ) -> Result<()> {
        if tick <= 0 || lot <= 0 {
            return Err("invalid units".into());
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
            // At the order's own price the level bounds the external queue
            // ahead from above, and that bound never rises for one
            // generation: later arrivals join behind it.
            let prior_same = prior.and_then(|prior| prior.same_level_ahead_lots);
            let same_level_ahead_lots = match (prior_same, level) {
                (Some(prior), Some(level)) => Some(prior.min(level)),
                (prior, level) => prior.or(level),
            };
            let ahead = level.and(same_level_ahead_lots).map(|same| {
                Interval::point(0.0).hull(Interval::from_integer(i128::from(same)))
            });
            let others = level.map(|level| (level - own_resting_lots(fact.side, fact.price_atoms)).max(0));
            let mut queue_ahead = prior.and_then(|prior| prior.queue_ahead.clone());
            let mut queue_entering = false;
            let mut queue_track = prior.and_then(|prior| prior.queue_track.clone());
            // The entry record: this generation's own, or the one kept for
            // it under the generation whose amendment requested it.
            let mut queue_entry = match prior {
                Some(prior) => prior.queue_entry.clone(),
                None => self.orders.values().find_map(|order| order.amend_entry.as_ref()
                    .filter(|(generation, price, _)| order.order_id == fact.order_id
                        && *generation == fact.generation && *price == price_ticks)
                    .map(|(_, _, entry)| entry.clone()))
                    .or_else(|| QueueEntry::begin(self.depth_ms, self.depth_rebased, level, own_resting_lots(fact.side, fact.price_atoms))),
            };
            if queue_track.is_none() {
                QueueEntry::follow(&mut queue_entry, self.depth_ms, self.depth_rebased, level,
                    own_resting_lots(fact.side, fact.price_atoms) - if fact.resting { remaining_lots } else { 0 });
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
                    None => return QueueEntry::begin(self.depth_ms, self.depth_rebased, amend_level, own_before)
                        .map(|entry| (generation, amend_ticks, entry)),
                };
                QueueEntry::follow(&mut entry, self.depth_ms, self.depth_rebased, amend_level, own_before);
                entry.map(|entry| (generation, amend_ticks, entry))
            });
            if !fact.resting {
                // A placement not yet confirmed has no queue position.
                queue_ahead = None;
                queue_track = None;
            } else if filled_lots > 0 {
                // Price-time priority: the order was reached, so no external
                // lot is ahead of it, and later arrivals join behind.
                queue_ahead = Some(QueueBelief::point(0));
                queue_entry = None;
                let track = queue_track.get_or_insert_with(|| QueueTrack::reached(self.depth_ms));
                track.reached = true;
                track.others_level_lots = others;
                track.depth_ms = self.depth_ms;
                track.settled = QueueBelief::point(0);
                track.pending_prints.clear();
                track.last_window = None;
            } else if let Some(track) = queue_track.as_mut() {
                match (track.others_level_lots, others, track.depth_ms, self.depth_ms) {
                    (Some(before), Some(now), Some(from), Some(to)) if !self.depth_rebased && to >= from => {
                        if to > from {
                            // One depth update: its window's prints, then
                            // the rest of the fall as removals.
                            let fall = (before - now).max(0);
                            track.pending_prints.sort_unstable();
                            let mut printed = 0_i64;
                            let mut prints = Vec::new();
                            track.pending_prints.retain(|&(ms, lots)| {
                                // A print at the update's own time belongs to
                                // it as far as the fall accounts for its lots.
                                let inside = ms < to || (ms == to && printed.saturating_add(lots) <= fall);
                                if inside {
                                    printed = printed.saturating_add(lots);
                                    prints.push((ms, lots));
                                }
                                !inside
                            });
                            let window = QueueWindow {
                                before: track.settled.clone(), removals_before: track.ahead_removals,
                                level_before_lots: before, fall_lots: fall, from_ms: from, to_ms: to, prints,
                            };
                            let (settled, removals) = window.settle(removal_ahead_odds)?;
                            track.settled = settled;
                            track.ahead_removals = window.removals_before.plus(removals);
                            track.last_window = Some(window);
                            track.depth_ms = Some(to);
                        }
                        track.others_level_lots = Some(now);
                        track.settled.cap(now);
                        queue_ahead = Some(track.view(Some(now)));
                    }
                    (_, Some(now), _, Some(to)) => {
                        // Coverage returns or the book was rebuilt: no fall
                        // is identified across the gap.
                        track.others_level_lots = Some(now);
                        track.depth_ms = Some(to);
                        track.last_window = None;
                        track.pending_prints.retain(|&(ms, _)| ms > to);
                        track.settled.cap(now);
                        queue_ahead = Some(track.view(Some(now)));
                    }
                    (_, None, ..) => {
                        // The level is not covered: nothing is conditioned.
                        track.others_level_lots = None;
                        track.last_window = None;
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
                match entry.rest(effective_ms, remaining_lots, removal_ahead_odds)? {
                    QueueRest::Placed(track) => {
                        queue_ahead = Some(track.view(track.others_level_lots));
                        queue_track = Some(*track);
                        queue_entry = None;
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
                    queue_ahead,
                    queue_track,
                    queue_entry,
                    amend_entry,
                    queue_entering,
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
        self.depth_rebased = false;
        Ok(())
    }

    /// One committed aggregate trade print (final design §6): its ordinary
    /// (non-RPI) lots at one price serve the same-price queue of an own
    /// resting order on the passive side from the front, A' = max(A − V, 0),
    /// in the window its exchange time (`print_ms`) puts it in. Without an
    /// ordinary quantity or an exchange time the print is no identifiable
    /// service node: the total quantity q is market activity, not V, so the
    /// queue belief of the orders it could have served is dropped. The
    /// order's own fill arrives on the private stream and sets A = 0 there;
    /// a print never fills an order here.
    pub fn observe_trade(
        &mut self, aggressor: i8, price_ticks: i64, ordinary_lots: Option<i64>, removal_ahead_odds: f64,
    ) -> Result<()> {
        let touched = |order: &OrderBelief| order.resting && order.side == -aggressor
            && order.price_ticks == price_ticks && order.queue_track.as_ref().is_some_and(|track| !track.reached);
        let entering = |order: &OrderBelief| order.side == -aggressor
            && ((order.price_ticks == price_ticks && order.queue_entry.is_some())
                || order.amend_entry.as_ref().is_some_and(|(_, price, _)| *price == price_ticks));
        let print_ms = self.print_ms;
        // The prints at a level a generation is entering are placed against
        // its effect time when that is known.
        if self.orders.values().any(entering) {
            for order in Arc::make_mut(&mut self.orders).values_mut().filter(|order| entering(order)) {
                let print = ordinary_lots.zip(print_ms);
                if order.price_ticks == price_ticks {
                    match (order.queue_entry.as_mut(), print) {
                        (Some(entry), Some((lots, ms))) => entry.prints.push((ms, lots)),
                        _ => order.queue_entry = None,
                    }
                }
                if order.amend_entry.as_ref().is_some_and(|(_, price, _)| *price == price_ticks) {
                    match (order.amend_entry.as_mut(), print) {
                        (Some((_, _, entry)), Some((lots, ms))) => entry.prints.push((ms, lots)),
                        _ => order.amend_entry = None,
                    }
                }
            }
        }
        if !self.orders.values().any(touched) {
            return Ok(());
        }
        for order in Arc::make_mut(&mut self.orders).values_mut().filter(|order| touched(order)) {
            let (Some(lots), Some(ms), Some(track)) = (ordinary_lots, print_ms, order.queue_track.as_mut()) else {
                order.queue_ahead = None;
                order.queue_track = None;
                continue;
            };
            if lots <= 0 {
                continue;
            }
            let Some(depth_ms) = track.depth_ms else { continue };
            // Whether the last settled window still has a fall these lots
            // can account for at its closing time.
            let closes = track.last_window.as_ref().is_some_and(|window| ms == window.to_ms
                && window.prints.iter().map(|print| print.1).sum::<i64>().saturating_add(lots) <= window.fall_lots);
            if ms > depth_ms || (ms == depth_ms && !closes) {
                // After the last depth update: served now, settled with the next.
                track.pending_prints.push((ms, lots));
                track.printed_lots = track.printed_lots.saturating_add(lots);
            } else if let Some(window) = track.last_window.as_mut().filter(|window| ms > window.from_ms) {
                // Its window was settled without it: settle it again from
                // the belief before that window.
                window.prints.push((ms, lots));
                track.printed_lots = track.printed_lots.saturating_add(lots);
                let (settled, removals) = window.settle(removal_ahead_odds)?;
                track.settled = settled;
                track.ahead_removals = window.removals_before.plus(removals);
                if let Some(now) = track.others_level_lots {
                    track.settled.cap(now);
                }
            } else {
                // Older than every window still held: its fall is already
                // conditioned on as a removal and cannot be reopened.
                continue;
            }
            order.queue_ahead = Some(track.view(track.others_level_lots));
        }
        Ok(())
    }
}

/// What one resting generation's queue belief was conditioned on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueTrack {
    /// Others' displayed lots at the price at the last conditioning cut;
    /// None while the depth there is not covered.
    pub others_level_lots: Option<i64>,
    /// Exchange time (ms) of the depth update `settled` is conditioned through.
    pub depth_ms: Option<u64>,
    /// E[A] at the generation's effect time.
    pub ahead_at_rest_lots: f64,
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
    pub pending_prints: Vec<(u64, i64)>,
    /// The last settled window, for a print of it that arrives late.
    pub last_window: Option<QueueWindow>,
}

impl QueueTrack {
    /// A generation an own fill has reached.
    fn reached(depth_ms: Option<u64>) -> Self {
        Self {
            others_level_lots: None, depth_ms, ahead_at_rest_lots: 0.0, printed_lots: 0, ahead_removals: AheadRemovals::default(),
            reached: true, settled: QueueBelief::point(0), pending_prints: Vec::new(), last_window: None,
        }
    }

    /// The belief at the cut: the settled one served by the prints after
    /// its depth update, within the others' displayed level.
    fn view(&self, others: Option<i64>) -> QueueBelief {
        let mut belief = self.settled.clone();
        belief.serve(self.pending_prints.iter().map(|print| print.1).sum());
        if let Some(others) = others {
            belief.cap(others);
        }
        belief
    }
}

/// The level a generation is entering (final design §6): the displayed
/// lots at its price at each depth update since the first sight of its
/// command, and the ordinary prints there, by exchange time. Its effect
/// time places it among them (`QueueEntry::rest`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueEntry {
    /// (exchange ms of the depth update, displayed lots, own lots among
    /// them that leave when the generation takes effect).
    updates: Vec<(u64, i64, i64)>,
    /// (exchange ms, ordinary lots) of the prints at the price.
    prints: Vec<(u64, i64)>,
}

enum QueueRest {
    Placed(Box<QueueTrack>),
    /// No depth update at or after the effect time yet.
    Waiting,
    Unknown,
}

impl QueueEntry {
    fn begin(depth_ms: Option<u64>, rebased: bool, level: Option<i64>, own_before: i64) -> Option<Self> {
        let (ms, level) = depth_ms.filter(|_| !rebased).zip(level)?;
        Some(Self { updates: vec![(ms, level, own_before)], prints: Vec::new() })
    }

    /// Record the latest depth update; a level that is not covered, an
    /// update without its exchange time or a rebuilt book ends the record.
    fn follow(entry: &mut Option<Self>, depth_ms: Option<u64>, rebased: bool, level: Option<i64>, own_before: i64) {
        let Some(held) = entry.as_mut() else { return };
        match (depth_ms.filter(|_| !rebased), level, held.updates.last().map(|update| update.0)) {
            (Some(ms), Some(level), Some(last)) if ms > last => held.updates.push((ms, level, own_before)),
            (Some(ms), Some(_), Some(last)) if ms == last => {}
            _ => *entry = None,
        }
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
    fn rest(&self, effective_ms: u64, own_lots: i64, odds: f64) -> Result<QueueRest> {
        let others = |&(ms, level, own_before): &(u64, i64, i64)| (level - if ms >= effective_ms { own_lots } else { own_before }).max(0);
        let Some(index) = self.updates.iter().position(|update| update.0 >= effective_ms) else { return Ok(QueueRest::Waiting) };
        if index == 0 {
            return Ok(QueueRest::Unknown);
        }
        let (from, to) = (self.updates[index - 1].0, self.updates[index].0);
        let (before_level, after_level) = (others(&self.updates[index - 1]), others(&self.updates[index]));
        let lots_in = |low: u64, high: u64| -> Vec<(u64, i64)> {
            self.prints.iter().copied().filter(|print| print.0 > low && print.0 <= high).collect()
        };
        // A print at E's own millisecond is not known to follow it: it does not serve.
        let earlier: i64 = self.prints.iter().filter(|print| print.0 > from && print.0 <= effective_ms).map(|print| print.1).sum();
        let later = lots_in(effective_ms, to);
        let later_lots: i64 = later.iter().map(|print| print.1).sum();
        let unattributed = before_level - after_level - earlier - later_lots;
        let position = ((effective_ms - from) as f64 / (to - from) as f64).clamp(0.0, 1.0);
        let (mut atoms, mut removals, mut ahead) = (Vec::new(), AheadRemovals::default(), 0.0);
        for (split, weight) in binomial(unattributed.abs(), position) {
            let split = split.clamp(0, unattributed.abs());
            let (at_effect, removed_after) = if unattributed >= 0 {
                ((before_level - earlier - split).max(0), unattributed - split)
            } else {
                ((before_level - earlier + split).max(0), 0)
            };
            let window = QueueWindow {
                before: QueueBelief::point(at_effect), removals_before: AheadRemovals::default(), level_before_lots: at_effect,
                fall_lots: later_lots + removed_after, from_ms: effective_ms, to_ms: to, prints: later.clone(),
            };
            let (belief, added) = window.settle(odds)?;
            ahead += weight * at_effect as f64;
            removals = removals.plus(added.scaled(weight));
            atoms.extend(belief.atoms.iter().map(|&(lots, mass)| (lots, weight * mass)));
        }
        let mut settled = QueueBelief { atoms };
        settled.settle();
        settled.cap(after_level);
        let mut track = QueueTrack {
            others_level_lots: Some(after_level), depth_ms: Some(to), ahead_at_rest_lots: ahead,
            printed_lots: self.prints.iter().filter(|print| print.0 > effective_ms).map(|print| print.1).sum(),
            ahead_removals: removals, reached: false, settled, pending_prints: Vec::new(), last_window: None,
        };
        for pair in self.updates[index..].windows(2) {
            let (level_before, level_now) = (others(&pair[0]), others(&pair[1]));
            let window = QueueWindow {
                before: track.settled.clone(), removals_before: track.ahead_removals,
                level_before_lots: level_before, fall_lots: (level_before - level_now).max(0),
                from_ms: pair[0].0, to_ms: pair[1].0, prints: lots_in(pair[0].0, pair[1].0),
            };
            let (settled, added) = window.settle(odds)?;
            track.settled = settled;
            track.settled.cap(level_now);
            track.ahead_removals = window.removals_before.plus(added);
            track.others_level_lots = Some(level_now);
            track.depth_ms = Some(pair[1].0);
            track.last_window = Some(window);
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
    before: QueueBelief,
    removals_before: AheadRemovals,
    level_before_lots: i64,
    fall_lots: i64,
    from_ms: u64,
    to_ms: u64,
    prints: Vec<(u64, i64)>,
}

impl QueueWindow {
    /// The belief after the window and the removals ahead it expects. The
    /// prints serve V lots; the fall they do not account for is c removed
    /// lots among the L others. With both, the c removals are spread evenly
    /// over the window (the base law), so the number before the prints is
    /// Binomial(c, θ), θ the prints' lot-weighted position in the window;
    /// the belief is the mixture over it of removal, service, removal, on
    /// every atom of that binomial.
    fn settle(&self, odds: f64) -> Result<(QueueBelief, AheadRemovals)> {
        let printed: i64 = self.prints.iter().map(|print| print.1).sum();
        let removed = (self.fall_lots - printed).max(0);
        let log_odds = odds.ln();
        let remove = |belief: &mut QueueBelief, lots: i64, population: i64| -> Result<AheadRemovals> {
            if lots <= 0 || population <= 0 {
                return Ok(AheadRemovals::default());
            }
            let (expected, slope) = belief.remove(lots, population, odds)?;
            Ok(AheadRemovals { expected_lots: expected, slope_lots: slope, slope_log_odds_lots: slope * log_odds })
        };
        if printed == 0 || removed == 0 {
            let mut belief = self.before.clone();
            belief.serve(printed);
            let removals = remove(&mut belief, removed, self.level_before_lots)?;
            return Ok((belief, removals));
        }
        let weighted: f64 = self.prints.iter().map(|&(ms, lots)| ms.saturating_sub(self.from_ms) as f64 * lots as f64).sum();
        let span = self.to_ms.saturating_sub(self.from_ms) as f64;
        let position = if span > 0.0 { (weighted / printed as f64 / span).clamp(0.0, 1.0) } else { 1.0 };
        let mut atoms = Vec::new();
        let mut removals = AheadRemovals::default();
        for (earlier, weight) in binomial(removed, position) {
            let earlier = earlier.clamp(0, removed);
            let mut belief = self.before.clone();
            let mut added = remove(&mut belief, earlier, self.level_before_lots)?;
            belief.serve(printed);
            added = added.plus(remove(&mut belief, removed - earlier, self.level_before_lots - earlier - printed)?);
            removals = removals.plus(added.scaled(weight));
            atoms.extend(belief.atoms.iter().map(|&(lots, mass)| (lots, weight * mass)));
        }
        let mut belief = QueueBelief { atoms };
        belief.settle();
        Ok((belief, removals))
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
/// probability mass on whole lots (final design §6). Mass below binary64
/// precision of the total is dropped; nothing else is merged, so the
/// support is as wide as the allocation noise of the removals observed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueBelief {
    /// (lots, probability), lots strictly increasing, probabilities summing to 1.
    atoms: Vec<(i64, f64)>,
}

impl QueueBelief {
    pub fn point(lots: i64) -> Self {
        Self { atoms: vec![(lots.max(0), 1.0)] }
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
        Ok(())
    }

    pub fn atoms(&self) -> &[(i64, f64)] {
        &self.atoms
    }

    pub fn mean(&self) -> f64 {
        self.atoms.iter().map(|&(lots, mass)| lots as f64 * mass).sum()
    }

    /// The largest lots with mass.
    pub fn deepest(&self) -> i64 {
        self.atoms.last().map_or(0, |atom| atom.0)
    }

    /// With a ahead, every lot ahead stays with probability `survival(a)`,
    /// independently: each atom a becomes Binomial(a, survival(a)), exactly
    /// (final design §6: removals before the service of the event; the
    /// rate of a lot ahead depends on how many are ahead,
    /// `QueueRemovalLaw::ahead_rate`). Mass below binary64 precision of each
    /// binomial's mode is dropped, nothing else.
    pub fn thinned(&self, survival: impl Fn(i64) -> f64) -> Self {
        let mut atoms = Vec::new();
        for &(lots, weight) in &self.atoms {
            atoms.extend(binomial(lots, survival(lots).clamp(0.0, 1.0)).into_iter().map(|(kept, mass)| (kept, weight * mass)));
        }
        let mut belief = Self { atoms };
        belief.settle();
        belief
    }

    /// Merge equal lots, drop mass below binary64 precision and normalize.
    fn settle(&mut self) {
        self.atoms.sort_by_key(|atom| atom.0);
        let mut merged: Vec<(i64, f64)> = Vec::with_capacity(self.atoms.len());
        for &(lots, mass) in &self.atoms {
            match merged.last_mut() {
                Some(last) if last.0 == lots => last.1 += mass,
                _ => merged.push((lots, mass)),
            }
        }
        let total: f64 = merged.iter().map(|atom| atom.1).sum();
        merged.retain(|atom| atom.1 > total * f64::EPSILON);
        let total: f64 = merged.iter().map(|atom| atom.1).sum();
        for atom in &mut merged {
            atom.1 /= total;
        }
        self.atoms = merged;
    }

    /// Same-price service of `lots` from the front: A' = max(A − V, 0).
    pub fn serve(&mut self, lots: i64) {
        if lots <= 0 {
            return;
        }
        for atom in &mut self.atoms {
            atom.0 = (atom.0 - lots).max(0);
        }
        self.settle();
    }

    /// Everything ahead is displayed: A ≤ the others' level.
    pub fn cap(&mut self, level: i64) {
        let level = level.max(0);
        if self.atoms.last().is_some_and(|atom| atom.0 > level) {
            for atom in &mut self.atoms {
                atom.0 = atom.0.min(level);
            }
            self.settle();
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
        let width = usize::try_from(highest - lowest + 1).map_err(|_| "queue belief support overflow")?;
        let mut mass = vec![0.0_f64; width];
        let (mut expected, mut variance) = (0.0, 0.0);
        for &(lots, weight) in &self.atoms {
            let ahead = lots.min(population);
            let behind = population - ahead;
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
            let mut weights: Vec<(i64, f64)> = vec![(mode, 1.0)];
            let mut value = 1.0;
            let mut k = mode;
            while k < most {
                value *= ratio(k);
                k += 1;
                if value <= f64::EPSILON { break; }
                weights.push((k, value));
            }
            value = 1.0;
            k = mode;
            while k > least {
                value /= ratio(k - 1);
                k -= 1;
                if value <= f64::EPSILON { break; }
                weights.push((k, value));
            }
            let total: f64 = weights.iter().map(|entry| entry.1).sum();
            let mean = weights.iter().map(|&(k, value)| k as f64 * value).sum::<f64>() / total;
            let spread = weights.iter().map(|&(k, value)| (k as f64 - mean).powi(2) * value).sum::<f64>() / total;
            expected += weight * mean;
            variance += weight * spread;
            for (k, value) in weights {
                mass[(ahead - k - lowest) as usize] += weight * value / total;
            }
        }
        self.atoms = mass.into_iter().enumerate().filter(|entry| entry.1 > 0.0)
            .map(|(offset, mass)| (lowest + offset as i64, mass)).collect();
        self.settle();
        Ok((expected, variance))
    }
}

/// Binomial(n, p) on whole lots: (k, P(K = k)), from its mode outward
/// until a term is below binary64 precision of the mode, normalized. The
/// terms follow P(k + 1)/P(k) = (n − k)p / ((k + 1)(1 − p)).
pub fn binomial(n: i64, p: f64) -> Vec<(i64, f64)> {
    let n = n.max(0);
    let p = p.clamp(0.0, 1.0);
    if n == 0 || p <= 0.0 {
        return vec![(0, 1.0)];
    }
    if p >= 1.0 {
        return vec![(n, 1.0)];
    }
    let odds = p / (1.0 - p);
    let ratio = |k: i64| (n - k) as f64 * odds / (k + 1) as f64;
    let mode = (((n + 1) as f64 * p).floor() as i64).clamp(0, n);
    let mut terms = vec![(mode, 1.0)];
    let (mut value, mut k) = (1.0, mode);
    while k < n {
        value *= ratio(k);
        k += 1;
        if value <= f64::EPSILON { break; }
        terms.push((k, value));
    }
    (value, k) = (1.0, mode);
    while k > 0 {
        value /= ratio(k - 1);
        k -= 1;
        if value <= f64::EPSILON { break; }
        terms.push((k, value));
    }
    terms.sort_unstable_by_key(|term| term.0);
    let total: f64 = terms.iter().map(|term| term.1).sum();
    for term in &mut terms {
        term.1 /= total;
    }
    terms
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
