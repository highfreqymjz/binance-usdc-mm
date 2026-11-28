//! Sparse finite-horizon Bellman evaluation on joint information states.
//! Physical propagation and executable interventions are provided by the
//! caller. The solver carries omitted support and numerical error separately
//! from the estimated value.
use crate::Result;
use serde::{Deserialize, Serialize};

pub mod cell_enclosure;
pub mod profile;

pub const OUTSIDE_SUPPORT: &str = "continuous state outside value support";
pub const RISK_OUTSIDE_SUPPORT: &str = "state outside risk-feasible value support";

/// Classify support refusals, optionally followed by a location.
pub fn outside_value_support(error: &str) -> bool {
    [OUTSIDE_SUPPORT, RISK_OUTSIDE_SUPPORT].iter().any(|support| {
        error
            .strip_prefix(support)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))
    })
}
/// Exhausting computation resources does not falsify a model or remove an
/// otherwise legal action. Callers classify this separately from model faults.
pub const COMPUTE_DEADLINE: &str = "sparse Bellman compute capacity/deadline exceeded";
thread_local! {
    static DECISION_CANCELLED: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> = const { std::cell::RefCell::new(None) };
    static DECISION_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}
/// Bind a background task's cancellation signal to its solver thread.
pub fn with_decision_cancellation<T>(
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    evaluate: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DECISION_CANCELLED.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(DECISION_CANCELLED.with(|slot| slot.replace(Some(cancelled))));
    evaluate()
}

/// Check whether a newer snapshot superseded this task.
pub fn check_decision_cancellation() -> Result<()> {
    if DECISION_CANCELLED.with(|slot| {
        slot.borrow().as_ref().is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    }) {
        return Err(format!("{COMPUTE_DEADLINE}: economic snapshot superseded"));
    }
    if DECISION_DEADLINE.with(|slot| slot.get().is_some_and(|deadline| std::time::Instant::now() >= deadline)) {
        return Err(format!("{COMPUTE_DEADLINE}: economic evaluation timed out"));
    }
    Ok(())
}

pub fn with_decision_deadline<T>(deadline: std::time::Instant, evaluate: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::time::Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DECISION_DEADLINE.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(DECISION_DEADLINE.with(|slot| {
        slot.replace(Some(slot.get().map_or(deadline, |outer| outer.min(deadline))))
    }));
    evaluate()
}
/// A capacity/deadline refusal. Sites may append ": <where>" so an operator
/// can tell which capacity was exhausted; the semantics are the same.
pub fn compute_deadline(error: &str) -> bool {
    error
        .strip_prefix(COMPUTE_DEADLINE)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))
}
/// Error of an interpolation at a NaN or infinite coordinate: a numerical
/// fault, never an action that is merely unavailable.
pub const NON_FINITE_STATE: &str = "non-finite continuous state";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub mode: usize,
    pub coordinates: Vec<f64>,
}
/// A Bellman state is the complete observable information state, including
/// its joint hidden posterior. Each outcome must already condition/merge all
/// hidden branches with the same locally observable result. Maximizing per
/// physical branch would grant information the controller does not have.
#[derive(Debug, Clone)]
pub struct SparseOutcome<S> {
    pub observation: FirstArrivalObservation,
    pub probability: f64,
    pub duration: f64,
    /// Open lower endpoint of the numerical receipt cell, in model seconds.
    /// The state time is its closed upper endpoint. Review atoms have no cell.
    pub integration_start: Option<f64>,
    pub state: S,
}
/// The receipt and its observable coordinate stratum at the outcome's clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstArrivalObservation {
    pub label: String,
    pub coordinates: Vec<u64>,
}

impl FirstArrivalObservation {
    pub const SILENT: &'static str = "silent";

    pub(super) fn is_silent_timer(&self) -> bool {
        self.label == Self::SILENT && self.coordinates.is_empty()
    }

    pub(super) fn public_quantity_label(
        label: &str,
        side: i8,
        lower: i64,
        upper: Option<i64>,
    ) -> crate::Result<String> {
        serde_json::to_string(&("public-quantity", label, side, lower, upper))
            .map_err(|error| error.to_string())
    }

    fn public_quantity(&self) -> crate::Result<Option<PublicArrivalQuantity>> {
        if !self.label.trim_start().starts_with('[') {
            return Ok(None);
        }
        let elements: Vec<serde_json::Value> =
            serde_json::from_str(&self.label).map_err(|error| error.to_string())?;
        if elements.first().and_then(serde_json::Value::as_str) != Some("public-quantity") {
            return Ok(None);
        }
        let (_, label, side, lower, upper): (String, String, i8, i64, Option<i64>) =
            serde_json::from_value(serde_json::Value::Array(elements))
                .map_err(|error| error.to_string())?;
        if label.is_empty() || !matches!(side, -1 | 1) || lower <= 0
            || upper.is_some_and(|upper| upper < lower)
        {
            return Err("invalid continuation public quantity cell".into());
        }
        Ok(Some(PublicArrivalQuantity { label, side, lower, upper }))
    }
}

struct PublicArrivalQuantity {
    label: String,
    side: i8,
    lower: i64,
    upper: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SparseAction<S> {
    pub outcomes: Vec<SparseOutcome<S>>,
    pub first_arrival_law: FirstArrivalLaw,
    pub projection: Option<FirstArrivalProjection>,
}

/// Separate projection contributions measured on the represented stopped row.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirstArrivalProjection {
    pub omitted_probability_upper: f64,
    pub pooled_l1_upper: f64,
}

impl FirstArrivalProjection {
    pub(crate) fn l1_upper(self) -> crate::Result<f64> {
        use super::numeric::{nonnegative_add_upper, nonnegative_product_upper};
        if !(0.0..=1.0).contains(&self.omitted_probability_upper)
            || !(0.0..=2.0).contains(&self.pooled_l1_upper)
        {
            return Err("invalid first-arrival projection contribution".into());
        }
        let omitted_l1 = nonnegative_product_upper(2.0, self.omitted_probability_upper)?;
        Ok(nonnegative_add_upper(omitted_l1, self.pooled_l1_upper)?.min(2.0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum FirstArrivalLaw {
    /// The full stopped law, including the receipt clock, matches the
    /// deterministic timer transition.
    ExactTimer,
    /// L1 projection diagnostic covering omitted mass and pooled marks.
    /// It does not certify mesh timing or the downstream value.
    ProjectionError(f64),
    Uncertified,
}

impl FirstArrivalLaw {
    pub(crate) fn numerically_exact(self) -> bool {
        matches!(self, Self::ExactTimer)
    }

    pub(crate) fn numerical_error(self) -> Option<f64> {
        match self {
            Self::ExactTimer => Some(0.0),
            Self::ProjectionError(error) => Some(error),
            Self::Uncertified => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseOptions {
    pub end: f64,
    pub maximum_states: usize,
    pub maximum_actions: usize,
    pub maximum_outcomes: usize,
    pub maximum_depth: usize,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Choice {
    Boundary,
    Terminal,
    Wait(String),
    Intervene(String),
}
/// Rounding slack of a posterior over `masses` hidden states stored as its
/// first `masses − 1` probabilities.
///
/// A stored coordinate is c_j = fl(m_j / R) with R = fl(Σ_k m_k) over the
/// n = `masses` nonnegative masses. With unit roundoff u = ε/2,
/// |fl(Σ) − Σ| ≤ γ_{n−1}·Σ, each quotient adds a factor (1 + u) and
/// summing the n − 1 stored coordinates again adds γ_{n−2}, so the
/// computed prefix sum is at most (Σ_{j<n} m_j / Σ m)·(1 + 2n·u + O(u²))
/// ≤ 1 + n·ε + O(ε²) (γ_k = k·u/(1 − k·u)). A prefix exceeding 1 by at
/// most 4·n·ε (twice that bound, with room for the second-order terms and
/// the reuse of 1 − Σ) is rounding of a point on the face p_n = 0, not a
/// posterior outside the simplex.
pub fn simplex_slack(masses: usize) -> f64 {
    4.0 * masses.max(2) as f64 * f64::EPSILON
}
/// The implied last mass 1 − Σ of a posterior prefix: `None` when a
/// coordinate is not finite or negative, or Σ exceeds 1 by more than
/// [`simplex_slack`]; within the slack the last mass is 0, never negative.
pub fn posterior_remainder(prefix: &[f64]) -> Option<f64> {
    if prefix.iter().any(|p| !p.is_finite() || *p < 0.0) {
        return None;
    }
    let total: f64 = prefix.iter().sum();
    (total <= 1.0 + simplex_slack(prefix.len() + 1)).then(|| (1.0 - total).max(0.0))
}
/// Stores a posterior prefix with Σ ≤ 1 exactly: a sum above 1 within
/// [`simplex_slack`] (rounding of a point on the face p_n = 0) is rescaled
/// by 1/Σ, then, if rounding of that product still leaves Σ > 1, the
/// largest coordinate is lowered one ulp at a time (at most a few ulps:
/// the rescaled sum is 1 + O(n·ε)). A larger excess is an error.
pub fn project_posterior_prefix(prefix: &mut [f64]) -> Result<()> {
    if posterior_remainder(prefix).is_none() {
        return Err("invalid posterior simplex".into());
    }
    let total: f64 = prefix.iter().sum();
    if total > 1.0 {
        for p in prefix.iter_mut() {
            *p /= total;
        }
        for _ in 0..64 * (prefix.len() + 1) {
            if prefix.iter().sum::<f64>() <= 1.0 {
                return Ok(());
            }
            let largest = prefix
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i)
                .ok_or("empty posterior prefix")?;
            prefix[largest] = prefix[largest].next_down().max(0.0);
        }
        return Err("posterior prefix projection did not converge".into());
    }
    Ok(())
}
pub(crate) fn required_report_option<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// Reference measure of the Bayes denominator. A marked density can exceed
/// one; it is not a probability and must never be added to a TV budget.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BellmanEvidenceUnit {
    ProbabilityMass,
    DensityPerSecond,
    /// Exact evidence divided by the mass of the represented measure.
    RelativeToRepresentedEvidence,
}

/// Error budget for incremental value at an already observed decision epoch.
/// TV covers the joint law of future-control state, excluding only accrued
/// additive wealth, which is accounted for separately. Escape is included in
/// TV, not an additional error term. Both are dimensionless.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionedBellmanBudget {
    pub evidence_unit: BellmanEvidenceUnit,
    pub normalizer: cell_enclosure::Interval,
    pub posterior_tv_upper: f64,
    pub omitted_probability_upper: f64,
}

impl ConditionedBellmanBudget {
    /// Transport the probability of the same event under a fixed modeled
    /// policy. An indicator has a complete payoff range of [0, 1].
    pub fn transport_probability(
        self,
        nominal: cell_enclosure::Interval,
    ) -> Result<cell_enclosure::Interval> {
        if nominal.lower < 0.0 || nominal.upper > 1.0 {
            return Err("event enclosure outside probability domain".into());
        }
        self.transport_value(nominal, cell_enclosure::Interval { lower: 0.0, upper: 1.0 })
    }

    /// Transport a value enclosure to the enclosed conditional law. The range
    /// is in the model's wealth units and must bound the expected *remaining*
    /// payoff on every physical state of both laws, including escaped states,
    /// for the SAME first action, feedback class and T/g. A range of nominal
    /// candidate estimates is not such a proof. Past wealth is handled apart.
    pub fn transport_value(
        self,
        nominal: cell_enclosure::Interval,
        complete_payoff_range: cell_enclosure::Interval,
    ) -> Result<cell_enclosure::Interval> {
        use cell_enclosure::Interval;
        self.normalizer.validate()?;
        nominal.validate()?;
        complete_payoff_range.validate()?;
        if self.normalizer.lower <= 0.0
            || (self.evidence_unit == BellmanEvidenceUnit::ProbabilityMass
                && self.normalizer.upper > 1.0)
            || !(0.0..=1.0).contains(&self.posterior_tv_upper)
            || !(0.0..=1.0).contains(&self.omitted_probability_upper)
        {
            return Err("invalid conditioned Bellman measure budget".into());
        }
        // |E_p f - E_q f| <= TV(p,q) * osc(f). In particular this costs
        // zero for a proved constant functional even with nonzero TV.
        let radius = if self.posterior_tv_upper == 0.0 {
            0.0
        } else {
            Interval::point(complete_payoff_range.upper)
                .sub(Interval::point(complete_payoff_range.lower))?
                .mul(Interval::point(self.posterior_tv_upper))?
                .upper
        };
        let expanded = nominal.add(Interval {
            lower: -radius,
            upper: radius,
        })?;
        let result = Interval {
            lower: expanded.lower.max(complete_payoff_range.lower),
            upper: expanded.upper.min(complete_payoff_range.upper),
        };
        result.validate()?;
        Ok(result)
    }
}

/// A pairwise comparison in joint-kernel wealth units. `None` denotes
/// unavailable evidence. These fields never authorize a send.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootActionComparison {
    pub action: String,
    /// Identity of the selected modeled graph, including unresolved bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation_sha256: Option<String>,
    /// Selected observable graph in the model's decision-root coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modeled_continuation: Option<std::sync::Arc<ModeledContinuation>>,
    /// Authorization cash enclosure valid under conditioning on any represented
    /// successor. Add this to decision-root wealth, including at terminal nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_operating_profit_offset: Option<cell_enclosure::Interval>,
    pub plan: super::control::Plan,
    pub review_seconds: f64,
    pub model_value: f64,
    /// Modeled Maker notional through the operating end, in settlement currency.
    pub modeled_maker_notional: cell_enclosure::Interval,
    /// Change in represented wealth from this decision cut through disposal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_wealth_change: Option<cell_enclosure::Interval>,
    /// Booked wealth change since the authorized opening plus represented
    /// forward wealth after reconciling the starting mark and adding any
    /// enclosed unbooked executions in the root posterior.
    /// Excludes unreported non-execution cash flows, operating costs,
    /// rewards outside the ledger and statistical error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_operating_wealth_change: Option<cell_enclosure::Interval>,
    /// Represented operating wealth minus the authorized profit floor, in
    /// settlement currency. This carries the same evidence limits as wealth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_operating_profit_margin: Option<cell_enclosure::Interval>,
    /// Represented profit margin with the authorization's off-ledger cash
    /// bounds applied. Unreported trading cash and statistical error still
    /// require separate evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_adjusted_profit_margin: Option<cell_enclosure::Interval>,
    /// Complete enclosure on the represented continuation.
    pub represented_maker_notional: Option<cell_enclosure::Interval>,
    /// Maker notional through T on the same modeled policy under the
    /// conditioned root, after accounting for root filtering error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditioned_maker_notional: Option<cell_enclosure::Interval>,
    /// Bellman and arithmetic error at the represented posterior, before
    /// transporting the root filtering error or applying calibration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_delta: Option<cell_enclosure::Interval>,
    pub numerical_delta: Option<cell_enclosure::Interval>,
    /// Applies released statistical calibration to the transported interval
    /// and the difference of the two arms' authorized off-ledger cash bounds
    /// when supplied. An executable reference and hard risk checks are still
    /// required.
    pub qualified_delta: Option<cell_enclosure::Interval>,
    pub statistical_report: Option<String>,
    pub calibration_error: Option<cell_enclosure::Interval>,
    /// Support of the released payoff range and any accompanying calibration.
    pub paired_coordinates: Option<Vec<cell_enclosure::Interval>>,
    pub paired_payoff_range: Option<cell_enclosure::Interval>,
    /// Breach interval on the frozen comparison graph, including unknown
    /// represented suffixes. This interval is diagnostic only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_path_risk: Option<cell_enclosure::Interval>,
    /// Maximum-loss touch on the same represented continuation as wealth and turnover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub represented_loss_touch: Option<cell_enclosure::Interval>,
    /// Maximum-loss touch for this modeled policy after transporting root
    /// posterior error. Model and execution calibration are separate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditioned_loss_touch: Option<cell_enclosure::Interval>,
    /// Independently qualified through disposal for the exact compared root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_policy_path_risk: Option<cell_enclosure::Interval>,
    /// Current Core prefix only. Full-horizon path risk is reported separately.
    pub prefix_risk_refusal: Option<String>,
}

/// Node zero is the root. Shared posterior nodes retain all incoming edges.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeledContinuation {
    pub nodes: Vec<ContinuationNode>,
}

impl ModeledContinuation {
    pub(crate) fn fingerprint(&self) -> crate::Result<String> {
        super::controller::fingerprint(&("selected-observable-continuation-v2", self))
    }

    pub(super) fn check_root_review(
        &self,
        duration: f64,
        review_time: f64,
        review_ns: u64,
    ) -> crate::Result<()> {
        let root = self.nodes.first().ok_or("missing continuation root")?;
        if !duration.is_finite() || duration <= 0.0
            || root.successors.iter().any(|edge| edge.duration > duration)
        {
            return Err("selected continuation differs from the proposed review duration".into());
        }
        if root.first_arrival_law == Some(FirstArrivalLaw::ExactTimer) {
            let timer = root.exact_timer_successor()?;
            if timer.duration != duration
                || self.exact_silent_successor(0, review_time, review_ns)? != Some(timer.successor)
            {
                return Err("exact continuation timer differs from the scheduled review".into());
            }
        }
        Ok(())
    }

    /// Match a certified timer to the receipt time, without snapping a live
    /// receipt to a nearby model node.
    pub(crate) fn exact_silent_successor(
        &self,
        parent: usize,
        time: f64,
        at_ns: u64,
    ) -> crate::Result<Option<usize>> {
        let parent = self.nodes.get(parent).ok_or("unknown continuation parent")?;
        if parent.first_arrival_law != Some(FirstArrivalLaw::ExactTimer) {
            return Ok(None);
        }
        let edge = parent.exact_timer_successor()?;
        let child = self.nodes.get(edge.successor).ok_or("unknown continuation timer node")?;
        Ok((child.at_ns == at_ns && child.model_time == time).then_some(edge.successor))
    }

    pub(crate) fn check_observable_graph(
        &self,
        business_end: f64,
        request_ns: u64,
        fifo: Option<&super::market::FifoParameters>,
        absolute_deadline: impl Fn(f64) -> crate::Result<u64>,
    ) -> crate::Result<()> {
        use cell_enclosure::Interval;
        let mut incoming = vec![Vec::new(); self.nodes.len()];
        for (parent, node) in self.nodes.iter().enumerate() {
            check_decision_cancellation()?;
            // The request root is already a received integer instant.
            // Only modeled successors use the ceiling used for scheduling.
            let expected_ns = if parent == 0 {
                request_ns
            } else {
                absolute_deadline(node.model_time)?
            };
            if expected_ns != node.at_ns {
                return Err("continuation node has a mismatched absolute clock".into());
            }
            if node.successors.is_empty() {
                if node.action.is_some() || node.first_arrival_law.is_some()
                    || node.first_arrival_projection.is_some() || node.boundary.is_none()
                {
                    return Err("continuation leaf lacks a terminal boundary".into());
                }
                continue;
            }
            let Some(law) = node.first_arrival_law else {
                return Err("continuation transition lacks an action or arrival law".into());
            };
            if node.action.as_ref().is_none_or(String::is_empty) || node.boundary.is_some() {
                return Err("invalid continuation transition action or terminal boundary".into());
            }
            if law.numerically_exact() {
                node.exact_timer_successor()?;
            } else if !node.value.transition_error_unresolved
                || (node.model_time < business_end && !node.value.maker_bound_unresolved)
            {
                return Err("continuation value omits unresolved first-arrival error".into());
            }
            if let FirstArrivalLaw::ProjectionError(error) = law
                && !(0.0..=2.0).contains(&error)
            {
                return Err("invalid continuation projection L1 error".into());
            }
            if let Some(projection) = node.first_arrival_projection
                && law != FirstArrivalLaw::ProjectionError(projection.l1_upper()?)
            {
                return Err("continuation projection components differ from their L1 bound".into());
            }
            node.check_successor_observations(&self.nodes, fifo)?;
            let mut mass = Interval::point(0.0);
            for edge in &node.successors {
                let child = self.nodes.get(edge.successor).ok_or("unknown continuation node")?;
                // The producer records either the requested timer duration or
                // the difference to a receipt's represented time.
                let duration_matches = node.model_time + edge.duration == child.model_time
                    || child.model_time - node.model_time == edge.duration;
                if child.model_time <= node.model_time
                    || !edge.duration.is_finite() || edge.duration <= 0.0
                    || !duration_matches || edge.probability.lower < 0.0
                {
                    return Err("invalid continuation edge clock or probability".into());
                }
                let crosses_business_end = node.model_time < business_end
                    && child.model_time >= business_end;
                if (child.value.transition_error_unresolved && !node.value.transition_error_unresolved)
                    || (!crosses_business_end && child.value.maker_bound_unresolved
                        && !node.value.maker_bound_unresolved)
                {
                    return Err("continuation value omits unresolved successor error".into());
                }
                if edge.frozen_maker_notional.is_some() != crosses_business_end {
                    return Err("continuation must freeze Maker notional at the operating boundary".into());
                }
                if let Some(frozen_maker) = edge.frozen_maker_notional {
                    frozen_maker.validate()?;
                    if frozen_maker.lower < 0.0
                        || (child.successors.is_empty() && frozen_maker != child.value.maker_notional)
                    {
                        return Err("invalid continuation Maker notional at the operating boundary".into());
                    }
                }
                mass = mass.add(edge.probability)?;
                incoming[edge.successor].push(parent);
            }
            if mass.lower > 1.0 || mass.upper < 1.0 {
                return Err("continuation probabilities do not enclose unit mass".into());
            }
        }
        for (index, (node, mut parents)) in self.nodes.iter().zip(incoming).enumerate() {
            parents.sort_unstable();
            let mut recorded = node.predecessors.clone();
            recorded.sort_unstable();
            if recorded != parents || parents.is_empty() != (index == 0) {
                return Err("invalid continuation predecessors".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContinuationNode {
    pub posterior_sha256: String,
    pub model_time: f64,
    pub at_ns: u64,
    pub action: Option<String>,
    pub boundary: Option<ContinuationBoundary>,
    pub first_arrival_law: Option<FirstArrivalLaw>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_arrival_projection: Option<FirstArrivalProjection>,
    pub value: ContinuationValue,
    pub predecessors: Vec<usize>,
    pub successors: Vec<ContinuationEdge>,
}

impl ContinuationNode {
    pub(super) fn check_successor_observations(
        &self,
        nodes: &[Self],
        fifo: Option<&super::market::FifoParameters>,
    ) -> crate::Result<()> {
        let mut observations = std::collections::BTreeSet::new();
        let mut public_cells = Vec::new();
        let mut receipt_cells = Vec::new();
        for edge in &self.successors {
            check_decision_cancellation()?;
            let child = nodes.get(edge.successor).ok_or("unknown continuation node")?;
            if self.first_arrival_law == Some(FirstArrivalLaw::ExactTimer) && child.at_ns <= self.at_ns {
                return Err("exact continuation timer does not advance the scheduling clock".into());
            }
            if edge.observation.label.is_empty()
                || !observations.insert((
                    child.at_ns,
                    edge.observation.label.as_str(),
                    edge.observation.coordinates.as_slice(),
                ))
            {
                return Err("continuation has an empty or ambiguous successor observation".into());
            }
            if let Some(start) = edge.integration_start {
                if !start.is_finite() || start < self.model_time || start >= child.model_time
                    || edge.observation.label == FirstArrivalObservation::SILENT
                {
                    return Err("invalid continuation receipt integration cell".into());
                }
                receipt_cells.push((start, child.model_time));
            }
            if let Some(cell) = edge.observation.public_quantity()? {
                if !fifo.is_some_and(|fifo| {
                    fifo.supports_public_quantity(&cell.label, cell.side, cell.lower, cell.upper)
                }) {
                    return Err("continuation public quantity cell is outside its released label".into());
                }
                let source = (child.at_ns, cell.label, cell.side, edge.observation.coordinates.as_slice());
                public_cells.push((source, cell.lower, cell.upper));
            }
        }
        receipt_cells.sort_unstable_by(|(start, end), (other_start, other_end)| {
            start.total_cmp(other_start).then_with(|| end.total_cmp(other_end))
        });
        receipt_cells.dedup();
        if receipt_cells.windows(2).any(|cells| cells[0].1 > cells[1].0) {
            return Err("continuation has overlapping receipt integration cells".into());
        }
        public_cells.sort_unstable();
        if public_cells.iter().zip(public_cells.iter().skip(1)).any(|current_and_next| {
            let ((source, _, upper), (next_source, next_lower, _)) = current_and_next;
            source == next_source && upper.is_none_or(|upper| upper >= *next_lower)
        }) {
            return Err("continuation has overlapping public quantity cells".into());
        }
        Ok(())
    }

    fn exact_timer_successor(&self) -> crate::Result<&ContinuationEdge> {
        match self.successors.as_slice() {
            [edge] if edge.observation.is_silent_timer()
                && edge.probability == cell_enclosure::Interval::point(1.0) => Ok(edge),
            _ => Err("exact continuation timer requires one silent successor of unit mass".into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationEdge {
    pub observation: FirstArrivalObservation,
    pub probability: cell_enclosure::Interval,
    pub duration: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_start: Option<f64>,
    /// When present, Maker is frozen on this T-crossing edge. The successor
    /// value carries only disposal wealth and risk.
    pub frozen_maker_notional: Option<cell_enclosure::Interval>,
    pub successor: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContinuationBoundary {
    FlatWait { wealth_increment: cell_enclosure::Interval },
    Settled,
    ReviewCut,
    DisposalCut,
    ResourceCut,
    Unavailable { reason: String },
}

/// All components belong to the same selected continuation. Wealth remains
/// cumulative from the decision root when a successor is backed up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContinuationValue {
    pub wealth: cell_enclosure::Interval,
    pub maker_notional: cell_enclosure::Interval,
    pub hard_breach: Option<cell_enclosure::Interval>,
    pub loss_touch: Option<cell_enclosure::Interval>,
    pub approximated_mass: cell_enclosure::Interval,
    pub transition_error_unresolved: bool,
    pub maker_bound_unresolved: bool,
    pub latest_flat_time: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootComparison {
    pub policy_sha256: String,
    pub baseline: String,
    /// Auditable prefix only. Can exclude unreported cash and execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub booked_operating_wealth_change_18: Option<i128>,
    /// Committed operating opening, independent of reviews and model releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operating_opening_sha256: Option<String>,
    /// Conditional public Shadow choice from the modeled no-exposure root.
    /// Account eligibility and the actual execution prefix remain unverified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_shadow_candidate: Option<String>,
    pub posterior_budget: Option<ConditionedBellmanBudget>,
    /// Post prefixes that passed the checks for this evaluation's scope,
    /// including candidates whose numerical evaluation was unavailable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checked_post_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conditional_public_reference: bool,
    pub protection_due: bool,
    pub candidates: Vec<RootActionComparison>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionErrorReport {
    /// None when the selected exit/boundary has different continuation
    /// semantics from the evaluated candidates.
    #[serde(deserialize_with = "required_report_option")]
    pub chosen_candidate: Option<String>,
    /// Probability of any physical mandate breach through the same fixed T/g
    /// under the chosen actual feedback policy, including its past prefix.
    /// None if its future continuation or physical history is unidentified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_horizon_path_risk: Option<cell_enclosure::Interval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_comparison: Option<RootComparison>,
    pub omissions: Vec<String>,
}

impl DecisionErrorReport {
    /// Keep root values and graph identities for operator diagnostics.
    pub fn retain_diagnostic_summary(&mut self) {
        if let Some(comparison) = &mut self.root_comparison {
            for candidate in &mut comparison.candidates {
                candidate.modeled_continuation = None;
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
    pub time: f64,
    pub state: State,
    pub choice: Choice,
    pub value: f64,
    pub continuation_value: f64,
    pub next_review: f64,
    /// Advantage of the chosen action over the no-new-risk value:
    /// Q̂(S,a) − Ŵ(S). `None` when the baseline itself is chosen or no
    /// supported restricted value was given.
    pub advantage: Option<f64>,
    /// Required in serialized decisions; output without a scope report
    /// cannot silently acquire a new completeness claim.
    pub error_report: DecisionErrorReport,
    /// The decision carries no qualified new-risk choice for live dispatch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unidentified: bool,
}
