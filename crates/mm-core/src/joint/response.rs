//! Joint marked-flow and price forecast. The state is [h, μ, 1].
//! With M = E[K], λ = μ + Ah, the drift of h_jk is
//! β_k (M E[g_j] λ_j - h_jk). Baseline relaxation follows the measured
//! Dirichlet energy of imbalance, not the frequency of book updates.
//! It does not infer causal order from feed arrival times.
//! Both live decisions and prospective scores integrate M λ on this state.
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
//! by Φ(a + b) = Φ(b) + Φ(a)e^{Db}.
use super::hawkes::Parameters;
use crate::Result;
#[cfg(test)]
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
    weight.min(super::statistics::kish_size(weight, weight_squared))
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
/// classes of the channel. The
/// marks of a class are conditioned on the class only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuantityImpact {
    pub category: usize,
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

    pub fn jump_standard_error(&self) -> Option<f64> {
        standard_error(self.jump_ticks, self.jump_ticks_squared, self.effective_jump_events)
    }
}

/// One retained aggregate print and the BBO of its own event (the
/// same-event state, the only one a mark is retained at).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlignedTradeMark {
    pub total_lots: i64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub ordinary_lots: Option<i64>,
    /// Print price minus the pre-event best price on the resting side.
    pub price_offset_ticks: i64,
    pub bid_change_ticks: i64,
    pub ask_change_ticks: i64,
    /// Raw BBO quantities in atoms before and after the response window.
    /// They constrain the transition without allocating it to FIFO service.
    #[serde(deserialize_with = "Option::deserialize")]
    pub touch_quantities: Option<TouchQuantities>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TouchQuantities {
    pub before: [i64; 2],
    pub after: [i64; 2],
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
    #[serde(deserialize_with = "Option::deserialize")]
    pub total_upper_lots: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub ordinary_lower_lots: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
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
    pub aligned_marks: Vec<(AlignedTradeMark, f64)>,
    /// Exact total-quantity frequencies, including trades without aligned quotes.
    pub quantity_weights: Vec<(i64, f64)>,
    /// Weight whose exact quantity was not retained (a quantity not
    /// tracked under a memory shortage). Together with retained quantities
    /// this accounts for the full class weight.
    pub unresolved_quantity_weight: f64,
}

// Outward rounding grows with tree depth. Linear accumulation can
// make a fully observed quantity look unidentified as the book ages.
#[cfg(test)]
fn weight_sum<T>(items: &[(T, f64)]) -> Result<Interval> {
    weight_sum_by(items, |item| item.1)
}

#[cfg(test)]
fn weight_sum_by<T>(items: &[T], value: impl Fn(&T) -> f64 + Copy) -> Result<Interval> {
    match items {
        [] => Ok(Interval::point(0.0)),
        [item] => Ok(Interval::point(value(item))),
        _ => {
            let (left, right) = items.split_at(items.len() / 2);
            weight_sum_by(left, value)?.add(weight_sum_by(right, value)?)
        }
    }
}

impl JointQuantityImpact {
    fn contains_total(&self, lots: i64) -> bool {
        lots >= self.total_lower_lots && self.total_upper_lots.is_none_or(|hi| lots <= hi)
    }


    /// The first condition this class fails, by name.
    fn failure(&self) -> Option<&'static str> {
        let ordinary_valid = match (self.ordinary_lower_lots, self.ordinary_upper_lots) {
            (None, upper) => upper.is_none(),
            (Some(lower), upper) => {
                lower >= 0 && upper.is_none_or(|upper| upper >= lower)
                    && self.total_upper_lots.is_none_or(|total| upper.is_some_and(|upper| upper <= total))
            }
        };
        let checks: [(bool, &'static str); 17] = [
            (self.total_lower_lots > 0, "total lower lots"),
            (self.total_upper_lots.is_none_or(|upper| upper >= self.total_lower_lots), "total upper lots"),
            (ordinary_valid, "ordinary lots"),
            (self.weight.is_finite() && self.weight > 0.0, "weight"),
            (self.tilt.iter().all(|value| value.is_finite()), "tilt"),
            (self.excitation_strength > 0.0 && self.excitation_strength <= 1.0, "excitation strength"),
            (self.jump_weight == self.touch_weight, "jump weight differs from touch weight"),
            (self.touch_weight >= 0.0 && self.touch_weight <= self.weight, "touch weight above weight"),
            (self.touch_changed_weight >= 0.0 && self.touch_changed_weight <= self.touch_weight, "touch changed weight above touch weight"),
            (self.jump_ticks.is_finite() && self.jump_ticks_squared.is_finite() && self.jump_ticks_squared >= 0.0, "jump ticks"),
            (self.unresolved_quantity_weight.is_finite() && self.unresolved_quantity_weight >= 0.0, "unresolved quantity weight"),
            (self.quantity_weights.windows(2).all(|pair| pair[0].0 < pair[1].0), "quantity weights out of order"),
            (self.quantity_weights.iter().all(|&(lots, weight)| {
                self.contains_total(lots) && weight.is_finite() && weight > 0.0
            }), "quantity weight entry"),
            ({
                let represented = self.quantity_weights.iter().map(|entry| entry.1).sum::<f64>() + self.unresolved_quantity_weight;
                represented == self.weight
            }, "quantity ledger differs from class weight"),
            (self.aligned_marks.windows(2).all(|pair| pair[0].0 < pair[1].0), "aligned marks out of order"),
            (self.aligned_marks.iter().all(|(mark, weight)| {
                *weight > 0.0 && weight.is_finite()
                    && mark.total_lots >= self.total_lower_lots
                    && self.total_upper_lots.is_none_or(|upper| mark.total_lots <= upper)
                    && mark.touch_quantities.is_none_or(|depth| {
                        depth.before.into_iter().chain(depth.after).all(|quantity| quantity > 0)
                    })
                    && match (mark.ordinary_lots, self.ordinary_lower_lots) {
                        (None, None) => true,
                        (Some(lots), Some(lower)) => {
                            lots >= lower && lots <= mark.total_lots
                                && self.ordinary_upper_lots.is_none_or(|upper| lots <= upper)
                        }
                        _ => false,
                    }
            }), "aligned mark entry"),
            // Match the ledger's lot order and partition. Adding nonnegative
            // residuals to either bucket cannot lower its accumulated mass.
            ({
                let mut touched = 0.;
                let mut changed = 0.;
                let mut quantities = self.quantity_weights.iter().peekable();
                self.aligned_marks.chunk_by(|a,b| a.0.total_lots == b.0.total_lots).all(|group| {
                    let lots = group[0].0.total_lots;
                    while quantities.peek().is_some_and(|q| q.0 < lots) { quantities.next(); }
                    let mut mass = [0.;2];
                    for (mark, w) in group {
                        mass[usize::from(mark.bid_change_ticks != 0 || mark.ask_change_ticks != 0)] += w;
                    }
                    changed += mass[1];
                    touched += mass[0] + mass[1];
                    quantities.next().is_some_and(|&(q, weight)| q == lots && mass[0] + mass[1] <= weight)
                }) && touched <= self.touch_weight && changed <= self.touch_changed_weight
            }, "aligned marks exceed their quantity or touch partition"),
        ];
        checks.iter().find(|(holds, _)| !holds).map(|(_, what)| *what)
    }

}

/// Prospective score of the response against realized BBO-mid changes over
/// covered intervals of `receipts` consecutive Official Mark receipts
/// (1, 2, 4, …: as long as the covered runs and the response horizon L
/// allow). Every interval is scored once, when it closes, by the response
/// that was installed when it began; h is the Hawkes memory at its start,
/// and v is its length. The forecast is f = cᵀΦ(v)h and the realized
/// change y is measured from the BBO mid.
/// Receipt-clock diagnostics only. The quote uses external-mid outcomes
/// paired at its own lag and horizon.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseScore {
    pub receipts: u64,
    /// Σw of the intervals and their `effective_observations`: the weights
    /// decay with the same learned forgetting rate as the event marks, so a
    /// response that has changed is not judged by old intervals, and older
    /// intervals lose influence.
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

}

impl ResponseScore {
    fn valid(&self) -> bool {
        self.receipts >= 1 && self.weight > 0.0 && self.weight.is_finite()
            && self.effective_intervals > 0.0 && self.effective_intervals.is_finite()
            && [self.seconds, self.realized_ticks_squared, self.error_ticks_squared]
                .iter().all(|value| value.is_finite() && *value >= 0.0)
            && self.excess_ticks_squared.is_finite()
            && self.excess_second_moment.is_finite() && self.excess_second_moment >= 0.0
    }
}

/// The class key of the response: the one place that says which quantity of
/// an aggregate trade its price and memory marks are conditioned on and how
/// that quantity maps to a class. The key is the trade's ordinary (non-RPI)
/// quantity nq in lots: the quantity the same-price queue of ordinary
/// orders takes (final design §2.1, §6). Its categories are 0 for nq = 0 (a
/// trade matched only against RPI liquidity serves no ordinary queue), then
/// the offset-0 quantity bins of the channel's mark law in order, then its
/// open class. The learner keys its sums with `quantity_lots` and
/// `category` and publishes classes from `categories`.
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
        marks.bin_index(0, lots)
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
/// the next solve builds it again on first use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceResponse {
    /// The market law whose channels `impacts` follows.
    pub market_parameters_sha256: String,
    /// Canonical Hawkes trade rows. None means no aligned price evidence.
    pub impacts: Vec<Option<EventImpact>>,
    /// Per channel, the event marks by quantity class in increasing
    /// `lower_lots`: the joint law of an event's quantity and its price and
    /// memory marks, from which E[response · 1{S ≥ x}] follows.
    pub classes: Vec<Vec<QuantityImpact>>,
    /// Per channel, the conditional joint law of full Hawkes quantity and
    /// identified ordinary service quantity. Absence is never an empty law.
    pub joint_classes: Vec<Vec<JointQuantityImpact>>,
    /// Same-timestamp Gram blocks normalized by both class jump masses.
    pub normalized_cluster_products: Vec<([(usize,usize);2],[f64;4])>,
    /// Maximum duration covered by the conditional response operator, in seconds.
    pub maximum_seconds: f64,
    pub forgetting_per_second: f64,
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

#[derive(Default, Clone, Copy)]
pub struct ConditionalImpact {
    pub jump_ticks: f64,
    pub second: f64,
    pub standard_error: f64,
    pub supported_mass: f64,
    // Probability that two draws from the aligned conditional law
    // belong to distinct exchange timestamps, including category ties.
    pub distinct_time_mass: f64,
    pub ordinary_lots: f64,
}

// Conditional moments on aligned observations. Counts of unaligned prints
// remain in the size law; they do not constitute zero price jumps.
pub(crate) fn aligned_row(classes: &[QuantityImpact], features: &[f64]) -> Result<(ConditionalImpact, Vec<f64>, Vec<f64>)> {
    if classes.iter().any(|c| c.tilt.len() != features.len()) {
        return Err("conditional size covariates changed".into());
    }
    let linear: Vec<f64> = classes.iter().map(|c|
        c.tilt.iter().zip(features).map(|(a,b)| a*b).sum()).collect();
    let mut all = Vec::new();
    let mut aligned = Vec::new();
    let weights: Vec<_> = classes.iter().map(|c| c.weight).collect();
    let jumps: Vec<_> = classes.iter().map(|c| c.jump_weight).collect();
    super::online::tilted_probabilities(&weights, &linear, &mut all)
        .ok_or("invalid conditional size distribution")?;
    if jumps.iter().all(|&w| w == 0.) {
        let ordinary_lots = classes.iter().zip(&all).map(|(c,p)| p*c.mean_lots).sum();
        return Ok((ConditionalImpact { ordinary_lots, ..Default::default() }, aligned, all));
    }
    super::online::tilted_probabilities(&jumps, &linear, &mut aligned)
        .ok_or("no aligned price response in trade row")?;
    let mut result = ConditionalImpact::default();
    for ((c,p),&q) in classes.iter().zip(all.iter().copied()).zip(&aligned) {
        result.ordinary_lots += p * c.mean_lots;
        result.supported_mass += p * (c.jump_weight / c.weight);
        result.jump_ticks += q * c.jump_ticks;
        result.second += q * c.jump_ticks_squared;
    }
    Ok((result, aligned, all))
}

pub(crate) struct ImpactCut {
    pub moments:Vec<ConditionalImpact>,
    terms:Vec<(usize,usize,f64,f64)>,
    pub(crate) imbalance_slopes: Vec<f64>,
    pub(crate) ordinary_probabilities: Vec<Vec<f64>>,
}
impl ImpactCut {
    pub(crate) fn variance(&self,counts:&[f64])->Result<(f64,f64,[f64;2])>{
        if counts.len()!=self.moments.len(){return Err("impact exposure mismatch".into());}
        let mut side=[0_f64;2];
        let (mut diagonal,mut cross,mut scale)=(0.,0.,0.);
        for &(i,j,v,magnitude) in &self.terms {
            let term=counts[i]*counts[j]*v;
            scale+=(counts[i]*counts[j]).abs()*magnitude;
            if i==j {diagonal+=term;} else {cross+=term;}
            if i%2==j%2 {side[1-i%2]+=term;}
        }
        let tol=scale*f64::EPSILON*(self.terms.len()+8) as f64;
        if !scale.is_finite() || diagonal+cross < -tol || side.iter().any(|v|*v< -tol){
            return Err("invalid joint impact covariance".into());
        }
        Ok((diagonal,cross,[0,1].map(|s| side[s].max(0.).sqrt())))
    }
}
impl PriceResponse {
    pub(crate) fn impact_cut(&self,features:&[f64])->Result<ImpactCut>{
        if self.classes.is_empty() || self.classes.len()!=self.impacts.len(){return Err("missing per-level impacts".into());}
        // Project only observed rows. An omitted regressor contributes
        // no signed forecast, not an observation of a zero price jump.
        // The live risk calculation also uses realized whole-market moves.
        let mut moments=Vec::new();
        let mut ordinary_probabilities=Vec::new();
        let mut imbalance_slopes=Vec::with_capacity(self.classes.len());
        let mut influence=std::collections::BTreeMap::new();
        for (i,row) in self.classes.iter().enumerate(){
            if row.is_empty() {
                let mut moment = ConditionalImpact::default();
                if let Some(observed) = self.impacts[i] {
                    moment.second = observed.jump_ticks_squared;
                }
                moments.push(moment);
                ordinary_probabilities.push(Vec::new());
                imbalance_slopes.push(0.);
                continue;
            }
            let (moment,probs,ordinary)=aligned_row(row,features)?;
            if self.impacts[i].is_none() && !probs.is_empty() {
                return Err("aligned classes lack channel impact".into());
            }
            // Differentiate the normalized class weights as well as the
            // event intensities. Intercept-only diagnostic laws have no z1.
            let slope=row.iter().zip(&probs).map(|(c,p)|
                p*(c.jump_ticks-moment.jump_ticks)*if features.len()>1 {c.tilt[1]} else {0.}
            ).sum::<f64>();
            if !slope.is_finite(){return Err("invalid conditional impact sensitivity".into());}
            imbalance_slopes.push(slope);
            ordinary_probabilities.push(ordinary);
            for (c,&p) in row.iter().zip(&probs) {
                if p == 0. {continue;}
                let key=(i,c.category);
                self.normalized_cluster_products.binary_search_by_key(&[key,key],|pair|pair.0)
                    .map_err(|_|"missing price cluster")?;
                if influence.insert(key,p).is_some() {
                    return Err(format!("duplicate price cluster category at row {i}"));
                }
            }
            moments.push(moment);
        }
        // Contract category pairs into same-timestamp row scores once.
        let n = moments.len();
        let mut concentration = vec![0.;n];
        let mut pairs = Vec::new();
        for ([a,b],[ww,xw,wy,xy]) in &self.normalized_cluster_products {
            let (Some(&p),Some(&q))=(influence.get(a),influence.get(b)) else {continue};
            let factor = p*q*if a==b {1.} else {2.};
            if a.0==b.0 {concentration[a.0]+=factor*ww;}
            pairs.push((a.0,b.0,factor,[*ww,*xw,*wy,*xy]));
        }
        // Normalize each row by its own effective independent timestamp mass.
        let eps=f64::EPSILON*(self.normalized_cluster_products.len()+8) as f64;
        let mut excluded=vec![false;n];
        for (i,h) in concentration.iter_mut().enumerate(){
            if self.impacts[i].is_none() || self.classes[i].is_empty() {
                excluded[i] = true;
                continue;
            }
            // Omit a single-cluster predictor from BOTH origin and live
            // prices. Keep the observed second moment in market risk.
            if *h>0. && (1.-*h).abs()<=eps {
                excluded[i]=true;
                moments[i].jump_ticks=0.;
                moments[i].supported_mass=0.;
                imbalance_slopes[i]=0.;
                continue;
            }
            if !(*h>0. && 1.-*h>eps) {return Err(format!("invalid concentration for independent price clusters at row {i}: {h}"));}
            moments[i].distinct_time_mass = 1. - *h;
            *h=moments[i].distinct_time_mass.sqrt();
        }
        let mut terms=Vec::with_capacity(pairs.len());
        let mut scales=vec![0.;n];
        for (i,j,k,[ww,xw,wy,xy]) in pairs {
            if excluded[i] || excluded[j] {continue;}
            let (x,y)=(moments[i].jump_ticks,moments[j].jump_ticks);
            let weight=k/(concentration[i]*concentration[j]);
            let value=weight*(xy-x*wy-y*xw+x*y*ww);
            let magnitude=weight.abs()*(xy.abs()+(x*wy).abs()+(y*xw).abs()+(x*y*ww).abs());
            if !value.is_finite() || !magnitude.is_finite(){return Err("nonfinite price cluster contribution".into());}
            if i==j {
                moments[i].standard_error+=value;
                scales[i]+=magnitude;
            }
            terms.push((i,j,value,magnitude));
        }
        for (i,m) in moments.iter_mut().enumerate(){
            if m.standard_error < -eps*scales[i] {return Err("negative row impact variance".into());}
            m.standard_error=m.standard_error.max(0.).sqrt();
        }
        Ok(ImpactCut{moments,terms,ordinary_probabilities,imbalance_slopes})
    }
    pub fn conditioned(&self, features: &[f64]) -> Result<Vec<ConditionalImpact>> {
        // External diagnostics require an actual observed mark.
        if !self.impacts.iter().any(Option::is_some) {
            return Err("no observed price response".into());
        }
        Ok(self.impact_cut(features)?.moments)
    }
}

impl PriceResponse {
    pub fn new(
        market_parameters_sha256: String, impacts: Vec<Option<EventImpact>>, classes: Vec<Vec<QuantityImpact>>,
        joint_classes: Vec<Vec<JointQuantityImpact>>, normalized_cluster_products:Vec<([(usize,usize);2],[f64;4])>, maximum_seconds: f64, forgetting_per_second: f64,
    ) -> Result<Self> {
        let response = Self {
            market_parameters_sha256, impacts, classes, joint_classes, normalized_cluster_products, maximum_seconds, forgetting_per_second, prospective: Vec::new(),
            operator: CachedOperator::default(),
        };
        response.validate()?;
        Ok(response)
    }

    pub fn validate(&self) -> Result<()> {
        // Each failed condition is reported by name: a cold start lacking one
        // kind of evidence (say, no price jump yet after one aggressor side)
        // must be told apart from a malformed response.
        let fail = |what: &str| -> Result<()> { Err(format!("invalid conditional price response inputs: {what}").into()) };
        if self.market_parameters_sha256.len() != 64
            || !self.market_parameters_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return fail("market parameters digest");
        }
        if !self.forgetting_per_second.is_finite() || self.forgetting_per_second < 0. {
            return fail("invalid impact discount rate");
        }
        if self.impacts.is_empty() || !self.impacts.len().is_multiple_of(2) {
            return fail("expected both trade directions at each distance");
        }
        if !(self.maximum_seconds.is_finite() && self.maximum_seconds > 0.0) {
            return fail("maximum seconds");
        }
        for (channel, impact) in self.impacts.iter().enumerate() {
            let Some(impact) = impact else { continue };
            let what = if !(impact.weight > 0.0 && impact.weight.is_finite()) {
                "weight"
            } else if !(impact.jump_weight > 0.0 && impact.jump_weight.is_finite()) {
                "jump weight (no price jump observed after this channel's trades)"
            } else if !(impact.effective_jump_events > 0.0 && impact.effective_jump_events.is_finite()) {
                "effective jump events"
            } else if !(impact.shared_node_weight >= 0.0 && impact.shared_node_weight.is_finite()) {
                "shared node weight"
            } else if !(impact.class_forecast_weight >= 0.0 && impact.class_forecast_weight.is_finite()) {
                "class forecast weight"
            } else if !impact.class_log_likelihood.is_finite() || !impact.class_frequency_log_likelihood.is_finite()
                || !(impact.class_log_likelihood <= 0.0 && impact.class_frequency_log_likelihood <= 0.0) {
                "class log likelihood"
            } else if !(impact.excitation_strength > 0.0 && impact.excitation_strength < 1.0) {
                "excitation strength outside (0, 1)"
            } else if !impact.jump_ticks.is_finite()
                || !(impact.jump_ticks_squared.is_finite() && impact.jump_ticks_squared >= 0.0)
            {
                "jump ticks"
            } else {
                continue;
            };
            return fail(&format!("channel {channel} {what}"));
        }
        if self.normalized_cluster_products.windows(2).any(|p|p[0].0>=p[1].0)
            || self.normalized_cluster_products.iter().any(|([a,b],v)|a>b || b.0>=self.impacts.len()
                || v[0]<=0. || v.iter().any(|x|!x.is_finite())) {
            return fail("invalid joint impact covariance evidence");
        }
        if self.classes.len() != self.impacts.len() {
            return fail("class lists do not match the channels");
        }
        // The classes partition the trades of their channel: their
        // weights, and their attributed weights, sum to the channel's to
        // the rounding of the sum.
        for (channel, (classes, impact)) in self.classes.iter().zip(&self.impacts).enumerate() {
            if classes.is_empty() { continue; }
            let rounding = f64::EPSILON * (classes.len() as f64 + 1.0);
            let weight: f64 = classes.iter().map(|class| class.weight).sum();
            let jump_weight: f64 = classes.iter().map(|class| class.jump_weight).sum();
            if impact.as_ref().map_or(jump_weight != 0., |impact|
                (weight - impact.weight).abs() > impact.weight * rounding
                || (jump_weight - impact.jump_weight).abs() > impact.jump_weight * rounding)
            {
                return fail(&format!("channel {channel} class weights do not sum to the channel's"));
            }
            if classes.windows(2).any(|pair| pair[0].lower_lots >= pair[1].lower_lots) {
                return fail(&format!("channel {channel} classes out of order"));
            }
            if classes.iter().any(|class| class.tilt.len() != classes[0].tilt.len()
                || class.tilt.iter().any(|value| !value.is_finite()))
            {
                return fail(&format!("channel {channel} class tilts"));
            }
            for class in classes {
                let what = if class.lower_lots < 0 {
                    "lower lots"
                } else if !(class.weight > 0.0 && class.weight.is_finite()) {
                    "weight"
                } else if !(class.jump_weight >= 0.0 && class.jump_weight.is_finite()) {
                    "jump weight"
                } else if class.jump_weight == 0.0 && (class.jump_ticks != 0.0 || class.jump_ticks_squared != 0.0) {
                    "jump ticks without jump weight"
                } else if !(class.effective_jump_events >= 0.0 && class.effective_jump_events.is_finite()) {
                    "effective jump events"
                } else if !(class.touch_weight >= 0.0 && class.touch_weight.is_finite()) {
                    "touch weight"
                } else if !(class.touch_changed_weight >= 0.0 && class.touch_changed_weight <= class.touch_weight) {
                    "touch changed weight"
                } else if !(class.mean_lots.is_finite() && class.mean_lots >= class.lower_lots as f64) {
                    "mean lots"
                } else if !(class.excitation_strength > 0.0 && class.excitation_strength < 1.0) {
                    "excitation strength outside (0, 1)"
                } else if !class.jump_ticks.is_finite()
                    || !(class.jump_ticks_squared.is_finite() && class.jump_ticks_squared >= 0.0)
                {
                    "jump ticks"
                } else if !(class.forecast_weight.is_finite() && class.forecast_weight >= 0.0)
                    || !class.forecast_error_ticks.is_finite()
                    || !(class.forecast_error_ticks_squared.is_finite() && class.forecast_error_ticks_squared >= 0.0)
                {
                    "forecast error"
                } else {
                    continue;
                };
                return fail(&format!("channel {channel} class from {} lots {what}", class.lower_lots));
            }
        }
        {
            if self.joint_classes.len() != self.impacts.len() {
                return fail("joint class lists do not match the channels");
            }
            for (channel, classes) in self.joint_classes.iter().enumerate() {
                if classes.windows(2).any(|pair| {
                    (pair[0].total_lower_lots, pair[0].ordinary_lower_lots)
                        >= (pair[1].total_lower_lots, pair[1].ordinary_lower_lots)
                }) {
                    return fail(&format!("channel {channel} joint classes out of order"));
                }
                if let Some((class, what)) = classes.iter().find_map(|class| class.failure().map(|what| (class, what))) {
                    return fail(&format!("channel {channel} joint class from {} lots: {what}", class.total_lower_lots));
                }
                if classes.windows(2)
                    .filter(|pair| pair[0].total_lower_lots == pair[1].total_lower_lots)
                    .any(|pair| pair[0].total_upper_lots != pair[1].total_upper_lots)
                {
                    return fail(&format!("channel {channel} joint class bounds"));
                }
            }
        }
        if self.prospective.iter().any(|score| !score.valid()) {
            return fail("prospective score");
        }
        Ok(())
    }



    /// The generator depends on the Hawkes law and supported horizon.
    /// Conditional price marks are applied only after integration.
    pub fn reuse_integrals(&mut self, prior: &Self) {
        if self.market_parameters_sha256 == prior.market_parameters_sha256
            && self.maximum_seconds == prior.maximum_seconds
            && let Some(Ok(operator)) = prior.operator.0.get()
        {
            let _ = self.operator.0.set(Ok(Arc::clone(operator)));
        }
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
        let op = self.operator.0.get_or_init(|| {
            ResponseOperator::build(law, self.impacts.len(), self.maximum_seconds).map(Arc::new)
        }).clone()?;
        // A cloned response can retain its OnceLock while a caller changes
        // an input. Compare the generator directly without hashing the full
        // quantity distributions on every observation.
        if op.channel_rows.len() != self.impacts.len()
            || op.maximum_seconds != self.maximum_seconds || op.beta != law.beta
            || op.refresh != law.imbalance_memory.rate()? || op.mean_baseline != law.mean_baseline
            || op.excitation != law.excitation || op.multiplicity != law.packet_mean()?
            || law.channels.len() != op.rates.len()
            || law.channels.iter().zip(&op.directions).any(|(c,d)| c.kind.impact_index() != *d)
        {
            return Err("conditional response inputs changed after construction".into());
        }
        for (channel, strength) in law.channels.iter().zip(&op.strengths) {
            if channel.marks.mean_strength(channel.mark_scale)? != *strength {
                return Err("Hawkes quantity strength changed after construction".into());
            }
        }
        Ok(op)
    }
}

struct Node {
    /// e^{Dv}, row-major.
    propagator: Vec<f64>,
    counts: Vec<Vec<f64>>,
}

/// cᵀ∫₀ᵛe^{Ds}ds on the dyadic nodes v₀2^m, with D and c for the remainder
/// below v₀. Coordinates are (channel j, decay k) ↦ j·K + k.
pub struct ResponseOperator {
    pub(crate) stationary: Vec<f64>,
    // Immutable operator owns the cache. Only the adjoint is reusable:
    // information roots, observations, service and risk are read every cut.
    adjoint:std::sync::Mutex<Option<Arc<Adjoint>>>,
    refresh: f64,
    mean_baseline: Vec<f64>,
    rates: Vec<Vec<f64>>,
    directions: Vec<Option<usize>>,
    beta: Vec<f64>,
    excitation: Vec<Vec<Vec<f64>>>,
    multiplicity: f64,
    strengths: Vec<f64>,
    step_seconds: f64,
    nodes: Vec<Node>,
    drift: Vec<f64>,
    maximum_seconds: f64,
    /// max |DΦ(v) − e^{Dv} + I| over the nodes.
    pub defect: f64,
    /// |cᵀΦ(L) − cᵀΦ̂(L)| by coordinate, Φ̂ the same integral computed from
    /// a base step half as long (one more doubling): the numerical error
    /// estimate of `horizon_row`.
    horizon_error: Vec<Vec<f64>>,
    /// γ_n·Σ_i |c_i|(|Φ(L)_ik| + |Φ̂(L)_ik|) by coordinate, γ_n = nu/(1 − nu)
    /// with u the unit roundoff and n the dimension: Higham's bound on the
    /// rounding of the final inner product cᵀΦ in each of the two
    /// computations. It bounds only that last step: the rounding carried
    /// into Φ through the Taylor sum and the doublings is not bounded here
    /// (an a-priori bound would run the same recursion on |D|, whose
    /// exponential over L is vacuous), so it is a floor below which a
    /// difference says nothing, not a bound on the whole error.
    horizon_rounding: Vec<Vec<f64>>,
    /// Integrated mark count for each channel on [h, μ, 1].
    channel_rows: Vec<Vec<f64>>,
}

/// e^{Dv} and Φ(v) = ∫₀ᵛ e^{Ds}ds at v = step·2^m, m = 0..=doublings, with
/// the defect max |DΦ − e^{Dv} + I| over the nodes.
fn dyadic(drift: &[f64], n: usize, step_seconds: f64, doublings: usize, keep_levels: bool) -> Result<(Vec<(Vec<f64>, Vec<f64>)>, f64)> {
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
    let mut scratch = vec![0.; n * n];
    for order in 1..=64u32 {
        multiply_into(&term, &scaled, n, &mut scratch);
        std::mem::swap(&mut term, &mut scratch);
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
    let mut nodes = Vec::with_capacity(if keep_levels { doublings + 1 } else { 1 });
    let mut defect = 0.0_f64;
    for level in 0..=doublings {
        multiply_into(drift, &integral, n, &mut scratch);
        for index in 0..n * n {
            let residual = scratch[index] - propagator[index] + identity[index];
            if !residual.is_finite() { return Err("nonfinite conditional response defect".into()); }
            defect = defect.max(residual.abs());
        }
        if propagator.iter().chain(&integral).any(|value| !value.is_finite()) || !defect.is_finite() {
            return Err("conditional price response overflow".into());
        }
        if level < doublings {
            // The half-step refinement needs only its endpoint. Still check
            // every level, recycling the two buffers after each doubling.
            multiply_into(&propagator, &integral, n, &mut scratch);
            for (add, value) in scratch.iter_mut().zip(&integral) { *add = *value + *add; }
            multiply_into(&propagator, &propagator, n, &mut term);
            std::mem::swap(&mut propagator, &mut term);
            std::mem::swap(&mut integral, &mut scratch);
            if keep_levels {
                nodes.push((term, scratch));
                term = vec![0.; n * n];
                scratch = vec![0.; n * n];
            }
        } else {
            nodes.push((std::mem::take(&mut propagator), std::mem::take(&mut integral)));
        }
    }
    Ok((nodes, defect))
}

struct Adjoint {
    ns:u64,
    jumps:Vec<u64>,
    state:Vec<f64>,
    baseline_gradient:Vec<f64>,
    derivative:Vec<f64>,
}

pub(crate) fn multiply_into(a:&[f64],b:&[f64],n:usize,out:&mut [f64]){
    for (source,dest) in a.chunks_exact(n).zip(out.chunks_exact_mut(n)){
        dest.fill(0.);
        for (&scale,row) in source.iter().zip(b.chunks_exact(n)){
            if scale==0. {continue;}
            for (d,&x) in dest.iter_mut().zip(row){*d+=scale*x;}
        }
    }
}

/// xᵀM for a row vector x.
fn row_times(x: &[f64], matrix: &[f64], n: usize, out: &mut [f64]) {
    out.fill(0.0);
    for (i, &value) in x.iter().enumerate() {
        if value == 0.0 {
            continue;
        }
        for (dst, &entry) in out.iter_mut().zip(&matrix[i*n..(i+1)*n]) {
            *dst += value * entry;
        }
    }
}

// Correlated shape parameters can nearly cancel. Retain product and
// addition residuals for both contractions of the covariance matrix.
fn compensated_dot(a: &[f64], b: &[f64]) -> f64 {
    let (mut sum, mut residual) = (0., 0.);
    for (&x, &y) in a.iter().zip(b) {
        let product = x*y;
        let next = sum + product;
        let part = next - sum;
        residual += ((sum - (next - part)) + (product - part)) + x.mul_add(y, -product);
        sum = next;
    }
    sum + residual
}

// G_i=Σw f_i f_iᵀ determines u_i=G_i⁺g_i. Each packet affects every
// target, so the sandwich uses J_ij=Σw² f_i f_jᵀ, including its diagonal.
fn paired_score_variance(rows: &[Vec<f64>], u: &[f64], dim: usize) -> Result<f64> {
    let _cost = super::timing::CONTRACT.start();
    if dim == 0 || !u.len().is_multiple_of(dim) { return Err("invalid score coordinates".into()); }
    let n = u.len()/dim;
    if rows.len() != n*(n+1)/2 { return Err("missing paired scores".into()); }
    let mut value = 0.;
    let mut residual = 0.;
    // A zero block of the projected gradient annihilates both its diagonal
    // and every cross term. Do not touch the potentially large score payload.
    let active: Vec<_> = u.chunks_exact(dim).map(|v| v.iter().any(|&x| x != 0.)).collect();
    for (i, left) in u.chunks_exact(dim).enumerate() {
        for (j, right) in u[..(i+1)*dim].chunks_exact(dim).enumerate() {
            let block = &rows[i*(i+1)/2+j];
            if block.len() != dim*dim { return Err("invalid score block".into()); }
            if !active[i] || !active[j] { continue; }
            let copies = if i == j { 1. } else { 2. };
            for (&a, row) in left.iter().zip(block.chunks_exact(dim)) {
                if a == 0. { continue; }
                let alpha = copies*a;
                let dot = compensated_dot(row,right);
                let term = alpha*dot;
                let next = value + term;
                let part = next - value;
                residual += ((value-(next-part))+(term-part))+alpha.mul_add(dot,-term);
                value = next;

            }
        }
    }
    value += residual;
    if !value.is_finite() { return Err("nonfinite paired Hawkes score variance".into()); }
    if value >= 0. { return Ok(value); }
    // Only a negative result needs a roundoff bound. Avoid a second traversal
    // of every dense block on each ordinary positive risk calculation.
    let mut magnitude = 0.;
    for (i, left) in u.chunks_exact(dim).enumerate() {
        for (j, right) in u[..(i+1)*dim].chunks_exact(dim).enumerate() {
            if !active[i] || !active[j] { continue; }
            let block = &rows[i*(i+1)/2+j];
            let copies = if i == j { 1. } else { 2. };
            for (&a, row) in left.iter().zip(block.chunks_exact(dim)) {
                if a != 0. {
                    magnitude += copies*a.abs()*row.iter().zip(right).map(|(x,y)|(x*y).abs()).sum::<f64>();
                }
            }
        }
    }
    if !magnitude.is_finite() || value < -f64::EPSILON * (rows.len()+dim) as f64 * magnitude {
        return Err("invalid paired Hawkes score variance".into());
    }
    Ok(value.max(0.))
}

#[test]
fn paired_scores_preserve_reinforcement_and_cancellation() {
    let blocks = [vec![1.],vec![1.],vec![1.]];
    assert_eq!(paired_score_variance(&blocks, &[1.,1.],1).unwrap(),4.);
    assert_eq!(paired_score_variance(&blocks, &[0.,2.],1).unwrap(),4.);
    assert_eq!(paired_score_variance(&blocks, &[0.,0.],1).unwrap(),0.);
    assert_eq!(paired_score_variance(&[vec![1.],vec![1.+f64::EPSILON],vec![1.]], &[1.,-1.],1).unwrap(),0.);
    assert_eq!(paired_score_variance(&blocks, &[1.,-1.],1).unwrap(),0.);
    assert!(paired_score_variance(&[vec![1.],vec![2.],vec![1.]], &[1.,-1.],1).is_err());
    assert!(paired_score_variance(&[], &[1.,-1.],1).is_err());
    let matrix = [vec![0.,0.,0.,1.], vec![0.,1.,0.,0.], vec![1.,0.,0.,0.]];
    assert_eq!(paired_score_variance(&matrix, &[0.,1.,1.,0.],2).unwrap(),4.);
    // One score f=1, w=1/4, g=1. G⁺=4 but J=1/16 gives variance 1.
    assert_eq!(paired_score_variance(&[vec![0.0625]], &[4.],1).unwrap(),1.);
}

impl ResponseOperator {
    /// First-order exposure to the observed imbalance through the complete
    /// baseline-to-trade propagator. Keep the origin's marks frozen.
    pub(crate) fn imbalance_sensitivity(&self, law:&Parameters, features:&[f64], ns:u64, jumps:&[f64])->Result<f64> {
        if self.channel_rows.len()!=jumps.len() || law.channels.len()!=self.rates.len() {
            return Err("incomplete price sensitivity".into());
        }
        let h=law.channels.len()*self.beta.len();
        let mut slopes=Vec::with_capacity(law.channels.len());
        for c in &law.channels {
            let (p,q)=c.baseline_fractions(features)?;
            slopes.push(c.cap*p*q*c.weights.get(1).ok_or("missing imbalance coefficient")?);
        }
        let mut result=0.;
        for (i,direction) in self.directions.iter().enumerate() {
            let Some(j)=*direction else { continue };
            let row=self.integrated_row(i, ns as f64*1e-9)?;
            result+=jumps[j]*row[h..].iter().zip(&slopes).map(|(r,d)|r*d).sum::<f64>();
        }
        if !result.is_finite(){return Err("nonfinite imbalance sensitivity".into())}
        Ok(result)
    }

    /// Adjoint Frechet derivative of the full marked-flow integral.
    /// The last coordinate accumulates price. Differentiating exp(B t)
    /// includes all descendants, not only the first excitation.
    pub(crate) fn parameter_variance(&self, law: &crate::control::model::MarketLaw,
        memory: &[Vec<f64>], features: &[f64], base: &[f64], ns: u64,
        impacts: &[ConditionalImpact]) -> Result<([f64;4], f64)> {
    let _cost = super::timing::PROPAGATE.start();
        let n = self.rates[0].len();
        let m = n + 1;
        let h = self.beta.len() * self.rates.len();
        if ns == 0 || ns as f64 * 1e-9 > self.maximum_seconds {
            return Err("outside marked-flow sensitivity horizon".into());
        }
        if law.parameters.channels.len() != self.rates.len()
            || law.information.len() != self.rates.len() || impacts.len() != self.channel_rows.len()
            || base.len()!=self.rates.len() || memory.len()!=base.len()
            || memory.iter().any(|r| r.len()!=self.beta.len()) {
            return Err("incomplete Hawkes sensitivity coordinates".into());
        }
        // At fixed J=0, d[Jᵀ(N-rH)]/dθ vanishes exactly. This is not
        // cancellation of a nonzero J against one particular flow. The
        // caller still contracts dJ with excess counts and charges QV.
        if impacts.iter().all(|c| c.jump_ticks == 0.) {
            return Ok(([0.;4], 0.));
        }
        let jump = |i:usize| self.directions[i].map_or(0., |k| impacts[k].jump_ticks);
        let coordinates = || memory.iter().flatten().chain(base).copied().chain([1.]);
        let jump_bits = || impacts.iter().map(|c| c.jump_ticks.to_bits());
        let hit = self.adjoint.try_lock().ok().and_then(|cache| cache.as_ref().filter(|a|
            a.ns == ns && a.jumps.iter().copied().eq(jump_bits()) &&
            a.state.iter().copied().map(f64::to_bits).eq(coordinates().map(f64::to_bits))
        ).cloned());
        let adjoint=if let Some(hit)=hit {hit} else {
            let x: Vec<_> = coordinates().collect();
            let jumps = jump_bits().collect();
            let mut a = vec![0.; m*m];
            for i in 0..n {
                for j in 0..n { a[j*m+i] = self.drift[i*n+j]; }
            }
            for (i,row) in self.rates.iter().enumerate() {
                for j in 0..n { a[j*m+n] += jump(i)*row[j]; }
            }
            if a.iter().chain(&x).any(|v| !v.is_finite()) {
                return Err("nonfinite Hawkes sensitivity input".into());
            }
            let mut dt = ns as f64 * 1e-9;
            let norm = a.chunks_exact(m).map(|r| r.iter().map(|x| x.abs()).sum::<f64>()).fold(0.,f64::max);
            if !norm.is_finite() || dt<=0. { return Err("invalid sensitivity horizon".into()); }
            let mut steps = 0;
            while dt*norm > 0.5 { dt *= 0.5; steps+=1; }
            for v in &mut a { *v *= dt; }
            // Both Taylor recurrences right-multiply by the same scaled
            // transpose. Separate its price column so it cannot widen every
            // row. Trim exact zeros only, preserving ascending source order.
            let rows: Vec<_> = a.chunks_exact(m).map(|row| {
                let body = &row[..n];
                let start = body.iter().position(|&v| v != 0.).unwrap_or(0);
                let end = body.iter().rposition(|&v| v != 0.).map_or(0, |i| i + 1);
                (start, &body[start..end], row[n])
            }).collect();
            let right_product = |src: &[f64], out: &mut [f64]| {
                for (source, dest) in src.chunks_exact(m).zip(out.chunks_exact_mut(m)) {
                    dest.fill(0.);
                    for (&scale, &(start, row, price)) in source.iter().zip(&rows) {
                        if scale == 0. { continue; }
                        for (d, &value) in dest[start..start + row.len()].iter_mut().zip(row) {
                            *d += scale * value;
                        }
                        dest[n] += scale * price;
                    }
                }
            };
            let mut e = vec![0.; m*m];
            for i in 0..m { e[i*m+i]=1.; }
            let mut u = e.clone();
            let mut v = vec![0.; m*m];
            let mut g = v.clone();
            let mut next=vec![0.;m*m];
            let mut other=vec![0.;m*m];
            let mut converged = false;
            for k in 1..=64 {
                right_product(&v, &mut next);
                for i in 0..m {
                    for j in 0..n { next[i*m+j] += u[i*m+n]*x[j]*dt; }
                }
                right_product(&u, &mut other);
                std::mem::swap(&mut u,&mut other);
                std::mem::swap(&mut v,&mut next);
                let mut changed=false;
                for l in 0..m*m {
                    u[l]/=k as f64;
                    v[l]/=k as f64;
                    let old=(e[l],g[l]);
                    e[l]+=u[l]; g[l]+=v[l];
                    changed |= old!=(e[l],g[l]);
                }
                if !changed { converged=true; break; }
            }
            if !converged { return Err("Hawkes sensitivity series failed".into()); }
            for _ in 0..steps {
                multiply_into(&e,&g,m,&mut next);
                multiply_into(&g,&e,m,&mut other);
                for l in 0..m*m {g[l]=next[l]+other[l];}
                multiply_into(&e,&e,m,&mut next);
                std::mem::swap(&mut e,&mut next);
            }
            // A downstream projection may not touch every coordinate.
            // Never publish a partially nonfinite derivative to other readers.
            if e.iter().chain(&g).any(|v| !v.is_finite()) {
                return Err("nonfinite Hawkes sensitivity propagation".into());
            }
            // Only the price column at baseline coordinates is needed after squaring.
            let baseline_gradient = e.chunks_exact(m).skip(h).take(self.rates.len())
                .map(|row| row[n]).collect();
            let computed=Arc::new(Adjoint{ns,jumps,state:x,baseline_gradient,derivative:g});
            if let Ok(mut slot)=self.adjoint.try_lock(){*slot=Some(computed.clone());}
            computed
        };
        let g=&adjoint.derivative;
        let channels=self.rates.len();
        let mut shape=vec![0.;2*channels+self.beta.len()];
        let mut unresolved=0.;
        let mut marks=0.;
        // For w=(I-B)^(-T)J and r=k(I-B)^(-1)μ̄, with μ̄ held
        // at its observed value, d(Jᵀr)=wᵀ(dB r + μ̄ dk).
        let w = law.parameters.stationary_adjoint((0..channels).map(jump).collect())?;
        let seconds = ns as f64 * 1e-9;
        let mut packet_grad=0.;
        let dim=features.len()+h;
        let mut z=Vec::with_capacity(dim);
        let mut projected = Vec::with_capacity(channels*dim);
        for (i,r) in law.information.iter().enumerate() {
            let c=&law.parameters.channels[i];
            if r.len()!=dim*dim || c.weights.len()!=features.len() {
                return Err("Hawkes information dimension mismatch".into());
            }
            z.clear();
            let (p,q)=c.baseline_fractions(features)?;
            let slope=adjoint.baseline_gradient[i]*c.cap*p*q;
            // Rate and memory drift rows use memory and their own baseline only.
            let dot = |row: usize, v: &[f64]| {
                let gradient = &g[row*m..row*m+n];
                gradient[..h].iter().zip(v).map(|(x,y)| x*y).sum::<f64>()
                    + gradient[h+i]*v[h+i]
            };
            let mut strength_grad=0.;
            for (k,b) in self.beta.iter().enumerate() {
                let row=i*self.beta.len()+k;
                shape[2*channels+k]+=dot(row,&self.drift[row*n..(row+1)*n]);
                strength_grad+=b*dot(row,&self.rates[i]);
            }
            let influence = w.iter().zip(&self.excitation)
                .map(|(weight,row)| weight * row[i].iter().sum::<f64>()).sum::<f64>();
            strength_grad -= seconds*self.multiplicity*self.stationary[i]*influence;
            let (var,derivative)=c.marks.strength_risk(c.mark_scale)?;
            marks+=strength_grad.powi(2)*var;
            shape[i]=strength_grad*derivative;
            shape[channels+i]=adjoint.baseline_gradient[i]*base[i];
            packet_grad+=(jump(i)*dot(n,&self.rates[i])+strength_grad*self.strengths[i]
                - seconds*jump(i)*self.stationary[i])/self.multiplicity;
            z.extend(features.iter().map(|f| slope*f));
            z.extend(g[n*m..n*m+h].iter().map(|value| jump(i)*value));
            let excitation = &mut z[features.len()..];
            for (k,b) in self.beta.iter().enumerate() {
                let gain = b*self.strengths[i];
                let start = (i*self.beta.len()+k)*m;
                for (d, value) in excitation.iter_mut().zip(&g[start..start+h]) {
                    *d += gain*value;
                }
            }
            for (j, block) in excitation.chunks_exact_mut(self.beta.len()).enumerate() {
                let stationary = seconds*w[i]*self.strengths[j]*self.stationary[j];
                for d in block { *d = self.multiplicity*(*d-stationary); }
            }
            if z.iter().all(|&v| v == 0.) {
                projected.extend_from_slice(&z);
                continue;
            }
            let sensitivity = compensated_dot(&z,&z);
            let (_, null) = super::online::ProjectedNaturalGradient::solve_identified(r, &mut z)?;
            projected.extend_from_slice(&z);
            if !sensitivity.is_finite() || !null.is_finite() {
                return Err("nonfinite online null sensitivity".into());
            }
            if null > (dim as f64*f64::EPSILON).powi(2)*sensitivity {
                unresolved += null;
            }
        }
        let variance = paired_score_variance(&law.online_cross,&projected,dim)?;
        let packets=law.parameters.packet_totals()?.0 as f64;
        if packets<=1. {return Err("insufficient packet observations".into());}
        let packet=packet_grad.powi(2)*law.parameters.packet_sizes.iter().map(|&(k,w)|
            w as f64*(k as f64-self.multiplicity).powi(2)).sum::<f64>()/(packets*(packets-1.));
        if law.shape_covariance.len()!=shape.len() || law.shape_covariance.iter().any(|r|r.len()!=shape.len()) {
            return Err("missing shape covariance".into());
        }
        z.clear();
        z.extend(law.shape_covariance.iter().map(|row| compensated_dot(&shape, row)));
        let fixed = compensated_dot(&shape, &z);
        // These rows are columns of the batch null projection restricted
        // to shape, transposed. Compare the full residual to the input scale;
        // testing individual near-zero rows against themselves would veto
        // an identified shape due solely to QR roundoff.
        let mut missing = 0.;
        for row in &law.shape_null {
            if row.len() != shape.len() { return Err("missing shape null coordinates".into()); }
            missing += compensated_dot(row,&shape).powi(2);
        }
        let scale = compensated_dot(&shape,&shape);
        if !scale.is_finite() || !missing.is_finite() {
            return Err("nonfinite batch null sensitivity".into());
        }
        if missing > (law.shape_null.len().max(shape.len()) as f64*f64::EPSILON).powi(2)*scale {
            unresolved += missing;
        }
        let parts=[variance,marks,packet,fixed];
        if !unresolved.is_finite() || parts.iter().any(|v|!v.is_finite() || *v<0.) {return Err("invalid Hawkes uncertainty".into());}
        Ok((parts, unresolved))
    }

    pub fn numerical_check(&self, memory: &[Vec<f64>], base: &[f64], impacts: &[ConditionalImpact]) -> Result<()> {
        if impacts.len() != self.channel_rows.len() { return Err("impact ladder mismatch".into()); }
        let (mut error,mut rounding,mut variance) = (0.,0.,0.);
        for (side,c) in impacts.iter().enumerate() {
            error += c.jump_ticks.abs()*self.project(&self.horizon_error[side], memory, base)?;
            rounding += c.jump_ticks.abs()*self.project(&self.horizon_rounding[side], memory, base)?;
            variance += (c.standard_error*self.project(&self.channel_rows[side], memory, base)?).powi(2);
        }
        if !error.is_finite() || !rounding.is_finite() || !variance.is_finite() {
            return Err("conditional price response numerical check overflow".into());
        }
        if error > variance.sqrt() && error > rounding {
            return Err(format!("conditional response refinement error {error:e} exceeds sampling and rounding uncertainty"));
        }
        Ok(())
    }

    fn build(law: &Parameters, rows: usize, maximum_seconds: f64) -> Result<Self> {
        let channels = law.channels.len();
        let decays = law.beta.len();
        if !law.joint_support() || decays < 2 || law.mean_baseline.len() != channels
        {
            return Err("missing multiscale book response".into());
        }
        let memory = channels.checked_mul(decays).ok_or("response dimension overflow")?;
        let n = memory + channels + 1;
        if rows != channels / 3
            || law.excitation.len() != channels
            || law.excitation.iter().any(|row| row.len() != channels || row.iter().any(|a| a.len() != decays))
            || !(maximum_seconds.is_finite() && maximum_seconds > 0.0)
        {
            return Err("conditional price response does not match the market law".into());
        }
        let multiplicity = law.packet_mean()?;
        let mut drift = vec![0.0; n * n];
        let directions: Vec<_> = law.channels.iter().map(|c| c.kind.impact_index()).collect();
        let rates: Vec<Vec<f64>> = (0..channels).map(|i| {
            let mut row: Vec<_> = law.excitation[i].iter().flatten().map(|a| a * multiplicity).collect();
            row.resize(n, 0.);
            row[memory + i] = multiplicity;
            row
        }).collect();
        let relaxation = law.imbalance_memory.rate()?;
        let mut strengths = Vec::with_capacity(channels);
        for j in 0..channels {
            let source = &law.channels[j];
            let strength = source.marks.mean_strength(source.mark_scale)?;
            strengths.push(strength);
            let baseline = memory + j;
            drift[baseline * n + baseline] = -relaxation;
            drift[baseline * n + n - 1] = relaxation * law.mean_baseline[j];
            for k in 0..decays {
                let row = j * decays + k;
                drift[row * n + row] -= law.beta[k];
                let gain = multiplicity * law.beta[k] * strength;
                drift[row * n + baseline] = gain;
                for parent in 0..channels {
                    for basis in 0..decays {
                        drift[row * n + parent * decays + basis] += gain * law.excitation[j][parent][basis];
                    }
                }
            }
        }
        let row_norm = (0..n).map(|i| (0..n).map(|j| drift[i * n + j].abs()).sum::<f64>()).fold(0.0, f64::max);
        let column_norm = (0..n).map(|j| (0..n).map(|i| drift[i * n + j].abs()).sum::<f64>()).fold(0.0, f64::max);
        let norm = row_norm.max(column_norm);
        if !(norm.is_finite() && norm > 0.0) {
            return Err("conditional price response generator is not finite".into());
        }
        // Smallest dyadic refinement with ‖D‖v₀ ≤ 1/2.
        let mut doublings = 0usize;
        let mut step_seconds = maximum_seconds;
        while norm * step_seconds > 0.5 {
            step_seconds *= 0.5;
            doublings += 1;
            if doublings >= u128::BITS as usize {
                return Err("conditional price response horizon exceeds the dyadic refinement".into());
            }
        }
        let (mut dyadic_nodes, defect) = dyadic(&drift, n, step_seconds, doublings, true)?;
        let integrate = |integral: &[f64]| rates.iter().map(|rate| {
            let mut row = vec![0.; n];
            row_times(rate, integral, n, &mut row);
            row
        }).collect::<Vec<_>>();
        // The coarse contraction used by the refinement bound is the
        // final dyadic node's count matrix. Compute and retain it once.
        let (propagator, horizon) = dyadic_nodes.pop().ok_or("conditional price response has no node")?;
        let terminal = Node { propagator, counts: integrate(&horizon) };
        drop(horizon);
        let (refined, _) = dyadic(&drift, n, step_seconds / 2.0, doublings + 1, false)?;
        let (_, refined_horizon) = refined.last().ok_or("conditional price response has no node")?;
        let u = f64::EPSILON / 2.;
        let gamma = n as f64 * u / (1. - n as f64 * u);
        // Keep sensitivities separate. Today's conditioned jumps can differ
        // from the training averages and can have opposite signs.
        let mut horizon_error = vec![vec![0.;n];rows];
        let mut horizon_rounding = vec![vec![0.;n];rows];
        let mut channel_rows = vec![vec![0.;n];rows];
        let mut fine = vec![0.;n];
        for ((rate, direction), coarse) in rates.iter().zip(&directions).zip(&terminal.counts) {
            let Some(side) = *direction else { continue };
            row_times(rate, refined_horizon, n, &mut fine);
            for k in 0..n {
                channel_rows[side][k] += coarse[k];
                horizon_error[side][k] += (coarse[k]-fine[k]).abs();
                horizon_rounding[side][k] += gamma*(coarse[k].abs()+fine[k].abs());
            }
        }
        // Only the contracted error rows survive refinement.
        drop(refined);
        if horizon_error.iter().chain(&horizon_rounding).chain(&channel_rows).flatten().any(|v| !v.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        let nodes = dyadic_nodes.into_iter().map(|(propagator, integral)| Node {
            propagator, counts: integrate(&integral),
        }).chain(std::iter::once(terminal)).collect();
        let op = Self {
            stationary: law.stationary_mark_rates()?,
            adjoint:Default::default(),
            directions,
            beta: law.beta.clone(), excitation: law.excitation.clone(), multiplicity,
            strengths,
            refresh: relaxation, mean_baseline: law.mean_baseline.clone(), rates,
            step_seconds, nodes, drift, maximum_seconds, defect,
            horizon_error, horizon_rounding, channel_rows,
        };
        Ok(op)
    }

    pub(crate) fn forecast_moments(&self,memory:&[Vec<f64>],base:&[f64],ns:u64,marks:&[ConditionalImpact])
        ->Result<([f64;2],f64,f64)> {
        self.moments_from_counts(&self.conditional_marks(memory, base, ns)?, marks, ns)
    }

    pub(crate) fn moments_from_counts(&self, counts: &[f64], marks: &[ConditionalImpact], ns: u64)
        -> Result<([f64; 2], f64, f64)> {
        if marks.len()!=self.channel_rows.len() || counts.len()!=self.directions.len() {
            return Err("impact ladder changed".into());
        }
        let mut count=[0.;2];
        let (mut shift,mut qv)=(0.,0.);
        for ((&n,i), rate) in counts.iter().zip(&self.directions).zip(&self.stationary){
            let Some(i)=*i else{continue};
            let m=marks.get(i).ok_or("missing forecast impact")?;
            count[i%2]+=n;shift+=(-rate).mul_add(ns as f64*1e-9,n)*m.jump_ticks;qv+=n*m.second;
        }
        Ok((count,shift,qv))
    }

    fn integrated_row(&self, side: usize, seconds: f64) -> Result<Vec<f64>> {
        let n = self.rates[side].len();
        if !(seconds.is_finite() && seconds >= 0.) || seconds > self.maximum_seconds {
            return Err("outside marked-flow horizon".into());
        }
        let largest = 1u128 << (self.nodes.len() - 1);
        let whole = ((seconds / self.step_seconds).floor() as u128).min(largest);
        let remainder = (seconds - whole as f64 * self.step_seconds).clamp(0.0, self.step_seconds);
        // A single dyadic node already contains the exact row used by
        // the composition below, with no remainder or preceding offset.
        if remainder == 0. && whole.is_power_of_two() {
            let row = &self.nodes[whole.trailing_zeros() as usize].counts[side];
            if row.iter().any(|value| !value.is_finite()) {
                return Err("conditional price response overflow".into());
            }
            return Ok(row.clone());
        }
        // cᵀΦ(r) = Σ_{m≥0} r^{m+1} cᵀD^m/(m+1)!, with ‖D‖r ≤ 1/2.
        let mut term: Vec<f64> = self.rates[side].iter().map(|value| value * remainder).collect();
        let mut out = term.clone();
        let mut next = vec![0.0; n];
        if remainder > 0.0 {
            let mut converged = false;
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
                    converged = true;
                    break;
                }
            }
            if !converged { return Err("unresolved response row integral".into()); }
        }
        // Φ(a + b) = Φ(b) + Φ(a)e^{Db} over the binary digits of `whole`.
        for (level, node) in self.nodes.iter().enumerate() {
            if whole >> level & 1 == 1 {
                row_times(&out, &node.propagator, n, &mut next);
                for index in 0..n {
                    out[index] = node.counts[side][index] + next[index];
                }
            }
        }
        if out.iter().any(|value| !value.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        Ok(out)
    }

    fn project(&self, row: &[f64], h: &[Vec<f64>], base: &[f64]) -> Result<f64> {
        if h.len() != self.rates.len() || base.len() != h.len() || h.iter().any(|v| v.len() != self.beta.len())
            || row.len() != h.len() * (self.beta.len() + 1) + 1
        {
            return Err("invalid marked-flow coordinates".into());
        }
        let state = h.iter().flatten().chain(base).copied().chain(std::iter::once(1.));
        let value = row.iter().zip(state).map(|(a, b)| a * b).sum::<f64>();
        if !value.is_finite() { return Err("marked-flow projection overflow".into()); }
        Ok(value)
    }

    pub fn conditional_marks(&self, memory: &[Vec<f64>], base: &[f64], ns: u64) -> Result<Vec<f64>> {
        if memory.len()!=self.rates.len() || base.len()!=memory.len() ||
            memory.iter().any(|r|r.len()!=self.beta.len()) {
            return Err("invalid conditional mark coordinates".into());
        }
        let seconds=ns as f64*1e-9;
        if seconds>self.maximum_seconds {return Err("outside marked-flow horizon".into())}
        let counts = {
            let mut state:Vec<_>=memory.iter().flatten().chain(base).copied().chain([1.]).collect();
            let n=state.len();
            let whole=((seconds/self.step_seconds).floor() as u128).min(1u128<<(self.nodes.len()-1));
            let dt=(seconds-whole as f64*self.step_seconds).clamp(0.,self.step_seconds);
            let dot=|a:&[f64],b:&[f64]| a.iter().zip(b).map(|(x,y)|x*y).sum::<f64>();
            let mut sums=vec![0.;self.rates.len()];
            let mut next=vec![0.;n];
            for (bit,node) in self.nodes.iter().enumerate() {
                if whole>>bit&1==0 {continue;}
                for (s,row) in sums.iter_mut().zip(&node.counts){*s+=dot(row,&state);}
                // No state propagation after the last complete step if
                // there is no fractional integral left to evaluate.
                if dt == 0. && (whole >> bit) == 1 { break; }
                for (v,row) in next.iter_mut().zip(node.propagator.chunks_exact(n)){*v=dot(row,&state);}
                std::mem::swap(&mut next,&mut state);
            }
            if dt>0. {
                if state.iter().any(|x| !x.is_finite()) {
                    return Err("nonfinite conditional mark state".into());
                }
                let mut term = state;
                for x in &mut term { *x *= dt; }
                let mut integral=term.clone();
                let decays = self.beta.len();
                let h = self.rates.len() * decays;
                let mut converged=false;
                for order in 2..=65 {
                    let mut changed=false;
                    // In [memory, baselines, 1] coordinates the memory
                    // rows use all memories and just their own baseline.
                    // Keep the original order of nonzero products.
                    let (memory_out, tail) = next.split_at_mut(h);
                    for (j, block) in memory_out.chunks_exact_mut(decays).enumerate() {
                        let baseline = h + j;
                        for (k, v) in block.iter_mut().enumerate() {
                            let start = (j * decays + k) * n;
                            let row = &self.drift[start..start+n];
                            *v = (dot(&row[..h], &term[..h]) + row[baseline] * term[baseline])
                                * dt / order as f64;
                        }
                        let row = &self.drift[baseline*n..(baseline+1)*n];
                        tail[j] = (row[baseline]*term[baseline] + row[n-1]*term[n-1])
                            * dt / order as f64;
                    }
                    next[n-1] = 0.;
                    for (sum,v) in integral.iter_mut().zip(&next) {
                        let old=*sum; *sum+=v; changed|=old!=*sum;
                    }
                    if !changed {converged=true;break;}
                    std::mem::swap(&mut next,&mut term);
                }
                if !converged{return Err("unresolved latency integral".into());}
                for (s,r) in sums.iter_mut().zip(&self.rates){*s+=dot(r,&integral);}
            }
            sums
        };
        if counts.iter().any(|x|!x.is_finite() || *x<0.) {return Err("invalid conditional flow".into());}
        Ok(counts)
    }

    pub fn price_change(&self, jumps: &[f64], memory: &[Vec<f64>], base: &[f64], ns: u64) -> Result<f64> {
        if jumps.len() != self.channel_rows.len() { return Err("missing price response rows".into()); }
        let counts = self.conditional_marks(memory, base, ns)?;
        let mut sides = [0.; 2];
        for ((&n, direction), &rate) in counts.iter().zip(&self.directions).zip(&self.stationary) {
            if let Some(j) = *direction {
                sides[j % 2] += (-rate).mul_add(ns as f64 * 1e-9, n) * jumps[j];
            }
        }
        let ticks: f64 = sides.iter().sum();
        if !ticks.is_finite() { return Err("conditional price overflow".into()); }
        Ok(ticks)
    }
}

#[test]
fn many_exact_prints_preserve_a_point_share() {
    let mut entries = vec![((), 0.1); 4096];
    entries.push(((), 409.6));
    let sum = weight_sum(&entries).unwrap();
    let share = Interval::point(409.6).div_positive(sum).unwrap();
    assert!(share.lower <= 0.5 && share.upper >= 0.5);
    assert!(share.width() <= 64.0 * f64::EPSILON);
}

#[cfg(test)]
pub(crate) mod conditional_flow_tests {
    use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw, Parameters};

    pub(crate) fn parameters() -> Parameters {
        let marks = MarkLaw {
            bins: vec![MarkBin { lower: 1, upper: 3, offset: 0, probability: 0.5 }],
            tail_start: 4, tail_probability: 0.5, quantities: [(1,0.5),(4,0.5)].into_iter().collect(), tail_offset: 0,
            fit_events: 2.,
        };
        Parameters {
            book_exposure_seconds: 1., imbalance_memory: { let mut m=crate::joint::hawkes::ImbalanceMemory::default(); m.observe(-1.,1.,1.,0.,1.);m.observe(1.,1.,1.,1.,1.);m }, mean_baseline: vec![2.; 2],
            packet_sizes: vec![(2, 1)], shared_direction: 0., beta: vec![1.],
            excitation: vec![vec![vec![0.]; 2]; 2],
            channels: [EventKind::ConsumeAsk, EventKind::ConsumeBid].map(|kind| Channel {
                kind, cap: 4., weights: vec![0., 0.], mark_scale: 9., marks: marks.clone(),
            }).to_vec(),
        }
    }
}

#[test]
fn unaligned_volume_is_not_a_zero_jump_or_a_veto() {
    let class = |category, weight, jump_weight, jump_ticks| QuantityImpact {
        category, lower_lots: category as i64 + 1, weight, tilt: vec![0.],
        mean_lots: category as f64 + 1., excitation_strength: 0.5,
        jump_weight, effective_jump_events: jump_weight, jump_ticks,
        jump_ticks_squared: jump_ticks * jump_ticks, touch_weight: jump_weight,
        touch_changed_weight: jump_weight, forecast_weight: 0.,
        forecast_error_ticks: 0., forecast_error_ticks_squared: 0.,
    };
    let sample = [class(0, 2., 0., 0.), class(1, 1., 1., 2.), class(2, 1., 1., 4.)];
    let (row, aligned, ordinary) = aligned_row(&sample, &[1.]).unwrap();
    assert_eq!(aligned[0], 0.);
    assert_eq!(ordinary[0], 0.5);
    assert_eq!(row.jump_ticks, 3.);
    assert_eq!(row.second, 10.);
    assert_eq!(row.supported_mass, 0.5);
    assert_eq!(row.ordinary_lots, 1.75);
    let (size_only, aligned, ordinary) = aligned_row(&sample[..1], &[1.]).unwrap();
    assert_eq!(size_only.supported_mass, 0.);
    assert!(aligned.is_empty());
    assert_eq!(ordinary, vec![1.]);

    // Two independent touch events and one deep print in the first
    // cluster. Sharing that timestamp must not create a third cluster.
    let impact = EventImpact {
        weight: 2., excitation_strength: 0.5, jump_weight: 2.,
        effective_jump_events: 2., jump_ticks: 3., jump_ticks_squared: 10.,
        shared_node_weight: 0., class_forecast_weight: 0.,
        class_log_likelihood: 0., class_frequency_log_likelihood: 0.,
    };
    let mut r = PriceResponse {
        market_parameters_sha256: "a".repeat(64),
        impacts: vec![Some(impact);3],
        classes: vec![sample.to_vec(), sample.to_vec(), vec![class(0,1.,1.,6.)]],
        joint_classes: vec![], maximum_seconds: 1., forgetting_per_second: 0.,
        prospective: vec![], operator: CachedOperator::default(),
        normalized_cluster_products: vec![
            ([(0,1),(0,1)], [1.,2.,2.,4.]),
            ([(0,1),(2,0)], [1.,2.,6.,12.]),
            ([(0,2),(0,2)], [1.,4.,4.,16.]),
            ([(1,1),(1,1)], [1.,2.,2.,4.]),
            ([(1,2),(1,2)], [1.,4.,4.,16.]),
            ([(2,0),(2,0)], [1.,6.,6.,36.]),
        ],
    };
    // A publication can include a size-only level and a wholly absent
    // opposite level without changing the coordinates of the touch rows.
    let mut published = r.clone();
    let measured = Some(EventImpact { weight: 4., ..impact });
    published.impacts = vec![measured, measured, None, None];
    published.classes[2] = sample[..1].to_vec();
    published.classes.push(Vec::new());
    published.joint_classes = vec![Vec::new(); 4];
    published.normalized_cluster_products.retain(|([_, b], _)| b.0 < 2);
    published.validate().unwrap();
    let cut = published.impact_cut(&[1.]).unwrap();
    assert_eq!(cut.moments.len(), 4);
    assert_eq!(cut.ordinary_probabilities[2], vec![1.]);
    assert!(cut.ordinary_probabilities[3].is_empty());
    assert_eq!(cut.moments[0].jump_ticks, 3.);
    assert_eq!(cut.moments[1].jump_ticks, 3.);
    published.impacts[0] = None;
    assert!(published.validate().is_err());

    // One deep cluster supplies risk but cannot identify a directional
    // contribution. It must not suppress either estimable touch row.
    let partial = r.impact_cut(&[1.]).unwrap();
    assert_eq!(partial.moments[0].jump_ticks, 3.);
    assert_eq!(partial.moments[1].jump_ticks, 3.);
    assert_eq!(partial.moments[0].distinct_time_mass, 0.5);
    assert_eq!(partial.moments[2].distinct_time_mass, 0.);
    assert_eq!(partial.moments[2].supported_mass, 0.);
    assert_eq!(partial.moments[2].jump_ticks, 0.);
    assert_eq!(partial.moments[2].second, 36.);
    let mut no_touch = r.clone();
    no_touch.classes[0].truncate(2);
    let touch = no_touch.impact_cut(&[1.]).unwrap();
    assert_eq!(touch.moments[0].jump_ticks, 0.);
    assert_eq!(touch.moments[0].second, 4.);
    let mut sparse = r.clone();
    sparse.impacts[0] = None;
    sparse.classes[0].clear();
    let cut = sparse.impact_cut(&[1.]).unwrap();
    assert_eq!(cut.moments[0].supported_mass, 0.);
    assert_eq!(cut.moments[1].jump_ticks, 3.);
    assert_eq!(cut.moments[2].second, 36.);
    sparse.impacts[2] = None;
    sparse.classes[2].clear();
    let partial = sparse.impact_cut(&[1.]).unwrap();
    assert_eq!(partial.moments[0].supported_mass, 0.);
    assert_eq!(partial.moments[1].jump_ticks, 3.);
    let mut empty = sparse.clone();
    empty.impacts.fill(None);
    assert!(empty.impact_cut(&[1.]).is_err());
    // No aligned marks, but real size observations. The public clock may
    // track mid risk without issuing a measured response to diagnostics.
    let mut sizes = published.clone();
    sizes.impacts.fill(None);
    sizes.classes[0].clear();
    sizes.classes[1].clear();
    sizes.normalized_cluster_products.clear();
    sizes.validate().unwrap();
    let cut = sizes.impact_cut(&[1.]).unwrap();
    assert_eq!(cut.ordinary_probabilities[2], vec![1.]);
    assert!(cut.moments.iter().all(|m| m.distinct_time_mass == 0. && m.supported_mass == 0.));
    assert!(sizes.conditioned(&[1.]).is_err());
    sparse.impacts[0] = Some(impact);
    let cut = sparse.impact_cut(&[1.]).unwrap();
    assert_eq!(cut.moments[0].second, 10.);
    assert!(cut.ordinary_probabilities[0].is_empty());
    // A second independent deep observation makes its own error estimable.
    r.classes[2][0].jump_weight=2.;
    r.classes[2][0].weight=2.;
    r.normalized_cluster_products.last_mut().unwrap().1=[0.5,3.,3.,18.];
    r.normalized_cluster_products[1].1=[0.5,1.,3.,6.];
    let cut=r.impact_cut(&[1.]).unwrap();
    assert_eq!(cut.moments[2].jump_ticks,6.);
    assert_eq!(cut.moments[2].standard_error,0.);
    let (diag,cross,side)=cut.variance(&[0.,1.,0.]).unwrap();
    assert!((diag+cross-1.).abs()<1e-12 && (side[0]-1.).abs()<1e-12);
    r.normalized_cluster_products.retain(|(key,_)| key[0] != (2,0));
    assert!(r.impact_cut(&[1.]).is_err());
}


#[test]
fn stationary_price_adjoint_tracks_asymmetric_excitation() {
    let mut p = conditional_flow_tests::parameters();
    p.excitation[0][1][0] = 0.1;
    p.excitation[1][0][0] = 0.2;
    let r = p.stationary_mark_rates().unwrap();
    let w = p.stationary_adjoint(vec![1.,-1.]).unwrap();
    let c = &p.channels[1];
    let d = w[0]*p.packet_mean().unwrap()*c.marks.mean_strength(c.mark_scale).unwrap()*r[1];
    let price = |value| {
        let mut q = p.clone();
        q.excitation[0][1][0] = value;
        let r = q.stationary_mark_rates().unwrap();
        r[0]-r[1]
    };
    assert!(((price(0.100001)-price(0.099999))/2e-6-d).abs() < 1e-8);
}

#[test]
fn aligned_mass_cannot_borrow_from_another_size_or_unchanged_touch() {
    let mark = AlignedTradeMark {
        total_lots: 1, ordinary_lots: None, price_offset_ticks: 0,
        bid_change_ticks: 1, ask_change_ticks: 0, touch_quantities: None,
    };
    let mut class = JointQuantityImpact {
        total_lower_lots: 1, total_upper_lots: None,
        ordinary_lower_lots: None, ordinary_upper_lots: None,
        weight: 2., tilt: vec![], excitation_strength: 0.5,
        jump_weight: 2., jump_ticks: 0.25, jump_ticks_squared: 0.125,
        touch_weight: 2., touch_changed_weight: 1.,
        aligned_marks: vec![(mark, 1.)], quantity_weights: vec![(1, 1.), (2, 1.)],
        unresolved_quantity_weight: 0.,
    };
    assert_eq!(class.failure(), None);
    class.quantity_weights = vec![(1, 0.5), (2, 1.5)];
    assert!(class.failure().is_some());
    class.quantity_weights = vec![(1, 1.), (2, 1.)];
    class.touch_changed_weight = 0.;
    assert!(class.failure().is_some());
    class.touch_changed_weight = 1.;
    class.weight = 2_f64.next_up();
    assert!(class.failure().is_some());
}

#[test]
fn stationary_turnover_has_variation_but_no_direction() {
    use crate::joint::hawkes::EventKind;
    let mut law = conditional_flow_tests::parameters();
    let template = law.channels[0].clone();
    law.channels = EventKind::ladder(0).map(|kind| {
        let mut c = template.clone();
        c.kind = kind;
        c
    }).collect();
    law.beta = vec![1., 2.];
    law.excitation = vec![vec![vec![0.; 2]; 6]; 6];
    law.mean_baseline = vec![2.; 6];
    let op = ResponseOperator::build(&law, 2, 1.).unwrap();
    let marks = [ConditionalImpact { jump_ticks: 2., second: 4., ..Default::default() },
                 ConditionalImpact { jump_ticks: -1., second: 1., ..Default::default() }];
    let memory = vec![vec![0.; 2]; 6];
    let (counts, shift, qv) = op.forecast_moments(&memory, &[2.; 6], 500_000_000, &marks).unwrap();
    assert!(counts.iter().all(|v| (*v - 2.).abs() < 1e-12));
    assert!(shift.abs() < 1e-12 && (qv - 10.).abs() < 1e-12);
    assert!(op.price_change(&[2., -1.], &memory, &[2.; 6], 500_000_000).unwrap().abs() < 1e-12);
}

#[test]
fn signed_stationary_adjoint_matches_asymmetric_finite_difference() {
    let mut p = conditional_flow_tests::parameters();
    p.excitation = vec![vec![vec![0.1], vec![0.2]], vec![vec![0.03], vec![0.07]]];
    let w = p.stationary_adjoint(vec![2., -1.]).unwrap();
    let r = p.stationary_mark_rates().unwrap();
    for i in 0..2 {
        for j in 0..2 {
            let c = &p.channels[j];
            let exact = w[i] * p.packet_mean().unwrap() * c.marks.mean_strength(c.mark_scale).unwrap() * r[j];
            let value = |epsilon| {
                let mut perturbed = p.clone();
                perturbed.excitation[i][j][0] += epsilon;
                let v = perturbed.stationary_mark_rates().unwrap();
                2. * v[0] - v[1]
            };
            let numerical = (value(1e-5) - value(-1e-5)) / 2e-5;
            assert!((exact - numerical).abs() < 1e-8);
        }
    }
}
