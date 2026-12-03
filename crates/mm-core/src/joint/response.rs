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
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

/// Learned conditional marks of the events of one channel, from the
/// observed public stream: sample means over its events.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventImpact {
    /// Aggregate trades of the channel with an ordinary quantity.
    pub events: u64,
    /// ḡ: mean of g(quantity) = q/(q + mark_scale) over those trades.
    pub excitation_strength: f64,
    /// Trades with an attributed price mark.
    pub jump_events: u64,
    /// d: mean BBO-mid change attributed to one trade, ticks.
    pub jump_ticks: f64,
    /// Mean squared attributed change, ticks² (sampling error of `jump_ticks`).
    pub jump_ticks_squared: f64,
    /// Attributed trades whose millisecond held another trade of the same
    /// aggressor: the share of the node attribution (`QuantityImpact`).
    pub shared_node_events: u64,
    /// The declared clock approximation of the price mark: a node's quote
    /// change is placed at the receipt of its last trade. Over the
    /// attributed nodes whose quote changed: their number, and the mean,
    /// mean square and largest magnitude of the receipt time of that quote
    /// less the receipt time of that trade, seconds.
    pub quote_offset_events: u64,
    pub quote_offset_seconds: f64,
    pub quote_offset_seconds_squared: f64,
    pub quote_offset_max_seconds: f64,
}

impl EventImpact {
    /// Standard error of `jump_ticks`, treating the attributed trades as
    /// independent draws. None with fewer than two.
    pub fn jump_standard_error(&self) -> Option<f64> {
        if self.jump_events < 2 {
            return None;
        }
        let n = self.jump_events as f64;
        let variance = (self.jump_ticks_squared - self.jump_ticks * self.jump_ticks).max(0.0) * n / (n - 1.0);
        Some((variance / n).sqrt())
    }
}

/// The marks of the aggregate trades of one channel whose keyed quantity
/// (`ClassKey`) lies in one class: a category of the law's quantity marks
/// applied to the trade's ordinary quantity, or the class of no ordinary
/// quantity (`lower_lots` = 0). Only a category with observed trades is a
/// class: the frequency of its trades is its probability, so the classes
/// are the joint law of the service quantity of an aggregate trade, its
/// price and memory marks and whether the touch changed with it. A class
/// lacking any of these has no value; nothing is taken from a neighbouring
/// category or from the law of the total quantity.
///
/// One event node (final design §5): the trades of one aggressor in one
/// exchange millisecond (a sweep) and the BBO change of that millisecond.
/// The node's mid change is attributed once, to its last trade; its other
/// trades carry a change of zero (a structural assumption: the trades of a
/// node are not ordered by the quotes). Every trade of a node shares its
/// touch outcome.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuantityImpact {
    pub lower_lots: i64,
    /// Trades of the class, every one with an ordinary quantity.
    pub events: u64,
    /// E[S | channel, S in the class], lots.
    pub mean_lots: f64,
    /// E[g(q) | channel, S in the class], g of the trade's total quantity q
    /// (the quantity that excites the memory).
    pub excitation_strength: f64,
    /// Trades of the class with an attributed price mark.
    pub jump_events: u64,
    /// E[J | channel, S in the class], ticks, over those.
    pub jump_ticks: f64,
    /// Mean squared attributed change of the class, ticks².
    pub jump_ticks_squared: f64,
    /// Trades of the class whose node's touch outcome was observed, and
    /// those among them whose node changed the best bid or ask.
    pub touch_events: u64,
    pub touch_changed_events: u64,
    /// Prospective score of the class mean: each attributed J was first
    /// compared with the mean of the J attributed before it in its own
    /// category, then added to that mean. Forecasts scored, mean error
    /// J − forecast (ticks) and mean squared error (ticks²).
    pub forecast_events: u64,
    pub forecast_error_ticks: f64,
    pub forecast_error_ticks_squared: f64,
}

impl QuantityImpact {
    /// P(the touch changes with the trade | channel, S in the class).
    pub fn touch_change(&self) -> f64 {
        self.touch_changed_events as f64 / self.touch_events as f64
    }
}

/// Prospective score of the memory response Ψ(v; h) against realized BBO-mid
/// changes on the Official Mark receipt clock: over each covered interval
/// between two consecutive Official Mark receipts, of length v, the realized
/// mid change less cᵀΦ(v)h of the response published before the interval
/// began, h the Hawkes memory at its start. The forecast omits the baseline
/// term μ(z) and whatever the events of the interval add beyond their
/// expected cascade: those are in the error.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseScore {
    pub intervals: u64,
    /// Mean realized − forecast, ticks.
    pub error_ticks: f64,
    /// Mean squared error, ticks².
    pub error_ticks_squared: f64,
    /// Mean squared realized change, ticks²: the error of forecasting zero.
    pub realized_ticks_squared: f64,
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
    /// Horizon the cached nodes cover, seconds: the operating horizon at
    /// publication, which bounds every review of the continuation. A review
    /// evaluates the response at its own horizon, never at this bound.
    pub maximum_seconds: f64,
    /// Score of the responses published before this one for the same law
    /// over the intervals that followed each; None before the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prospective: Option<ResponseScore>,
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
        maximum_seconds: f64,
    ) -> Result<Self> {
        let response = Self {
            market_parameters_sha256, impacts, classes, maximum_seconds, prospective: None,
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
            || self.impacts.iter().any(|impact| impact.events == 0 || impact.jump_events == 0
                || impact.jump_events > impact.events || impact.shared_node_events > impact.jump_events
                || ![impact.quote_offset_seconds, impact.quote_offset_seconds_squared, impact.quote_offset_max_seconds]
                    .iter().all(|value| value.is_finite())
                || impact.quote_offset_seconds_squared < 0.0 || impact.quote_offset_max_seconds < 0.0
                || !(impact.excitation_strength > 0.0 && impact.excitation_strength < 1.0)
                || !impact.jump_ticks.is_finite()
                || !(impact.jump_ticks_squared.is_finite() && impact.jump_ticks_squared >= 0.0))
            || self.classes.len() != self.impacts.len()
            || self.classes.iter().zip(&self.impacts).any(|(classes, impact)| classes.is_empty()
                || classes.iter().map(|class| class.events).sum::<u64>() != impact.events
                || classes.iter().map(|class| class.jump_events).sum::<u64>() != impact.jump_events
                || classes.windows(2).any(|pair| pair[0].lower_lots >= pair[1].lower_lots)
                || classes.iter().any(|class| class.lower_lots < 0 || class.events == 0
                    || class.jump_events == 0 || class.jump_events > class.events
                    || class.touch_events == 0 || class.touch_events > class.events
                    || class.touch_changed_events > class.touch_events
                    || !(class.mean_lots.is_finite() && class.mean_lots >= class.lower_lots as f64)
                    || !(class.excitation_strength > 0.0 && class.excitation_strength < 1.0)
                    || !class.jump_ticks.is_finite()
                    || !(class.jump_ticks_squared.is_finite() && class.jump_ticks_squared >= 0.0)
                    || class.forecast_events > class.jump_events
                    || !class.forecast_error_ticks.is_finite()
                    || !(class.forecast_error_ticks_squared.is_finite() && class.forecast_error_ticks_squared >= 0.0)))
            || self.prospective.is_some_and(|score| score.intervals == 0
                || !score.error_ticks.is_finite()
                || !(score.error_ticks_squared.is_finite() && score.error_ticks_squared >= 0.0)
                || !(score.realized_ticks_squared.is_finite() && score.realized_ticks_squared >= 0.0))
        {
            return Err("invalid conditional price response inputs".into());
        }
        Ok(())
    }

    /// The class of `channel` whose category starts at the keyed quantity
    /// `lower_lots` (`ClassKey::categories`); None when that category has no
    /// observed event.
    pub fn class_of(&self, channel: usize, lower_lots: i64) -> Option<&QuantityImpact> {
        self.classes.get(channel)?.iter().find(|class| class.lower_lots == lower_lots)
    }

    /// The operator of these inputs under `law`, which must be the law
    /// `market_parameters_sha256` names (the caller holds that identity).
    /// Built at most once per value; a failed build is kept as well.
    pub fn operator(&self, law: &Parameters) -> Result<Arc<ResponseOperator>> {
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
        // Taylor sums at v₀: E = Σ (Dv₀)^r/r!, Φ = v₀ Σ (Dv₀)^r/(r+1)!.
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
            let product = multiply(&drift, &integral, n);
            for index in 0..n * n {
                defect = defect.max((product[index] - propagator[index] + identity[index]).abs());
            }
            let mut response = vec![0.0; n];
            row_times(&price, &integral, n, &mut response);
            if propagator.iter().chain(&response).any(|value| !value.is_finite()) || !defect.is_finite() {
                return Err("conditional price response overflow".into());
            }
            if level < doublings {
                let carried = multiply(&propagator, &integral, n);
                integral.iter_mut().zip(carried).for_each(|(value, add)| *value += add);
                let squared = multiply(&propagator, &propagator, n);
                nodes.push(Node { propagator: std::mem::replace(&mut propagator, squared), response });
            } else {
                nodes.push(Node { propagator: std::mem::take(&mut propagator), response });
            }
        }
        Ok(Self { dimension: n, decays, step_seconds, nodes, drift, price, maximum_seconds, defect })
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
    /// cᵀΦ(L)e^{Dv} that the memory h_t is expected to carry v seconds
    /// later, E[Ψ(L; h_(t+v)) | h_t] = Ψ(v + L; h_t) − Ψ(v; h_t), under the
    /// same closed affine law as Ψ (the baseline term omitted alike). The
    /// potential a position is expected to hold at a later cut (design K4).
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
            events: 10, excitation_strength: strength, jump_events: 10, jump_ticks: jump, jump_ticks_squared: jump * jump,
            shared_node_events: 0, quote_offset_events: 0, quote_offset_seconds: 0.0,
            quote_offset_seconds_squared: 0.0, quote_offset_max_seconds: 0.0,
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
