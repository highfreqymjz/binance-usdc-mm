//! Conditional price response of the public marked Hawkes law (final design
//! §5, K1 "条件冲击响应").
//!
//! Local closed affine model. With the memory h_jk of `hawkes::Memory`
//! (1/s), the intensities are λ_i = μ_i + Σ_jk A_ijk h_jk and
//!   dh_jk = −β_k h_jk dt + β_k g_j(Z) dN_j.
//! Taking the expectation of the memory jump over the event's own mark,
//! ḡ_j = E[g_j(Z) | event j], the mean memory follows dE[h] = (D E[h] + Gμ)dt
//! with
//!   D_(jk),(j'k') = −β_k 1{(jk) = (j'k')} + β_k ḡ_j A_jj'k'   (1/s).
//! An event of channel i moves the price by a mark of conditional mean d_i
//! (ticks), so the expected price change per second is dᵀλ and a change Δh
//! of the memory changes the expected price path by
//!   Ψ(v, Δh) = cᵀ ∫₀ᵛ e^{Ds} ds Δh,   c_(j'k') = Σ_i d_i A_ij'k'   (ticks·s).
//! The jump of the event that causes Δh is not part of Ψ; callers add it.
//!
//! What is frozen: A, β (the installed law), ḡ and d (the learned event
//! marks). The baseline μ(z) does not enter Ψ at all, so Ψ is exact for this
//! law at every state as long as Δh does not change the future baseline
//! path. It does in the real market (an event changes the book covariates
//! of the sigmoid baseline): that part of the response is not modeled here
//! and is the declared approximation, to be measured prospectively against
//! realized prices.
//!
//! Numerical method. D is never inverted. With the smallest node v₀ chosen
//! so that ‖D‖v₀ ≤ 1/2, e^{Dv₀} and Φ(v₀) = ∫₀^{v₀} e^{Ds}ds are summed from
//! their Taylor series until a term no longer changes the sum in binary64;
//! the dyadic nodes v₀2^m follow from
//!   e^{D2v} = (e^{Dv})²,   Φ(2v) = Φ(v) + e^{Dv}Φ(v).
//! D has nonnegative off-diagonal entries (A, ḡ, β ≥ 0), so e^{Dv} and Φ(v)
//! are entrywise nonnegative and the doubling adds nonnegative products:
//! there is no cancellation. `defect` reports max |DΦ(v) − e^{Dv} + I| over
//! the nodes, the residual of the identity the integral satisfies.
//! A response at any v ≤ the largest node is composed from the cached nodes
//! by Φ(a + b) = Φ(b) + Φ(a)e^{Db} with vector–matrix products only. The
//! decision path reads only the last node, cᵀΦ(L) (`horizon_row`); a
//! composed row serves the prospective score of the response on the
//! Official Mark clock.
use super::hawkes::Parameters;
use crate::Result;
use crate::control::interval::Interval;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

/// The effective number of discounted observations of total weight Σw:
/// min(Σw, (Σw)²/Σw²). Kish's ratio alone is unchanged when every weight
/// decays alike, so information would never fade with forgetting; Σw does
/// (design §12: I′ = I₀ + ρ(I − I₀) + J). Below one unit nothing is
/// identified.
pub fn effective_observations(weight: f64, weight_squared: f64) -> f64 {
    if !(weight > 0.0 && weight_squared > 0.0) {
        return 0.0;
    }
    weight.min(weight * weight / weight_squared)
}

/// Standard error of a discounted sample mean with second moment
/// `mean_squared` over `effective` observations (`effective_observations`),
/// treating them as independent draws. None with at most one.
fn standard_error(mean: f64, mean_squared: f64, effective: f64) -> Option<f64> {
    if !(effective > 1.0) {
        return None;
    }
    let variance = (mean_squared - mean * mean).max(0.0) * effective / (effective - 1.0);
    Some((variance / effective).sqrt()).filter(|error| error.is_finite())
}

/// Learned conditional marks of the events of one channel, from the
/// observed public stream: discounted sample means. Each observation's
/// weight decays as exp(−κ·age) with κ the forgetting rate the public
/// Hawkes estimator learns from its own forward likelihood (design §12:
/// forgetting by prospective error and effective information); without a
/// learned κ the weights are 1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventImpact {
    /// Σw of the aggregate trades of the channel with an ordinary quantity.
    pub weight: f64,
    /// ḡ: mean of g(quantity) = q/(q + mark_scale) over those trades.
    pub excitation_strength: f64,
    /// Σw of the trades with an attributed price mark, and its
    /// `effective_observations`.
    pub jump_weight: f64,
    pub effective_jump_events: f64,
    /// d: mean BBO-mid change attributed to one trade, ticks.
    pub jump_ticks: f64,
    /// Mean squared attributed change, ticks².
    pub jump_ticks_squared: f64,
    /// Σw of the attributed trades whose millisecond held another trade of
    /// the same aggressor: the share of the node attribution
    /// (`QuantityImpact`).
    pub shared_node_weight: f64,
    /// Prospective score of the conditional class law
    /// (`joint::online::ConditionalClassLaw`): each classed trade whose
    /// class already held weight was forecast by the law before it learned
    /// from it. Σw of those trades, and their mean log-probability under the
    /// conditional law and under the class frequencies alone. The classes'
    /// tilts are those of the conditional law only while its mean is at
    /// least the frequencies'; otherwise they are 0 and the class law in
    /// force is the frequency law.
    pub class_forecast_weight: f64,
    pub class_log_likelihood: f64,
    pub class_frequency_log_likelihood: f64,
}

impl EventImpact {
    /// Standard error of `jump_ticks`, treating the attributed trades as
    /// independent draws. None with at most one effective trade.
    pub fn jump_standard_error(&self) -> Option<f64> {
        standard_error(self.jump_ticks, self.jump_ticks_squared, self.effective_jump_events)
    }
}

/// The marks of the aggregate trades of one channel whose keyed quantity
/// (`ClassKey`) lies in one class: a category of the law's quantity marks
/// applied to the trade's ordinary quantity, or the class of no ordinary
/// quantity (`lower_lots` = 0). Only a category holding weight is a class:
/// the weight of its trades is its frequency, so the classes are the joint
/// law of the service quantity of an aggregate trade, its price and memory
/// marks and whether the touch changed with it. A class whose trades all lie
/// in nodes without an identifiable quote change has its frequency but no
/// marks (`marked`): it is published so the service quantity law stays
/// whole, and whatever needs its marks is Unknown; nothing is taken from a
/// neighbouring category or from the law of the total quantity.
///
/// One event node (final design §5): the trades of one aggressor in one
/// exchange millisecond (a sweep) and the BBO change of that millisecond.
/// The node's mid change is attributed once, to its trade at the price
/// nearest the touch it met: the lowest price a buyer lifted, the highest
/// a seller hit. A sweep takes the touch first, and an order resting at
/// the touch is served by that trade and so bears the node's change; the
/// node's deeper trades carry a change of zero (a structural assumption:
/// the quotes do not order the trades of a node, the prices do). Every
/// trade of a node shares its touch outcome.
///
/// The probability of a class given the visible state is the conditional
/// class law: its weight tilted by exp(`tilt`ᵀ z), normalized over the
/// classes of the channel (`PriceResponse::class_probabilities`). The
/// marks of a class are conditioned on the class only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuantityImpact {
    pub lower_lots: i64,
    /// Σw of the trades of the class, every one with an ordinary quantity.
    pub weight: f64,
    /// θ of the class in the conditional class law, one coefficient per
    /// baseline covariate of the market law.
    pub tilt: Vec<f64>,
    /// E[S | channel, S in the class], lots: `lower_lots` plus the mean
    /// excess over it, so it is never below the lower bound.
    pub mean_lots: f64,
    /// E[g(q) | channel, S in the class], g of the trade's total quantity q
    /// (the quantity that excites the memory).
    pub excitation_strength: f64,
    /// Σw of the trades of the class with an attributed price mark, and its
    /// `effective_observations`.
    pub jump_weight: f64,
    pub effective_jump_events: f64,
    /// E[J | channel, S in the class], ticks, over those; zero without one.
    pub jump_ticks: f64,
    /// Mean squared attributed change of the class, ticks².
    pub jump_ticks_squared: f64,
    /// Σw of the trades of the class whose node's touch outcome was
    /// observed, and of those among them whose node changed the best bid or
    /// ask.
    pub touch_weight: f64,
    pub touch_changed_weight: f64,
    /// Prospective score of the class mean: each attributed J was first
    /// compared with the mean of the J attributed before it in its own
    /// category, then added to that mean. Weight of the forecasts scored,
    /// mean error J − forecast (ticks) and mean squared error (ticks²).
    pub forecast_weight: f64,
    pub forecast_error_ticks: f64,
    pub forecast_error_ticks_squared: f64,
}

impl QuantityImpact {
    /// The class has an attributed price mark and touch outcome.
    pub fn marked(&self) -> bool {
        self.jump_weight > 0.0 && self.touch_weight > 0.0
    }

    /// P(the touch changes with the trade | channel, S in the class); None
    /// without an observed outcome.
    pub fn touch_change(&self) -> Option<f64> {
        (self.touch_weight > 0.0).then(|| self.touch_changed_weight / self.touch_weight)
    }

    /// E[J | class, touch outcome] when the attributed-price and touch
    /// outcomes cover the same observations. A row whose BBO is unchanged
    /// has exactly zero midpoint jump. For a changed row, divide the
    /// attributed jump sum by the weight of changed observations, rather
    /// than reusing the unconditional class mean.
    pub fn conditional_jump_ticks(&self, changed: bool) -> Option<f64> {
        let probability = self.touch_change()?;
        let scale = self.jump_weight.max(self.touch_weight);
        let rounding = 8.0 * f64::EPSILON * scale;
        if !(probability.is_finite() && (0.0..=1.0).contains(&probability))
            || (self.jump_weight - self.touch_weight).abs() > rounding
        {
            return None;
        }
        if !changed {
            return Some(0.0);
        }
        if self.touch_changed_weight <= 0.0 {
            return (self.jump_ticks == 0.0).then_some(0.0);
        }
        let jump_sum = self.jump_ticks * self.jump_weight;
        let conditional = jump_sum / self.touch_changed_weight;
        conditional.is_finite().then_some(conditional)
    }

    pub fn jump_standard_error(&self) -> Option<f64> {
        standard_error(self.jump_ticks, self.jump_ticks_squared, self.effective_jump_events)
    }
}

/// One retained aggregate print and its first later BBO observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlignedTradeMark {
    pub total_lots: i64,
    pub ordinary_lots: Option<i64>,
    /// Exchange-millisecond offset of the BBO observation from the print.
    /// Zero is the same-event state. Missing in older checkpoints, whose
    /// paired BBO chronology is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_offset_ms: Option<i64>,
    /// Print price minus the pre-event best price on the resting side.
    pub price_offset_ticks: i64,
    pub bid_change_ticks: i64,
    pub ask_change_ticks: i64,
    /// Raw BBO quantities in atoms before and after the response window.
    /// They constrain the transition without allocating it to FIFO service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch_quantities: Option<TouchQuantities>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TouchQuantities {
    pub before: [i64; 2],
    pub after: [i64; 2],
}

/// A real aggregate print, retained in venue units and source order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicTradeMark {
    pub record_sequence: u64,
    pub transaction_ms: u64,
    pub trade_id: u64,
    pub side: i8,
    pub price_atoms: i64,
    pub quantity_atoms: i64,
    pub normal_quantity_atoms: Option<i64>,
    pub receive_ns: u64,
}

impl PublicTradeMark {
    pub fn valid(&self) -> bool {
        self.record_sequence > 0 && self.transaction_ms > 0 && self.trade_id > 0
            && matches!(self.side, -1 | 1) && self.price_atoms > 0 && self.quantity_atoms > 0
            && self.normal_quantity_atoms.is_none_or(|quantity|
                quantity >= 0 && quantity <= self.quantity_atoms)
    }

    /// Feasible ordinary FIFO service in lots. A public aggregate quantity
    /// bounds service from above, but does not identify which displayed
    /// orders received it or how much was outside the ordinary book.
    pub fn ordinary_service_lots_support(&self, lot_atoms: i64) -> Result<[u64; 2]> {
        if !self.valid() || lot_atoms <= 0 {
            return Err("invalid public trade FIFO support".into());
        }
        let ordinary_upper = self.normal_quantity_atoms.unwrap_or(self.quantity_atoms);
        let upper = u64::try_from(ordinary_upper / lot_atoms)
            .map_err(|_| "public trade FIFO support overflow")?;
        Ok([0, upper])
    }
}

/// One canonical L2 delta with its covered before and after quantities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthLevelTransition {
    pub price_atoms: i64,
    /// Unknown outside the coverage of the corresponding book.
    pub quantity_atoms: [Option<i64>; 2],
}

/// Feasible queue effects retained from one real aggregate trade aligned
/// with a real same-millisecond L2 transition. These bounds do not assign
/// probability to a FIFO split or order the trade against other events in
/// the batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FifoEventSupport {
    pub record_sequence: u64,
    pub trade_id: u64,
    pub resting_side: usize,
    pub price_atoms: i64,
    pub level_quantity_atoms: [Option<i64>; 2],
    pub ordinary_service_lots: [u64; 2],
    pub queue_removal_ahead_lots: [u64; 2],
    pub trades_complete: bool,
}

/// Observed changes in a depth batch. Exchange transaction time can associate
/// this batch with aggregate prints. It cannot order them within the batch
/// or distinguish cancellations from additions and executions at a level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepthTransition {
    pub record_sequence: u64,
    pub exchange_transaction_ms: u64,
    pub receive_ns: [u64; 2],
    pub epoch: u64,
    pub depth_sequences: [u64; 2],
    pub bbo_atoms: [[i64; 2]; 2],
    pub coverage_atoms: [[i64; 2]; 2],
    /// Every real aggregate print in the same exchange millisecond, when the
    /// trade stream history remains within its retained coverage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub same_millisecond_trades: Vec<PublicTradeMark>,
    pub trade_coverage_from_ms: Option<u64>,
    pub trade_clock_through_ms: Option<u64>,
    pub trade_clock_through_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trade_clock_through_receive_ns: Option<u64>,
    /// True only after the continuous trade stream advanced strictly past
    /// this depth event's exchange millisecond.
    pub trades_complete: bool,
    /// Bid and ask updates, in ascending price order on each side.
    pub levels: [Vec<DepthLevelTransition>; 2],
}

impl DepthTransition {
    pub const CAPACITY: usize = 256;
    pub const MAX_LEVEL_CHANGES: usize = 256;

    /// Feasible cancellation service ahead of one order at a changed
    /// level. Additions within the event window can offset cancellations in
    /// the net book delta, so every amount from zero through the pre-event
    /// displayed quantity remains possible. The result is support only.
    pub fn queue_removal_ahead_lots_support(
        &self, side: usize, price_atoms: i64, queue_ahead_lots: u64, lot_atoms: i64,
    ) -> Result<Option<[u64; 2]>> {
        if side >= self.levels.len() || price_atoms <= 0 || lot_atoms <= 0 {
            return Err("invalid public depth FIFO support query".into());
        }
        let Some(level) = self.levels[side].iter()
            .find(|level| level.price_atoms == price_atoms)
        else {
            return Ok(None);
        };
        let Some(before_atoms) = level.quantity_atoms[0] else {
            return Ok(None);
        };
        let displayed_lots = u64::try_from(before_atoms / lot_atoms)
            .map_err(|_| "public depth FIFO support overflow")?;
        Ok(Some([0, queue_ahead_lots.min(displayed_lots)]))
    }

    /// Pair a retained trade receipt with this real L2 transition and
    /// return only the queue-effect support justified by both observations.
    pub fn fifo_event_support(
        &self,
        trade_id: u64,
        price_atoms: i64,
        queue_ahead_lots: u64,
        lot_atoms: i64,
    ) -> Result<Option<FifoEventSupport>> {
        let Some(trade) = self.same_millisecond_trades.iter()
            .find(|trade| trade.trade_id == trade_id)
        else {
            return Ok(None);
        };
        if !trade.valid()
            || trade.transaction_ms != self.exchange_transaction_ms
        {
            return Err("misaligned public trade and depth FIFO evidence".into());
        }
        if trade.price_atoms != price_atoms {
            return Ok(None);
        }
        let resting_side = usize::from(trade.side > 0);
        let Some(level) = self.levels[resting_side].iter()
            .find(|level| level.price_atoms == price_atoms)
        else {
            return Ok(None);
        };
        let ordinary_service_lots = trade.ordinary_service_lots_support(lot_atoms)?;
        let queue_removal_ahead_lots = self.queue_removal_ahead_lots_support(
            resting_side, price_atoms, queue_ahead_lots, lot_atoms,
        )?.ok_or("aligned depth level lost its queue support")?;
        Ok(Some(FifoEventSupport {
            record_sequence: self.record_sequence,
            trade_id,
            resting_side,
            price_atoms,
            level_quantity_atoms: level.quantity_atoms,
            ordinary_service_lots,
            queue_removal_ahead_lots,
            trades_complete: self.trades_complete,
        }))
    }

    /// Whether this observed transition ends at the committed Core book.
    /// This checks only the retained L2 coordinates. It does not identify a
    /// future transition law or turn the net delta into a cancellation mark.
    pub fn ends_at_book(&self, book: &crate::facts::Book) -> bool {
        let Some(coverage) = book.coverage.as_ref() else {
            return false;
        };
        let Some(bid) = book.bids.last_key_value().map(|(price, _)| *price) else {
            return false;
        };
        let Some(ask) = book.asks.first_key_value().map(|(price, _)| *price) else {
            return false;
        };
        if book.invalid.is_some()
            || self.epoch != book.epoch
            || self.depth_sequences[1] != book.sequence
            || self.receive_ns[1] != book.receive_ns
            || self.bbo_atoms[1] != [bid, ask]
            || self.coverage_atoms[1] != [coverage.bid_floor, coverage.ask_ceiling]
        {
            return false;
        }
        self.levels.iter().enumerate().all(|(side, levels)| {
            levels.iter().all(|level| {
                let Some(expected) = level.quantity_atoms[1] else {
                    return true;
                };
                let observed = if side == 0 { &book.bids } else { &book.asks };
                observed.iter()
                    .find_map(|(price, quantity)| (*price == level.price_atoms).then_some(*quantity))
                    .unwrap_or(0) == expected
            })
        })
    }

    pub fn observe(
        before: &crate::facts::Book, after: &crate::facts::Book, delta: &crate::facts::Delta,
        record_sequence: u64, exchange_transaction_ms: u64,
        mut same_millisecond_trades: Vec<PublicTradeMark>,
        trade_coverage_from_ms: Option<u64>, trade_clock: Option<(u64, u64, u64)>,
    ) -> Option<Self> {
        let coverage = |book: &crate::facts::Book| {
            let bounds = book.coverage.as_ref()?;
            Some([bounds.bid_floor, bounds.ask_ceiling])
        };
        let bbo = |book: &crate::facts::Book| {
            Some([*book.bids.last_key_value()?.0, *book.asks.first_key_value()?.0])
        };
        if record_sequence == 0 || exchange_transaction_ms == 0
            || before.invalid.is_some() || after.invalid.is_some()
            || before.epoch != delta.epoch || after.epoch != delta.epoch
            || before.sequence != delta.parent_sequence || after.sequence != delta.sequence
            || before.receive_ns > delta.receive_ns || after.receive_ns != delta.receive_ns
            || delta.bids.len().saturating_add(delta.asks.len()) > Self::MAX_LEVEL_CHANGES
            || same_millisecond_trades.len() > Self::MAX_LEVEL_CHANGES
            || same_millisecond_trades.iter().any(|trade|
                !trade.valid() || trade.transaction_ms != exchange_transaction_ms)
        {
            return None;
        }
        same_millisecond_trades.sort_unstable_by_key(|trade|
            (trade.record_sequence, trade.trade_id));
        let mut trade_ids = std::collections::BTreeSet::new();
        if same_millisecond_trades.iter().any(|trade| !trade_ids.insert(trade.trade_id)) {
            return None;
        }
        let unique_prices = |levels: &[crate::facts::Level]| {
            let mut prices = std::collections::BTreeSet::new();
            levels.iter().all(|level| prices.insert(level.price))
        };
        if !unique_prices(&delta.bids) || !unique_prices(&delta.asks) {
            return None;
        }
        let coverage_atoms = [coverage(before)?, coverage(after)?];
        let levels = std::array::from_fn(|side| {
            let changes = if side == 0 { &delta.bids } else { &delta.asks };
            let quantity = |book: &crate::facts::Book, bounds: [i64; 2], price| {
                let inside = if side == 0 { price >= bounds[0] } else { price <= bounds[1] };
                let side = if side == 0 { &book.bids } else { &book.asks };
                inside.then(|| side.get(&price).copied().unwrap_or(0))
            };
            let mut levels: Vec<_> = changes.iter().map(|level| DepthLevelTransition {
                price_atoms: level.price,
                quantity_atoms: [quantity(before, coverage_atoms[0], level.price),
                    quantity(after, coverage_atoms[1], level.price)],
            }).collect();
            levels.sort_unstable_by_key(|level| level.price_atoms);
            levels
        });
        let (trade_clock_through_ms, trade_clock_through_sequence, trade_clock_through_receive_ns) =
            trade_clock.map_or((None, None, None), |(ms, sequence, receive_ns)| {
                (Some(ms), Some(sequence), Some(receive_ns))
            });
        Some(Self {
            record_sequence,
            exchange_transaction_ms,
            receive_ns: [before.receive_ns, after.receive_ns],
            epoch: delta.epoch,
            depth_sequences: [before.sequence, after.sequence],
            bbo_atoms: [bbo(before)?, bbo(after)?],
            coverage_atoms,
            same_millisecond_trades,
            trade_coverage_from_ms,
            trade_clock_through_ms,
            trade_clock_through_sequence,
            trade_clock_through_receive_ns,
            trades_complete: trade_coverage_from_ms.is_some_and(|from| exchange_transaction_ms >= from)
                && trade_clock_through_ms.is_some_and(|through| through > exchange_transaction_ms),
            levels,
        })
    }

    pub fn validate_history(rows: &[Self], through: u64, latest_ns: u64, tick: i64) -> Result<()> {
        if tick <= 0 || rows.len() > Self::CAPACITY
            || rows.windows(2).any(|pair| {
                pair[0].record_sequence > pair[1].record_sequence
                    || pair[0].record_sequence == pair[1].record_sequence
                        && (pair[0].exchange_transaction_ms != pair[1].exchange_transaction_ms
                            || pair[0].receive_ns[1] != pair[1].receive_ns[0])
                    || pair[0].receive_ns[1] > pair[1].receive_ns[1]
                    || pair[0].epoch != pair[1].epoch
                    || pair[0].depth_sequences[1] != pair[1].depth_sequences[0]
                    || pair[0].bbo_atoms[1] != pair[1].bbo_atoms[0]
                    || pair[0].coverage_atoms[1] != pair[1].coverage_atoms[0]
            })
            || rows.iter().any(|row| {
                let mut seen_trade_ids = std::collections::BTreeSet::new();
                row.record_sequence == 0 || row.record_sequence > through
                    || row.exchange_transaction_ms == 0 || row.epoch == 0
                    || row.depth_sequences[0] >= row.depth_sequences[1]
                    || row.receive_ns[0] > row.receive_ns[1] || row.receive_ns[1] > latest_ns
                    || row.levels[0].len().saturating_add(row.levels[1].len()) > Self::MAX_LEVEL_CHANGES
                    || row.same_millisecond_trades.len() > Self::MAX_LEVEL_CHANGES
                    || row.same_millisecond_trades.iter().any(|trade|
                        !trade.valid() || trade.transaction_ms != row.exchange_transaction_ms
                            || trade.record_sequence > through || trade.receive_ns > latest_ns
                            || !seen_trade_ids.insert(trade.trade_id))
                    || row.same_millisecond_trades.windows(2).any(|pair|
                        (pair[0].record_sequence, pair[0].trade_id)
                            >= (pair[1].record_sequence, pair[1].trade_id))
                    || row.trades_complete != (row.trade_coverage_from_ms
                        .is_some_and(|from| row.exchange_transaction_ms >= from)
                        && row.trade_clock_through_ms
                            .is_some_and(|through| through > row.exchange_transaction_ms))
                    || row.trade_clock_through_ms.is_some() != row.trade_clock_through_sequence.is_some()
                    || row.trade_clock_through_ms.is_some() != row.trade_clock_through_receive_ns.is_some()
                    || row.trades_complete && (row.trade_clock_through_ms.is_none()
                        || row.trade_clock_through_sequence.is_none()
                        || row.trade_clock_through_receive_ns.is_none())
                    || row.trade_clock_through_sequence.is_some_and(|sequence| sequence == 0 || sequence > through)
                    || row.trade_clock_through_receive_ns.is_some_and(|receive_ns| receive_ns > latest_ns)
                    || row.bbo_atoms.into_iter().zip(row.coverage_atoms).any(|([bid, ask], [floor, ceiling])| {
                        floor <= 0 || bid < floor || ask > ceiling || bid >= ask
                            || [bid, ask, floor, ceiling].iter().any(|value| value % tick != 0)
                    })
                    || row.levels.iter().enumerate().any(|(side, levels)| {
                        levels.windows(2).any(|pair| pair[0].price_atoms >= pair[1].price_atoms)
                            || levels.iter().any(|level| {
                                level.price_atoms <= 0 || level.price_atoms % tick != 0
                                    || level.quantity_atoms.into_iter().zip(row.coverage_atoms).any(|(lots, bounds)| {
                                        let covered = if side == 0 { level.price_atoms >= bounds[0] }
                                            else { level.price_atoms <= bounds[1] };
                                        covered != lots.is_some() || lots.is_some_and(|lots| lots < 0)
                                    })
                            })
                    })
            })
        {
            return Err("invalid canonical depth transition history".into());
        }
        Ok(())
    }
}

/// One observed joint mark class for a public aggregate event. `total_*`
/// is the Hawkes mark (the trade's full aggregate quantity). `ordinary_*`
/// is the reported non-RPI quantity, an upper bound on attributable ordinary
/// service. A missing ordinary lower endpoint records unclassified quantity,
/// with its own weight. An open upper endpoint denotes a tail class.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointQuantityImpact {
    pub total_lower_lots: i64,
    pub total_upper_lots: Option<i64>,
    pub ordinary_lower_lots: Option<i64>,
    pub ordinary_upper_lots: Option<i64>,
    /// Discounted frequency of this joint class within its Hawkes total-quantity class.
    pub weight: f64,
    /// Conditional class tilt over the market covariates. Empty denotes
    /// the empirical frequency law with no fitted covariate dependence.
    pub tilt: Vec<f64>,
    /// E[g(total quantity)] in this joint category.
    pub excitation_strength: f64,
    pub jump_weight: f64,
    pub jump_ticks: f64,
    pub jump_ticks_squared: f64,
    pub touch_weight: f64,
    pub touch_changed_weight: f64,
    /// Discounted observations. Residual weight is unresolved and remains
    /// in the denominator, including observations outside retained support.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aligned_marks: Vec<(AlignedTradeMark, f64)>,
    /// Exact total-quantity frequencies, including trades without aligned quotes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quantity_weights: Vec<(i64, f64)>,
    /// Weight whose exact quantity was not retained. Older releases only
    /// carried the class total, so their entire class weight is unresolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved_quantity_weight: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AlignedTradeShares {
    pub marks: Vec<(AlignedTradeMark, Interval)>,
    pub unresolved: Interval,
}

impl JointQuantityImpact {
    fn contains_total(&self, lots: i64) -> bool {
        lots >= self.total_lower_lots && self.total_upper_lots.is_none_or(|hi| lots <= hi)
    }

    fn total_weight_upper(&self, lots: i64) -> Result<Interval> {
        if self.total_upper_lots == Some(self.total_lower_lots) {
            return Ok(Interval::point(self.weight));
        }
        let Some(unresolved) = self.unresolved_quantity_weight else {
            return Ok(Interval::point(self.weight));
        };
        let exact = self.quantity_weights.binary_search_by_key(&lots, |entry| entry.0)
            .ok().map_or(0.0, |index| self.quantity_weights[index].1);
        let unresolved = Interval::point(unresolved);
        let represented = Interval::sum(self.quantity_weights.iter().map(|entry| Interval::point(entry.1)))?
            .add(unresolved)?;
        let other = Interval::point(self.weight).sub(represented)?.max(Interval::point(0.0));
        Interval::point(exact).add(unresolved)?.add(other)
    }

    fn valid(&self) -> bool {
        let ordinary_valid = match (self.ordinary_lower_lots, self.ordinary_upper_lots) {
            (None, upper) => upper.is_none(),
            (Some(lower), upper) => {
                lower >= 0 && upper.is_none_or(|upper| upper >= lower)
                    && self.total_upper_lots.is_none_or(|total| upper.is_some_and(|upper| upper <= total))
            }
        };
        self.total_lower_lots > 0
            && self.total_upper_lots.is_none_or(|upper| upper >= self.total_lower_lots)
            && ordinary_valid
            && self.weight.is_finite() && self.weight > 0.0
            && self.tilt.iter().all(|value| value.is_finite())
            && self.excitation_strength > 0.0 && self.excitation_strength <= 1.0
            && self.jump_weight == self.touch_weight
            && self.touch_weight >= 0.0 && self.touch_weight <= self.weight
            && self.touch_changed_weight >= 0.0 && self.touch_changed_weight <= self.touch_weight
            && self.jump_ticks.is_finite()
            && self.jump_ticks_squared.is_finite() && self.jump_ticks_squared >= 0.0
            && self.unresolved_quantity_weight.is_none_or(|weight| weight.is_finite() && weight >= 0.0)
            && (self.unresolved_quantity_weight.is_some() || self.quantity_weights.is_empty())
            && self.quantity_weights.windows(2).all(|pair| pair[0].0 < pair[1].0)
            && self.quantity_weights.iter().all(|&(lots, weight)| {
                self.contains_total(lots) && weight.is_finite() && weight > 0.0
            })
            && self.unresolved_quantity_weight.is_none_or(|unresolved| {
                let represented = self.quantity_weights.iter().map(|entry| entry.1).sum::<f64>() + unresolved;
                represented.is_finite()
                    && represented <= self.weight * (1.0 + f64::EPSILON * (self.quantity_weights.len() + 2) as f64)
            })
            && self.aligned_marks.windows(2).all(|pair| pair[0].0 < pair[1].0)
            && self.aligned_marks.iter().all(|(mark, weight)| {
                *weight > 0.0 && weight.is_finite()
                    && mark.total_lots >= self.total_lower_lots
                    && self.total_upper_lots.is_none_or(|upper| mark.total_lots <= upper)
                    && mark.touch_quantities.is_none_or(|depth| {
                        depth.before.into_iter().chain(depth.after).all(|quantity| quantity > 0)
                    })
                    && mark.event_offset_ms.is_none_or(|offset| offset == 0)
                    && match (mark.ordinary_lots, self.ordinary_lower_lots) {
                        (None, None) => true,
                        (Some(lots), Some(lower)) => {
                            lots >= lower && lots <= mark.total_lots
                                && self.ordinary_upper_lots.is_none_or(|upper| lots <= upper)
                        }
                        _ => false,
                    }
            })
            && self.aligned_marks.iter().map(|(_, weight)| weight).sum::<f64>()
                <= self.touch_weight * (1.0 + f64::EPSILON * (self.aligned_marks.len() + 2) as f64)
    }

    /// Fraction among attributed observations. Unattributed mass is
    /// retained in `weight` and has no inferred touch outcome.
    pub fn touch_change_given_attribution(&self) -> Option<f64> {
        (self.touch_weight > 0.0).then(|| self.touch_changed_weight / self.touch_weight)
    }
}

/// Prospective score of the response against realized BBO-mid changes over
/// covered intervals of `receipts` consecutive Official Mark receipts
/// (1, 2, 4, …: as long as the covered runs and the response horizon L
/// allow). Every interval is scored once, when it closes, by the response
/// that was installed when it began; h is the Hawkes memory at its start,
/// h′ at its end, v its length.
///   y = realized mid change,
///   f = cᵀΦ(v)h: the forecast of y from the memory alone (no baseline),
///   a = Ψ(L; h), the potential the valuation adds to the mid at the start,
///   m = y + Ψ(L; h′) − a: the realized increment of M̃ = mid + Ψ(L; h).
/// If M̃ is the martingale the valuation takes it for, m has mean zero and
/// is uncorrelated with a: `increment_slope` = Σ m·a / Σ a² is 0, and −1
/// when the potential has no predictive content at this interval length.
/// The forecast f is rejected (`rejects`) when its squared error exceeds
/// that of forecasting no change by more than the sampling error of that
/// excess allows.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseScore {
    pub receipts: u64,
    /// Σw of the intervals and their `effective_observations`: the weights
    /// decay with the same learned forgetting rate as the event marks, so a
    /// response that has changed is not judged by old intervals, and an old
    /// rejection fades as its weight does.
    pub weight: f64,
    pub effective_intervals: f64,
    /// Mean interval length v, seconds.
    pub seconds: f64,
    /// Mean y² and mean (y − f)², ticks².
    pub realized_ticks_squared: f64,
    pub error_ticks_squared: f64,
    /// Mean δ and mean δ² of δ = (y − f)² − y² over the intervals, ticks²
    /// and ticks⁴.
    pub excess_ticks_squared: f64,
    pub excess_second_moment: f64,
    /// Mean and mean square of m, ticks and ticks².
    pub increment_ticks: f64,
    pub increment_ticks_squared: f64,
    /// Σ m·a / Σ a²; None when the potential was zero throughout.
    pub increment_slope: Option<f64>,
}

impl ResponseScore {
    /// Whether the intervals reject the forecast at `confidence` when
    /// `tests` interval lengths are tested together.
    ///
    /// One-sided test of E[δ] ≤ 0 at level α = (1 − confidence)/tests
    /// (Bonferroni over the lengths tested at this cut): reject when
    ///   mean δ > k·√(mean δ² / n),   k = √((1 − α)/α)   (Cantelli),
    /// n the effective intervals. The raw second moment bounds the variance
    /// from above without estimating a centre, and since mean δ ≤ √(mean δ²)
    /// the statistic is at most √n: with n ≤ k² = (1 − α)/α intervals no
    /// sample can reject, so a level is never rejected on fewer effective
    /// intervals than the confidence requires. With n ≤ 1 nothing rejects.
    /// δ is unbounded, so no finite-sample bound holds for every
    /// distribution; this is the conservative one that needs no constant.
    pub fn rejects(&self, confidence: f64, tests: usize) -> bool {
        if !(confidence > 0.0 && confidence < 1.0) || tests == 0 || !(self.effective_intervals > 1.0) {
            return false;
        }
        let alpha = (1.0 - confidence) / tests as f64;
        let k = ((1.0 - alpha) / alpha).sqrt();
        self.excess_ticks_squared > k * (self.excess_second_moment / self.effective_intervals).sqrt()
    }

    fn valid(&self) -> bool {
        self.receipts >= 1 && self.weight > 0.0 && self.weight.is_finite()
            && self.effective_intervals > 0.0 && self.effective_intervals.is_finite()
            && [self.seconds, self.realized_ticks_squared, self.error_ticks_squared, self.increment_ticks_squared]
                .iter().all(|value| value.is_finite() && *value >= 0.0)
            && self.excess_ticks_squared.is_finite() && self.increment_ticks.is_finite()
            && self.excess_second_moment.is_finite() && self.excess_second_moment >= 0.0
            && self.increment_slope.is_none_or(f64::is_finite)
    }
}

/// The class key of the response: the one place that says which quantity of
/// an aggregate trade its price and memory marks are conditioned on and how
/// that quantity maps to a class. The key is the trade's ordinary (non-RPI)
/// quantity nq in lots: the quantity the same-price queue of ordinary
/// orders takes (final design §2.1, §6). Its categories are 0 for nq = 0 (a
/// trade matched only against RPI liquidity serves no ordinary queue), then
/// the offset-0 quantity bins of the channel's mark law in order, then its
/// geometric tail. The learner keys its sums with `quantity_lots` and
/// `category`, publishes classes from `categories`, and the kernel builds
/// the service quantity law and its mark weights from the same classes
/// (`control::kernel::ServicePmf::joint`), reading a class only through
/// `PriceResponse::class_of`.
pub struct ClassKey;

impl ClassKey {
    /// The keyed quantity of `trade`, lots; None when the trade carries no
    /// ordinary quantity (its total quantity is never taken for it).
    pub fn quantity_lots(trade: &crate::facts::PublicTrade, lot: i64) -> Result<Option<i64>> {
        if lot <= 0 || trade.quantity <= 0 || trade.quantity % lot != 0
            || trade.normal_quantity.is_some_and(|ordinary| ordinary < 0 || ordinary % lot != 0)
        {
            return Err("aggregate trade quantity is not a lot multiple".into());
        }
        Ok(trade.normal_quantity.map(|ordinary| ordinary / lot))
    }

    /// The category of a keyed quantity under `marks`; None outside every
    /// category.
    pub fn category(marks: &super::hawkes::MarkLaw, lots: i64) -> Option<usize> {
        if lots == 0 {
            return Some(0);
        }
        marks.bins.iter().position(|bin| bin.offset == 0 && bin.lower <= lots && lots <= bin.upper)
            .or_else(|| (lots >= marks.tail_start && marks.tail_offset == 0).then_some(marks.bins.len()))
            .map(|index| index + 1)
    }

    /// (lower bound in lots, category) of every category of `marks`, in
    /// increasing quantity.
    pub fn categories(marks: &super::hawkes::MarkLaw) -> Vec<(i64, usize)> {
        let mut categories: Vec<(i64, usize)> = marks.bins.iter().enumerate()
            .filter(|(_, bin)| bin.offset == 0).map(|(index, bin)| (bin.lower, index + 1)).collect();
        if marks.tail_offset == 0 {
            categories.push((marks.tail_start, marks.bins.len() + 1));
        }
        categories.push((0, 0));
        categories.sort_unstable();
        categories
    }

    /// Quantity support of one ordinary-service class. A tail has no finite
    /// upper endpoint; `None` as the class index is reserved for an
    /// unclassified ordinary quantity and is not the zero-service class.
    pub fn interval(marks: &super::hawkes::MarkLaw, category: usize) -> Option<(i64, Option<i64>)> {
        if category == 0 {
            return Some((0, Some(0)));
        }
        if category == marks.bins.len() + 1 {
            return (marks.tail_offset == 0).then_some((marks.tail_start, None));
        }
        let bin = marks.bins.get(category - 1)?;
        (bin.offset == 0).then_some((bin.lower, Some(bin.upper)))
    }
}

/// The published inputs of the response operator of one market law. The
/// operator itself is a function of these and the law's A and β: it is
/// built once per publication (on the Learner thread, `operator`), carried
/// in memory with the snapshot and never serialized; a value read back from
/// the WAL or a checkpoint builds it again on first use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceResponse {
    /// The market law whose channels `impacts` follows.
    pub market_parameters_sha256: String,
    pub impacts: Vec<EventImpact>,
    /// Per channel, the event marks by quantity class in increasing
    /// `lower_lots`: the joint law of an event's quantity and its price and
    /// memory marks, from which E[response · 1{S ≥ x}] follows.
    pub classes: Vec<Vec<QuantityImpact>>,
    /// Per channel, the conditional joint law of full Hawkes quantity and
    /// identified ordinary service quantity. Older publications leave this
    /// empty and cannot seed the multi-event K3 producer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joint_classes: Vec<Vec<JointQuantityImpact>>,
    /// The response horizon L, seconds: the operating horizon remaining at
    /// publication. Every cut under this publication reads the potential
    /// Ψ(L; h) at this one L, at both ends of every row, so within a
    /// publication the potential is a function of the state alone. The next
    /// publication has a shorter L′: the potential of the same state then
    /// differs by Ψ(L′; h) − Ψ(L; h) = −cᵀe^{DL′}Φ(L − L′)h, which no row
    /// books. It is negligible while L′ is many memory lifetimes and is not
    /// near the operating end, where Ψ(L′; ·) itself goes to zero: there the
    /// terminal potential (`potential_ticks` at the terminal cut, under the
    /// publication then in force) is what returns wealth to the Official
    /// Mark.
    pub maximum_seconds: f64,
    /// Prospective scores of the responses installed before this one for
    /// the same law, by interval length; empty before the first scored
    /// interval.
    pub prospective: Vec<ResponseScore>,
    #[serde(skip)]
    operator: CachedOperator,
}

#[derive(Clone, Default)]
struct CachedOperator(OnceLock<std::result::Result<Arc<ResponseOperator>, String>>);

impl PartialEq for CachedOperator {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for CachedOperator {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.get() {
            Some(Ok(operator)) => write!(formatter, "ResponseOperator({} nodes, defect {:e})",
                operator.nodes.len(), operator.defect),
            Some(Err(reason)) => write!(formatter, "ResponseOperator(unavailable: {reason})"),
            None => formatter.write_str("ResponseOperator(absent)"),
        }
    }
}

impl PriceResponse {
    pub fn new(
        market_parameters_sha256: String, impacts: Vec<EventImpact>, classes: Vec<Vec<QuantityImpact>>,
        joint_classes: Vec<Vec<JointQuantityImpact>>, maximum_seconds: f64,
    ) -> Result<Self> {
        let response = Self {
            market_parameters_sha256, impacts, classes, joint_classes, maximum_seconds, prospective: Vec::new(),
            operator: CachedOperator::default(),
        };
        response.validate()?;
        Ok(response)
    }

    pub fn validate(&self) -> Result<()> {
        if self.market_parameters_sha256.len() != 64
            || !self.market_parameters_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            || self.impacts.is_empty()
            || !(self.maximum_seconds.is_finite() && self.maximum_seconds > 0.0)
            || self.impacts.iter().any(|impact| !(impact.weight > 0.0 && impact.weight.is_finite())
                || !(impact.jump_weight > 0.0 && impact.jump_weight.is_finite())
                || !(impact.effective_jump_events > 0.0 && impact.effective_jump_events.is_finite())
                || !(impact.shared_node_weight >= 0.0 && impact.shared_node_weight.is_finite())
                || !(impact.class_forecast_weight >= 0.0 && impact.class_forecast_weight.is_finite())
                || !(impact.class_log_likelihood <= 0.0 && impact.class_frequency_log_likelihood <= 0.0)
                || !(impact.excitation_strength > 0.0 && impact.excitation_strength < 1.0)
                || !impact.jump_ticks.is_finite()
                || !(impact.jump_ticks_squared.is_finite() && impact.jump_ticks_squared >= 0.0))
            || self.classes.len() != self.impacts.len()
            // The classes partition the trades of their channel: their
            // weights, and their attributed weights, sum to the channel's to
            // the rounding of the sum.
            || self.classes.iter().zip(&self.impacts).any(|(classes, impact)| {
                let rounding = f64::EPSILON * (classes.len() as f64 + 1.0);
                let weight: f64 = classes.iter().map(|class| class.weight).sum();
                let jump_weight: f64 = classes.iter().map(|class| class.jump_weight).sum();
                (weight - impact.weight).abs() > impact.weight * rounding
                    || (jump_weight - impact.jump_weight).abs() > impact.jump_weight * rounding
            })
            || self.classes.iter().any(|classes| classes.is_empty()
                || classes.windows(2).any(|pair| pair[0].lower_lots >= pair[1].lower_lots)
                || classes.iter().any(|class| class.tilt.len() != classes[0].tilt.len()
                    || class.tilt.iter().any(|value| !value.is_finite()))
                || classes.iter().any(|class| class.lower_lots < 0
                    || !(class.weight > 0.0 && class.weight.is_finite())
                    || !(class.jump_weight >= 0.0 && class.jump_weight.is_finite())
                    || (class.jump_weight == 0.0 && (class.jump_ticks != 0.0 || class.jump_ticks_squared != 0.0))
                    || !(class.effective_jump_events >= 0.0 && class.effective_jump_events.is_finite())
                    || !(class.touch_weight >= 0.0 && class.touch_weight.is_finite())
                    || !(class.touch_changed_weight >= 0.0 && class.touch_changed_weight <= class.touch_weight)
                    || !(class.mean_lots.is_finite() && class.mean_lots >= class.lower_lots as f64)
                    || !(class.excitation_strength > 0.0 && class.excitation_strength < 1.0)
                    || !class.jump_ticks.is_finite()
                    || !(class.jump_ticks_squared.is_finite() && class.jump_ticks_squared >= 0.0)
                    || !(class.forecast_weight.is_finite() && class.forecast_weight >= 0.0)
                    || !class.forecast_error_ticks.is_finite()
                    || !(class.forecast_error_ticks_squared.is_finite() && class.forecast_error_ticks_squared >= 0.0)))
            || (!self.joint_classes.is_empty()
                && (self.joint_classes.len() != self.impacts.len()
                    || self.joint_classes.iter().any(|classes| {
                        classes.windows(2).any(|pair| {
                                (pair[0].total_lower_lots, pair[0].ordinary_lower_lots)
                                    >= (pair[1].total_lower_lots, pair[1].ordinary_lower_lots)
                            })
                            || classes.iter().any(|class| !class.valid())
                            || classes.windows(2).filter(|pair| {
                                pair[0].total_lower_lots == pair[1].total_lower_lots
                            }).any(|pair| {
                                pair[0].total_upper_lots != pair[1].total_upper_lots
                            })
                    })))
            || self.prospective.iter().any(|score| !score.valid())
        {
            return Err("invalid conditional price response inputs".into());
        }
        Ok(())
    }

    /// P(class | channel, z) of each class of `channel`, in `classes` order:
    /// the conditional class law at the baseline covariates `features`.
    /// None without the channel, or when `features` does not match the
    /// classes' tilts.
    pub fn class_probabilities(&self, channel: usize, features: &[f64]) -> Option<Vec<f64>> {
        let classes = self.classes.get(channel)?;
        if classes.iter().any(|class| class.tilt.len() != features.len()) {
            return None;
        }
        let weights: Vec<f64> = classes.iter().map(|class| class.weight).collect();
        let linear: Vec<f64> = classes.iter()
            .map(|class| class.tilt.iter().zip(features).map(|(a, b)| a * b).sum())
            .collect();
        let mut probabilities = Vec::with_capacity(classes.len());
        super::online::tilted_probabilities(&weights, &linear, &mut probabilities)?;
        Some(probabilities)
    }

    /// The class of `channel` whose category starts at the keyed quantity
    /// `lower_lots` (`ClassKey::categories`); None when that category has no
    /// observed event.
    pub fn class_of(&self, channel: usize, lower_lots: i64) -> Option<&QuantityImpact> {
        self.classes.get(channel)?.iter().find(|class| class.lower_lots == lower_lots)
    }

    /// Conditional ordinary-quantity classes within one Hawkes total-mark
    /// category, with the class tilt evaluated at the current covariates.
    pub fn joint_class_probabilities(
        &self,
        channel: usize,
        total_lower_lots: i64,
        features: &[f64],
    ) -> Option<Vec<(&JointQuantityImpact, f64)>> {
        let classes: Vec<_> = self.joint_classes.get(channel)?.iter()
            .filter(|class| class.total_lower_lots == total_lower_lots)
            .collect();
        if classes.is_empty() || features.iter().any(|value| !value.is_finite())
            || classes.iter().any(|class| !class.tilt.is_empty() && class.tilt.len() != features.len())
        {
            return None;
        }
        let weights: Vec<_> = classes.iter().map(|class| class.weight).collect();
        let linear: Vec<_> = classes.iter().map(|class| {
            class.tilt.iter().zip(features).map(|(a, b)| a * b).sum()
        }).collect();
        let mut probabilities = Vec::with_capacity(classes.len());
        super::online::tilted_probabilities(&weights, &linear, &mut probabilities)?;
        Some(classes.into_iter().zip(probabilities).collect())
    }

    /// Aligned observation shares conditional on one exact total quantity.
    /// The same denominator covers attributed, unattributed, and untracked
    /// observations. The residual receives the unassigned share. These
    /// intervals enclose rounding of the empirical submeasure, whose
    /// out-of-sample use requires a separate prediction-error assessment.
    pub(crate) fn aligned_trade_shares(
        &self,
        channel: usize,
        total_lots: i64,
        keep: impl Fn(&AlignedTradeMark) -> bool,
        work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<AlignedTradeShares> {
        let one = Interval::point(1.0);
        let zero = Interval::point(0.0);
        let mut result = AlignedTradeShares { marks: Vec::new(), unresolved: one };
        let Some(classes) = self.joint_classes.get(channel) else {
            return Ok(result);
        };
        work.charge(classes.len())?;
        let mut denominator = zero;
        let mut attributed = zero;
        let mut kept = zero;
        for class in classes.iter().filter(|class| class.contains_total(total_lots)) {
            if !class.tilt.is_empty() {
                return Ok(AlignedTradeShares { marks: Vec::new(), unresolved: one });
            }
            work.charge(class.quantity_weights.len().saturating_add(class.aligned_marks.len()))?;
            denominator = denominator.add(class.total_weight_upper(total_lots)?)?;
            let first = class.aligned_marks.partition_point(|(mark, _)| mark.total_lots < total_lots);
            let end = class.aligned_marks.partition_point(|(mark, _)| mark.total_lots <= total_lots);
            for &(mark, weight) in &class.aligned_marks[first..end] {
                if mark.event_offset_ms != Some(0) {
                    continue;
                }
                let weight = Interval::point(weight);
                attributed = attributed.add(weight)?;
                if keep(&mark) {
                    kept = kept.add(weight)?;
                    if result.marks.len() == result.marks.capacity() {
                        let additional = result.marks.capacity().max(1);
                        crate::control::inventory::reserve_solver_items::<(AlignedTradeMark, Interval)>(work, additional)?;
                        result.marks.reserve_exact(additional);
                    }
                    result.marks.push((mark, weight));
                }
            }
        }
        if result.marks.is_empty() {
            return Ok(result);
        }
        // Discounted summaries are accumulated separately. Attributed
        // observations are part of the denominator even if their stored
        // total slightly exceeds the reported observation weight.
        let denominator = denominator.max(attributed);
        for (_, weight) in &mut result.marks {
            *weight = weight.div_positive(denominator)?.probability()?;
        }
        result.unresolved = one.sub(kept.div_positive(denominator)?.probability()?)?.probability()?;
        Ok(result)
    }

    /// Ψ(L; h) = cᵀΦ(L)h in ticks: the potential the prediction price
    /// M̃ = mid + Ψ(L; h) adds to the BBO mid at Hawkes memory `memory_h`
    /// (h[channel][decay], the coordinates of `hawkes::Memory::h`), under
    /// `law`. The terminal potential of design §8 is
    /// Φ(s_T) = u·q_T·(mid_T + Ψ(L; h_T) − M_T) with this value at the
    /// terminal cut.
    pub fn potential_ticks(&self, law: &Parameters, memory_h: &[Vec<f64>]) -> Result<f64> {
        let operator = self.operator(law)?;
        let potential = operator.decayed(operator.horizon_row(), memory_h, &law.beta, 0.0)?;
        if !potential.is_finite() {
            return Err("conditional price response overflow".into());
        }
        Ok(potential)
    }

    /// Calendar-time representative of the local affine closure. The installed
    /// law certifies sum_k A_ijk as a conditional dominator (g <= 1).
    /// Freeze the same channel mean jumps used in the response generator.
    pub fn representative_memory(&self, law: &Parameters, features: &[f64]) -> Result<Vec<Vec<f64>>> {
        let n = law.channels.len();
        if n == 0 || self.impacts.len() != n || law.excitation.len() != n {
            return Err("conditional memory channel dimension".into());
        }
        let baseline = law.baseline(features)?;
        let mut rates = baseline.clone();
        let mut marked_branching = Vec::with_capacity(n);
        let mut marked_dominator = Vec::with_capacity(n);
        for row in &law.excitation {
            if row.len() != n {
                return Err("conditional memory excitation dimension".into());
            }
            let mut branching_row = Vec::with_capacity(n);
            let mut dominator_row = Vec::with_capacity(n);
            for (parent, coefficients) in row.iter().enumerate() {
                let gain = self.impacts[parent].excitation_strength;
                if coefficients.len() != law.beta.len()
                    || !(gain.is_finite() && (0.0..1.0).contains(&gain))
                {
                    return Err("invalid conditional memory mark mean".into());
                }
                let mut coefficient_sum = 0.0;
                let mut upper_marked_sum = 0.0;
                for &coefficient in coefficients {
                    if !(coefficient.is_finite() && coefficient >= 0.0) {
                        return Err("invalid conditional memory excitation".into());
                    }
                    coefficient_sum += coefficient;
                    upper_marked_sum = super::numeric::nonnegative_add_upper(
                        upper_marked_sum,
                        super::numeric::nonnegative_product_upper(coefficient, gain)?,
                    )?;
                }
                branching_row.push(coefficient_sum * gain);
                dominator_row.push(upper_marked_sum);
            }
            marked_branching.push(branching_row);
            marked_dominator.push(dominator_row);
        }
        // Certify the actual independent-mark branching matrix B̄_ij =
        // Σ_k A_ijk E[g_j]. Parameters also carry the stronger unmarked
        // dominator because 0 ≤ g < 1, but this check binds the representative
        // solve to the marks used by its local affine closure.
        super::numeric::stability_certificate(&marked_dominator, 0.0, 10_000)?;
        let mut system = marked_branching
            .iter()
            .enumerate()
            .map(|(i, row)| {
                row.iter()
                    .enumerate()
                    .map(|(j, &value)| f64::from(i == j) - value)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let original = system.clone();
        for k in 0..n {
            let pivot = system[k][k];
            if !(pivot > 0.0 && pivot.is_finite()) { return Err("invalid marked branching pivot".into()) }
            let (upper, lower) = system.split_at_mut(k + 1);
            for (i, row) in lower.iter_mut().enumerate() {
                let factor = row[k] / pivot;
                for j in k + 1..n { row[j] -= factor * upper[k][j]; }
                rates[k + 1 + i] -= factor * rates[k];
            }
        }
        for k in (0..n).rev() {
            let rest: f64 = system[k][k + 1..].iter().zip(&rates[k + 1..]).map(|(a, x)| a*x).sum();
            rates[k] = (rates[k] - rest) / system[k][k];
            if !(rates[k].is_finite() && rates[k] >= 0.0) { return Err("invalid representative event rate".into()) }
        }
        for (row, &rhs) in original.iter().zip(&baseline) {
            let (value, scale) = row.iter().zip(&rates).fold((0.0, rhs.abs()), |(value, scale), (&a, &x)| {
                let term = a * x;
                (value + term, scale + term.abs())
            });
            if !scale.is_finite() || (value - rhs).abs() > 8.0 * n as f64 * f64::EPSILON * scale {
                return Err("representative memory solve failed its residual check".into());
            }
        }
        Ok(rates.iter().zip(&self.impacts).map(|(rate, impact)|
            vec![rate * impact.excitation_strength; law.beta.len()]).collect())
    }

    /// Whether the numerical value of Ψ(L; h) at memory `memory_h` is
    /// accurate enough to use. Its numerical error estimate (the difference
    /// of two base steps, `ResponseOperator::horizon_error`) is judged
    /// against two scales, and the response does not apply only when it
    /// exceeds both:
    /// - its sampling standard error from the mean jumps d_i,
    ///   se(Ψ) = √(Σ_i se(d_i)² (a_iᵀΦ(L)h)²)
    ///   (the strengths ḡ_i enter D and are not propagated);
    /// - the rounding the last step of the computation alone can leave
    ///   (`ResponseOperator::horizon_rounding`): a difference below it is
    ///   not evidence of a numerical error, even when se(Ψ) is zero (every
    ///   observed jump of a channel equal).
    /// Unknown while a channel's mean jump has no standard error (at most
    /// one effective event).
    pub fn numerical_check(&self, law: &Parameters, memory_h: &[Vec<f64>]) -> Result<()> {
        let operator = self.operator(law)?;
        let error = operator.decayed(&operator.horizon_error, memory_h, &law.beta, 0.0)?;
        let mut variance = 0.0;
        for (impact, row) in self.impacts.iter().zip(&operator.channel_rows) {
            let standard_error = impact.jump_standard_error().ok_or(
                "Unknown: a mean price jump has no standard error (at most one effective event)")?;
            let response = operator.decayed(row, memory_h, &law.beta, 0.0)?;
            variance += standard_error * standard_error * response * response;
        }
        let sampling = variance.sqrt();
        if !(error.is_finite() && sampling.is_finite()) {
            return Err("conditional price response numerical check overflow".into());
        }
        let rounding = operator.decayed(&operator.horizon_rounding, memory_h, &law.beta, 0.0)?;
        if error > sampling && error > rounding {
            return Err(format!(
                "numerical error of the price potential {error:e} ticks exceeds its sampling standard error {sampling:e} ticks and the rounding of its last step {rounding:e} ticks (operator defect {:e})",
                operator.defect,
            ));
        }
        Ok(())
    }

    /// The operator of these inputs under `law`, which must be the law
    /// `market_parameters_sha256` names (the caller holds that identity).
    /// Built at most once per value; a failed build is kept as well.
    pub fn operator(&self, law: &Parameters) -> Result<Arc<ResponseOperator>> {
        if self.operator.0.get().is_none()
            && super::controller::fingerprint(law)? != self.market_parameters_sha256
        {
            return Err("conditional price response belongs to another Hawkes parameter version".into());
        }
        self.operator.0.get_or_init(|| {
            ResponseOperator::build(law, &self.impacts, self.maximum_seconds).map(Arc::new)
        }).clone()
    }
}

struct Node {
    /// e^{Dv}, row-major.
    propagator: Vec<f64>,
    /// cᵀΦ(v), ticks.
    response: Vec<f64>,
}

/// cᵀ∫₀ᵛe^{Ds}ds on the dyadic nodes v₀2^m, with D and c for the remainder
/// below v₀. Coordinates are (channel j, decay k) ↦ j·K + k.
pub struct ResponseOperator {
    dimension: usize,
    decays: usize,
    step_seconds: f64,
    nodes: Vec<Node>,
    drift: Vec<f64>,
    price: Vec<f64>,
    maximum_seconds: f64,
    /// max |DΦ(v) − e^{Dv} + I| over the nodes.
    pub defect: f64,
    /// |cᵀΦ(L) − cᵀΦ̂(L)| by coordinate, Φ̂ the same integral computed from
    /// a base step half as long (one more doubling): the numerical error
    /// estimate of `horizon_row`.
    horizon_error: Vec<f64>,
    /// γ_n·Σ_i |c_i|(|Φ(L)_ik| + |Φ̂(L)_ik|) by coordinate, γ_n = nu/(1 − nu)
    /// with u the unit roundoff and n the dimension: Higham's bound on the
    /// rounding of the final inner product cᵀΦ in each of the two
    /// computations. It bounds only that last step: the rounding carried
    /// into Φ through the Taylor sum and the doublings is not bounded here
    /// (an a-priori bound would run the same recursion on |D|, whose
    /// exponential over L is vacuous), so it is a floor below which a
    /// difference says nothing, not a bound on the whole error.
    horizon_rounding: Vec<f64>,
    /// a_iᵀΦ(L) for each event channel i, a_i = A_i flattened: the response
    /// of a unit price jump of channel i, by memory coordinate.
    channel_rows: Vec<Vec<f64>>,
}

/// e^{Dv} and Φ(v) = ∫₀ᵛ e^{Ds}ds at v = step·2^m, m = 0..=doublings, with
/// the defect max |DΦ − e^{Dv} + I| over the nodes.
fn dyadic(drift: &[f64], n: usize, step_seconds: f64, doublings: usize) -> Result<(Vec<(Vec<f64>, Vec<f64>)>, f64)> {
    // Taylor sums at the base step: E = Σ (Dv₀)^r/r!, Φ = v₀ Σ (Dv₀)^r/(r+1)!.
    let scaled: Vec<f64> = drift.iter().map(|value| value * step_seconds).collect();
    let mut identity = vec![0.0; n * n];
    for i in 0..n {
        identity[i * n + i] = 1.0;
    }
    let mut term = identity.clone();
    let mut propagator = identity.clone();
    let mut integral = identity.clone();
    let mut converged = false;
    for order in 1..=64u32 {
        term = multiply(&term, &scaled, n);
        let inverse = 1.0 / f64::from(order);
        term.iter_mut().for_each(|value| *value *= inverse);
        let mut changed = false;
        for index in 0..n * n {
            let before = (propagator[index], integral[index]);
            propagator[index] += term[index];
            integral[index] += term[index] / f64::from(order + 1);
            changed |= before != (propagator[index], integral[index]);
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        return Err("conditional price response Taylor series did not converge".into());
    }
    integral.iter_mut().for_each(|value| *value *= step_seconds);
    let mut nodes = Vec::with_capacity(doublings + 1);
    let mut defect = 0.0_f64;
    for level in 0..=doublings {
        let product = multiply(drift, &integral, n);
        for index in 0..n * n {
            defect = defect.max((product[index] - propagator[index] + identity[index]).abs());
        }
        if propagator.iter().chain(&integral).any(|value| !value.is_finite()) || !defect.is_finite() {
            return Err("conditional price response overflow".into());
        }
        if level < doublings {
            let carried = multiply(&propagator, &integral, n);
            let next: Vec<f64> = integral.iter().zip(carried).map(|(value, add)| value + add).collect();
            let squared = multiply(&propagator, &propagator, n);
            nodes.push((std::mem::replace(&mut propagator, squared), std::mem::replace(&mut integral, next)));
        } else {
            nodes.push((std::mem::take(&mut propagator), std::mem::take(&mut integral)));
        }
    }
    Ok((nodes, defect))
}

fn multiply(a: &[f64], b: &[f64], n: usize) -> Vec<f64> {
    let mut out = vec![0.0; n * n];
    for i in 0..n {
        for k in 0..n {
            let x = a[i * n + k];
            if x == 0.0 {
                continue;
            }
            for j in 0..n {
                out[i * n + j] += x * b[k * n + j];
            }
        }
    }
    out
}

/// xᵀM for a row vector x.
fn row_times(x: &[f64], matrix: &[f64], n: usize, out: &mut [f64]) {
    out.fill(0.0);
    for (i, &value) in x.iter().enumerate() {
        if value == 0.0 {
            continue;
        }
        for j in 0..n {
            out[j] += value * matrix[i * n + j];
        }
    }
}

impl ResponseOperator {
    fn build(law: &Parameters, impacts: &[EventImpact], maximum_seconds: f64) -> Result<Self> {
        let channels = law.channels.len();
        let decays = law.beta.len();
        let n = channels.checked_mul(decays).filter(|n| *n > 0).ok_or("empty response dimension")?;
        if impacts.len() != channels
            || law.excitation.len() != channels
            || law.excitation.iter().any(|row| row.len() != channels || row.iter().any(|a| a.len() != decays))
            || !(maximum_seconds.is_finite() && maximum_seconds > 0.0)
        {
            return Err("conditional price response does not match the market law".into());
        }
        let mut drift = vec![0.0; n * n];
        let mut price = vec![0.0; n];
        for j in 0..channels {
            for k in 0..decays {
                let row = j * decays + k;
                drift[row * n + row] -= law.beta[k];
                let gain = law.beta[k] * impacts[j].excitation_strength;
                for parent in 0..channels {
                    for basis in 0..decays {
                        drift[row * n + parent * decays + basis] += gain * law.excitation[j][parent][basis];
                    }
                }
            }
        }
        for (i, impact) in impacts.iter().enumerate() {
            for parent in 0..channels {
                for basis in 0..decays {
                    price[parent * decays + basis] += impact.jump_ticks * law.excitation[i][parent][basis];
                }
            }
        }
        let row_norm = (0..n).map(|i| (0..n).map(|j| drift[i * n + j].abs()).sum::<f64>()).fold(0.0, f64::max);
        let column_norm = (0..n).map(|j| (0..n).map(|i| drift[i * n + j].abs()).sum::<f64>()).fold(0.0, f64::max);
        let norm = row_norm.max(column_norm);
        if !(norm.is_finite() && norm > 0.0) || price.iter().any(|value| !value.is_finite()) {
            return Err("conditional price response generator is not finite".into());
        }
        // Smallest dyadic refinement with ‖D‖v₀ ≤ 1/2.
        let mut doublings = 0usize;
        let mut step_seconds = maximum_seconds;
        while norm * step_seconds > 0.5 {
            step_seconds *= 0.5;
            doublings += 1;
            if doublings > 1000 {
                return Err("conditional price response horizon exceeds the dyadic refinement".into());
            }
        }
        let (dyadic_nodes, defect) = dyadic(&drift, n, step_seconds, doublings)?;
        let (_, horizon) = dyadic_nodes.last().ok_or("conditional price response has no node")?;
        let mut coarse = vec![0.0; n];
        row_times(&price, horizon, n, &mut coarse);
        // The same horizon from a base step half as long.
        let (refined, _) = dyadic(&drift, n, step_seconds / 2.0, doublings + 1)?;
        let (_, refined_horizon) = refined.last().ok_or("conditional price response has no node")?;
        let mut fine = vec![0.0; n];
        row_times(&price, refined_horizon, n, &mut fine);
        let horizon_error: Vec<f64> = coarse.iter().zip(&fine).map(|(a, b)| (a - b).abs()).collect();
        let unit_roundoff = f64::EPSILON / 2.0;
        let gamma = n as f64 * unit_roundoff / (1.0 - n as f64 * unit_roundoff);
        let magnitude: Vec<f64> = price.iter().map(|value| value.abs()).collect();
        let absolute = |integral: &[f64]| {
            let integral: Vec<f64> = integral.iter().map(|value| value.abs()).collect();
            let mut row = vec![0.0; n];
            row_times(&magnitude, &integral, n, &mut row);
            row
        };
        let horizon_rounding: Vec<f64> = absolute(horizon).iter().zip(absolute(refined_horizon))
            .map(|(coarse, fine)| gamma * (coarse + fine)).collect();
        let channel_rows = (0..channels).map(|i| {
            let flat: Vec<f64> = law.excitation[i].iter().flatten().copied().collect();
            let mut row = vec![0.0; n];
            row_times(&flat, horizon, n, &mut row);
            row
        }).collect::<Vec<_>>();
        if horizon_error.iter().chain(&horizon_rounding).chain(channel_rows.iter().flatten()).any(|value| !value.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        let nodes = dyadic_nodes.into_iter().map(|(propagator, integral)| {
            let mut response = vec![0.0; n];
            row_times(&price, &integral, n, &mut response);
            Node { propagator, response }
        }).collect();
        Ok(Self {
            dimension: n, decays, step_seconds, nodes, drift, price, maximum_seconds, defect,
            horizon_error, horizon_rounding, channel_rows,
        })
    }

    pub fn dimension(&self) -> usize {
        self.dimension
    }

    /// cᵀΦ(L) at the horizon L the operator was built for: its last node.
    pub fn horizon_row(&self) -> &[f64] {
        self.nodes.last().map_or(&[], |node| node.response.as_slice())
    }

    /// cᵀΦ(seconds) into `out` (ticks·s per unit of memory, by coordinate).
    /// Unknown beyond the cached horizon.
    pub fn response_row(&self, seconds: f64, out: &mut [f64]) -> Result<()> {
        let n = self.dimension;
        if out.len() != n || !(seconds.is_finite() && seconds >= 0.0)
            || seconds > self.maximum_seconds * (1.0 + 4.0 * f64::EPSILON)
        {
            return Err("Unknown: conditional price response requested outside its cached horizon".into());
        }
        let largest = 1u128 << (self.nodes.len() - 1).min(120);
        let whole = ((seconds / self.step_seconds).floor() as u128).min(largest);
        let remainder = (seconds - whole as f64 * self.step_seconds).clamp(0.0, self.step_seconds);
        // cᵀΦ(r) = Σ_{m≥0} r^{m+1} cᵀD^m/(m+1)!, with ‖D‖r ≤ 1/2.
        let mut term: Vec<f64> = self.price.iter().map(|value| value * remainder).collect();
        out.copy_from_slice(&term);
        let mut next = vec![0.0; n];
        if remainder > 0.0 {
            for order in 1..=64u32 {
                row_times(&term, &self.drift, n, &mut next);
                let scale = remainder / f64::from(order + 1);
                let mut changed = false;
                for index in 0..n {
                    term[index] = next[index] * scale;
                    let before = out[index];
                    out[index] += term[index];
                    changed |= before != out[index];
                }
                if !changed {
                    break;
                }
            }
        }
        // Φ(a + b) = Φ(b) + Φ(a)e^{Db} over the binary digits of `whole`.
        for (level, node) in self.nodes.iter().enumerate() {
            if level < 128 && whole >> level & 1 == 1 {
                row_times(out, &node.propagator, n, &mut next);
                for index in 0..n {
                    out[index] = node.response[index] + next[index];
                }
            }
        }
        if out.iter().any(|value| !value.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        Ok(())
    }

    /// rowᵀe^{D·seconds} into `out`: with `row` = cᵀΦ(L), the response
    /// cᵀΦ(L)e^{Dv} that transports a difference between two initial
    /// memories under the same closed affine law. For absolute memory the
    /// immigration term must also be included, for example by centering at
    /// the stationary memory.
    /// Unknown beyond the cached horizon.
    pub fn propagated_row(&self, row: &[f64], seconds: f64, out: &mut [f64]) -> Result<()> {
        let n = self.dimension;
        if row.len() != n || out.len() != n || !(seconds.is_finite() && seconds >= 0.0)
            || seconds > self.maximum_seconds * (1.0 + 4.0 * f64::EPSILON)
        {
            return Err("Unknown: conditional price response requested outside its cached horizon".into());
        }
        let largest = 1u128 << (self.nodes.len() - 1).min(120);
        let whole = ((seconds / self.step_seconds).floor() as u128).min(largest);
        let remainder = (seconds - whole as f64 * self.step_seconds).clamp(0.0, self.step_seconds);
        // xᵀe^{Dr} = Σ_{m≥0} r^m xᵀD^m/m!, with ‖D‖r ≤ 1/2.
        let mut term = row.to_vec();
        out.copy_from_slice(row);
        let mut next = vec![0.0; n];
        if remainder > 0.0 {
            for order in 1..=64u32 {
                row_times(&term, &self.drift, n, &mut next);
                let scale = remainder / f64::from(order);
                let mut changed = false;
                for index in 0..n {
                    term[index] = next[index] * scale;
                    let before = out[index];
                    out[index] += term[index];
                    changed |= before != out[index];
                }
                if !changed {
                    break;
                }
            }
        }
        // e^{D(a+b)} = e^{Da}e^{Db} over the binary digits of `whole`.
        for (level, node) in self.nodes.iter().enumerate() {
            if level < 128 && whole >> level & 1 == 1 {
                row_times(out, &node.propagator, n, &mut next);
                out.copy_from_slice(&next);
            }
        }
        if out.iter().any(|value| !value.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        Ok(())
    }

    /// Σ_jk row_(jk) e^{−β_k elapsed} h_jk: the response of the memory `h`
    /// after `elapsed` seconds without an event.
    pub fn decayed(&self, row: &[f64], h: &[Vec<f64>], beta: &[f64], elapsed: f64) -> Result<f64> {
        if beta.len() != self.decays || h.len() * self.decays != self.dimension
            || h.iter().any(|channel| channel.len() != self.decays) || row.len() != self.dimension
        {
            return Err("conditional price response memory dimension".into());
        }
        let mut total = 0.0;
        for (k, &decay) in beta.iter().enumerate() {
            let factor = (-decay * elapsed).exp();
            for (j, channel) in h.iter().enumerate() {
                total += row[j * self.decays + k] * factor * channel[k];
            }
        }
        Ok(total)
    }

    /// Σ_k row_(channel,k) β_k: the response of the memory jump of one
    /// event of `channel` with unit excitation strength.
    pub fn excited(&self, row: &[f64], channel: usize, beta: &[f64]) -> Result<f64> {
        let start = channel.checked_mul(self.decays).filter(|start| start + self.decays <= row.len())
            .ok_or("conditional price response channel")?;
        Ok(beta.iter().zip(&row[start..start + self.decays]).map(|(decay, value)| decay * value).sum())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::hawkes::{Channel, EventKind, MarkLaw};

    fn law(beta: Vec<f64>, excitation: Vec<Vec<Vec<f64>>>) -> Parameters {
        let channel = |kind| Channel {
            kind, cap: 1.0, weights: vec![0.0], mark_scale: 10.0,
            marks: MarkLaw { bins: vec![], tail_start: 1, tail_probability: 1.0, tail_success: 0.5, tail_offset: 0 },
        };
        let kinds = [EventKind::ConsumeAsk, EventKind::ConsumeBid];
        Parameters { beta, channels: excitation.iter().enumerate().map(|(i, _)| channel(kinds[i])).collect(), excitation }
    }

    fn impact(strength: f64, jump: f64) -> EventImpact {
        EventImpact {
            weight: 10.0, excitation_strength: strength, jump_weight: 10.0, effective_jump_events: 10.0,
            jump_ticks: jump, jump_ticks_squared: jump * jump, shared_node_weight: 0.0,
            class_forecast_weight: 0.0, class_log_likelihood: 0.0, class_frequency_log_likelihood: 0.0,
        }
    }

    /// One channel, one decay: D = −β(1 − ḡa), c = d·a, so
    /// cᵀΦ(v) = d·a·(1 − e^{Dv})/(−D).
    #[test]
    fn scalar_response_matches_closed_form() {
        let (beta, a, g, d) = (3.0, 0.6, 0.5, -0.4);
        let operator = ResponseOperator::build(&law(vec![beta], vec![vec![vec![a]]]), &[impact(g, d)], 40.0).unwrap();
        let rate = -beta * (1.0 - g * a);
        for seconds in [0.0, 1e-4, 0.013, 0.7, 5.0, 39.9, 40.0] {
            let mut row = [0.0];
            operator.response_row(seconds, &mut row).unwrap();
            let exact = d * a * (rate * seconds).exp_m1() / rate;
            assert!((row[0] - exact).abs() <= 1e-12 * exact.abs().max(1e-12), "{seconds}: {} vs {exact}", row[0]);
        }
        assert!(operator.defect < 1e-12);
    }

    /// Two channels, two decays against direct RK4 integration of
    /// y' = Dy + x, y(0) = 0, whose value at v is Φ(v)x.
    #[test]
    fn matrix_response_matches_direct_integration() {
        let parameters = law(vec![0.8, 25.0], vec![
            vec![vec![0.20, 0.10], vec![0.05, 0.15]],
            vec![vec![0.04, 0.12], vec![0.25, 0.05]],
        ]);
        let impacts = [impact(0.4, 0.35), impact(0.6, -0.5)];
        let operator = ResponseOperator::build(&parameters, &impacts, 12.0).unwrap();
        let n = operator.dimension();
        let x = [0.7, 1.3, 0.2, 2.1];
        for seconds in [0.05, 1.0, 11.0] {
            let steps = 200_000;
            let dt = seconds / steps as f64;
            let f = |y: &[f64]| -> Vec<f64> {
                (0..n).map(|i| x[i] + (0..n).map(|j| operator.drift[i * n + j] * y[j]).sum::<f64>()).collect()
            };
            let mut y = vec![0.0; n];
            for _ in 0..steps {
                let k1 = f(&y);
                let k2 = f(&(0..n).map(|i| y[i] + 0.5 * dt * k1[i]).collect::<Vec<_>>());
                let k3 = f(&(0..n).map(|i| y[i] + 0.5 * dt * k2[i]).collect::<Vec<_>>());
                let k4 = f(&(0..n).map(|i| y[i] + dt * k3[i]).collect::<Vec<_>>());
                for i in 0..n {
                    y[i] += dt / 6.0 * (k1[i] + 2.0 * k2[i] + 2.0 * k3[i] + k4[i]);
                }
            }
            let direct: f64 = (0..n).map(|i| operator.price[i] * y[i]).sum();
            let mut row = vec![0.0; n];
            operator.response_row(seconds, &mut row).unwrap();
            let cached: f64 = row.iter().zip(&x).map(|(a, b)| a * b).sum();
            assert!((cached - direct).abs() <= 1e-9 * direct.abs().max(1e-9), "{seconds}: {cached} vs {direct}");
        }
    }
}
