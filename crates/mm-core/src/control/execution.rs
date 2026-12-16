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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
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
    // An incomplete reduction is never a posterior or a learner label.
    #[serde(skip_serializing_if = "Option::is_none")]
    deferred: Option<Arc<RemovalReduction>>,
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
    #[serde(skip)]
    pub filter_loss: FilterLoss,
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

impl OrderBelief {
    /// The last complete track is held privately until the removal
    /// integral is finished. Keep the generation open in the learner.
    pub fn removal_pending(&self) -> bool { self.deferred.is_some() }

    /// Only an intact entry or a complete no-service depth record can
    /// wait under the conservative rank envelope.
    pub(super) fn awaiting_rank(&self) -> bool {
        self.resting && self.remaining_lots > 0 && !self.reduce_only
            && ((self.queue_entering && self.queue_entry.is_some()) || self.deferred.is_some())
            && self.queue_track.is_none() && self.queue_ahead.is_none()
    }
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub continuous_prints: Option<(u64, u64)>,
    /// (exchange ms of a depth update, best bid and ask in ticks after it)
    /// of the depth updates a later print may still precede: the resting
    /// best a print's allocation condition reads is that of the last depth
    /// update strictly before the print (`observe_trade`), not a book that
    /// already holds updates after it. Bounded by the published budget's
    /// live entries; the oldest leaves first.
    best_by_depth: imbl::Vector<(u64, [Option<i64>; 2])>,
    /// Work units (`QueueFilterBudget::work`'s unit) the filter has formed
    /// since this belief was built: a runtime count, not state. A replay
    /// forms the same expansions and counts them again.
    #[serde(skip)]
    units_total: RuntimeCount,
    #[serde(skip)]
    filter_cpu_ns: RuntimeCount,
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

/// First loss since the most recent usable posterior or intact pending
/// computation. This is runtime evidence only, like RuntimeCount.
#[derive(Debug, Clone, Copy, Default)]
pub struct FilterLoss(pub Option<&'static str>, pub Option<FilterRefusal>);

#[derive(Debug, Clone, Copy, Serialize)]
pub struct FilterRefusal {
    line: u32,
    visits: usize,
    remaining: u64,
    entries: usize,
    free_states: u64,
}

impl PartialEq for FilterLoss {
    fn eq(&self, _: &Self) -> bool { true }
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

/// A same-price, pre-dispatch external top. Generation, side and price
/// are bound by the containing entry. The native sequence disambiguates
/// two quantity updates within the same exchange millisecond.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostAnchor {
    pub sequence: u64,
    pub transaction_ms: u64,
    pub lots: i64,
}

/// The authoritative order facts the belief is conditioned on, read from
/// the Core's order and command tables by the engine.
pub struct OrderFact {
    pub post_anchor: Option<PostAnchor>,
    /// Last ordinary print capable of serving this resting side.
    pub service_through_ms: Option<u64>,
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
    // The global tape establishes continuity and closes the right
    // boundary. Only service on this side can be missing from the left
    // boundary. Unknown aggressors advance both sides in State::apply.
    fn entry_span(&self, service: Option<u64>) -> Option<(u64,u64)> {
        let (first,last) = self.continuous_prints?;
        let through = first.max(service.unwrap_or(first));
        (through <= last).then_some((first,through))
    }

    pub(crate) fn can_start_entry(&self, budget: Option<super::model::QueueFilterBudget>, service: Option<u64>) -> bool {
        !self.depth_rebased && self.depth_ms.zip(self.entry_span(service))
            .is_some_and(|(depth, (first, through))| first < depth && through <= depth)
            && budget.is_some_and(|b| b.states >= 3 && b.work > 0)
    }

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
            order.filter_loss.0.get_or_insert("public_gap");
            order.deferred = None;
            order.queue_entry = None;
            order.amend_entry = None;
            order.queue_entering = false;
            if let Some(track) = order.queue_track.as_mut().filter(|track| track.reached) {
                track.entry_belief = None;
                track.entry_fall = None;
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
        public_advanced: bool,
    ) -> Result<()> {
        let mut work = FilterWork::of(budget);
        if tick <= 0 || lot <= 0 {
            return Err("invalid units".into());
        }
        // Never carry a pre-bridge best across an observation gap.
        if self.depth_rebased || self.depth_ms.is_some_and(|ms|
            self.best_by_depth.back().is_some_and(|entry| entry.0 > ms))
        {
            self.best_by_depth = Default::default();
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
        // Two ordinary sides need no extra allocation. For larger cuts, aggregate
        // once alongside validation. Overflow stays local to the queried level.
        let mut resting = std::collections::BTreeMap::new();
        let index_levels = facts.len() > 2;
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
            if index_levels && fact.resting {
                let total = resting.entry((fact.side, fact.price_atoms)).or_insert(Some(0i64));
                *total = total.and_then(|sum| sum.checked_add(fact.remaining_atoms / lot));
            }
        }
        // Own confirmed quantity at a price is part of its displayed level.
        let own_resting_lots = |side: i8, price_atoms: i64| -> Option<i64> {
            if index_levels {
                return resting.get(&(side, price_atoms)).copied().unwrap_or(Some(0));
            }
            facts.iter().filter(|fact| fact.resting && fact.side == side && fact.price_atoms == price_atoms)
                .try_fold(0i64, |sum, fact| sum.checked_add(fact.remaining_atoms / lot))
        };
        // Ordinary depth recording belongs to non-filter apply time.
        let charged_before = work.charged;
        let started = if facts.is_empty() { None } else { super::inventory::thread_cpu_ns() };
        let mut seen = std::collections::BTreeSet::new();
        let mut unresolved_ids = std::collections::BTreeSet::new();
        for (index,fact) in facts.iter().enumerate() {
            // Optional row work cannot spend the remaining orders' share.
            let participants = (facts.len()-index) as u64;
            let refusals_before = work.refusals;
            let key = OrderKey { id: fact.order_id, generation: fact.generation };
            seen.insert(key);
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
            let entry_span = self.entry_span(fact.service_through_ms);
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
            let own = own_resting_lots(fact.side, fact.price_atoms).ok_or("resting quantity overflow")?;
            let others = level.map(|level| (level - own).max(0));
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
                    .or_else(|| QueueEntry::begin(self.depth_ms, entry_span, self.depth_rebased, level,
                        own, removal_ahead_odds, &work)),
            };
            {
                if prior.is_none() && own == 0 && !fact.resting && work.has_room(3)
                    && let Some(entry) = queue_entry.as_mut()
                {
                    entry.post_anchor = fact.post_anchor;
                }
                let had_history = queue_entry.is_some();
                QueueEntry::follow(&mut queue_entry, self.depth_ms, self.depth_rebased, level,
                    own - if fact.resting { remaining_lots } else { 0 }, removal_ahead_odds, &work);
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
                let (amend_level, own_before) = if amend_price_atoms == fact.price_atoms {
                    (level, own)
                } else {
                    (covered_depth_lots(book, fact.side, amend_price_atoms, lot),
                        own_resting_lots(fact.side, amend_price_atoms)?)
                };
                let mut entry = match prior.and_then(|prior| prior.amend_entry.as_ref())
                    .filter(|(held, price, _)| *held == generation && *price == amend_ticks)
                {
                    Some((_, _, entry)) => Some(entry.clone()),
                    None => return QueueEntry::begin(self.depth_ms, entry_span, self.depth_rebased, amend_level, own_before, removal_ahead_odds, &work)
                        .map(|entry| (generation, amend_ticks, entry)),
                };
                QueueEntry::follow(&mut entry, self.depth_ms, self.depth_rebased, amend_level, own_before, removal_ahead_odds, &work);
                entry.map(|entry| (generation, amend_ticks, entry))
            });
            let mut deferred = None;
            if fact.resting && !revised && !self.depth_rebased && !reached
                && let Some(previous) = prior
                && let Some(job) = &previous.deferred
                && previous.remaining_lots == remaining_lots && previous.price_ticks == price_ticks
                && previous.side == fact.side && previous.filled_lots == filled_lots
                && let Some((now, depth)) = self.depth_ms.zip(others)
                && now >= job.latest_ms()
                && (now > job.latest_ms() || depth == job.latest_depth())
            {
                // A command preparation, duplicate or checkpoint cache
                // miss does not supply another public event's budget.
                if !public_advanced && now == job.latest_ms() {
                    deferred = Some(Arc::clone(job));
                } else if job.can_resume(&mut work) {
                    let cursor = job.cursor;
                    let mut job = Arc::clone(job);
                    let state = Arc::make_mut(&mut job);
                    if state.retain_cut(now, depth, removal_ahead_odds, &mut work) {
                        if state.step(&mut work,participants)? {
                            match state.finish(self.continuous_prints,&mut work,None)? {
                                ReductionEnd::Settled(track) => {
                                    queue_ahead = Some(track.settled.clone());
                                    queue_track = Some(*track);
                                }
                                ReductionEnd::Pending => deferred = Some(job),
                                ReductionEnd::Lost => {}
                            }
                        } else if state.cursor > cursor {
                            deferred = Some(job);
                        }
                    }
                }
            }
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
                    // Private/account events can revisit the identical depth
                    // cut. The print handler already advanced the posterior.
                    (Some(before), Some(now), Some(from), Some(to))
                        if from == to && before == now && queue_ahead.is_some() => {}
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
                                None => {
                                    // Only a pure depth fall can wait: no
                                    // unreported service and no missing cut.
                                    if queue_entry.is_none() && track.pending_prints.is_empty()
                                        && window.prints.is_empty() && window.before.beyond.is_empty()
                                        && work.refusals > refusals_before
                                    {
                                        if let Some(mut job) = RemovalReduction::start(track,window,&mut work) {
                                            job.advance_rows(&mut work,participants)?;
                                            deferred = Some(Arc::new(job));
                                        }
                                    }
                                    expansion_refused = true;
                                }
                            }
                        }
                        track.others_level_lots = Some(now);
                        if !expansion_refused {
                            track.settled.cap(now);
                            queue_ahead = track.view(Some(now), &mut work);
                        }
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
                    QueueRest::Deferred(mut job) => {
                        // Only a final effect timestamp can release entry
                        // history. Otherwise keep waiting for private proof.
                        queue_ahead = None;
                        if fact.effect_confirmed {
                            queue_entry = None;
                            if job.step(&mut work, participants)? {
                                match job.finish(self.continuous_prints,&mut work,None)? {
                                    ReductionEnd::Settled(track) => {
                                        queue_ahead = Some(track.settled.clone());
                                        queue_track = Some(*track);
                                    }
                                    ReductionEnd::Pending => deferred = Some(Arc::from(job)),
                                    ReductionEnd::Lost => {}
                                }
                            } else {
                                deferred = Some(Arc::from(job));
                            }
                        } else {
                            queue_entering = true;
                        }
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
            let mut filter_loss = prior.map_or(FilterLoss::default(), |p| p.filter_loss);
            if queue_ahead.is_some() || deferred.is_some() || (queue_entering && queue_entry.is_some()) {
                filter_loss = FilterLoss::default();
            } else if fact.resting {
                let refused = work.refusals > refusals_before;
                if refused && filter_loss.0.is_none() { filter_loss.1 = work.denied; }
                filter_loss.0.get_or_insert(if self.depth_rebased { "depth_rebased" }
                    else if level.is_none() { "uncovered_level" }
                    else if prior.is_some_and(OrderBelief::removal_pending) {
                        if refused { "resume_budget" } else { "resume_evidence_or_progress" }
                    } else if expansion_refused || prior.is_some_and(|p| p.queue_track.is_some()) {
                        if refused { "depth_budget" } else { "depth_evidence" }
                    } else if refused { "entry_budget" } else { "entry_evidence" });
            }
            Arc::make_mut(&mut self.orders).insert(
                key,
                OrderBelief {
                    filter_loss,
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
                    deferred,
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
        // OrderKey sorts by id then generation. Retain a report while any
        // tracked generation of that order is at or before its cut.
        self.report_cuts.retain(|cut| {
            let first = OrderKey { id: cut.key.id, generation: 0 };
            seen.range(first..=cut.key).next().is_some()
        });
        self.depth_rebased = false;
        self.record_expansion(started, work.charged - charged_before);
        Ok(())
    }

    /// Per tracked order: (refusals, evaluations) of the shared filter
    /// budget, runtime counts since this process formed the order.
    pub fn filter_counts(&self) -> impl Iterator<Item = (&OrderKey, u64, u64)> {
        self.orders.iter().map(|(key, order)| (key, order.filter_refusals.0, order.filter_evaluations.0))
    }

    // Measurements are runtime metadata only. They cannot change an
    // expansion or its admission on the current published model.
    fn record_expansion(&mut self, started: Option<u64>, units: u64) {
        if units == 0 { return; }
        let Some(ns) = started.and_then(|t| super::inventory::thread_cpu_ns()?.checked_sub(t))
            .filter(|&v| v > 0) else { return };
        self.units_total.0 = self.units_total.0.saturating_add(units);
        self.filter_cpu_ns.0 = self.filter_cpu_ns.0.saturating_add(ns);
    }

    pub fn filter_totals(&self) -> (u64,u64) {
        (self.units_total.0, self.filter_cpu_ns.0)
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
    /// Without an installed law, ordinary quantity, exchange time or resting best the
    /// print is no identifiable service node (the total quantity q is market
    /// activity, not V) and the queue belief of the orders it could have
    /// served is dropped. The order's own fill arrives on the private stream
    /// and sets A = 0 there; a print never fills an order here.
    pub fn observe_trade(
        &mut self, aggressor: i8, price_ticks: i64, ordinary_lots: Option<i64>, native_ids: Option<(u64, u64)>,
        service: Option<&super::model::ConditionalServiceLaw>, resting_best_ticks: Option<i64>,
        budget: Option<super::model::QueueFilterBudget>,
    ) -> Result<()> {
        let mut work = FilterWork::of(budget);
        // RPI-only prints still excite public flow but supply no ordinary
        // queue service and require no allocation law or historical best.
        if ordinary_lots == Some(0) { return Ok(()); }
        let resting_best_ticks = self.resting_best_before_print(aggressor, resting_best_ticks);
        let allocation = |order: &OrderBelief, lots: i64| -> Option<f64> {
            let best = resting_best_ticks?;
            let side = if order.side > 0 { 0 } else { 1 };
            Some(service?.allocation_probability(super::model::ServiceCondition {
                side,
                distance_ticks: if side == 0 { best - price_ticks } else { price_ticks - best },
                order_lots: u64::try_from(order.remaining_lots).ok()?,
                ordinary_lots: u64::try_from(lots).ok()?,
            }))
        };
        let touched = |order: &OrderBelief| order.resting && order.side == -aggressor
            && order.price_ticks == price_ticks && (order.queue_track.is_some() || order.deferred.is_some());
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
                                order.filter_loss.0.get_or_insert("entry_print_unavailable");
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
        if !self.orders.values().any(touched) { return Ok(()); }
        let started = super::inventory::thread_cpu_ns();
        for order in Arc::make_mut(&mut self.orders).values_mut().filter(|order| touched(order)) {
            let refusals_before = work.refusals;
            'order: {
                if let Some(mut job) = order.deferred.take() {
                    let Some((ms, lots, p)) = print_ms.zip(ordinary_lots)
                        .and_then(|(ms,n)| allocation(order,n).map(|p| (ms,n,p)))
                        .filter(|&(_,n,p)| n > 0 && (0.0..=1.0).contains(&p))
                        else { break 'order };
                    let end = job.latest_ms();
                    // The newest boundary owns a tie only if its fall
                    // covers the print. Otherwise normal pending service
                    // applies after this cut, exactly as on a settled track.
                    let inside = ms < end || (ms == end && lots <= job.latest_fall());
                    if !job.can_resume(&mut work) { break 'order; }
                    let pending = Arc::make_mut(&mut job);
                    let corrected = inside.then_some((ms,lots,p));
                    if !(inside && ms <= pending.window.to_ms) && !pending.step(&mut work,1)? {
                        break 'order;
                    }
                    let ReductionEnd::Settled(track) = pending.finish(self.continuous_prints,&mut work,corrected)?
                        else { break 'order };
                    order.queue_ahead = Some(track.settled.clone());
                    order.queue_track = Some(*track);
                    if inside { break 'order; }
                }
                if order.queue_track.as_ref().is_some_and(|track| track.reached) {
                    // Reached orders remain at risk up to the remaining size.
                    // Already reported executions must not serve them twice.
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
                    // The current view already includes the pending prefix.
                    // Service only moves rank toward zero, so the settled
                    // depth cap remains valid. Keep the full evidence for
                    // the next depth settlement or out-of-order correction.
                    track.pending_prints.push((ms, lots, p));
                    track.printed_lots = track.printed_lots.saturating_add(lots);
                    if let Some(mut belief) = order.queue_ahead.take() {
                        if belief.serve(lots, p, &mut work).is_some() {
                            order.queue_ahead = Some(belief);
                        }
                        break 'order;
                    }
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
            if order.queue_ahead.is_none() {
                if work.refusals > refusals_before && order.filter_loss.0.is_none() { order.filter_loss.1 = work.denied; }
                order.filter_loss.0.get_or_insert(if work.refusals > refusals_before {
                    "print_budget"
                } else { "print_evidence" });
            }
            order.filter_evaluations.0 = order.filter_evaluations.0.saturating_add(1);
            if work.refusals > refusals_before {
                order.filter_refusals.0 = order.filter_refusals.0.saturating_add(1);
            }
        }
        self.record_expansion(started, work.charged);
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
        let mut work = FilterWork { states, retained: 0, work: u64::MAX, charged: 0, refusals: 0, denied: None, stop: Some(stop), next_stop_check: 0 };
        for side in 0..2 {
            let best = if side == 0 { book.bids.last_key_value() } else { book.asks.first_key_value() };
            let Some((_, &quantity)) = best else { continue };
            let level = quantity / lot;
            let side_prints: Vec<Print> = prints.iter().filter(|print| print.2 == side && print.1 > 0)
                .map(|&(ms, lots, _)| (ms, lots, allocation)).collect();
            if level <= 0 { continue; }
            // Exercise the real entry kernel at the observed depth scale.
            // Mid-window placement maximizes split variance for this n.
            // No synthetic observation enters the FIFO posterior.
            let Some(split) = binomial(level, 0.5, &mut work) else {
                return Ok((work.charged, false));
            };
            // Two lots exercise the general tilted removal recurrence
            // (one lot has its own fast path) with linear total work.
            let mut placed = QueueBelief { atoms: split.into(), beyond: Default::default() };
            if !placed.admit_removals(2, level, &mut work) {
                return Ok((work.charged, false));
            }
            std::hint::black_box(placed.remove(2, level, 1.)?);
            std::hint::black_box(placed);
            if side_prints.is_empty() {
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

    /// Last strictly preceding observation. The closing depth in the
    /// same exchange millisecond may already include this aggregate.
    /// Keep the predecessor for other prints sharing the timestamp.
    fn resting_best_before_print(&mut self, aggressor: i8, current: Option<i64>) -> Option<i64> {
        let resting = usize::from(aggressor > 0);
        let best = match (self.depth_ms, self.print_ms) {
            (Some(depth), Some(print)) if depth < print => current,
            (Some(_), Some(print)) => self.best_by_depth.iter().rev()
                .find(|entry| entry.0 < print).and_then(|entry| entry.1[resting]),
            _ => None,
        };
        if let Some(print) = self.print_ms {
            while self.best_by_depth.len() > 1 && self.best_by_depth.get(1).is_some_and(|entry| entry.0 < print) {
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
        let mut work = FilterWork { states, retained: 0, work: u64::MAX, charged: 0, refusals: 0, denied: None, stop: Some(stop), next_stop_check: 0 };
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub entry_window_start_ms: Option<u64>,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    entry_belief: Option<QueueBelief>,
    // Entry rank = initial - Binomial(fall, fraction). The closing
    // posterior is a point, independent of this historical split.
    #[serde(skip_serializing_if = "Option::is_none")]
    entry_fall: Option<(i64, i64, f64)>,
    /// First raw L2 bound strictly after effect, including frames already
    /// buffered when the private timestamp arrives. A at this frame is in
    /// [0, displayed]. The bound describes this frame only.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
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
    open_windows: imbl::Vector<Arc<QueueWindow>>,
    /// The last settled window, for a print of it that arrives late.
    pub last_window: Option<Arc<QueueWindow>>,
}

impl QueueTrack {
    /// The learner alone consumes the distribution at the effect time.
    /// Insufficient workspace omits the entire optional observation.
    pub fn entry_distribution(&self, max_terms: u64) -> Option<QueueBelief> {
        let Some((initial, fall, fraction)) = self.entry_fall else {
            return self.entry_belief.clone();
        };
        if fall <= 0 || initial < fall || !(0.0..=1.0).contains(&fraction) { return None; }
        let mut work = FilterWork::of(Some(super::model::QueueFilterBudget {
            states: max_terms, work: max_terms,
        }));
        let mut terms = binomial(fall, fraction, &mut work)?;
        terms.reverse();
        for (n, _) in &mut terms { *n = initial - *n; }
        Some(QueueBelief { atoms: terms.into(), beyond: Default::default() })
    }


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
        self.append_window(window, span);
        self.history_has_room(work)
    }

    fn append_window(&mut self, window: QueueWindow, span: Option<(u64, u64)>) {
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
            entry_belief: None, entry_fall: None, reached: true, settled: QueueBelief::point(0), pending_prints: Vec::new(), open_windows: Default::default(), last_window: None,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) post_anchor: Option<PostAnchor>,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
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
    Deferred(Box<RemovalReduction>),
    Placed(Box<QueueTrack>),
    /// No depth update at or after the effect time yet.
    Waiting,
    Unknown,
}

impl QueueEntry {
    /// The record holds at most the published budget's live entries.
    fn has_room(&self, work: &FilterWork, additional_odds: bool) -> bool {
        let records = self.updates.len().saturating_add(usize::from(self.post_anchor.is_some()))
            .saturating_add(self.prints.len())
            .saturating_add(self.odds_by_cut.len());
        work.has_room(records.saturating_add(usize::from(additional_odds)))
    }

    fn begin(depth_ms: Option<u64>, prints: Option<(u64, u64)>, rebased: bool, level: Option<i64>, own_before: i64, odds: f64, work: &FilterWork) -> Option<Self> {
        if !work.has_room(1) { return None; }
        let (ms, level) = depth_ms.filter(|_| !rebased).zip(level)?;
        Some(Self {
            post_anchor: None,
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

    // Marginals of a signed sum of independent binomials. Combine equal
    // factors before convolution. Index the represented support, never
    // the absolute queue size. No positive probability cutoff.
    fn rank_sum(
        base: i64, factors: impl Iterator<Item=(i64, i64, f64)>, work: &mut FilterWork,
    ) -> Option<QueueBelief> {
        let mut groups = BTreeMap::<(i64,u64),i64>::new();
        for (sign,n,p) in factors {
            if n < 0 || !(0.0..=1.0).contains(&p) { return None; }
            if n == 0 || p == 0. { continue; }
            let count = groups.entry((sign,p.to_bits())).or_default();
            *count = count.checked_add(n)?;
        }
        let mut atoms = vec![(base,1.)];
        for ((sign,bits),n) in groups {
            let mut law = binomial(n,f64::from_bits(bits),work)?;
            if sign < 0 {
                law.reverse();
                for (k,_) in &mut law { *k = -*k; }
            }
            if atoms.len() == 1 {
                let shift = atoms[0].0;
                for (k,_) in &mut law { *k = k.checked_add(shift)?; }
                atoms = law;
                continue;
            }
            if law.len() == 1 {
                work.admit_cost(0,atoms.len())?;
                for (k,_) in &mut atoms { *k = k.checked_add(law[0].0)?; }
                continue;
            }
            let lo = atoms.first()?.0.checked_add(law.first()?.0)?;
            let hi = atoms.last()?.0.checked_add(law.last()?.0)?;
            let width = usize::try_from(hi.checked_sub(lo)?).ok()?.checked_add(1)?;
            work.admit_cost(width,atoms.len().checked_mul(law.len())?)?;
            let mut out = Vec::new();
            out.try_reserve_exact(width).ok()?;
            out.extend((lo..=hi).map(|k| (k,0.)));
            for &(a,w) in &atoms {
                for &(k,p) in &law {
                    out[(a+k-lo) as usize].1 += w*p;
                }
            }
            out.retain(|&(_,p)| p > 0.);
            if out.is_empty() { return None; }
            atoms = out;
        }
        if atoms.first()?.0 < 0 { return None; }
        let mut law = QueueBelief { atoms: atoms.into(), beyond: Default::default() };
        law.atoms.normalize();
        Some(law)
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
        groups: Option<&[PrintService<'_>; 2]>, totals: (i64, i64), work: &mut FilterWork,
    ) -> Option<Vec<(i64,f64)>> {
        // If original depth covers all service, every ordering is
        // feasible. Only the number of joins before effect matters.
        if totals.0.checked_add(totals.1)? <= initial {
            let p = (effect-from) as f64 / (to-from) as f64;
            let mut law = binomial(joins,p,work)?;
            for (rank,_) in &mut law {
                *rank = (initial-totals.0).checked_add(*rank)?;
            }
            return Some(law);
        }
        // The two sorted slices bracket the effect, so their concatenation
        // already has the required (time, kind, index) order.
        // Conditional on the early total, every early prefix is feasible
        // if it fits the starting level. Marginalize all pre-effect join
        // times in one binomial draw at E, even if late service can cross.
        let groups = groups?;
        let covered = totals.0 <= initial;
        let nodes = groups[0].prints.iter().enumerate()
            .skip(if covered { groups[0].prints.len() } else { 0 })
            .map(|(i, p)| (p.0, 0, i))
            .chain(std::iter::once((effect, 1, 0)))
            .chain(groups[1].prints.iter().enumerate().map(|(i, p)| (p.0, 2, i)));
        // Cumulative service is fixed by the group total minus its
        // remainder. Retain only joins left, entry depth and service left.
        type Key = (i64, Option<i64>, i64);
        let mut states: Vec<(Key, f64)> = vec![((joins, None, if covered { 0 } else { totals.0 }), 1.0)];
        let mut ranks = Vec::new();
        let total = totals.0.checked_add(totals.1)?;
        let mut previous = from;
        let mut draws = Vec::new();
        for (ms, kind, index) in nodes {
            let elapsed = ms - previous;
            let share = if previous == to { 0.0 } else { elapsed as f64 / (to - previous) as f64 };
            let mut next: Vec<(Key, f64)> = Vec::new();
            for ((remaining, entry, service_left), mass) in states {
                let present = initial.checked_add(joins - remaining)?;
                let consumed = if kind == 2 { total } else { totals.0 } - service_left;
                // Once the effect has fixed the rank and displayed lots
                // cover the remaining service, conditional suffix mass is one.
                if let Some(rank) = entry && present >= total {
                    work.admit(1)?;
                    ranks.try_reserve(1).ok()?;
                    ranks.push((rank,mass));
                    continue;
                }
                draws.clear();
                match kind {
                    1 => draws.push((0, 1.0)),
                    0 => groups[0].conditional(index, service_left, &mut draws, work)?,
                    _ => groups[1].conditional(index, service_left, &mut draws, work)?,
                }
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
                        next.push(((remaining, Some(available), totals.1), mass * probability));
                        continue;
                    }
                    for &(served, weight) in &draws {
                        if served > available { continue; }
                        next.push(((remaining, entry, service_left - served), mass * probability * weight));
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
        // Preserve the conditional probability of feasibility. An
        // impossible ordering contributes zero, never a redistribution
        // among the survivors of just this service-total pair.
        work.admit(states.len())?;
        ranks.try_reserve_exact(states.len()).ok()?;
        for ((_,entry,left),mass) in states {
            if let (Some(ahead),0) = (entry,left) && mass > 0. {
                ranks.push((ahead,mass));
            }
        }
        Some(ranks)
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
        // A tied depth frame cannot establish whether it includes us.
        // Integrate across the nearest strictly bracketing frames. A tied
        // trade can change our fill and still requires private evidence.
        let Some(left) = self.updates.iter().rposition(|update| update.0 < effective_ms)
            else { return Ok(QueueRest::Unknown) };
        let Some(index) = self.updates.iter().position(|update| update.0 > effective_ms)
            else { return Ok(QueueRest::Waiting) };
        // A prepared Post was not yet on the venue. Its observed BBO
        // size is all external. A later pre-effect L2 cut takes priority.
        // An exchange-time tie never proves a pre-effect observation.
        let (mut from, to) = (self.updates[left].0, self.updates[index].0);
        let mut before_level = others(&self.updates[left]);
        if let Some(PostAnchor {transaction_ms: ms, lots, ..}) = self.post_anchor
            && ms > from && ms < effective_ms
        {
            from = ms;
            before_level = lots;
        }
        if self.collecting_since.is_none_or(|start| start > from) || self.prints.iter().any(|p| p.0 == effective_ms) {
            return Ok(QueueRest::Unknown);
        }
        let Some((first, last)) = span else { return Ok(QueueRest::Unknown) };
        if first >= from { return Ok(QueueRest::Unknown); }
        if last <= to { return Ok(QueueRest::Waiting); }
        let after_level = others(&self.updates[index]);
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
        let (mut atoms, mut removals) = (Vec::new(), AheadRemovals::default());
        let (mut front, mut passed) = (0., 0.);
        let mut entry = QueueBelief { atoms: Default::default(), beyond: Default::default() };
        // With known service fully accounted for by the fall, no
        // arrivals are needed. At E the rank is before - early service
        // - Binomial(unexplained fall, position). At close it is after.
        let known = |prints: &[Print]| prints.iter().try_fold(0_i64, |sum, &(_, n, p)| {
            if n < 0 { None } else if p == 1. { sum.checked_add(n) }
                else if p == 0. { Some(sum) } else { None }
        });
        let fixed = known(earlier).zip(known(later));
        let falling = fixed.and_then(|(early,late)| {
            let base = before_level.checked_sub(early)?;
            let remaining = base.checked_sub(late)?;
            (remaining >= after_level).then(|| (base, remaining - after_level))
        });
        // When initial liquidity covers both known service totals, no
        // service prefix can cross the front. At E the rank is L0-early+J,
        // at close it is L0-early-late+J with the same binomial draw J.
        let rising = fixed.and_then(|(early,late)| {
            let base = before_level.checked_sub(early)?;
            let left = base.checked_sub(late)?;
            (left >= 0 && left < after_level).then_some((base,late))
        });
        let mut marginal_close = None;
        let maximum = earlier.iter().chain(later).try_fold(0_i64, |sum,&(_,n,p)|
            (n >= 0 && (0.0..=1.0).contains(&p)).then(||sum.checked_add(if p == 0. {0} else {n})).flatten());
        let delta = after_level - before_level;
        if let Some((_, unexplained)) = falling {
            if work.admit_cost(0, earlier.len().saturating_add(later.len())).is_none() {
                return Ok(QueueRest::Unknown);
            }
            removals.expected_lots = unexplained as f64 * (1. - position);
        } else if let Some((base,late)) = rising {
            if work.admit_cost(0, earlier.len().saturating_add(later.len())).is_none() {
                return Ok(QueueRest::Unknown);
            }
            let Some(mut splits) = binomial(after_level - (base-late), position, work)
                else { return Ok(QueueRest::Unknown) };
            if base.checked_add(splits.last().map_or(0, |v| v.0)).is_none() {
                return Ok(QueueRest::Unknown);
            }
            for (n, _) in &mut splits { *n += base; }
            entry.atoms = splits.into();
        } else if let Some(max) = maximum.filter(|&v| v <= before_level && (delta >= 0 || v <= -delta)) {
            // The sign of net additions cannot change with service. Thin
            // each potential service lot independently instead of expanding
            // (early total, late total, split). Only the two marginals
            // are consumed; never sample them as independent paths.
            let count = earlier.len().saturating_add(later.len()).saturating_add(1);
            if work.admit(count).is_none() { return Ok(QueueRest::Unknown); }
            let rest = 1. - position;
            if delta >= 0 {
                // Every served lot requires one compensating join. Early
                // service costs a rank iff its join is late. Late service
                // adds a rank at E iff its join is early.
                let common = std::iter::once((1,delta,position))
                    .chain(earlier.iter().map(|&(_,n,q)| (-1,n,q*rest)));
                let Some(at) = Self::rank_sum(before_level,common.clone()
                    .chain(later.iter().map(|&(_,n,q)| (1,n,q*position))),work)
                    else { return Ok(QueueRest::Unknown) };
                marginal_close = if later.is_empty() { Some(at.clone()) } else {
                    Self::rank_sum(before_level,common
                        .chain(later.iter().map(|&(_,n,q)| (-1,n,q*rest))),work)
                };
                entry = at;
            } else {
                // All potential service fits the observed fall. Each
                // remaining removal contributes one rank at E iff late.
                let spare = -delta - max;
                let factors = std::iter::once((1,spare,rest))
                    .chain(earlier.iter().filter(|p|p.2>0.).map(|&(_,n,q)| (1,n,(1.-q)*rest)))
                    .chain(later.iter().filter(|p|p.2>0.).map(|&(_,n,q)| (1,n,q+(1.-q)*rest)));
                let Some(at) = Self::rank_sum(after_level,factors,work)
                    else { return Ok(QueueRest::Unknown) };
                entry = at;
                marginal_close = Some(QueueBelief::point(after_level));
                removals.expected_lots = rest * earlier.iter().chain(later)
                    .filter(|p|p.2>0.).fold(spare as f64, |sum,&(_,n,q)| sum+n as f64*(1.-q));
            }
            if marginal_close.is_none() { return Ok(QueueRest::Unknown); }
        } else {
            // The prints' service is random (`Print`): the window's net change
            // is decomposed for each pair of totals served before and after E.
            // When all possible service fits in L0, every prefix is
            // feasible. Even for a change of sign in net additions, the
            // two totals suffice. Build suffixes only for path constraints.
            let ordered = if maximum.is_some_and(|v| v <= before_level) {
                if work.admit(earlier.len().saturating_add(later.len())).is_none() {
                    return Ok(QueueRest::Unknown);
                }
                None
            } else {
                let (Some(a),Some(b)) = (PrintService::new(earlier,work),PrintService::new(later,work))
                    else { return Ok(QueueRest::Unknown) };
                Some([a,b])
            };
            let totals = |index: usize, prints: &[Print], work: &mut FilterWork| -> Option<QueueMass> {
                if let Some(groups) = ordered.as_ref() {
                    let group = &groups[index];
                    work.admit(group.suffix[0].1.len())?;
                    Some(group.total().collect::<Vec<_>>().into())
                } else {
                    Some(Self::rank_sum(0,prints.iter().map(|&(_,n,p)| (1,n,p)),work)?.atoms)
                }
            };
            let (Some(early_totals),Some(late_totals)) = (totals(0,earlier,work),totals(1,later,work))
                else { return Ok(QueueRest::Unknown) };
            let Some(pairs) = early_totals.len().checked_mul(late_totals.len()) else { return Ok(QueueRest::Unknown) };
            if work.admit_cost(0, pairs).is_none() { return Ok(QueueRest::Unknown); }
            for &(early_served, early_mass) in early_totals.iter() {
                for &(late_served, late_mass) in late_totals.iter() {
                    let pair = early_mass * late_mass;
                    if pair == 0. { continue; }
                    let Some(unattributed) = (before_level-after_level)
                        .checked_sub(early_served).and_then(|v| v.checked_sub(late_served))
                        .filter(|&v| v != i64::MIN) else { return Ok(QueueRest::Unknown) };
                    if unattributed < 0 {
                        let Some(placed) = Self::entry_with_joins(from,to,effective_ms,before_level,
                            -unattributed,ordered.as_ref(),(early_served,late_served),work)
                            else { return Ok(QueueRest::Unknown) };
                        if placed.len().checked_mul(2).and_then(|n| work.admit(n)).is_none()
                            || entry.atoms.try_reserve(placed.len()).is_err()
                            || atoms.try_reserve(placed.len()).is_err()
                        { return Ok(QueueRest::Unknown); }
                        for (rank,probability) in placed {
                            let weight = pair * probability;
                            if weight > 0. {
                                entry.atoms.push((rank,weight));
                                // After E, later joins are behind this
                                // generation. External service reaching
                                // them implies an unreported execution.
                                match rank.cmp(&late_served) {
                                    std::cmp::Ordering::Greater => atoms.push((rank-late_served,weight)),
                                    std::cmp::Ordering::Equal => front += weight,
                                    std::cmp::Ordering::Less => passed += weight,
                                }
                            }
                        }
                    } else {
                        let Some(splits) = binomial(unattributed, position, work) else { return Ok(QueueRest::Unknown) };
                        // No joins: every remaining lot is ahead, so neither
                        // service nor removals can reach beyond the front.
                        // Only the entry rank needs the random removal split.
                        if work.admit(splits.len().saturating_add(1)).is_none() {
                            return Ok(QueueRest::Unknown);
                        }
                        entry.atoms.extend(splits.into_iter().map(|(split, weight)|
                            (before_level - early_served - split, pair * weight)));
                        if after_level == 0 { front += pair; }
                        else { atoms.push((after_level, pair)); }
                        removals.expected_lots += pair * unattributed as f64 * (1. - position);
                    }
                }
            }
        }
        let entry_fall = falling.filter(|&(_, n)| n > 0).map(|(base,n)| (base,n,position));
        let (settled, ahead_at_rest_lots, entry_belief) = if let Some((base, n)) = falling {
            let mean = (base - n) as f64 + removals.expected_lots;
            let settled = QueueBelief::point(after_level);
            let at_effect = (n == 0).then(|| if base == after_level { settled.clone() }
                else { QueueBelief::point(base) });
            (settled, mean, at_effect)
        } else if let Some(close) = marginal_close {
            (close, entry.mean(), Some(entry))
        } else if let Some((_,late)) = rising {
            let mut close = entry.clone();
            if late > 0 {
                if work.admit(entry.atoms.len()).is_none() { return Ok(QueueRest::Unknown); }
                for (rank,_) in close.atoms.iter_mut() { *rank -= late; }
            }
            (close, entry.mean(), Some(entry))
        } else {
            let evidence = entry.atoms.iter().map(|&(_,w)| w).sum::<f64>();
            if !evidence.is_finite() || evidence <= 0. { return Ok(QueueRest::Unknown); }
            // Both marginals condition on the same feasible paths.
            removals.expected_lots /= evidence;
            entry.settle();
            let mut beyond = QueueMass::default();
            if front + passed > 0. {
                atoms.push((0,front + passed));
                if passed > 0. {
                    if work.admit(1 + usize::from(front > 0.)).is_none() {
                        return Ok(QueueRest::Unknown);
                    }
                    if front > 0. { beyond.push((0,front)); }
                    beyond.push((REACHED_PAST,passed));
                }
            }
            let mut law = QueueBelief { atoms: atoms.into(), beyond };
            law.settle();
            law.normalize_beyond();
            law.cap(after_level);
            (law, entry.mean(), Some(entry))
        };
        let mut track = QueueTrack {
            entry_window_start_ms: Some(from),
            effective_ms: Some(effective_ms),
            first_depth_after_effect: self.updates.iter().find(|(ms, _, _)| *ms > effective_ms)
                .map(|&(ms, lots, _)| (ms, lots)),
            others_level_lots: Some(after_level), depth_ms: Some(to), ahead_at_rest_lots,
            entry_belief, entry_fall,
            printed_lots: self.prints.iter().filter(|print| print.0 > effective_ms).map(|print| print.1).sum(),
            ahead_removals: removals, reached: false, settled, pending_prints: Vec::new(), open_windows: Default::default(), last_window: None,
        };
        for (i, (before, after)) in self.updates.iter().skip(index).zip(self.updates.iter().skip(index + 1)).enumerate() {
            let (level_before, level_now) = (others(before), others(after));
            let window = QueueWindow {
                frozen_odds: Some(odds_at(after.0)),
                before: track.settled.clone(), removals_before: track.ahead_removals,
                level_before_lots: level_before, fall_lots: (level_before - level_now).max(0),
                from_ms: before.0, to_ms: after.0, prints: lots_in(before.0, after.0).to_vec(),
            };
            let refusals = work.refusals;
            let Some((settled, added)) = window.settle(odds_at(after.0), work)? else {
                // The entry bridge is already sealed by the trade watermark.
                // Only depth-only tails can be streamed. Every later fall
                // keeps its own population and frozen cancellation law.
                if work.refusals == refusals || !window.prints.is_empty()
                    || !window.before.beyond.is_empty()
                    || prints.last().is_some_and(|p| p.0 > before.0)
                {
                    return Ok(QueueRest::Unknown);
                }
                let Some(mut job) = RemovalReduction::start(&track, window, work)
                    else { return Ok(QueueRest::Unknown) };
                let tail = index + i + 2;
                if work.admit(self.updates.len() - tail).is_none() {
                    return Ok(QueueRest::Unknown);
                }
                for cut in self.updates.iter().skip(tail) {
                    if !job.retain_cut(cut.0, others(cut), odds_at(cut.0), work) {
                        return Ok(QueueRest::Unknown);
                    }
                }
                return Ok(QueueRest::Deferred(Box::new(job)));
            };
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    frozen_odds: Option<f64>,
    before: QueueBelief,
    removals_before: AheadRemovals,
    level_before_lots: i64,
    fall_lots: i64,
    from_ms: u64,
    to_ms: u64,
    prints: Vec<Print>,
}

// Address the exact rank union without materializing its empty tails.
// One page holds 32 binary64 probabilities. Snapshot clones share pages
// until a completed row contributes to that page.
const RANK_PAGE: usize = 32;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SurvivorMass {
    low: i64,
    width: usize,
    pages: Vec<Option<Arc<[f64; RANK_PAGE]>>>,
}

impl SurvivorMass {
    fn new(low: i64, width: usize, work: &mut FilterWork) -> Option<Self> {
        let count = width.div_ceil(RANK_PAGE);
        // Full row, accumulator, and normalized output may coexist.
        work.reserve_scratch(width.checked_mul(3)?.checked_add(count)?, count)?;
        let mut pages = Vec::new();
        pages.try_reserve_exact(count).ok()?;
        pages.resize(count, None);
        Some(Self { low, width, pages })
    }

    fn add(&mut self, rank: i64, probability: f64) {
        if probability == 0. { return; }
        let offset = (rank-self.low) as usize;
        let page = self.pages[offset/RANK_PAGE].get_or_insert_with(|| Arc::new([0.;RANK_PAGE]));
        Arc::make_mut(page)[offset%RANK_PAGE] += probability;
    }

    fn output_work(&self) -> usize {
        self.pages.iter().filter(|p| p.is_some()).count().saturating_mul(RANK_PAGE)
            .saturating_add(self.pages.len())
    }

    fn atoms(&self) -> Option<QueueMass> {
        let mut atoms = Vec::new();
        atoms.try_reserve_exact(self.output_work().min(self.width)).ok()?;
        for (i, page) in self.pages.iter().enumerate() {
            let Some(page) = page else { continue };
            for (j, &p) in page.iter().enumerate() {
                if p == 0. { continue; }
                let offset = i*RANK_PAGE+j;
                if offset >= self.width || !p.is_finite() || p < 0. { return None; }
                atoms.push((self.low.checked_add(i64::try_from(offset).ok()?)?,p));
            }
        }
        (!atoms.is_empty()).then(|| atoms.into())
    }
}

/// One active no-print integral. Subsequent depth facts have no
/// posterior of their own until all preceding rows have been reduced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RemovalReduction {
    track: QueueTrack,
    window: QueueWindow,
    // Compact (time, depth, odds) facts only, bounded by history capacity.
    cuts: Vec<(u64, i64, f64)>,
    cursor: usize,
    mass: SurvivorMass,
    moments: (f64,f64),
}

enum ReductionEnd {
    Settled(Box<QueueTrack>),
    Pending,
    Lost,
}

impl RemovalReduction {
    fn latest_ms(&self) -> u64 {
        self.cuts.last().map_or(self.window.to_ms, |cut| cut.0)
    }

    fn retain_cut(&mut self, now: u64, depth: i64, odds: f64, work: &mut FilterWork) -> bool {
        if depth < 0 || now < self.latest_ms() { return false; }
        if now == self.latest_ms() { return depth == self.latest_depth(); }
        // The completed track charges each retained cut its full rank
        // support, even though immutable atoms are shared.
        let records = self.mass.width.saturating_add(1)
            .saturating_mul(self.cuts.len().saturating_add(1));
        if !work.has_room(records)
            || self.cuts.try_reserve(1).is_err() { return false; }
        self.cuts.push((now, depth, odds));
        true
    }

    fn latest_depth(&self) -> i64 {
        self.cuts.last().map_or_else(|| self.closing_depth(), |cut| cut.1)
    }

    fn latest_fall(&self) -> i64 {
        let Some(&(_, depth, _)) = self.cuts.last() else { return self.window.fall_lots };
        let previous = self.cuts.iter().rev().nth(1).map_or_else(|| self.closing_depth(), |cut| cut.1);
        (previous-depth).max(0)
    }

    fn closing_depth(&self) -> i64 {
        self.window.level_before_lots - self.window.fall_lots
    }

    fn start(track: &QueueTrack, window: QueueWindow, work: &mut FilterWork) -> Option<Self> {
        let n = window.fall_lots;
        let population = window.level_before_lots;
        if n <= 0 || n > population || window.before.atoms.len() < 2
            || !track.history_has_room(work) { return None; }
        let (low,high) = window.before.survivor_bounds(n,population);
        let width = usize::try_from(high.checked_sub(low)?).ok()?.checked_add(1)?;
        let mass = SurvivorMass::new(low, width, work)?;
        Some(Self { track: track.clone(), window, cuts: Vec::new(), cursor: 0, mass, moments: (0.,0.) })
    }

    fn can_resume(&self, work: &mut FilterWork) -> bool {
        let copy = self.mass.pages.len().saturating_add(self.cuts.len()).saturating_add(1);
        self.track.history_has_room(work) &&
            work.reserve_scratch(copy.saturating_add(self.mass.width.saturating_mul(3)), copy).is_some()
    }

    fn step(&mut self, work: &mut FilterWork, participants: u64) -> Result<bool> {
        self.advance_rows(work, participants)?;
        Ok(self.cursor == self.window.before.atoms.len() && work.admit_cost(0,
            self.mass.output_work().saturating_add(self.cuts.len())).is_some())
    }

    fn advance_rows(&mut self, work: &mut FilterWork, participants: u64) -> Result<()> {
        let reserved = work.work - work.work / participants;
        let rows = &self.window.before.atoms;
        let population = self.window.level_before_lots;
        let n = self.window.fall_lots;
        let odds = self.window.frozen_odds.ok_or("deferred queue odds missing")?;
        let start = self.cursor;
        let (low,high) = self.window.before.survivor_bounds(n,population);
        if start > rows.len() || n <= 0 || n > population || low != self.mass.low
            || high.checked_sub(low).and_then(|v|v.checked_add(1)) != Some(self.mass.width as i64)
            || self.mass.pages.len() != self.mass.width.div_ceil(RANK_PAGE)
            || !odds.is_finite() || odds <= 0. {
            return Err("invalid pending removal window".into());
        }
        // The theoretical support can be much wider than the actual
        // recurrence. Bill every visited term, including an unfinished
        // row. Only fully normalized rows may change the accumulator.
        let budget = work.work - reserved;
        let mut left = budget;
        let done = QueueBelief::remove_rows(&rows[start..],n,population,odds,
            &mut self.moments, |rank,w| self.mass.add(rank,w), || {
                if left == 0 { return false; }
                left -= 1;
                true
            })?;
        let used = usize::try_from(budget-left).map_err(|_| "removal work overflow")?;
        work.admit_cost(0,used).ok_or("removal charge exceeds reserved budget")?;
        self.cursor += done;
        Ok(())
    }

    fn finish(&mut self, span: Option<(u64,u64)>, work: &mut FilterWork,
        mut correction: Option<Print>) -> Result<ReductionEnd> {
        let mut track = self.track.clone();
        track.others_level_lots = Some(self.closing_depth());
        track.depth_ms = Some(self.window.to_ms);
        let correcting = correction.is_some();
        if let Some(print) = correction {
            track.printed_lots = track.printed_lots.saturating_add(print.1);
        }
        if let Some(print) = correction.filter(|p| p.0 <= self.window.to_ms) {
            // The fall was not pure. Discard its partial integral, keep
            // every earlier cut until the affected suffix has been rebuilt.
            if work.admit(self.cuts.len().saturating_add(1)).is_none() { return Ok(ReductionEnd::Lost); }
            track.append_window(self.window.clone(),None);
            if !track.replay_print(print,work)? { return Ok(ReductionEnd::Lost); }
            correction = None;
        } else {
            if self.cursor != self.window.before.atoms.len() { return Ok(ReductionEnd::Lost); }
            let Some(atoms) = self.mass.atoms() else { return Ok(ReductionEnd::Lost) };
            track.settled = QueueBelief { atoms, beyond: Default::default() };
            track.settled.atoms.normalize();
            let (expected_lots,slope_lots) = self.moments;
            track.ahead_removals = self.window.removals_before.plus(AheadRemovals {
                expected_lots, slope_lots, slope_log_odds_lots: slope_lots*self.window.frozen_odds.ok_or("missing deferred odds")?.ln(),
            });
            track.append_window(self.window.clone(), span);
        }
        for (i,&(to_ms, depth, odds)) in self.cuts.iter().enumerate() {
            let Some((from_ms, level)) = track.depth_ms.zip(track.others_level_lots)
                else { return Ok(ReductionEnd::Lost) };
            if to_ms <= from_ms || depth < 0 { return Ok(ReductionEnd::Lost); }
            let mut window = QueueWindow {
                frozen_odds: Some(odds), before: track.settled.clone(),
                removals_before: track.ahead_removals, level_before_lots: level,
                fall_lots: (level - depth).max(0), from_ms, to_ms, prints: Vec::new(),
            };
            if let Some(print) = correction.filter(|p| p.0 <= to_ms) {
                if print.0 <= from_ms || (print.0 == to_ms && !window.covers(print.1)) {
                    return Ok(ReductionEnd::Lost);
                }
                window.prints.push(print);
                correction = None;
            }
            if depth < level || !window.prints.is_empty() {
                let refusals = work.refusals;
                if let Some((law, added)) = window.settle(odds, work)? {
                    track.settled = law;
                    track.settled.cap(depth);
                    track.ahead_removals = track.ahead_removals.plus(added);
                } else {
                    if correcting || work.refusals == refusals { return Ok(ReductionEnd::Lost); }
                    let Some(mut next) = Self::start(&track, window, work)
                        else { return Ok(ReductionEnd::Lost) };
                    // Never recurse or retain a second accumulator. Each
                    // transfer has consumed at least one complete cut.
                    let tail = &self.cuts[i+1..];
                    if !work.has_room(next.mass.width.saturating_add(1).saturating_mul(tail.len()))
                        || next.cuts.try_reserve_exact(tail.len()).is_err()
                    { return Ok(ReductionEnd::Lost); }
                    next.cuts.extend_from_slice(tail);
                    *self = next;
                    return Ok(ReductionEnd::Pending);
                }
            }
            track.append_window(window, span);
            track.others_level_lots = Some(depth);
            track.depth_ms = Some(to_ms);
        }
        Ok(if correction.is_none() && track.history_has_room(work) { ReductionEnd::Settled(Box::new(track)) }
            else { ReductionEnd::Lost })
    }
}

impl QueueWindow {
    fn covers(&self, additional: i64) -> bool {
        self.prints.iter().try_fold(additional, |lots, p| lots.checked_add(p.1))
            .is_some_and(|lots| lots <= self.fall_lots)
    }

    fn settle(&self, odds: f64, work: &mut FilterWork) -> Result<Option<(QueueBelief, AheadRemovals)>> {
        if self.prints.is_empty() && self.fall_lots == 0 {
            // Identity transition. The historical record still consumes
            // space checked by advance_window; no atoms are expanded.
            return Ok(Some((self.before.clone(), AheadRemovals::default())));
        }
        // At the front no cancellation can remove an ahead lot. In a
        // settled window any positive external service has passed us.
        // Keep the prior hidden-service law on the zero-service branch.
        if self.before.atoms.as_slice() == [(0, 1.0)] {
            if self.prints.is_empty() {
                return Ok(Some((self.before.clone(), AheadRemovals::default())));
            }
            let support = self.before.joint_len().saturating_add(1);
            if work.admit_cost(support,support.saturating_add(self.prints.len())).is_none() {
                return Ok(None);
            }
            let mut log_zero = 0.;
            for &(_, lots, p) in &self.prints {
                if lots < 0 || !(0.0..=1.0).contains(&p) { return Ok(None); }
                if lots > 0 { log_zero += lots as f64 * (-p).ln_1p(); }
            }
            let zero = log_zero.exp();
            let passed = -log_zero.exp_m1();
            let prior = self.before.joint_atoms().map(|(_,u,w)| (0,u,w*zero));
            let law = QueueBelief::from_joint(prior.chain([(0,REACHED_PAST,passed)]))?;
            return Ok(Some((law,AheadRemovals::default())));
        }
        // All L external lots are ahead. Conditional on total service S,
        // C=(F-S)+ cancellations must also be ahead. If C>0, every
        // prefix consumes at most F<=L. Otherwise service alone moves
        // the front. Neither ordering nor the cancellation tilt matters.
        if self.before.beyond.is_empty()
            && self.before.atoms.as_slice() == [(self.level_before_lots, 1.0)]
            && (0..=self.level_before_lots).contains(&self.fall_lots)
            && self.prints.iter().all(|&(_, n, p)| n >= 0 && (0.0..=1.0).contains(&p))
        {
            if work.admit_cost(1, self.prints.len()).is_none() { return Ok(None); }
            let level = self.level_before_lots;
            let fall = self.fall_lots;
            if self.covers(0) {
                let expected_lots = self.prints.iter().fold(fall as f64,
                    |left, &(_, n, p)| left - n as f64 * p).max(0.);
                return Ok(Some((QueueBelief::point(level - fall),
                    AheadRemovals { expected_lots, ..Default::default() })));
            }
            let Some(service) = QueueEntry::rank_sum(0,
                self.prints.iter().map(|&(_,n,p)| (1,n,p)), work)
                else { return Ok(None) };
            if work.admit(service.atoms.len().saturating_mul(2)).is_none() { return Ok(None); }
            let mut expected_lots = 0.;
            let law = QueueBelief::from_joint(service.atoms.iter().map(|&(served, mass)| {
                expected_lots += (fall - served).max(0) as f64 * mass;
                ((level - fall.max(served)).max(0),
                    if served > level { REACHED_PAST } else { 0 }, mass)
            }))?;
            return Ok(Some((law, AheadRemovals { expected_lots, ..Default::default() })));
        }
        // With deterministic allocation and no unexplained fall, each
        // settled print is a FIFO translation. Only the sum matters.
        // Passing the front in settled external service means the entire
        // order was reached. Pending public prints retain their exact U.
        if !self.prints.is_empty()
            && let Some(served) = self.prints.iter().try_fold(0_i64, |n,&(_,v,p)| {
                if v < 0 { return None; }
                if p == 1. { n.checked_add(v) } else if p == 0. { Some(n) } else { None }
            })
            && served >= self.fall_lots
        {
            let size = self.before.joint_len();
            if work.admit_cost(size,size.saturating_add(self.prints.len())).is_none() {
                return Ok(None);
            }
            let mut after = self.before.clone();
            if served > 0 {
                let reached = after.atoms.partition_point(|&(a,_)| a <= served);
                if reached > 0 {
                    let past = after.atoms[..reached].iter().filter(|(a,_)| *a < served)
                        .map(|(_,p)| p).sum::<f64>();
                    let exact = after.atoms[reached-1];
                    let front = if exact.0 == served { exact.1 } else { 0. };
                    after.beyond.clear();
                    if past > 0. {
                        if front > 0. { after.beyond.push((0,front)); }
                        after.beyond.push((REACHED_PAST,past));
                        after.normalize_beyond();
                    }
                    after.atoms.drain(..reached-1);
                    after.atoms[0] = (served,front+past);
                }
                for (a,_) in after.atoms.iter_mut() { *a -= served; }
                after.atoms.normalize();
            }
            return Ok(Some((after,AheadRemovals::default())));
        }
        // If even guaranteed service covers the fall, no removal is
        // interleaved. Only total service matters. This law is for settled
        // external prints, not pending prints with an unknown own fill.
        if !self.prints.is_empty() && self.prints.iter().try_fold(0_i64, |sum,&(_,n,p)| {
            if n < 0 || !(0.0..=1.0).contains(&p) { return None; }
            if p == 1. { sum.checked_add(n) } else { Some(sum) }
        }).is_some_and(|minimum| minimum >= self.fall_lots) {
            if work.admit(self.prints.len()).is_none() { return Ok(None); }
            let Some(service) = QueueEntry::rank_sum(0,
                self.prints.iter().map(|&(_,n,p)| (1,n,p)),work)
                else { return Ok(None) };
            return self.before.settled_service(&service,work)
                .map(|result| result.map(|law| (law,AheadRemovals::default())));
        }
        // Without prints there is exactly one removal interval. Avoid
        // building suffixes, conditional states and two identical mixtures.
        if self.prints.is_empty() && self.level_before_lots > 0 {
            if work.admit(self.before.joint_len()).is_none()
                || !self.before.admit_removals(self.fall_lots,self.level_before_lots,work)
            { return Ok(None); }
            let mut belief = self.before.clone();
            let (expected_lots,slope_lots) = belief.remove(self.fall_lots,self.level_before_lots,odds)?;
            return Ok(Some((belief,AheadRemovals {
                expected_lots,slope_lots,slope_log_odds_lots: slope_lots * odds.ln(),
            })));
        }
        let mut prints = std::borrow::Cow::Borrowed(self.prints.as_slice());
        if !prints.is_sorted_by_key(|p| (p.0, p.1)) {
            prints.to_mut().sort_by_key(|p| (p.0, p.1));
        }
        let Some(service) = PrintService::new(&prints, work) else { return Ok(None) };
        // Split the mixture BEFORE expanding conditional paths. Totals
        // S>=F have no cancellations, even when other totals do. Only
        // S<F requires the interleaved service and removal recursion.
        let fall = self.fall_lots;
        let mut low = 0.;
        let mut high = 0.;
        let mut high_count = 0usize;
        for (served, mass) in service.total() {
            if served < fall { low += mass; }
            else { high += mass; high_count += 1; }
        }
        let total = low + high;
        if !(total.is_finite() && total > 0.) { return Ok(None); }
        let mut direct = None;
        if high > 0. {
            if work.admit(high_count).is_none() { return Ok(None); }
            let draws = QueueBelief {
                atoms: service.total().filter(|&(s,_)| s >= fall)
                    .map(|(s,p)| (s,p/high)).collect::<Vec<_>>().into(),
                beyond: Default::default(),
            };
            direct = self.before.settled_service(&draws, work)?;
            if direct.is_none() { return Ok(None); }
        }
        if low == 0. { return Ok(direct.map(|law| (law,AheadRemovals::default()))); }
        let Some((removed, exposure)) = service.settle(&self.before, self.level_before_lots, fall,
            (self.from_ms, self.to_ms), odds,
            service.total().take_while(|&(s,_)| s < fall).map(|(s,p)| (s,p/low)), work)?
            else { return Ok(None) };
        let Some(direct) = direct else { return Ok(Some((removed, exposure))); };
        let support = removed.joint_len().saturating_add(direct.joint_len());
        if work.admit(support.saturating_mul(2)).is_none() { return Ok(None); }
        let joint = removed.joint_atoms().map(|(a,u,p)| (a,u,p*(low/total)))
            .chain(direct.joint_atoms().map(|(a,u,p)| (a,u,p*(high/total))));
        Ok(Some((QueueBelief::from_joint(joint)?, exposure.scaled(low/total))))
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
            // Every starting total has the very same pre-window belief.
            // Duplicate totals only change its weight.
            let key = (removed, total, level_before_lots);
            if let Some((held,_)) = states.get_mut(&key) {
                *held += mass;
            } else {
                if work.admit(before.joint_len()).is_none() { return Ok(None); }
                states.insert(key,(mass,before.clone()));
            }
        }
        let mut exposure = AheadRemovals::default();
        let mut previous = from_ms;
        let mut draws = Vec::new();
        for (index, print) in prints.iter().enumerate() {
            let ms = print.0.clamp(previous, to_ms);
            let fraction = if ms == to_ms { 1.0 } else {
                (ms - previous) as f64 / (to_ms - previous) as f64
            };
            // (state, queue ahead, mass) of every successor atom.
            let mut next: Vec<((i64, i64, i64), i64, i64, f64)> = Vec::new();
            for ((remaining, service_left, population), (mass, belief)) in states {
                draws.clear();
                if self.conditional(index, service_left, &mut draws, work).is_none() { return Ok(None); }
                let Some(counts) = binomial(remaining, fraction, work) else { return Ok(None) };
                for (count, probability) in counts {
                    let branch = mass * probability;
                    if branch == 0.0 { continue; }
                    // The support of a hypergeometric draw has width
                    // 1+min(ahead, behind, count, population-count).
                    // Sparse atoms pay no memory for gaps in their prices.
                    if work.admit(belief.joint_len()).is_none() { return Ok(None); }
                    if !belief.admit_removals(count,population,work) { return Ok(None); }
                    let mut after = belief.clone();
                    exposure = exposure.plus(remove(&mut after, count, population)?.scaled(branch));
                    // The joint (A, U) support: a service of others past
                    // the lots ahead reached lots behind the order, so the
                    // order was wholly served (U saturates at REACHED_PAST).
                    let support = after.joint_len();
                    // Admit the memory of these successors before forming them.
                    let Some(additional) = support.checked_mul(draws.len()) else { return Ok(None) };
                    if work.admit(additional).is_none() || next.try_reserve(additional).is_err() {
                        return Ok(None);
                    }
                    for &(served, weight) in &draws {
                        let key = (remaining - count, service_left - served, population - count - served);
                        next.extend(after.joint_atoms().filter_map(|(ahead, u, w)| {
                            let mass = branch * weight * w;
                            if mass == 0. { return None; }
                            let u = if served > ahead { REACHED_PAST } else { u };
                            Some((key, (ahead - served).max(0), u, mass))
                        }));
                    }
                }
            }
            if next.is_empty() { return Ok(None); }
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
        // No print remains. The final removal count is known in each
        // state. Settle in place without a binomial draw, a zero-service
        // successor, sorting or a second normalization by population.
        let mut support = 0usize;
        for (&(remaining, service_left, population), (mass, belief)) in &mut states {
            if service_left != 0 || !mass.is_finite() || *mass <= 0. {
                return Err("queue window lost its conditional mass".into());
            }
            if remaining > 0 && population > 0 {
                if work.admit(belief.joint_len()).is_none()
                    || !belief.admit_removals(remaining,population,work) { return Ok(None); }
                exposure = exposure.plus(remove(belief,remaining,population)?.scaled(*mass));
            }
            support = support.saturating_add(belief.joint_len());
        }
        if states.len() == 1 {
            let (_,belief) = states.into_values().next().unwrap();
            return Ok(Some((belief,exposure)));
        }
        if work.admit(support).is_none() { return Ok(None); }
        let joint = states.values().flat_map(|(mass,belief)|
            belief.joint_atoms().map(move |(ahead,u,w)| (ahead,u,mass*w)));
        Ok(Some((QueueBelief::from_joint(joint)?, exposure)))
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

// A posterior is shared by the visible cut, the settled cut and every
// open depth window until a transition actually changes that marginal.
// Transparent serialization keeps each historical cut self-contained.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(transparent)]
struct QueueMass(Arc<Vec<(i64, f64)>>);

impl QueueMass {
    fn valid_distribution(&self) -> bool {
        let mut previous = -1;
        let mut total = 0.0;
        for &(lots, mass) in self.iter() {
            if lots <= previous || !mass.is_finite() || mass <= 0.0 {
                return false;
            }
            previous = lots;
            total += mass;
        }
        !self.is_empty() && (total - 1.0).abs() <= self.len() as f64 * f64::EPSILON
    }

    fn normalize(&mut self) {
        if self.is_empty() { return; }
        let mut total = 0.0;
        self.retain(|&(_, mass)| {
            if mass > 0.0 {
                total += mass;
                true
            } else {
                false
            }
        });
        for atom in self.iter_mut() {
            atom.1 /= total;
        }
    }
}

impl std::ops::Deref for QueueMass {
    type Target = Vec<(i64, f64)>;
    fn deref(&self) -> &Self::Target { &self.0 }
}

impl std::ops::DerefMut for QueueMass {
    fn deref_mut(&mut self) -> &mut Self::Target { Arc::make_mut(&mut self.0) }
}

impl From<Vec<(i64, f64)>> for QueueMass {
    fn from(values: Vec<(i64, f64)>) -> Self { Self(Arc::new(values)) }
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
    atoms: QueueMass,
    /// The joint coordinate of own fills matched but not yet reported
    /// (final design "信念与可估覆盖"). Under FIFO an order with external
    /// lots ahead (A > 0) cannot have been reached, so its unreported fill
    /// is 0; only at A = 0 can service have run past the front. This is
    /// the conditional law, given A = 0, of the lots served past the front
    /// since the last private report, U = Σ max(S − A, 0): (lots,
    /// probability), lots strictly increasing, summing to 1. Empty: the
    /// point U = 0 (no service past the front). The own fill is min(Q, U),
    /// Q the order's remaining lots. An unreported fill blocks ordinary valuation.
    beyond: QueueMass,
}

/// U at which the order is wholly filled whatever its size: a window's
/// service of others behind the order (`QueueWindow::settle`) consumed it.
pub const REACHED_PAST: i64 = i64::MAX / 4;

impl QueueBelief {
    pub fn point(lots: i64) -> Self {
        Self { atoms: vec![(lots.max(0), 1.0)].into(), beyond: Default::default() }
    }

    pub(super) fn joint_len(&self) -> usize {
        self.atoms.len().saturating_add(self.beyond.len().saturating_sub(1))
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
        let mut belief = Self { atoms: atoms.into_iter().collect::<Vec<_>>().into(), beyond: past.into_iter().collect::<Vec<_>>().into() };
        belief.atoms.normalize();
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
            for atom in self.beyond.iter_mut() {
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
        self.beyond.normalize();
        // Empty encodes the conditional point mass at zero service.
        if self.beyond.len() == 1 && self.beyond[0].0 == 0 {
            self.beyond.clear();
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
        for atom in self.beyond.iter_mut() { atom.0 -= reported; }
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
        if !self.atoms.valid_distribution() {
            return Err("invalid queue belief".into());
        }
        if !self.beyond.is_empty() && (self.zero_mass() <= 0.0 || !self.beyond.valid_distribution()) {
            return Err("invalid unreported fill belief".into());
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
        self.atoms.normalize();
    }

    /// Exact FIFO displacement and service beyond the front.
    pub(crate) fn displace(ahead: i64, served: i64) -> (i64, i64) {
        ((ahead - served).max(0), (served - ahead).max(0))
    }

    // For rank a, all S>a have the same settled successor (0,REACHED_PAST).
    // Sum those probabilities from the right to preserve small tails.
    // At S=a the previous unreported lots survive, including at a=S=0.
    fn settled_service(&self, service: &Self, work: &mut FilterWork) -> Result<Option<Self>> {
        let draws = service.atoms.as_slice();
        let mut suffix = Vec::new();
        if work.admit(draws.len()).is_none() || suffix.try_reserve_exact(draws.len()).is_err() {
            return Ok(None);
        }
        let mut sum = 0.;
        for &(_,p) in draws.iter().rev() {
            sum += p;
            suffix.push(sum);
        }
        let mut count = 0;
        let mut visits = 0usize;
        for &(a,_) in self.atoms.iter() {
            while count < draws.len() && draws[count].0 <= a { count += 1; }
            visits = visits.saturating_add(count.saturating_add(1));
        }
        let visits = visits.saturating_add(self.beyond.len());
        // A shift can create only positive differences of the two supports,
        // plus the previous hidden-service law and the reached sentinel.
        let largest = self.atoms.last().ok_or("empty FIFO law")?.0;
        let least = draws.first().ok_or("empty service law")?.0;
        let support = usize::try_from(largest.saturating_sub(least).max(0))
            .unwrap_or(usize::MAX).saturating_add(self.beyond.len()).saturating_add(2);
        if work.admit_cost(support.min(visits).saturating_mul(2), visits).is_none() { return Ok(None); }
        let mut mass = BTreeMap::<i64,f64>::new();
        let (mut passed,mut equal,mut retained) = (0.,0.,0.);
        for &(a,w) in self.atoms.iter() {
            let end = draws.partition_point(|&(s,_)| s <= a);
            if end < draws.len() { passed += w * suffix[draws.len()-end-1]; }
            for &(s,p) in &draws[..end] {
                let m = w*p;
                if s < a { *mass.entry(a-s).or_default() += m; }
                else if a == 0 && !self.beyond.is_empty() { retained += m; }
                else { equal += m; }
            }
        }
        let zero = equal + retained + passed;
        let mut past = Vec::new();
        if retained > 0. {
            past.extend(self.beyond.iter().map(|&(u,p)| (u,retained*p)));
        }
        if equal > 0. {
            if let Some(v) = past.first_mut().filter(|v| v.0 == 0) { v.1 += equal; }
            else { past.insert(0,(0,equal)); }
        }
        if passed > 0. {
            if let Some(v) = past.last_mut().filter(|v| v.0 == REACHED_PAST) { v.1 += passed; }
            else { past.push((REACHED_PAST,passed)); }
        }
        if zero > 0. { mass.insert(0,zero); }
        let mut out = Self { atoms: mass.into_iter().collect::<Vec<_>>().into(), beyond: past.into() };
        out.atoms.normalize();
        out.normalize_beyond();
        out.validate()?;
        Ok(Some(out))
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
        if !(0.0..=1.0).contains(&allocation) { return None; }
        if allocation == 0.0 { return Some(()); }
        if allocation == 1.0 {
            // FIFO shift. The positive-ahead prefix reaches the front in
            // reverse order of past service. Existing service then follows
            // in ascending order. No tree or product support is needed.
            work.admit(self.joint_len())?;
            let reached = self.atoms.partition_point(|a| a.0 <= lots);
            if reached == 0 {
                for a in self.atoms.iter_mut() { a.0 -= lots; }
                return Some(());
            }
            let front = self.zero_mass();
            let skip = usize::from(front > 0.);
            let mut past: Vec<(i64,f64)> = Vec::new();
            past.try_reserve_exact(reached.checked_add(self.beyond.len().saturating_sub(1))?).ok()?;
            let mut add = |u: i64, weight: f64| {
                let u = u.min(REACHED_PAST);
                if let Some(last) = past.last_mut() && last.0 == u {
                    last.1 += weight;
                } else {
                    past.push((u,weight));
                }
            };
            for &(ahead,weight) in self.atoms[skip..reached].iter().rev() {
                add(lots - ahead,weight);
            }
            if front > 0. {
                if self.beyond.is_empty() { add(lots,front); }
                for &(u,weight) in self.beyond.iter() {
                    let mass = front * weight;
                    if mass <= 0. { return None; }
                    add(u.saturating_add(lots),mass);
                }
            }
            let cumulative = self.atoms[..reached].iter().map(|a| a.1).sum();
            self.atoms.drain(..reached-1);
            self.atoms[0] = (0,cumulative);
            for a in &mut self.atoms[1..] { a.0 -= lots; }
            self.beyond = past.into();
            self.atoms.normalize();
            self.normalize_beyond();
            return Some(());
        }
        let law = binomial(lots, allocation, work)?;
        // The joint (A, U) support: U only at A = 0. A print of S lots
        // reaching the queue moves (a, u) to (a − S, u) while S ≤ a, else
        // to (0, u + S − a): the service past the front is the own order's
        // (unreported until its private report).
        let branches = self.joint_len().checked_mul(law.len())?;
        // FIFO successors lie on two axes, never at A>0 and U>0.
        let max_a = self.atoms.last()?.0.saturating_sub(law.first()?.0).max(0);
        let max_u = self.beyond.last().map_or(0, |x| x.0)
            .saturating_add(law.last()?.0).min(REACHED_PAST);
        let support = usize::try_from(max_a.saturating_add(max_u).saturating_add(1))
            .unwrap_or(usize::MAX).min(branches);
        work.admit_cost(support, branches)?;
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
            let first = self.atoms.partition_point(|atom| atom.0 < level);
            let tail = self.atoms[first..].iter().map(|a| a.1).sum();
            self.atoms.truncate(first);
            self.atoms.push((level,tail));
            self.atoms.normalize();
            self.rebalance_beyond(zero_before);
        }
    }

    fn admit_removals(&self, count: i64, population: i64, work: &mut FilterWork) -> bool {
        if count <= 0 || population <= 0 { return true; }
        let n = count.min(population);
        // Each conditional row is reduced immediately into the same
        // accumulator. Only the longest row and the union of output
        // ranks coexist. Charge CPU for every term, including overlaps.
        let mut visits = 0usize;
        let mut longest = 0usize;
        for &(rank, _) in self.atoms.iter() {
            let a = rank.min(population);
            let span = a.min(population-a).min(n).min(population-n);
            let width = usize::try_from(span).unwrap_or(usize::MAX).saturating_add(1);
            longest = longest.max(width);
            visits = visits.saturating_add(width);
        }
        let (lo, hi) = self.survivor_bounds(n, population);
        let union = usize::try_from(hi - lo).unwrap_or(usize::MAX).saturating_add(1);
        work.admit_cost(longest.saturating_add(union.min(visits)), visits).is_some()
    }

    fn survivor_bounds(&self, removed: i64, population: i64) -> (i64, i64) {
        let lo = self.atoms.first().map_or(0, |atom| (atom.0.min(population) - removed).max(0));
        let hi = self.atoms.last().map_or(0, |atom| atom.0.min(population - removed));
        (lo, hi)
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
        let (lowest, highest) = self.survivor_bounds(removed, population);
        // A pair of distant queue atoms need not allocate the gap between
        // them. Use a dense accumulator only when its storage fits within
        // the size of the input (lots, mass) pairs.
        let width = usize::try_from(highest - lowest).ok().and_then(|v| v.checked_add(1));
        let dense = width.filter(|&w| w <= self.atoms.len().saturating_mul(2));
        let mut mass = vec![0.0_f64; dense.unwrap_or(0)];
        let mut sparse = BTreeMap::<i64, f64>::new();
        let mut accumulate = |lots: i64, weight: f64| {
            if weight == 0.0 { return; }
            if dense.is_some() { mass[(lots - lowest) as usize] += weight; }
            else { *sparse.entry(lots).or_default() += weight; }
        };
        let mut moments = (0.,0.);
        Self::remove_rows(&self.atoms,removed,population,odds,&mut moments,&mut accumulate,|| true)?;
        let zero_before = self.zero_mass();
        // The prior can still be referenced by a late-print window.
        // Replace it without copying atoms that are about to be discarded.
        self.atoms = QueueMass::default();
        if dense.is_some() {
            self.atoms.extend(mass.into_iter().enumerate().filter(|entry| entry.1 > 0.0)
                .map(|(offset, mass)| (lowest + offset as i64, mass)));
        } else {
            self.atoms.extend(sparse);
        }
        self.atoms.normalize();
        self.rebalance_beyond(zero_before);
        Ok(moments)
    }

    fn remove_rows(rows: &[(i64,f64)], removed: i64, population: i64, odds: f64,
        moments: &mut (f64,f64), mut accumulate: impl FnMut(i64,f64),
        mut visit: impl FnMut() -> bool) -> Result<usize> {
        let mut weights = Vec::<f64>::new();

        for (index, &(lots, weight)) in rows.iter().enumerate() {
            if !visit() { return Ok(index); }
            let ahead = lots.min(population);
            let behind = population - ahead;
            if removed == 1 {
                if !visit() { return Ok(index); }
                let (p, q) = Self::removal_probability(ahead, behind, odds)?;
                moments.0 += weight * p;
                moments.1 += weight * p * q;
                if p > 0. { accumulate(ahead - 1, weight * p); }
                if q > 0. { accumulate(ahead, weight * q); }
                continue;
            }
            let least = (removed - behind).max(0);
            let most = ahead.min(removed);
            // w(k + 1) / w(k), decreasing in k.
            let shape = |k: i64| ((ahead - k) as f64 * (removed - k) as f64)
                / ((k + 1) as f64 * (behind - removed + k + 1) as f64);
            // Compare before multiplying by extreme odds. For the lower
            // tail evaluate the inverse directly, without overflowing w(k+1)/w(k).
            let inverse_odds = 1.0 / odds;
            // The mode: the least k whose next weight is smaller.
            let (mut low, mut high) = (least, most);
            while low < high {
                let middle = low + (high - low) / 2;
                if shape(middle) < inverse_odds { high = middle; } else { low = middle + 1; }
            }
            let mode = low;
            weights.clear();
            // As in binomial(), keep subnormal tails off the rounding plateau.
            const SCALE: f64 = (1u128 << 64) as f64;
            // Store only the weights. Track E[K-mode] while generating
            // both tails. The final displacement pass also computes the
            // centered variance without subtracting two large moments.
            let mut total = SCALE;
            let mut centered = 0.;
            weights.push(SCALE);
            let mut value = SCALE;
            let mut k = mode;
            while k < most {
                if !visit() { return Ok(index); }
                value = if odds > 1.0 { value * (shape(k) * odds) } else { (value * shape(k)) * odds };
                k += 1;
                if value < f64::MIN_POSITIVE { break; }
                total += value;
                centered += (k-mode) as f64 * value;
                weights.push(value);
            }
            let split = weights.len();
            value = SCALE;
            k = mode;
            while k > least {
                if !visit() { return Ok(index); }
                value = if odds < 1.0 { value / (shape(k - 1) * odds) } else { (value / shape(k - 1)) / odds };
                k -= 1;
                if value < f64::MIN_POSITIVE { break; }
                total += value;
                centered += (k-mode) as f64 * value;
                weights.push(value);
            }
            let offset = centered / total;
            let mut spread = 0.;
            let steps = (0..split as i64).chain((1..=(weights.len()-split) as i64).map(|d| -d));
            for (step, &value) in steps.zip(&weights) {
                spread += (step as f64 - offset).powi(2) * value;
                accumulate(ahead - (mode + step), weight * value / total);
            }
            moments.0 += weight * (mode as f64 + offset);
            moments.1 += weight * (spread / total);
        }
        Ok(rows.len())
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
    // Keep the recurrence normal even when its normalized probability
    // is subnormal. Otherwise rounding can pin a decreasing tail at the
    // smallest positive float. MIN_POSITIVE / 2^64 = 2^-1086, below
    // half the smallest binary64 subnormal even before normalization.
    const SCALE: f64 = (1u128 << 64) as f64;
    let mut terms = vec![(mode, SCALE)];
    // Charge only representable terms, before growing the buffer. The
    // lower tail reversed followed by the upper tail is already sorted.
    let (mut value, mut k) = (SCALE, mode);
    while k > 0 {
        value /= ratio(k - 1);
        k -= 1;
        if value < f64::MIN_POSITIVE { break; }
        work.admit(1)?;
        terms.try_reserve(1).ok()?;
        terms.push((k, value));
    }
    terms.reverse();
    (value, k) = (SCALE, mode);
    while k < n {
        value *= ratio(k);
        k += 1;
        if value < f64::MIN_POSITIVE { break; }
        work.admit(1)?;
        terms.try_reserve(1).ok()?;
        terms.push((k, value));
    }
    let total: f64 = terms.iter().map(|term| term.1).sum();
    for term in &mut terms {
        term.1 /= total;
    }
    terms.retain(|&(_, mass)| mass > 0.);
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
    retained: u64,
    work: u64,
    charged: u64,
    /// Admissions refused in the event.
    refusals: u64,
    denied: Option<FilterRefusal>,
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
        Self { states, retained: 0, work, charged: 0, refusals: 0, denied: None, stop: None, next_stop_check: 0 }
    }

    /// Admit `additional` entries (formed, copied or touched). Every entry
    /// the event forms is counted as live until the event ends — an upper
    /// bound of its peak memory, whatever is dropped before — and as work.
    #[track_caller]
    fn admit(&mut self, additional: usize) -> Option<()> {
        self.admit_cost(additional, additional)
    }

    // Products streamed into a bounded accumulator cost one visit per
    // term and storage only for the accumulator. Probes have no measured
    // work ceiling yet, so retain the physical ceiling per inner loop.
    #[track_caller]
    fn admit_cost(&mut self, entries: usize, visits: usize) -> Option<()> {
        self.reserve_scratch(entries, visits.max(entries))
    }

    // Reserve peak simultaneous storage separately from actual CPU work.
    // Deferred rows and final output pay for visits when performed.
    #[track_caller]
    fn reserve_scratch(&mut self, entries: usize, visits: usize) -> Option<()> {
        let stopped = self.charged >= self.next_stop_check && self.stop.as_mut().is_some_and(|stop| {
            self.next_stop_check = self.charged.saturating_mul(2).max(1);
            stop()
        });
        let admitted = u64::try_from(visits).ok().filter(|_| !stopped).and_then(|additional| {
            let total = self.charged.checked_add(additional)?;
            let left = self.work.checked_sub(additional)?;
            let retained = self.retained.checked_add(u64::try_from(entries).ok()?)?;
            (retained <= self.states && (self.stop.is_none() || additional <= self.states))
                .then_some((total, left, retained))
        });
        let Some((total, left, retained)) = admitted else {
            self.denied = Some(FilterRefusal {
                line: std::panic::Location::caller().line(), visits, remaining: self.work,
                entries, free_states: self.states.saturating_sub(self.retained),
            });
            self.refusals = self.refusals.saturating_add(1);
            return None;
        };
        self.work = left;
        self.retained = retained;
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
    suffix: Vec<(i64, Arc<Vec<f64>>)>,
}

impl<'a> PrintService<'a> {
    /// None when the memory of the convolutions is not admitted.
    fn new(prints: &'a [Print], work: &mut FilterWork) -> Option<Self> {
        work.admit(prints.len().checked_mul(2)?.checked_add(1)?)?;
        let mut laws = Vec::new();
        laws.try_reserve_exact(prints.len()).ok()?;
        for print in prints {
            let law = binomial(print.1, print.2, work)?;
            laws.push(law);
        }
        let mut suffix = Vec::new();
        suffix.try_reserve_exact(laws.len().checked_add(1)?).ok()?;
        suffix.push((0_i64, Arc::new(vec![1.0])));
        for law in laws.iter().rev() {
            let (origin, last) = suffix.last()?;
            let first = law.first()?.0;
            let start = origin.checked_add(first)?;
            if law.len() == 1 {
                let shared = Arc::clone(last);
                suffix.push((start,shared));
                continue;
            }
            let span = usize::try_from(law.last()?.0.checked_sub(first)?).ok()?;
            let width = last.len().checked_add(span)?;
            start.checked_add(i64::try_from(width - 1).ok()?)?;
            // The convolution forms |last|·|law| terms into `width` cells, all
            // kept to the end of the expansion.
            work.admit_cost(width, last.len().checked_mul(law.len())?)?;
            let mut next = Vec::new();
            next.try_reserve_exact(width).ok()?;
            next.resize(width, 0.0);
            for &(served, probability) in law {
                let served = usize::try_from(served - first).ok()?;
                for (rest, mass) in last.iter().enumerate() {
                    next[served + rest] += probability * mass;
                }
            }
            suffix.push((start, Arc::new(next)));
        }
        suffix.reverse();
        Some(Self { prints, laws, suffix })
    }

    /// The law of Σ S_i over its support.
    fn total(&self) -> impl Iterator<Item = (i64, f64)> + '_ {
        let (start, values) = &self.suffix[0];
        values.iter().enumerate().filter(|entry| *entry.1 > 0.0)
            .map(move |(offset, mass)| (*start + offset as i64, *mass))
    }

    /// P(S_i = s | Σ_{j≥i} S_j = remaining).
    fn conditional(&self, index: usize, remaining: i64, draws: &mut Vec<(i64, f64)>, work: &mut FilterWork) -> Option<()> {
        let at = |(start, values): &(i64, Arc<Vec<f64>>), r: i64| {
            r.checked_sub(*start).and_then(|offset| usize::try_from(offset).ok())
                .and_then(|offset| values.get(offset).copied()).unwrap_or(0.0)
        };
        let here = at(&self.suffix[index], remaining);
        if !(here > 0.0) { return None; }
        // Intersect the sorted law with the translated suffix support
        // before evaluating conditional weights or allocating draws.
        let (start, values) = &self.suffix[index+1];
        let hi = remaining.checked_sub(*start)?;
        let lo = hi.saturating_sub(i64::try_from(values.len()-1).ok()?);
        let law = &self.laws[index];
        let first = law.partition_point(|&(k,_)| k < lo);
        let end = law.partition_point(|&(k,_)| k <= hi);
        let support = &law[first..end];
        work.admit(support.len())?;
        draws.try_reserve_exact(support.len()).ok()?;
        for &(served,probability) in support {
            let mass = probability * at(&self.suffix[index+1],remaining-served);
            if mass > 0. { draws.push((served,mass/here)); }
        }
        (!draws.is_empty()).then_some(())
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
    if book.invalid.is_some() || lot <= 0 || lot != book.units.lot || !matches!(side, -1 | 1) {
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
    (level >= 0 && level % lot == 0).then_some(level / lot)
}

#[cfg(test)]
#[test]
fn equal_time_and_delayed_prints_never_borrow_the_closing_book() {
    let mut belief = ExecutionBelief::default();
    belief.depth_ms = Some(30);
    for ms in [10, 20, 30] {
        belief.best_by_depth.push_back((ms, [Some(ms as i64), Some(ms as i64 + 1)]));
    }
    belief.print_ms = Some(10);
    assert_eq!(belief.resting_best_before_print(1, Some(31)), None);
    belief.print_ms = Some(20);
    assert_eq!(belief.resting_best_before_print(1, Some(31)), Some(11));
    assert_eq!(belief.resting_best_before_print(-1, Some(30)), Some(10));
    belief.print_ms = Some(30);
    assert_eq!(belief.resting_best_before_print(1, Some(31)), Some(21));
    belief.print_ms = Some(31);
    assert_eq!(belief.resting_best_before_print(1, Some(31)), Some(31));
}

#[test]
fn resting_entry_waits_for_both_feeds_but_not_after_loss() {
    let mut work = FilterWork::of(Some(super::model::QueueFilterBudget { states: 1024, work: 4096 }));
    let mut order = OrderBelief {
        order_id: 1, generation: 1, side: 1, price_ticks: 100, remaining_lots: 1,
        queue_ahead_lots: None, same_level_ahead_lots: None, conditioned_effect_ms: Some(15),
        queue_ahead: None, queue_track: None, deferred: None, amend_entry: None, queue_entering: true,
        queue_entry: QueueEntry::begin(Some(10), Some((1, 9)), false, Some(2), 0, 1.0, &work),
        filter_loss: FilterLoss::default(), filter_refusals: RuntimeCount(0), filter_evaluations: RuntimeCount(0),
        filled_lots: 0, resting: true, command_pending: false, reduce_only: false,
    };
    assert!(order.awaiting_rank());
    assert!(matches!(order.queue_entry.as_ref().unwrap().rest(15, 1, Some((1, 9)), &mut work).unwrap(), QueueRest::Waiting));
    QueueEntry::follow(&mut order.queue_entry, Some(20), false, Some(3), 0, 1.0, &work);
    let entry = order.queue_entry.as_ref().unwrap();
    assert!(matches!(entry.rest(15, 1, Some((1, 20)), &mut work).unwrap(), QueueRest::Waiting));
    assert!(matches!(entry.rest(15, 1, Some((1, 21)), &mut work).unwrap(), QueueRest::Placed(_)));
    QueueEntry::follow(&mut order.queue_entry, Some(21), true, None, 0, 1.0, &work);
    assert!(!order.awaiting_rank());
}

#[test]
fn entry_needs_an_observable_pre_effect_window() {
    let mut execution = ExecutionBelief::default();
    let budget = Some(super::model::QueueFilterBudget { states: 3, work: 10 });
    execution.depth_ms = Some(10);
    execution.continuous_prints = Some((1, 10));
    assert!(execution.can_start_entry(budget, Some(10)));
    assert!(!execution.can_start_entry(None, Some(10)));
    execution.continuous_prints = Some((1, 11));
    assert!(execution.can_start_entry(budget, Some(10)));
    assert!(!execution.can_start_entry(budget, Some(11)));
    assert_eq!(execution.entry_span(Some(10)), Some((1,10)));
    execution.continuous_prints = Some((1, 9));
    execution.depth_rebased = true;
    assert!(!execution.can_start_entry(budget, Some(9)));
}

#[test]
fn tied_depth_needs_strict_brackets_and_preserves_rank_mass() {
    let mut work = FilterWork::of(Some(super::model::QueueFilterBudget { states: 128, work: 256 }));
    let mut entry = QueueEntry::begin(Some(10), Some((1,9)), false, Some(8), 0, 1., &work);
    QueueEntry::follow(&mut entry, Some(15), false, Some(7), 0, 1., &work);
    let rest = |e: &Option<QueueEntry>, w: &mut FilterWork| e.as_ref().unwrap().rest(15,1,Some((1,21)),w).unwrap();
    assert!(matches!(rest(&entry,&mut work), QueueRest::Waiting));
    QueueEntry::follow(&mut entry, Some(20), false, Some(5), 0, 1., &work);
    let QueueRest::Placed(track) = rest(&entry,&mut work) else { panic!() };
    assert_eq!(track.ahead_at_rest_lots, 6.);
    assert_eq!(track.settled.mean(), 4.);
    assert_eq!(track.ahead_removals.expected_lots, 2.);
    entry.as_mut().unwrap().prints.push_back((15,1,1.));
    assert!(matches!(rest(&entry,&mut work), QueueRest::Unknown));
}

#[test]
fn queue_support_validation_distinguishes_empty_conditional_service() {
    let mut belief = QueueBelief::point(0);
    belief.validate().unwrap();
    for invalid in [
        vec![(-1, 1.0)],
        vec![(1, 0.5), (1, 0.5)],
        vec![(1, f64::NAN)],
        vec![(1, 0.75)],
        vec![(0, 0.0), (1, 1.0)],
    ] {
        belief.beyond = invalid.clone().into();
        assert!(belief.validate().is_err());
        let bad = QueueBelief { atoms: invalid.into(), beyond: Default::default() };
        assert!(bad.validate().is_err());
    }
    belief.beyond.clear();
    belief.atoms.clear();
    assert!(belief.validate().is_err());
}
