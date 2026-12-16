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
    /// tracked under a memory shortage). Class weight that no entry
    /// represents is also bounded as unresolved (`total_weight_upper`).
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
                represented.is_finite()
                    && represented <= self.weight * (1.0 + f64::EPSILON * (self.quantity_weights.len() + 2) as f64)
            }, "represented quantity weight above weight"),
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
            (self.aligned_marks.iter().map(|(_, weight)| weight).sum::<f64>()
                <= self.touch_weight * (1.0 + f64::EPSILON * (self.aligned_marks.len() + 2) as f64),
                "aligned mark weight above touch weight"),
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

}

impl ResponseScore {
    /// Whether the intervals' prospective score prefers the zero forecast:
    /// the mean excess squared error δ = (y − f)² − y² of the forecast,
    /// frozen before each interval was observed, is positive. A comparison
    /// of prospective scores (Gneiting–Raftery), not a test at a chosen
    /// level: whichever forecast scored better on the later intervals is
    /// the one used. With at most one effective interval nothing is
    /// compared.
    pub fn rejects(&self) -> bool {
        self.effective_intervals > 1.0 && self.excess_ticks_squared > 0.0
    }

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
/// geometric tail. The learner keys its sums with `quantity_lots` and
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
    pub impacts: Vec<EventImpact>,
    /// Per channel, the event marks by quantity class in increasing
    /// `lower_lots`: the joint law of an event's quantity and its price and
    /// memory marks, from which E[response · 1{S ≥ x}] follows.
    pub classes: Vec<Vec<QuantityImpact>>,
    /// Per channel, the conditional joint law of full Hawkes quantity and
    /// identified ordinary service quantity. Absence is never an empty law.
    pub joint_classes: Vec<Vec<JointQuantityImpact>>,
    /// Maximum duration covered by the conditional response operator, in seconds.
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
        // Each failed condition is reported by name: a cold start lacking one
        // kind of evidence (say, no price jump yet after one aggressor side)
        // must be told apart from a malformed response.
        let fail = |what: &str| -> Result<()> { Err(format!("invalid conditional price response inputs: {what}").into()) };
        if self.market_parameters_sha256.len() != 64
            || !self.market_parameters_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return fail("market parameters digest");
        }
        if self.impacts.is_empty() {
            return fail("no channel impact");
        }
        if !(self.maximum_seconds.is_finite() && self.maximum_seconds > 0.0) {
            return fail("maximum seconds");
        }
        for (channel, impact) in self.impacts.iter().enumerate() {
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
            } else if !(impact.class_log_likelihood <= 0.0 && impact.class_frequency_log_likelihood <= 0.0) {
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
        if self.classes.len() != self.impacts.len() {
            return fail("class lists do not match the channels");
        }
        // The classes partition the trades of their channel: their
        // weights, and their attributed weights, sum to the channel's to
        // the rounding of the sum.
        for (channel, (classes, impact)) in self.classes.iter().zip(&self.impacts).enumerate() {
            let rounding = f64::EPSILON * (classes.len() as f64 + 1.0);
            let weight: f64 = classes.iter().map(|class| class.weight).sum();
            let jump_weight: f64 = classes.iter().map(|class| class.jump_weight).sum();
            if (weight - impact.weight).abs() > impact.weight * rounding
                || (jump_weight - impact.jump_weight).abs() > impact.jump_weight * rounding
            {
                return fail(&format!("channel {channel} class weights do not sum to the channel's"));
            }
            if classes.is_empty() {
                return fail(&format!("channel {channel} has no class"));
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
        if !self.joint_classes.is_empty() {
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
    /// Unknown while a contributing channel's mean jump has no standard
    /// error. If every a_ijk is exactly zero, d_i drops out of cᵀΦ for
    /// every memory and horizon. This does not waive the observed jump
    /// or joint-mark requirements on a trade itself.
    pub fn numerical_check(&self, law: &Parameters, memory_h: &[Vec<f64>]) -> Result<()> {
        let operator = self.operator(law)?;
        let error = operator.project(&operator.horizon_error, memory_h)?;
        let mut variance = 0.0;
        for (impact, row) in self.impacts.iter().zip(&operator.channel_rows) {
            let Some(row) = row else { continue };
            let standard_error = impact.jump_standard_error().ok_or(
                "Unknown: a mean price jump has no standard error (at most one effective event)")?;
            let response = operator.project(row, memory_h)?;
            variance += standard_error * standard_error * response * response;
        }
        let sampling = variance.sqrt();
        if !(error.is_finite() && sampling.is_finite()) {
            return Err("conditional price response numerical check overflow".into());
        }
        let rounding = operator.project(&operator.horizon_rounding, memory_h)?;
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
        let op = self.operator.0.get_or_init(|| {
            ResponseOperator::build(law, &self.impacts, self.maximum_seconds).map(Arc::new)
        }).clone()?;
        // A cloned response can retain its OnceLock while a caller changes
        // an input. Compare the generator directly without hashing the full
        // quantity distributions on every observation.
        if op.maximum_seconds != self.maximum_seconds || op.beta != law.beta
            || op.excitation != law.excitation || op.multiplicity != law.packet_mean()?
            || law.channels.len() != op.marks.len() || self.impacts.len() != op.marks.len()
            || self.impacts.iter().zip(&op.marks).any(|(impact, pair)| {
                (impact.excitation_strength, impact.jump_ticks) != *pair
            })
        {
            return Err("conditional response inputs changed after construction".into());
        }
        Ok(op)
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
    beta: Vec<f64>,
    excitation: Vec<Vec<Vec<f64>>>,
    multiplicity: f64,
    marks: Vec<(f64, f64)>,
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
    /// None only for a structurally zero excitation row, never for
    /// numerical cancellation, underflow, or a zero current memory.
    channel_rows: Vec<Option<Vec<f64>>>,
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

// Bounded window cache per worker. The two constant coordinates are
// baseline rates, so neither current depth nor memory belongs in the key.
struct FlowGenerator {
    beta: Vec<f64>,
    excitation: Vec<Vec<Vec<f64>>>,
    mult: f64,
    strengths: [f64; 2],
}
struct FlowOperator {
    clocks: [u64; 3],
    rows: [[Vec<f64>; 2]; 5],
}
#[derive(Default)]
struct FlowCache {
    generator: Option<FlowGenerator>,
    operators: std::collections::VecDeque<FlowOperator>,
    used: usize,
}

impl FlowGenerator {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.beta.capacity() * 8
            + self.excitation.capacity() * std::mem::size_of::<Vec<Vec<f64>>>()
            + self.excitation.iter().map(|v| v.capacity() * std::mem::size_of::<Vec<f64>>()).sum::<usize>()
            + self.excitation.iter().flatten().map(|v| v.capacity() * 8).sum::<usize>()
    }
}

impl FlowOperator {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.rows.iter().flatten().map(|v| v.capacity() * 8).sum::<usize>()
    }
}

thread_local! {
    static FLOW: std::cell::RefCell<FlowCache> = std::cell::RefCell::new(FlowCache::default());
}
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
static FLOW_HITS: AtomicU64 = AtomicU64::new(0);
static FLOW_BUILDS: AtomicU64 = AtomicU64::new(0);
static FLOW_FAILURES: AtomicU64 = AtomicU64::new(0);
static FLOW_BUILD_NS: AtomicU64 = AtomicU64::new(0);
static FLOW_MAX_NS: AtomicU64 = AtomicU64::new(0);

/// Process-wide counters for all workers. Never read by the solver.
pub fn flow_metrics() -> [u64; 5] {
    [FLOW_HITS.load(Relaxed), FLOW_BUILDS.load(Relaxed), FLOW_FAILURES.load(Relaxed),
        FLOW_BUILD_NS.load(Relaxed), FLOW_MAX_NS.load(Relaxed)]
}

impl FlowCache {
    fn get(&mut self, law: &Parameters, clocks: [u64;3], mult: f64, strengths: [f64;2]) -> Result<&FlowOperator> {
        // Do not retain previous models. All entries use one generator.
        if self.generator.as_ref().is_some_and(|op| op.mult != mult || op.strengths != strengths
            || op.beta != law.beta || op.excitation != law.excitation) {
            self.operators.clear();
            self.generator = None;
            self.used = 0;
        }
        if let Some(i) = self.operators.iter().position(|op| op.clocks == clocks) {
            if i > 0 { self.operators.swap(0, i); }
            FLOW_HITS.fetch_add(1, Relaxed);
        } else {
            let start = std::time::Instant::now();
            let built = flow_operator(law, clocks, mult, strengths);
            let ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            FLOW_BUILDS.fetch_add(1, Relaxed);
            FLOW_BUILD_NS.fetch_add(ns, Relaxed);
            FLOW_MAX_NS.fetch_max(ns, Relaxed);
            let op = built.inspect_err(|_| { FLOW_FAILURES.fetch_add(1, Relaxed); })?;
            let bytes = op.bytes();
            let budget = crate::control::surface::SCRATCH_BYTES;
            // Charge one generator for the whole cache, even on eviction.
            let generator = self.generator.get_or_insert_with(|| FlowGenerator {
                beta: law.beta.clone(), excitation: law.excitation.clone(), mult, strengths,
            });
            let key_bytes = generator.bytes();
            if bytes.saturating_add(key_bytes) > budget {
                if self.operators.is_empty() { self.generator = None; }
                return Err("conditional operator exceeds cache budget".into());
            }
            if self.operators.is_empty() { self.used = key_bytes; }
            while self.used > budget - bytes {
                let old = self.operators.pop_back().ok_or("invalid flow cache accounting")?;
                self.used -= old.bytes();
            }
            self.used += bytes;
            self.operators.push_front(op);
        }
        self.operators.front().ok_or_else(|| "empty conditional flow cache".into())
    }
}

fn flow_operator(law: &Parameters, clocks: [u64; 3], mult: f64, strengths: [f64; 2]) -> Result<FlowOperator> {
    let k = law.beta.len();
    if law.excitation.len() != 2 || law.excitation.iter().any(|targets| {
        targets.len() != 2 || targets.iter().any(|basis| basis.len() != k
            || basis.iter().any(|a| !a.is_finite() || *a < 0.))
    }) || law.beta.iter().any(|b| !b.is_finite() || *b <= 0.)
        || !mult.is_finite() || mult < 1.
        || strengths.iter().any(|g| !(0.0..=1.0).contains(g))
    {
        return Err("invalid conditional flow generator".into());
    }
    let last = k.checked_mul(2).ok_or("flow dimension overflow")?;
    let n = last.checked_add(2).ok_or("flow dimension overflow")?;
    let bytes = n.saturating_mul(n).saturating_mul(std::mem::size_of::<f64>());
    let budget = crate::control::surface::SCRATCH_BYTES;
    if bytes > budget / 16 { return Err("conditional flow workspace unavailable".into()); }
    // Exact zero-kernel limit of the fitted law. No propagation, scaling
    // or workspace decision should depend on an unused decay frequency.
    if law.excitation.iter().flatten().flatten().all(|a| *a == 0.) {
        let [lag, hold, release] = clocks;
        let rows = [lag, hold - lag, release - lag, release, release].map(|ns| {
            std::array::from_fn(|side| {
                let mut row = vec![0.; n];
                row[last + side] = mult * (ns as f64 * 1e-9);
                row
            })
        });
        return Ok(FlowOperator {
            clocks, rows,
        });
    }
    let mut drift = vec![0.; n*n];
    for (j, mean) in strengths.into_iter().enumerate() {
        let strength = mult * mean;
        for (b, &beta) in law.beta.iter().enumerate() {
            let row = j*k + b;
            let gain = beta * strength;
            drift[row*n + row] -= beta;
            drift[row*n + last + j] = gain;
            for (col, a) in law.excitation[j].iter().flatten().enumerate() {
                drift[row*n + col] += gain * a;
            }
        }
    }
    let norm = drift.chunks_exact(n).map(|r| r.iter().map(|x| x.abs()).sum::<f64>())
        .fold(0_f64, f64::max);
    let max_power = clocks.into_iter().map(u64::trailing_zeros).max().unwrap();
    let offsets = clocks.map(|t| (max_power - t.trailing_zeros()) as usize);
    let mut levels = *offsets.iter().max().unwrap();
    let mut step = (1u64 << max_power) as f64 * 1e-9 * 0.5_f64.powi(levels as i32);
    while norm * step > 0.5 && step > 0. {
        levels += 1;
        step *= 0.5;
    }
    if !norm.is_finite() || step <= 0. || bytes.saturating_mul(16 + 2*levels) > budget {
        return Err("conditional flow refinement unavailable".into());
    }
    let (nodes, _) = dyadic(&drift, n, step, levels)?;
    let [lag, hold, release] = offsets.map(|offset| levels - offset);
    // Integrate [L,2L], [2L,4L], ... directly. Subtracting cumulative
    // integrals discards small but positive service after rapid decay.
    let mut live = vec![0.; n*n];
    let mut exit = vec![0.; n*n];
    for (level, (propagator, integral)) in nodes.iter().enumerate()
        .take(hold.max(release)).skip(lag)
    {
        let interval = multiply(integral, propagator, n);
        for (index, value) in interval.into_iter().enumerate() {
            if level < hold { live[index] += value; }
            if level < release { exit[index] += value; }
        }
    }
    // Propagate the integral over R by H and by H+R separately.
    // Never subtract nearly equal cumulative Hawkes intensities.
    let carry = multiply(&nodes[release].1, &nodes[hold].0, n);
    let renewal = multiply(&carry, &nodes[release].0, n);
    let phases = [
        nodes[lag].1.clone(),
        live,
        multiply(&exit, &nodes[hold].0, n),
        carry, renewal,
    ];
    // Precompose the intensity rows once. New cuts only need dot products.
    let intensities: [Vec<f64>; 2] = std::array::from_fn(|i| {
        let mut intensity = vec![0.; n];
        for (v, a) in intensity.iter_mut().zip(law.excitation[i].iter().flatten()) {
            *v = mult * a;
        }
        intensity[last+i] = mult;
        intensity
    });
    let rows = phases.map(|phi| std::array::from_fn(|i| {
        let mut row = vec![0.; n];
        row_times(&intensities[i], &phi, n, &mut row);
        row
    }));
    Ok(FlowOperator {
        clocks, rows,
    })
}

/// Expected marks on [0,L], (L,H] and (H+L,H+R] in channel order.
pub(crate) fn conditional_marks(
    law: &Parameters, memory: &[Vec<f64>], mu: &[f64], clocks: [u64; 3], mult: f64, strengths: [f64; 2],
) -> Result<[[f64; 2]; 3]> {
    conditional_rows(law,memory,mu,clocks,mult,strengths,0)
}

/// Carry spans H to H+R, renewal spans H+R to H+2R without another latency.
pub(crate) fn conditional_carry(
    law: &Parameters, memory: &[Vec<f64>], mu: &[f64], clocks: [u64; 3], mult: f64, strengths: [f64; 2],
) -> Result<[[f64; 2]; 2]> {
    conditional_rows(law,memory,mu,clocks,mult,strengths,3)
}
fn conditional_rows<const N: usize>(
    law: &Parameters, memory: &[Vec<f64>], mu: &[f64], clocks: [u64; 3],
    mult: f64, strengths: [f64;2], start: usize,
) -> Result<[[f64; 2]; N]> {
    let k = law.beta.len();
    if law.channels.len() != 2 || mu.len() != 2 || memory.len() != 2 || k == 0
        || memory.iter().flatten().chain(mu).any(|x| !x.is_finite() || *x < 0.)
        || memory.iter().any(|h| h.len() != k) || clocks.iter().any(|t| !t.is_power_of_two())
        || clocks[0] >= clocks[1] || clocks[0] >= clocks[2]
    {
        return Err("missing two-channel memory or execution clocks".into());
    }
    FLOW.with(|slot| {
        let mut cache = slot.borrow_mut();
        let op = cache.get(law, clocks, mult, strengths)?;
        let mut counts = [[0.; 2]; N];
        for (out, rows) in counts.iter_mut().zip(&op.rows[start..start+N]) {
            for (value, row) in out.iter_mut().zip(rows) {
                *value = row.iter().zip(memory.iter().flatten().chain(mu)).map(|(x,y)| x*y).sum::<f64>();
                if !value.is_finite() || *value < 0. { return Err("invalid conditional mark count".into()); }
            }
        }
        Ok(counts)
    })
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
        let multiplicity = law.packet_mean()?;
        let mut drift = vec![0.0; n * n];
        let mut price = vec![0.0; n];
        for j in 0..channels {
            for k in 0..decays {
                let row = j * decays + k;
                drift[row * n + row] -= law.beta[k];
                let gain = multiplicity * law.beta[k] * impacts[j].excitation_strength;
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
                    price[parent * decays + basis] += multiplicity * impact.jump_ticks * law.excitation[i][parent][basis];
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
            let flat: Vec<f64> = law.excitation[i].iter().flatten().map(|a| a * multiplicity).collect();
            if flat.iter().all(|&value| value == 0.0) {
                return None;
            }
            let mut row = vec![0.0; n];
            row_times(&flat, horizon, n, &mut row);
            Some(row)
        }).collect::<Vec<_>>();
        if horizon_error.iter().chain(&horizon_rounding).chain(channel_rows.iter().flatten().flatten()).any(|value| !value.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        // The last node is exactly the coarse horizon already projected above.
        let mut nodes = Vec::with_capacity(dyadic_nodes.len());
        let mut levels = dyadic_nodes.into_iter();
        let (last, _) = levels.next_back().ok_or("conditional price response has no node")?;
        for (propagator, integral) in levels {
            let mut response = vec![0.0; n];
            row_times(&price, &integral, n, &mut response);
            nodes.push(Node { propagator, response });
        }
        nodes.push(Node { propagator: last, response: coarse });
        Ok(Self {
            beta: law.beta.clone(), excitation: law.excitation.clone(), multiplicity,
            marks: impacts.iter().map(|i| (i.excitation_strength, i.jump_ticks)).collect(),
            step_seconds, nodes, drift, price, maximum_seconds, defect,
            horizon_error, horizon_rounding, channel_rows,
        })
    }

    pub fn dimension(&self) -> usize {
        self.price.len()
    }

    /// cᵀΦ(seconds) into `out` (ticks·s per unit of memory, by coordinate).
    /// Unknown beyond the cached horizon.
    pub fn response_row(&self, seconds: f64, out: &mut [f64]) -> Result<()> {
        let n = self.price.len();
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

    /// Project memory already advanced to the observation cut.
    pub fn project(&self, row: &[f64], h: &[Vec<f64>]) -> Result<f64> {
        if h.len().checked_mul(self.beta.len()) != Some(self.price.len())
            || h.iter().any(|channel| channel.len() != self.beta.len()) || row.len() != self.price.len()
        {
            return Err("conditional price response memory dimension".into());
        }
        let total: f64 = row.iter().zip(h.iter().flatten()).map(|(a, b)| a * b).sum();
        if !total.is_finite() {
            return Err("conditional price response projection overflow".into());
        }
        Ok(total)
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
    use super::conditional_marks;
    use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw, Parameters};

    pub(crate) fn parameters() -> Parameters {
        let marks = MarkLaw {
            bins: vec![MarkBin { lower: 1, upper: 3, offset: 0, probability: 0.5 }],
            tail_start: 4, tail_probability: 0.5, tail_success: 0.5, tail_offset: 0,
            fit_events: 2., fit_tail_events: 1.,
        };
        Parameters {
            packet_sizes: vec![(2, 1)], shared_direction: 0., beta: vec![1.],
            excitation: vec![vec![vec![0.]; 2]; 2],
            channels: [EventKind::ConsumeAsk, EventKind::ConsumeBid].map(|kind| Channel {
                kind, cap: 4., weights: vec![0., 0.], mark_scale: 9., marks: marks.clone(),
            }).to_vec(),
        }
    }

    #[test]
    fn geometric_mean_and_poisson_packet_counts() {
        let p = parameters();
        assert_eq!(p.channels[0].marks.mean_lots().unwrap(), 3.5);
        let clocks = [1 << 27, 1 << 29, 1 << 30];
        let m = conditional_marks(&p, &[vec![2.], vec![1.]], &[1., 2.], clocks, 2., [p.channels[0].marks.mean_strength(9.).unwrap(); 2]).unwrap();
        for (counts, ns) in m.into_iter().zip([clocks[0], clocks[1]-clocks[0], clocks[2]-clocks[0]]) {
            let seconds = ns as f64 * 1e-9;
            for (count, rate) in counts.into_iter().zip([2., 4.]) { assert!((count - rate * seconds).abs() < 64. * f64::EPSILON); }
        }
    }

    #[test]
    fn switching_windows_reuses_only_the_current_generator() {
        let mut cache = super::FlowCache::default();
        let mut p = parameters();
        let a = [2,8,16];
        let b = [2,16,32];
        let original = cache.get(&p,a,2.,[0.5;2]).unwrap().rows.clone();
        cache.get(&p,b,2.,[0.5;2]).unwrap();
        assert_eq!(cache.get(&p,a,2.,[0.5;2]).unwrap().rows, original);
        assert_eq!(cache.operators.len(), 2);
        p.excitation[0][1][0] = 0.25;
        assert_ne!(cache.get(&p,a,2.,[0.5;2]).unwrap().rows, original);
        assert_eq!(cache.operators.len(), 1);
        assert!(cache.used <= crate::control::surface::SCRATCH_BYTES);
    }

    #[test]
    fn directed_future_excitation_survives_zero_initial_memory() {
        let mut p = parameters();
        p.excitation[0][1][0] = 0.25;
        let m = conditional_marks(&p, &[vec![0.], vec![0.]], &[1., 1.], [1 << 30, 1 << 31, 1 << 31], 2., [p.channels[0].marks.mean_strength(9.).unwrap(); 2]).unwrap();
        let t = (1u64 << 30) as f64 * 1e-9;
        let strength = p.channels[1].marks.mean_strength(9.).unwrap();
        let expected = 2. * t + strength * (t + (-t).exp_m1());
        assert!((m[0][0] - expected).abs() < 64. * f64::EPSILON * expected);
        assert_eq!(m[0][1], 2. * t);
        for (i, start) in [(1, t), (2, 3. * t)] {
            let expected = 2. * t + strength * (t + (-start).exp() * (-t).exp_m1());
            assert!((m[i][0] - expected).abs() < 128. * f64::EPSILON * expected);
        }
        let other = conditional_marks(&p, &[vec![0.], vec![0.]], &[2., 2.],
            [1 << 30, 1 << 31, 1 << 31], 2., [p.channels[0].marks.mean_strength(9.).unwrap(); 2]).unwrap();
        assert_eq!(other, m.map(|phase| phase.map(|count| 2. * count)));
    }
}
