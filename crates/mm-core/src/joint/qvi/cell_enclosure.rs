//! Conditional Bellman bounds on continuous cells with discrete strata.
//!
//! This module checks finite interval algebra. It does NOT verify that supplied
//! probability/reward intervals enclose the joint kernel, that guards hold on a
//! cell, or that a policy is executable. Those are explicit proof obligations in
//! every result. No result here is a production qualification or a continuous
//! semigroup certificate. In particular a hash, a refinement difference, and a
//! caller's assertion cannot discharge those obligations.
//!
//! Values are bounded over an entire cell; maxima are never interpolated across
//! a risk boundary. Each successor is a posterior after a common observation,
//! with hidden paths already integrated. Failure, first-hit and omitted-tail
//! mass must remain in that same exhaustive joint probability row.

use crate::Result;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeSet;

/// Endpoints denote exact binary floating-point numbers. All operations below
/// round outwards; nonfinite endpoints and arithmetic overflow are errors.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interval {
    pub lower: f64,
    pub upper: f64,
}
impl Interval {
    pub fn point(value: f64) -> Self {
        Self {
            lower: value,
            upper: value,
        }
    }
    pub fn validate(self) -> Result<()> {
        if !self.lower.is_finite() || !self.upper.is_finite() || self.lower > self.upper {
            return Err("invalid cell interval".into());
        }
        Ok(())
    }
    fn rounded(lower: f64, upper: f64) -> Result<Self> {
        let result = Self {
            lower: lower.next_down(),
            upper: upper.next_up(),
        };
        result.validate()?;
        Ok(result)
    }
    pub fn add(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if self == Self::point(0.0) {
            return Ok(other);
        }
        if other == Self::point(0.0) {
            return Ok(self);
        }
        Self::rounded(self.lower + other.lower, self.upper + other.upper)
    }
    fn neg(self) -> Self {
        Self {
            lower: -self.upper,
            upper: -self.lower,
        }
    }
    pub fn sub(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if self.lower == self.upper && self == other {
            return Ok(Self::point(0.0));
        }
        self.add(other.neg())
    }
    pub fn mul(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if self == Self::point(0.0) || other == Self::point(0.0) {
            return Ok(Self::point(0.0));
        }
        if self == Self::point(1.0) {
            return Ok(other);
        }
        if other == Self::point(1.0) {
            return Ok(self);
        }
        let products = [
            self.lower * other.lower,
            self.lower * other.upper,
            self.upper * other.lower,
            self.upper * other.upper,
        ];
        if products.iter().any(|x| !x.is_finite()) {
            return Err("cell interval multiplication overflow".into());
        }
        Self::rounded(
            products.iter().copied().fold(f64::INFINITY, f64::min),
            products.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        )
    }

    /// Division by an interval strictly above zero, rounded outwards.
    pub fn div_positive(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        if other.lower <= 0.0 {
            return Err("interval denominator is not strictly positive".into());
        }
        if self == Self::point(0.0) {
            return Ok(self);
        }
        if other == Self::point(1.0) {
            return Ok(self);
        }
        let quotients = [
            self.lower / other.lower,
            self.lower / other.upper,
            self.upper / other.lower,
            self.upper / other.upper,
        ];
        Self::rounded(
            quotients.iter().copied().fold(f64::INFINITY, f64::min),
            quotients.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        )
    }
}

/// Exact comparison of a sum of nonnegative binary64 numbers with one.
/// TwoSum retains every rounding residual, including at the simplex boundary.
/// Addition of finite binary64 values has no subnormal rounding residual below
/// the smallest subnormal. No tolerance or silent normalization is used.
fn sum_cmp_one(values: impl IntoIterator<Item = f64>) -> Result<Ordering> {
    let mut expansion: Vec<f64> = Vec::new();
    for value in values.into_iter().chain(std::iter::once(-1.0)) {
        let mut carry = value;
        let mut next = Vec::with_capacity(expansion.len() + 1);
        for part in expansion {
            let sum = carry + part;
            if !sum.is_finite() {
                return Err("probability sum overflow".into());
            }
            let virtual_part = sum - carry;
            let error = (carry - (sum - virtual_part)) + (part - virtual_part);
            if error != 0.0 {
                next.push(error);
            }
            carry = sum;
        }
        if carry != 0.0 {
            next.push(carry);
        }
        expansion = next;
    }
    Ok(expansion.last().map_or(Ordering::Equal, |x| {
        if *x > 0.0 {
            Ordering::Greater
        } else {
            Ordering::Less
        }
    }))
}

/// A joint probability box intersected with the EXACT constraint sum p = 1.
/// It is not a collection of independent per-branch probabilities.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MassBox {
    pub probabilities: Vec<Interval>,
}
impl MassBox {
    pub fn validate(&self) -> Result<()> {
        if self.probabilities.is_empty() {
            return Err("empty joint probability row".into());
        }
        for probability in &self.probabilities {
            probability.validate()?;
            if probability.lower < 0.0 || probability.upper > 1.0 {
                return Err("joint probability interval outside [0,1]".into());
            }
        }
        if sum_cmp_one(self.probabilities.iter().map(|p| p.lower))? == Ordering::Greater
            || sum_cmp_one(self.probabilities.iter().map(|p| p.upper))? == Ordering::Less
        {
            return Err("joint probability box cannot conserve unit mass".into());
        }
        Ok(())
    }

    /// Exact support implication from the unit-mass constraint. No positive
    /// upper endpoint is dropped because it is small.
    pub fn possible_support(&self) -> Result<Vec<bool>> {
        self.validate()?;
        let fixed = sum_cmp_one(self.probabilities.iter().map(|p| p.lower))? == Ordering::Equal;
        Ok(self
            .probabilities
            .iter()
            .map(|p| p.upper > 0.0 && (!fixed || p.lower > 0.0))
            .collect())
    }
}

/// Enclose the exact normalization of the supplied finite binary numbers.
/// This does not recover rounding in the computation that produced `mass` and
/// is not by itself an enclosure of an actual physical posterior.
pub fn normalized_mass_box(mass: &[f64]) -> Result<MassBox> {
    if mass.is_empty()
        || mass.iter().any(|p| !p.is_finite() || *p < 0.0)
        || !mass.iter().any(|p| *p > 0.0)
    {
        return Err("invalid finite mass normalization input".into());
    }
    if sum_cmp_one(mass.iter().copied())? == Ordering::Equal {
        return Ok(MassBox {
            probabilities: mass.iter().copied().map(Interval::point).collect(),
        });
    }
    conditional_mass_box(
        &mass
            .iter()
            .copied()
            .map(Interval::point)
            .collect::<Vec<_>>(),
    )?
    .ok_or_else(|| "empty finite mass normalization".into())
}

/// Conditional normalization of a nonnegative joint-mass enclosure. If the
/// event can have zero mass, bounds apply only when it occurs; a zero lower
/// likelihood therefore widens the posterior, never manufactures a density.
/// None is reserved for an event proven to have zero mass everywhere.
pub fn conditional_mass_box(mass: &[Interval]) -> Result<Option<MassBox>> {
    if mass.is_empty() {
        return Err("empty conditional mass dimension".into());
    }
    let mut total = Interval::point(0.0);
    let mut positive = 0;
    for value in mass {
        value.validate()?;
        if value.lower < 0.0 {
            return Err("negative conditional mass".into());
        }
        positive += usize::from(value.upper > 0.0);
        total = total.add(*value)?;
    }
    if positive == 0 {
        return Ok(None);
    }
    let probabilities = mass
        .iter()
        .map(|value| {
            if value.upper == 0.0 {
                return Ok(Interval::point(0.0));
            }
            if positive == 1 {
                return Ok(Interval::point(1.0));
            }
            let enclosure = if total.lower > 0.0 {
                value.div_positive(total)?
            } else {
                Interval {
                    lower: value.div_positive(Interval::point(total.upper))?.lower,
                    upper: 1.0,
                }
            };
            Ok(Interval {
                lower: enclosure.lower.max(0.0),
                upper: enclosure.upper.min(1.0),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let result = MassBox { probabilities };
    result.validate()?;
    Ok(Some(result))
}

/// Enclose the minimum/maximum of sum p_i v_i over the conserved probability
/// box and the supplied continuation intervals. No sample or grid difference
/// enters this bound. The extremizing laws may differ between the two sides.
///
/// For any lambda, lambda + sum min_{p_i in [l_i,u_i]} p_i(v_i-lambda)
/// is a lower dual bound. The analogous maximum is an upper bound. A breakpoint
/// lambda=v_i contains a dual optimum. Prefix sums evaluate all breakpoints in
/// O(n log n), using outward arithmetic; exact primal feasibility is checked
/// separately. Thus floating-point optimizer choices cannot invalidate a bound.
pub fn mass_box_extrema(mass: &MassBox, values: &[Interval]) -> Result<Interval> {
    mass.validate()?;
    if values.len() != mass.probabilities.len() {
        return Err("joint probability/value dimension mismatch".into());
    }
    for value in values {
        value.validate()?;
    }
    let lower = dual_extremum(
        mass,
        &values.iter().map(|v| v.lower).collect::<Vec<_>>(),
        false,
    )?;
    let upper = dual_extremum(
        mass,
        &values.iter().map(|v| v.upper).collect::<Vec<_>>(),
        true,
    )?;
    let result = Interval { lower, upper };
    result.validate()?;
    Ok(result)
}

fn dual_extremum(mass: &MassBox, values: &[f64], maximize: bool) -> Result<f64> {
    // The public entry point has already validated every interval and proved
    // the conserved simplex nonempty. A convex combination always lies in
    // the coefficient hull. If the optional sharper dual calculation cannot
    // represent an intermediate outward endpoint, this hull remains a valid
    // finite bound. No model callback or support error is caught here.
    let hull = if maximize {
        values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
    } else {
        values.iter().copied().fold(f64::INFINITY, f64::min)
    };
    Ok(dual_extremum_sharpen(mass, values, maximize).unwrap_or(hull))
}

fn dual_extremum_sharpen(mass: &MassBox, values: &[f64], maximize: bool) -> Result<f64> {
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|i, j| values[*i].total_cmp(&values[*j]));
    // Below lambda: a maximum selects l, a minimum u. Above: conversely.
    let n = order.len();
    let mut prefix_mass = vec![Interval::point(0.0); n + 1];
    let mut prefix_value = prefix_mass.clone();
    let mut suffix_mass = prefix_mass.clone();
    let mut suffix_value = prefix_mass.clone();
    for k in 0..n {
        let i = order[k];
        let p = Interval::point(if maximize {
            mass.probabilities[i].lower
        } else {
            mass.probabilities[i].upper
        });
        prefix_mass[k + 1] = prefix_mass[k].add(p)?;
        prefix_value[k + 1] = prefix_value[k].add(p.mul(Interval::point(values[i]))?)?;
    }
    for k in (0..n).rev() {
        let i = order[k];
        let p = Interval::point(if maximize {
            mass.probabilities[i].upper
        } else {
            mass.probabilities[i].lower
        });
        suffix_mass[k] = suffix_mass[k + 1].add(p)?;
        suffix_value[k] = suffix_value[k + 1].add(p.mul(Interval::point(values[i]))?)?;
    }
    let mut bound = if maximize {
        f64::INFINITY
    } else {
        f64::NEG_INFINITY
    };
    for k in 0..n {
        let lambda = Interval::point(values[order[k]]);
        let probability = prefix_mass[k].add(suffix_mass[k])?;
        let weighted = prefix_value[k].add(suffix_value[k])?;
        // Algebraically identical to lambda + weighted - lambda*probability,
        // but a unit row with value 1e308 must not first form 2e308.
        let dual = weighted.add(lambda.mul(Interval::point(1.0).sub(probability)?)?)?;
        bound = if maximize {
            bound.min(dual.upper)
        } else {
            bound.max(dual.lower)
        };
    }
    // Convex combinations also lie between the smallest/largest coefficient.
    Ok(if maximize {
        bound.min(values.iter().copied().fold(f64::NEG_INFINITY, f64::max))
    } else {
        bound.max(values.iter().copied().fold(f64::INFINITY, f64::min))
    })
}

/// One continuous cell inside a fixed discrete order/FSM/latent-risk stratum.
/// `stratum` must preserve order bindings, conditional physical groups, pending
/// execution phases and path-risk latch states. Coordinate names include every
/// physical/risk/Hawkes/age coordinate; belief component keys preserve the
/// conditional groups, not merely an aggregated hidden-state marginal.
///
/// `guard_region` names an additional, potentially nonconvex subset of this
/// box. Its membership and the coverage of all cells require external proof;
/// this module does not mistake this opaque name for a verified predicate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellDomain {
    pub model_identity: String,
    pub exit_identity: String,
    pub fixed_end: f64,
    pub stratum: String,
    pub time: Interval,
    pub coordinates: Vec<(String, Interval)>,
    pub belief_components: Vec<String>,
    pub belief_mass: MassBox,
    pub guard_region: String,
}
impl CellDomain {
    fn validate(&self) -> Result<()> {
        self.time.validate()?;
        self.belief_mass.validate()?;
        if !self.fixed_end.is_finite()
            || self.time.upper > self.fixed_end
            || self.model_identity.is_empty()
            || self.exit_identity.is_empty()
            || self.stratum.is_empty()
            || self.guard_region.is_empty()
            || self.belief_components.len() != self.belief_mass.probabilities.len()
        {
            return Err("invalid fixed-contract Bellman cell".into());
        }
        let mut names = BTreeSet::new();
        for (name, bounds) in &self.coordinates {
            if name.is_empty() || !names.insert(name) {
                return Err("duplicate or empty cell coordinate".into());
            }
            bounds.validate()?;
        }
        let mut components = BTreeSet::new();
        if self
            .belief_components
            .iter()
            .any(|key| key.is_empty() || !components.insert(key))
        {
            return Err("duplicate or empty conditional belief component".into());
        }
        Ok(())
    }
}

/// Quantifiers apply on the WHOLE actual cell, including its guard_region.
/// MayLegal is not a license to execute the action at any particular point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Guard {
    MustLegal,
    MayLegal,
    Illegal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyLower {
    pub value: f64,
    /// Identity of one common-observation policy feasible throughout this cell.
    /// The identity is a reference, not a verified executability certificate.
    pub policy: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationEnvelope {
    pub lower: Option<PolicyLower>,
    pub upper: Option<f64>,
}
impl ContinuationEnvelope {
    fn validate(&self) -> Result<()> {
        if self
            .lower
            .as_ref()
            .is_some_and(|p| !p.value.is_finite() || p.policy.is_empty())
            || self.upper.is_some_and(|v| !v.is_finite())
            || self
                .lower
                .as_ref()
                .zip(self.upper)
                .is_some_and(|(l, u)| l.value > u)
        {
            return Err("invalid continuation envelope".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationCell {
    /// Includes observation-reference stratum (density/Dirac/singular part).
    /// All latent sources giving this observation must share one continuation.
    pub observation: String,
    pub destination_cell: String,
    pub continuation: ContinuationEnvelope,
}

/// Records what a local monetary error claims. Only the exact represented
/// operator and an externally checkable bound can enter a conditional result.
/// The latter remains an outstanding proof obligation, never certified here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ErrorBasis {
    ExactRepresentedOperator,
    ExternalBound { witness: String },
    EmpiricalEstimate { description: String },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalError {
    pub money: f64,
    pub basis: ErrorBasis,
}
impl LocalError {
    fn usable_amount(&self) -> Result<Option<f64>> {
        if !self.money.is_finite() || self.money < 0.0 {
            return Err("invalid local cell error".into());
        }
        match &self.basis {
            ErrorBasis::ExactRepresentedOperator if self.money == 0.0 => Ok(Some(0.0)),
            ErrorBasis::ExactRepresentedOperator => {
                Err("exact represented operator has nonzero error".into())
            }
            ErrorBasis::ExternalBound { witness } if !witness.is_empty() => Ok(Some(self.money)),
            ErrorBasis::ExternalBound { .. } => {
                Err("missing external operator-error witness".into())
            }
            ErrorBasis::EmpiricalEstimate { description } if !description.is_empty() => Ok(None),
            ErrorBasis::EmpiricalEstimate { .. } => {
                Err("missing empirical-error description".into())
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionCell {
    pub id: String,
    pub guard: Guard,
    /// Probability of the exhaustive joint observation partition, including
    /// failed/first-hit/tail outcomes; never conditional on success or survival.
    pub mass: MassBox,
    pub observations: Vec<ObservationCell>,
    /// Expected incremental wealth on these SAME paths (not per-branch reward
    /// counted again, and not an independent fill/mark prediction).
    pub reward: Interval,
    pub observation_partition_complete: bool,
    /// Conditional error of this Bellman operator on the supplied continuation
    /// envelope, including any kernel/time/quadrature/projection/tail defects.
    /// None and empirical estimates yield unidentified action bounds.
    pub local_error: Option<LocalError>,
}

/// Candidate restriction is separate from the error inside supplied actions.
/// An outside upper bound is an ABSOLUTE Q-value upper bound over every omitted
/// legal action, including continuous review times, not a sampled scope gap.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ActionCoverage {
    Complete,
    Subset { outside_upper: Option<f64> },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellInput {
    pub domain: CellDomain,
    pub actions: Vec<ActionCell>,
    pub coverage: ActionCoverage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalActionBound {
    pub action: String,
    pub guard: Guard,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    /// One child policy per positive-possible observation, only when lower is
    /// present. No policy is chosen by the unobservable hidden-source index.
    pub continuation_policies: Vec<(String, String)>,
}

/// None means unidentified, not zero and not negative infinity. All fields are
/// conditional mathematical conclusions; no field certifies the actual K.
#[derive(Debug, Clone, Serialize)]
pub struct ConditionalCellBound {
    pub lower: Option<f64>,
    pub lower_action: Option<String>,
    pub candidate_upper: Option<f64>,
    pub full_upper: Option<f64>,
    pub actions: Vec<ConditionalActionBound>,
    /// Always false. A separate continuous-kernel/guard/coverage/terminal
    /// certificate must be implemented and checked before production use.
    pub production_qualified: bool,
    pub outstanding_obligations: Vec<String>,
}

/// Conditional Bellman inference with nonconvex belief-dependent guards.
/// MustLegal actions can supply executable-policy lower bounds; MustLegal and
/// MayLegal actions both enter the upper relaxation. Any unknown possible child
/// blocks that side of the action, even if its probability is tiny.
pub fn cell_bellman(input: &CellInput) -> Result<ConditionalCellBound> {
    input.domain.validate()?;
    let mut ids = BTreeSet::new();
    let mut actions = Vec::new();
    let mut obligations = vec![
        "Verify the joint kernel, same-path reward and exhaustive observation measures over the entire fixed T/g cell.".into(),
        "Verify cell/stratum membership, conditional belief groups, nonconvex guards and executable continuation policies.".into(),
        "Verify first-passage/tail mass, terminal g and the claimed complete or omitted action cover.".into(),
    ];
    for action in &input.actions {
        if action.id.is_empty() || !ids.insert(&action.id) {
            return Err("duplicate or empty cell action".into());
        }
        action.mass.validate()?;
        action.reward.validate()?;
        if action.mass.probabilities.len() != action.observations.len() {
            return Err("cell action observation dimension mismatch".into());
        }
        let mut observations = BTreeSet::new();
        for child in &action.observations {
            if child.observation.is_empty()
                || child.destination_cell.is_empty()
                || !observations.insert(&child.observation)
            {
                return Err("cell observation is empty or split before common maximization".into());
            }
            child.continuation.validate()?;
        }
        let error = match &action.local_error {
            Some(error) => {
                let amount = error.usable_amount()?;
                if let ErrorBasis::ExternalBound { witness } = &error.basis {
                    obligations.push(format!(
                        "Recompute operator-error witness for {}: {}",
                        action.id, witness
                    ));
                }
                amount
            }
            None => None,
        };
        let mut bound = ConditionalActionBound {
            action: action.id.clone(),
            guard: action.guard,
            lower: None,
            upper: None,
            continuation_policies: vec![],
        };
        if action.guard != Guard::Illegal && action.observation_partition_complete {
            if let Some(error) = error {
                // If the lower bounds already sum to one, conservation fixes
                // every probability at its lower endpoint. A nominal positive
                // upper bound cannot make a forced-zero child reachable.
                let fixed_mass = sum_cmp_one(action.mass.probabilities.iter().map(|p| p.lower))?
                    == Ordering::Equal;
                let mut lower_values = Vec::new();
                let mut upper_values = Vec::new();
                let mut policies = Vec::new();
                let mut lower_known = action.guard == Guard::MustLegal;
                let mut upper_known = true;
                for (probability, child) in
                    action.mass.probabilities.iter().zip(&action.observations)
                {
                    if probability.upper == 0.0 || (fixed_mass && probability.lower == 0.0) {
                        lower_values.push(Interval::point(0.0));
                        upper_values.push(Interval::point(0.0));
                        continue;
                    }
                    match &child.continuation.lower {
                        Some(policy) => {
                            lower_values.push(Interval::point(policy.value));
                            policies.push((child.observation.clone(), policy.policy.clone()));
                        }
                        None => {
                            lower_known = false;
                            lower_values.push(Interval::point(0.0));
                        }
                    }
                    match child.continuation.upper {
                        Some(value) => upper_values.push(Interval::point(value)),
                        None => {
                            upper_known = false;
                            upper_values.push(Interval::point(0.0));
                        }
                    }
                }
                if lower_known {
                    let integral = mass_box_extrema(&action.mass, &lower_values)?;
                    bound.lower = Some(
                        action
                            .reward
                            .add(integral)?
                            .sub(Interval::point(error))?
                            .lower,
                    );
                    bound.continuation_policies = policies;
                }
                if upper_known {
                    let integral = mass_box_extrema(&action.mass, &upper_values)?;
                    bound.upper = Some(
                        action
                            .reward
                            .add(integral)?
                            .add(Interval::point(error))?
                            .upper,
                    );
                }
            }
        }
        actions.push(bound);
    }
    let best = actions
        .iter()
        .filter_map(|a| a.lower.map(|v| (v, a.action.clone())))
        .max_by(|a, b| a.0.total_cmp(&b.0));
    let possible: Vec<_> = actions
        .iter()
        .filter(|a| a.guard != Guard::Illegal)
        .collect();
    let candidate_upper = if possible.is_empty() || possible.iter().any(|a| a.upper.is_none()) {
        None
    } else {
        possible
            .iter()
            .filter_map(|a| a.upper)
            .max_by(f64::total_cmp)
    };
    let full_upper = match input.coverage {
        ActionCoverage::Complete => candidate_upper,
        ActionCoverage::Subset {
            outside_upper: Some(outside),
        } => {
            if !outside.is_finite() {
                return Err("nonfinite omitted-action upper bound".into());
            }
            if possible.is_empty() {
                Some(outside)
            } else {
                candidate_upper.map(|inside| inside.max(outside))
            }
        }
        ActionCoverage::Subset {
            outside_upper: None,
        } => None,
    };
    if best
        .as_ref()
        .zip(full_upper)
        .is_some_and(|(lower, upper)| lower.0 > upper)
    {
        return Err("inconsistent cell lower and full upper bounds".into());
    }
    Ok(ConditionalCellBound {
        lower: best.as_ref().map(|b| b.0),
        lower_action: best.map(|b| b.1),
        candidate_upper,
        full_upper,
        actions,
        production_qualified: false,
        outstanding_obligations: obligations,
    })
}

#[cfg(test)]
mod cell_enclosure_invariants {
    use super::*;

    fn domain() -> CellDomain {
        CellDomain {
            model_identity: "fixed-kernel".into(),
            exit_identity: "fixed-g".into(),
            fixed_end: 2.0,
            stratum: "same-order-bindings-and-risk-latch".into(),
            time: Interval {
                lower: 0.0,
                upper: 1.0,
            },
            coordinates: vec![(
                "remaining-risk".into(),
                Interval {
                    lower: 0.0,
                    upper: 1.0,
                },
            )],
            belief_components: vec!["conditional-group/hidden-0".into()],
            belief_mass: MassBox {
                probabilities: vec![Interval::point(1.0)],
            },
            guard_region: "whole-box".into(),
        }
    }
    fn action(id: &str, guard: Guard, reward: f64) -> ActionCell {
        ActionCell {
            id: id.into(),
            guard,
            mass: MassBox {
                probabilities: vec![Interval::point(1.0)],
            },
            observations: vec![ObservationCell {
                observation: "common-observation".into(),
                destination_cell: "terminal-cell".into(),
                continuation: ContinuationEnvelope {
                    lower: Some(PolicyLower {
                        value: 0.0,
                        policy: "execute-g".into(),
                    }),
                    upper: Some(0.0),
                },
            }],
            reward: Interval::point(reward),
            observation_partition_complete: true,
            local_error: Some(LocalError {
                money: 0.0,
                basis: ErrorBasis::ExactRepresentedOperator,
            }),
        }
    }

    #[test]
    fn conservation_extrema_and_exact_boundary_rejection() {
        let row = MassBox {
            probabilities: vec![
                Interval {
                    lower: 0.25,
                    upper: 0.75,
                },
                Interval {
                    lower: 0.125,
                    upper: 0.875,
                },
            ],
        };
        let bound = mass_box_extrema(&row, &[Interval::point(-4.0), Interval::point(8.0)]).unwrap();
        // p1=1-p0: extrema are -1 and 5, not the independent-box -2 and 6.
        assert!(bound.lower <= -1.0 && bound.lower > -1.0 - 1e-12);
        assert!(bound.upper >= 5.0 && bound.upper < 5.0 + 1e-12);
        let tiny = f64::from_bits(1);
        assert!(
            MassBox {
                probabilities: vec![Interval::point(1.0), Interval::point(tiny)]
            }
            .validate()
            .is_err()
        );
        assert!(
            MassBox {
                probabilities: vec![Interval::point(1.0f64.next_down()), Interval::point(tiny)]
            }
            .validate()
            .is_err()
        );
        assert_eq!(sum_cmp_one([0.5, 0.25, 0.25]).unwrap(), Ordering::Equal);
        let large = 1e308;
        let point = MassBox {
            probabilities: vec![Interval::point(1.0)],
        };
        assert_eq!(
            mass_box_extrema(&point, &[Interval::point(large)]).unwrap(),
            Interval::point(large)
        );
        // Dual prefix/suffix sums can overflow even though every convex
        // combination is finite. The coefficient hull is still a proof.
        let broad = MassBox {
            probabilities: vec![
                Interval {
                    lower: 0.0,
                    upper: 1.0,
                },
                Interval {
                    lower: 0.0,
                    upper: 1.0,
                },
            ],
        };
        assert_eq!(
            mass_box_extrema(&broad, &[Interval::point(large), Interval::point(large)]).unwrap(),
            Interval::point(large)
        );
    }

    #[test]
    fn guard_jump_is_not_interpolated_and_scope_stays_separate() {
        let mut input = CellInput {
            domain: domain(),
            actions: vec![
                action("safe", Guard::MustLegal, 0.0),
                action("threshold-action", Guard::MayLegal, 1.0),
            ],
            coverage: ActionCoverage::Subset {
                outside_upper: None,
            },
        };
        let result = cell_bellman(&input).unwrap();
        assert_eq!(result.lower_action.as_deref(), Some("safe"));
        assert_eq!(result.actions[1].lower, None);
        assert!(result.candidate_upper.unwrap() >= 1.0);
        assert_eq!(result.full_upper, None);
        assert!(!result.production_qualified);
        input.coverage = ActionCoverage::Complete;
        assert!(cell_bellman(&input).unwrap().full_upper.unwrap() >= 1.0);
        input.actions[1].guard = Guard::Illegal;
        assert_eq!(cell_bellman(&input).unwrap().full_upper, Some(0.0));
    }

    #[test]
    fn positive_unknown_child_and_missing_operator_error_never_become_zero() {
        let mut a = action("hold", Guard::MustLegal, 0.0);
        let mut unknown = a.observations[0].clone();
        unknown.observation = "unresolved-first-hit".into();
        unknown.continuation = ContinuationEnvelope {
            lower: None,
            upper: None,
        };
        a.observations.push(unknown);
        a.mass.probabilities = vec![
            Interval {
                lower: 0.0,
                upper: 1.0,
            },
            Interval {
                lower: 0.0,
                upper: f64::from_bits(1),
            },
        ];
        let mut input = CellInput {
            domain: domain(),
            actions: vec![a],
            coverage: ActionCoverage::Complete,
        };
        let unknown = cell_bellman(&input).unwrap();
        assert_eq!(unknown.lower, None);
        assert_eq!(unknown.full_upper, None);
        input.actions[0].mass.probabilities[1] = Interval::point(0.0);
        assert!(cell_bellman(&input).unwrap().lower.is_some());
        input.actions[0].mass.probabilities[0] = Interval::point(1.0);
        input.actions[0].mass.probabilities[1] = Interval {
            lower: 0.0,
            upper: f64::from_bits(1),
        };
        assert!(cell_bellman(&input).unwrap().lower.is_some());
        input.actions[0].local_error = None;
        assert_eq!(cell_bellman(&input).unwrap().lower, None);
        input.actions[0].local_error = Some(LocalError {
            money: 0.0,
            basis: ErrorBasis::EmpiricalEstimate {
                description: "identical refinements are not a proof".into(),
            },
        });
        assert_eq!(cell_bellman(&input).unwrap().full_upper, None);
    }

    #[test]
    fn duplicate_observation_and_incomplete_partition_are_not_hidden_policies() {
        let mut a = action("hold", Guard::MustLegal, 0.0);
        a.mass.probabilities = vec![Interval::point(0.5), Interval::point(0.5)];
        a.observations.push(a.observations[0].clone());
        let mut input = CellInput {
            domain: domain(),
            actions: vec![a],
            coverage: ActionCoverage::Complete,
        };
        assert!(cell_bellman(&input).is_err());
        input.actions[0].observations[1].observation = "different-observation".into();
        input.actions[0].observation_partition_complete = false;
        let result = cell_bellman(&input).unwrap();
        assert_eq!(result.lower, None);
        assert_eq!(result.full_upper, None);
    }
}
