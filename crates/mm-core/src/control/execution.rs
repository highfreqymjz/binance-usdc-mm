//! `ExecutionBelief::condition` (final design §6, K2): the low-dimensional
//! conditional execution state of each own passive order — its actual
//! remaining quantity and generation, the belief over the external ordinary
//! quantity A ahead of it in the same-price FIFO, and whether a command is
//! unresolved. Queue position is never an exchange fact. The belief is a
//! discrete distribution conditioned on the committed messages:
//!
//! - a generation first seen resting joins the back of its level: A is the
//!   others' displayed quantity at its price at that cut;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ahead: Option<QueueBelief>,
    /// What the belief was conditioned on, kept for the next message and
    /// for the generation's matured label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_track: Option<QueueTrack>,
    pub filled_lots: i64,
    /// The order is confirmed resting at the venue (a placement that is
    /// still pending or unknown is reachable exposure, not a resting quote).
    pub resting: bool,
    /// First local confirmation of this resting generation.
    #[serde(deserialize_with = "Option::deserialize")]
    pub confirmed_resting_since_ns: Option<u64>,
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
    pub updated_ns: u64,
    /// Exchange transaction time (ms) of the latest committed depth update;
    /// None when it carried none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth_ms: Option<u64>,
    /// The latest depth frame was a snapshot: level changes across it are
    /// not falls of one continuous book.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub depth_rebased: bool,
    /// Exchange transaction time (ms) of the latest aggregate trade frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
        now_ns: u64,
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
            let confirmed_resting_since_ns = if fact.resting {
                Some(prior.and_then(|prior| prior.confirmed_resting_since_ns).unwrap_or(now_ns))
            } else {
                None
            };
            let others = level.map(|level| (level - own_resting_lots(fact.side, fact.price_atoms)).max(0));
            let mut queue_ahead = prior.and_then(|prior| prior.queue_ahead.clone());
            let mut queue_track = prior.and_then(|prior| prior.queue_track.clone());
            if !fact.resting {
                // A placement not yet confirmed has no queue position.
                queue_ahead = None;
                queue_track = None;
            } else if filled_lots > 0 {
                // Price-time priority: the order was reached, so no external
                // lot is ahead of it, and later arrivals join behind.
                queue_ahead = Some(QueueBelief::point(0));
                let track = queue_track.get_or_insert_with(|| QueueTrack::at_rest(0, self.depth_ms));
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
                                before: track.settled.clone(), exposure_before: track.removal_exposure_lots,
                                level_before_lots: before, fall_lots: fall, from_ms: from, to_ms: to, prints,
                            };
                            let (settled, exposure) = window.settle(removal_ahead_odds)?;
                            track.settled = settled;
                            track.removal_exposure_lots = window.exposure_before + exposure;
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
            } else if let (Some(others), Some(_), true) = (others, self.depth_ms, prior.is_none_or(|prior| !prior.resting)) {
                // The generation is first seen resting, on a covered level:
                // it joined the back, behind the others displayed there. A
                // generation already resting earlier has no entry depth and
                // so no queue law (Unknown).
                queue_ahead = Some(QueueBelief::point(others));
                queue_track = Some(QueueTrack::at_rest(others, self.depth_ms));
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
                    filled_lots,
                    resting: fact.resting,
                    confirmed_resting_since_ns,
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
        self.updated_ns = now_ns;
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
        if !self.orders.values().any(touched) {
            return Ok(());
        }
        let print_ms = self.print_ms;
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
            } else if let Some(window) = track.last_window.as_mut().filter(|window| ms > window.from_ms) {
                // Its window was settled without it: settle it again from
                // the belief before that window.
                window.prints.push((ms, lots));
                let (settled, exposure) = window.settle(removal_ahead_odds)?;
                track.settled = settled;
                track.removal_exposure_lots = window.exposure_before + exposure;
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
    /// A when the generation was first seen resting.
    pub ahead_at_rest_lots: i64,
    /// Σ c·E[A]/L over the identifiable removals before the order was first
    /// reached: the removals ahead the uniform allocation expects.
    pub removal_exposure_lots: f64,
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
    fn at_rest(ahead: i64, depth_ms: Option<u64>) -> Self {
        Self {
            others_level_lots: Some(ahead), depth_ms, ahead_at_rest_lots: ahead, removal_exposure_lots: 0.0,
            reached: false, settled: QueueBelief::point(ahead), pending_prints: Vec::new(), last_window: None,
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

/// One depth update of an own order's level as the belief is settled over
/// it: the belief before it, the others' displayed lots before it, their
/// fall, the window of exchange time it closes and the prints in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueWindow {
    before: QueueBelief,
    exposure_before: f64,
    level_before_lots: i64,
    fall_lots: i64,
    from_ms: u64,
    to_ms: u64,
    prints: Vec<(u64, i64)>,
}

impl QueueWindow {
    /// The belief after the window and the removal exposure it adds. The
    /// prints serve V lots; the fall they do not account for is c removed
    /// lots among the L others. With both, the c removals are spread evenly
    /// over the window (the base law), so the number before the prints is
    /// Binomial(c, θ), θ the prints' lot-weighted position in the window;
    /// the belief is the mixture over it of removal, service, removal, on
    /// the Gauss atoms of that binomial.
    fn settle(&self, odds: f64) -> Result<(QueueBelief, f64)> {
        let printed: i64 = self.prints.iter().map(|print| print.1).sum();
        let removed = (self.fall_lots - printed).max(0);
        let remove = |belief: &mut QueueBelief, lots: i64, population: i64| -> Result<f64> {
            if lots <= 0 || population <= 0 {
                return Ok(0.0);
            }
            let exposure = lots.min(population) as f64 * belief.mean().min(population as f64) / population as f64;
            belief.remove(lots, population, odds)?;
            Ok(exposure)
        };
        if printed == 0 || removed == 0 {
            let mut belief = self.before.clone();
            belief.serve(printed);
            let exposure = remove(&mut belief, removed, self.level_before_lots)?;
            return Ok((belief, exposure));
        }
        let weighted: f64 = self.prints.iter().map(|&(ms, lots)| ms.saturating_sub(self.from_ms) as f64 * lots as f64).sum();
        let span = self.to_ms.saturating_sub(self.from_ms) as f64;
        let position = if span > 0.0 { (weighted / printed as f64 / span).clamp(0.0, 1.0) } else { 1.0 };
        let mut atoms = Vec::new();
        let mut exposure = 0.0;
        for (earlier, weight) in QueueMoments::point(removed).thinned(position).atoms() {
            if weight <= 0.0 {
                continue;
            }
            let earlier = earlier.clamp(0, removed);
            let mut belief = self.before.clone();
            let mut added = remove(&mut belief, earlier, self.level_before_lots)?;
            belief.serve(printed);
            added += remove(&mut belief, removed - earlier, self.level_before_lots - earlier - printed)?;
            exposure += weight * added;
            atoms.extend(belief.atoms.iter().map(|&(lots, mass)| (lots, weight * mass)));
        }
        let mut belief = QueueBelief { atoms };
        belief.settle();
        Ok((belief, exposure))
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

    /// E[A], E[A(A − 1)], E[A(A − 1)(A − 2)].
    pub fn moments(&self) -> QueueMoments {
        let mut factorial = [0.0; 3];
        for &(lots, mass) in &self.atoms {
            let a = lots as f64;
            factorial[0] += mass * a;
            factorial[1] += mass * a * (a - 1.0);
            factorial[2] += mass * a * (a - 1.0) * (a - 2.0);
        }
        QueueMoments { factorial }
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
    /// p_θ ∝ p_0 e^{θk}, ω = e^θ, the odds that a removed lot is ahead).
    /// Each atom moves to a − k with that mass.
    pub fn remove(&mut self, removed: i64, population: i64, odds: f64) -> Result<()> {
        if removed <= 0 {
            return Ok(());
        }
        if population <= 0 || !(odds.is_finite() && odds > 0.0) {
            return Err("invalid queue removal".into());
        }
        let removed = removed.min(population);
        let highest = self.atoms.last().map_or(0, |atom| atom.0.min(population));
        let lowest = (self.atoms.first().map_or(0, |atom| atom.0.min(population)) - removed).max(0);
        let width = usize::try_from(highest - lowest + 1).map_err(|_| "queue belief support overflow")?;
        let mut mass = vec![0.0_f64; width];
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
            for (k, value) in weights {
                mass[(ahead - k - lowest) as usize] += weight * value / total;
            }
        }
        self.atoms = mass.into_iter().enumerate().filter(|entry| entry.1 > 0.0)
            .map(|(offset, mass)| (lowest + offset as i64, mass)).collect();
        self.settle();
        Ok(())
    }
}

/// The first three factorial moments of a queue ahead, E[A], E[A(A − 1)]
/// and E[A(A − 1)(A − 2)], in lots: what the economic kernel reads of a
/// queue belief (final design §6). Independent removal of each lot ahead
/// with survival s multiplies them by s, s² and s³ exactly, and a two-node
/// Gauss rule matches all three.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueMoments {
    pub factorial: [f64; 3],
}

/// A queue ahead as at most four whole-lot atoms (lots, probability).
pub type QueueAtoms = [(i64, f64); 4];

impl QueueMoments {
    /// A known queue of `lots`.
    pub fn point(lots: i64) -> Self {
        let a = lots.max(0) as f64;
        Self { factorial: [a, a * (a - 1.0).max(0.0), a * (a - 1.0).max(0.0) * (a - 2.0).max(0.0)] }
    }

    pub fn validate(&self) -> Result<()> {
        if self.factorial.iter().any(|moment| !(moment.is_finite() && *moment >= 0.0)) {
            return Err("invalid queue moments".into());
        }
        Ok(())
    }

    /// Every lot ahead stays with probability `survival`, independently.
    pub fn thinned(self, survival: f64) -> Self {
        let s = survival.clamp(0.0, 1.0);
        Self { factorial: [self.factorial[0] * s, self.factorial[1] * s * s, self.factorial[2] * s * s * s] }
    }

    /// The Gauss nodes laid on whole lots: each node's weight is shared
    /// between the two lots around it in proportion to its distance from
    /// them, which keeps the mean and every function linear between whole
    /// lots. Unused entries carry zero weight.
    pub fn atoms(self) -> QueueAtoms {
        let mut atoms = [(0_i64, 0.0_f64); 4];
        for (index, (position, weight)) in self.nodes().into_iter().enumerate() {
            let below = position.floor();
            let share = position - below;
            let lots = if below < (i64::MAX / 4) as f64 { below as i64 } else { i64::MAX / 4 };
            atoms[2 * index] = (lots, weight * (1.0 - share));
            atoms[2 * index + 1] = (lots + 1, weight * share);
        }
        atoms
    }

    /// The two-node Gauss rule of the distribution: nodes x and weights w
    /// with Σ w x^n = E[A^n], n = 0..=3, so every cubic in A is integrated
    /// exactly. With standardized skewness γ the nodes are
    /// μ + σ(γ/2 ∓ √(1 + γ²/4)) with weights proportional to the other
    /// node's distance from the mean. A degenerate law is one node.
    pub fn nodes(self) -> [(f64, f64); 2] {
        let [first, second, third] = self.factorial;
        let mean = first;
        let raw_second = second + first;
        let raw_third = third + 3.0 * second + first;
        let variance = raw_second - mean * mean;
        if !(variance > f64::EPSILON * raw_second.max(1.0)) {
            return [(mean.max(0.0), 1.0), (mean.max(0.0), 0.0)];
        }
        let deviation = variance.sqrt();
        let central_third = raw_third - 3.0 * mean * raw_second + 2.0 * mean * mean * mean;
        let skewness = central_third / (variance * deviation);
        let root = (1.0 + skewness * skewness / 4.0).sqrt();
        let (low, high) = (skewness / 2.0 - root, skewness / 2.0 + root);
        [((mean + deviation * low).max(0.0), high / (2.0 * root)),
            ((mean + deviation * high).max(0.0), -low / (2.0 * root))]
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
