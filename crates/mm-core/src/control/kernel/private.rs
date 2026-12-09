//! Private successor laws of one joint event (#407 A1, final design §6–7):
//! the FIFO queue ahead of a working order, its same-price service by a
//! public aggregate print, and the competing answer clock of a command.
//!
//! Every law returns, per outcome, a probability enclosure together with
//! the estimate of the declared point model. The enclosure prices the path;
//! the estimate only orders refinement and feeds diagnostics. No outcome is
//! dropped: mass that is too small to expand individually is returned in a
//! single residual whose successor is left to the bounded tail reader.
//!
//! Model statements (each is a testable hypothesis, calibrated by K8):
//! * Queue removal ahead: each external lot ahead of an own order leaves
//!   without a trade at the rate of `QueueRemovalLaw::ahead_rate`
//!   independently of the other lots, so over an elapsed time Δ the queue
//!   ahead A becomes Binomial(A, e^{−rΔ}) before the event is applied
//!   (`QueueBelief::thinned`). An unknown displayed level L ≥ A gives the
//!   rate interval spanned by L ∈ [A, ∞).
//! * Same-price service: an aggregate print at the order's own price
//!   executes against the single visible FIFO queue of that price. Its
//!   ordinary (non-RPI) quantity is the service V of that queue, including
//!   any own execution, and F = min(Q, max(V − A, 0)) with the queue after
//!   the print max(A − V, 0) (final design §6). The ordinary quantity
//!   comes from the published joint law of the print's total and ordinary
//!   quantity; its position inside a class is not identified, so an
//!   outcome that depends on it carries the class mass as its upper bound.
//! * Command answers: per cause cumulative incidences F_c of the command
//!   law with a common survival denominator for a command already in
//!   flight (final design §6), with the published discretization error.
//!   The answer clock is taken independent of the public first arrival
//!   given the cut.
use super::{Interval, Result};
use crate::control::model::{
    CommandOperation, ConfirmationLatencyLaw, ConfirmationLatencyPoint, QueueRemovalLaw,
};

/// One outcome of a private law: its value, a probability enclosure and
/// the point model's estimate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Outcome<T> {
    pub value: T,
    pub mass: Interval,
    pub estimate: f64,
}

/// Outcomes plus the mass that was not expanded individually.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OutcomeLaw<T> {
    pub outcomes: Vec<Outcome<T>>,
    /// Upper bound of the probability of every outcome not listed.
    pub residual: Interval,
}

impl<T> OutcomeLaw<T> {
    fn point(value: T) -> Self {
        Self {
            outcomes: vec![Outcome { value, mass: Interval::point(1.0), estimate: 1.0 }],
            residual: Interval::point(0.0),
        }
    }
}

/// Relative outward inflation for a product of `terms` correctly rounded
/// binary64 operations.
fn inflate(value: f64, terms: u64) -> Interval {
    let slack = value.abs() * f64::EPSILON * (terms as f64 + 4.0);
    Interval { lower: (value - slack).max(0.0), upper: value + slack }
}

/// Binomial(n, p) probability mass at k for an exact p, by the product of
/// ratios from k = 0 in log space.
fn binomial_mass(n: u64, k: u64, p: f64) -> f64 {
    if p <= 0.0 {
        return if k == 0 { 1.0 } else { 0.0 };
    }
    if p >= 1.0 {
        return if k == n { 1.0 } else { 0.0 };
    }
    let mut log = 0.0_f64;
    // ln C(n, k) = Σ_{i<k} ln((n − i)/(i + 1)).
    for i in 0..k.min(n - k) {
        log += ((n - i) as f64).ln() - ((i + 1) as f64).ln();
    }
    log += k as f64 * p.ln() + (n - k) as f64 * (-p).ln_1p();
    log.exp()
}

/// Binomial(n, p) with p only known to lie in `survival`. Each outcome's
/// mass is enclosed by its extremes over p: the mass at k is unimodal in p
/// with its maximum at k/n. Outcomes whose upper mass is below `negligible`
/// are lumped into the residual instead of being listed.
pub(crate) fn binomial_outcomes(n: u64, survival: Interval, negligible: f64) -> Result<OutcomeLaw<u64>> {
    let survival = survival.probability()?;
    if n == 0 {
        return Ok(OutcomeLaw::point(0));
    }
    if survival.lower == 1.0 {
        return Ok(OutcomeLaw::point(n));
    }
    let estimate_p = survival.midpoint();
    let mut outcomes = Vec::new();
    let mut residual = Interval::point(0.0);
    for k in 0..=n {
        let peak = (k as f64 / n as f64).clamp(survival.lower, survival.upper);
        let upper = binomial_mass(n, k, peak);
        let lower = binomial_mass(n, k, survival.lower).min(binomial_mass(n, k, survival.upper));
        let mass = Interval::new(inflate(lower, 2 * n).lower, inflate(upper, 2 * n).upper.min(1.0))?;
        if mass.upper < negligible {
            residual = residual.add(Interval::new(0.0, mass.upper)?)?;
            continue;
        }
        outcomes.push(Outcome { value: k, mass, estimate: binomial_mass(n, k, estimate_p) });
    }
    Ok(OutcomeLaw { outcomes, residual: residual.probability()? })
}

/// Per-lot removal rate of the lots ahead, 1/s, for `ahead` lots ahead at a
/// level of `level` displayed external lots, or over every level ≥ ahead.
pub(crate) fn ahead_rate(law: &QueueRemovalLaw, side: i8, ahead: u64, level: Option<u64>) -> Result<Interval> {
    let ahead_lots = i64::try_from(ahead).map_err(|_| "queue ahead overflow")?;
    if let Some(level) = level {
        let level = i64::try_from(level.max(ahead)).map_err(|_| "queue level overflow")?;
        let rate = law.ahead_rate(side, ahead_lots, level);
        if !(rate.is_finite() && rate >= 0.0) {
            return Err("invalid queue removal rate".into());
        }
        return Ok(inflate(rate, 8));
    }
    // L = A gives the level rate r, L → ∞ gives ω r.
    let base = law.per_lot_second[usize::from(side < 0)];
    let far = base * law.ahead_odds;
    if !(base.is_finite() && base >= 0.0 && far.is_finite()) {
        return Err("invalid queue removal rate".into());
    }
    Ok(Interval::new(inflate(base.min(far), 4).lower, inflate(base.max(far), 4).upper)?)
}

/// Survival e^{−rΔ} of one lot ahead over an elapsed time support.
pub(crate) fn lot_survival(rate: Interval, elapsed_seconds: Interval) -> Result<Interval> {
    rate.validate()?;
    elapsed_seconds.validate()?;
    if rate.lower < 0.0 || elapsed_seconds.lower < 0.0 {
        return Err("negative queue removal exposure".into());
    }
    let exposure = rate.mul(elapsed_seconds)?.max(Interval::point(0.0));
    Interval::new(-exposure.upper, -exposure.lower)?.exp()?.probability()
}

/// One class of the same-price service V of a print, with its probability
/// conditional on the print's total-quantity cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ServiceClass {
    pub lower: u64,
    /// None: the open tail class.
    pub upper: Option<u64>,
    pub mass: Interval,
    pub estimate: f64,
}

/// The FIFO result of one print at an own order's price.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ServiceResult {
    pub filled: u64,
    pub ahead_after: u64,
}

/// F = min(Q, max(V − A, 0)) and A′ = max(A − V, 0) over the service
/// classes. A class whose whole range gives one result keeps its mass; a
/// class spanning several results gives each of them the class mass as an
/// upper bound and the uniform share as the estimate. Identical results of
/// different classes are combined.
pub(crate) fn service_outcomes(
    ahead: u64,
    remaining: u64,
    classes: &[ServiceClass],
) -> Result<OutcomeLaw<ServiceResult>> {
    if remaining == 0 {
        return Err("service of an order without a remainder".into());
    }
    let mut by_result = std::collections::BTreeMap::<ServiceResult, (Interval, Interval, f64)>::new();
    let mut add = |result: ServiceResult, lower: f64, upper: f64, estimate: f64| -> Result<()> {
        let entry = by_result.entry(result)
            .or_insert((Interval::point(0.0), Interval::point(0.0), 0.0));
        entry.0 = entry.0.add(Interval::point(lower))?;
        entry.1 = entry.1.add(Interval::point(upper))?;
        entry.2 += estimate;
        Ok(())
    };
    for class in classes {
        class.mass.validate()?;
        if class.mass.upper == 0.0 {
            continue;
        }
        let result_at = |v: u64| ServiceResult {
            filled: v.saturating_sub(ahead).min(remaining),
            ahead_after: ahead.saturating_sub(v),
        };
        // Distinct results inside the class range: every v ≤ A changes the
        // queue left, every v in (A, A + Q] changes the fill, and every
        // v ≥ A + Q gives the full fill.
        let saturation = ahead.saturating_add(remaining);
        let first = class.lower;
        let last = class.upper.map_or(saturation.max(first), |upper| upper.min(saturation.max(first)));
        let open_beyond = class.upper.is_none_or(|upper| upper > last);
        let distinct = last.saturating_sub(first).saturating_add(1);
        if distinct == 1 && (!open_beyond || result_at(first) == result_at(saturation.max(first))) {
            add(result_at(first), class.mass.lower, class.mass.upper, class.estimate)?;
            continue;
        }
        // Uniform share inside a finite class for the estimate; the open
        // tail class puts its estimate on the saturated result.
        let width = class.upper.map(|upper| upper - first + 1);
        for v in first..=last {
            let share = match width {
                Some(width) if v < last || !open_beyond => 1.0 / width as f64,
                Some(width) => (class.upper.unwrap_or(last) - last + 1) as f64 / width as f64,
                None => if v == last { 1.0 } else { 0.0 },
            };
            add(result_at(v), 0.0, class.mass.upper, class.estimate * share)?;
        }
    }
    let mut outcomes = Vec::with_capacity(by_result.len());
    for (value, (lower, upper, estimate)) in by_result {
        outcomes.push(Outcome {
            value,
            mass: Interval::new(lower.lower, upper.upper.min(1.0))?,
            estimate,
        });
    }
    Ok(OutcomeLaw { outcomes, residual: Interval::point(0.0) })
}

/// Venue answer of a command that proves its effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AnswerCause {
    /// Post or Amend installed, or Cancel applied.
    Applied,
    /// Amend terminated the order instead of amending it.
    Terminated,
    Rejected,
}

/// Where the cause masses of one answer come from.
enum CauseLaw<'a> {
    /// Published cumulative incidences F_c of every possible cause, each
    /// with its sup-norm error.
    Incidences(Vec<(AnswerCause, &'a [ConfirmationLatencyPoint], f64)>),
    /// Only the resolution clock R is published (no own answer of the
    /// operation yet). Causes listed as `exact` take the whole increment of
    /// R (the venue rules or a structural statement leave no other
    /// outcome); otherwise every possible cause keeps the support [0, ΔR].
    Resolution {
        answered: &'a [ConfirmationLatencyPoint],
        error: f64,
        causes: Vec<AnswerCause>,
        exact: bool,
    },
}

/// Competing-risk answer clock of one command (final design §6, "已在途命令
/// 的条件时钟与误差"): per cause cumulative incidence F_c from the decision
/// cut, read conditional on no answer at the time t_in the conditioning
/// state was reached, G_c(t) = (F_c(t) − F_c(t_in)) / S(t_in) with the
/// common survival S = 1 − ΣF_c. The published CDF error d enters every
/// incidence, t_in ranges over its whole time support, and each ratio is
/// enclosed at its joint extremes; no cause is normalized on its own. No
/// positive lower bound of S(t_in) leaves the clock Unknown.
///
/// The decision time may itself be a support [d0, d1] (an intent released
/// by its predecessor's answer inside the model). Every CDF read at an
/// absolute time t then encloses the law over the elapsed times
/// [t − d1, t − d0]; the CDF is nondecreasing, so its ends bound it.
pub(crate) struct CommandClock<'a> {
    law: CauseLaw<'a>,
    decision_ns: [u64; 2],
}

impl<'a> CommandClock<'a> {
    pub(crate) fn new(
        latency: &'a ConfirmationLatencyLaw,
        operation: CommandOperation,
        decision_ns: [u64; 2],
    ) -> Result<Self> {
        if decision_ns[0] > decision_ns[1] {
            return Err("invalid command decision support".into());
        }
        let index = match operation {
            CommandOperation::Post => 0,
            CommandOperation::Cancel => 1,
            CommandOperation::Amend => 2,
        };
        let error = latency.discretization();
        let basis = &latency.basis[index];
        let applied = latency.operations[index].as_slice();
        let law = if basis.outcome_share_known && !applied.is_empty() {
            let rejected = latency.rejected[index].as_deref()
                .ok_or("Unknown: command law has outcome shares but no rejection incidence")?;
            let mut causes = vec![
                (AnswerCause::Applied, applied, error[index]),
                (AnswerCause::Rejected, rejected, error[index]),
            ];
            if operation == CommandOperation::Amend {
                let terminated = latency.amend_terminated.as_deref()
                    .ok_or("Unknown: amendment law has no termination incidence")?;
                causes.push((AnswerCause::Terminated, terminated, error[3]));
            }
            CauseLaw::Incidences(causes)
        } else {
            let answered = latency.answered[index].as_slice();
            if answered.is_empty() {
                return Err("Unknown: command has no resolution clock".into());
            }
            // Before the operation's own first answer the outcome keeps the
            // support of the venue rules: a Post installs or is refused, an
            // Amend amends, terminates or is refused. A Cancel of a healthy
            // admitted channel has the structural no-refusal statement.
            let structural_cancel = operation == CommandOperation::Cancel
                && basis.rejection_source == super::super::model::ShareSource::StructuralNoCancelRefusal
                && basis.rejection_share == Some(0.0);
            let (causes, exact) = match operation {
                CommandOperation::Cancel if structural_cancel => (vec![AnswerCause::Applied], true),
                CommandOperation::Cancel | CommandOperation::Post => {
                    (vec![AnswerCause::Applied, AnswerCause::Rejected], false)
                }
                CommandOperation::Amend => (
                    vec![AnswerCause::Applied, AnswerCause::Terminated, AnswerCause::Rejected], false,
                ),
            };
            CauseLaw::Resolution { answered, error: error[index], causes, exact }
        };
        Ok(Self { law, decision_ns })
    }

    /// Elapsed seconds since the decision at `at_ns`: [t − d1, t − d0],
    /// the lower end clamped at the decision.
    fn seconds(&self, at_ns: u64) -> Result<[f64; 2]> {
        let most = at_ns.checked_sub(self.decision_ns[0])
            .ok_or("command clock read before its decision")?;
        let least = at_ns.saturating_sub(self.decision_ns[1]);
        Ok([least as f64 / 1e9, most as f64 / 1e9])
    }

    /// The CDF at an absolute time: the published point at the latest
    /// retained time at or before each elapsed end, with its error.
    fn incidence_at(points: &[ConfirmationLatencyPoint], elapsed: [f64; 2], error: f64) -> Result<Interval> {
        let least = Self::incidence(points, elapsed[0], error)?;
        let most = Self::incidence(points, elapsed[1], error)?;
        Interval::new(least.lower, most.upper)
    }

    /// The published point CDF at `seconds` with its error: the value at
    /// the latest retained time at or before it.
    fn incidence(points: &[ConfirmationLatencyPoint], seconds: f64, error: f64) -> Result<Interval> {
        if !(seconds.is_finite() && seconds >= 0.0) {
            return Err("invalid command clock time".into());
        }
        let before = points.partition_point(|point| point.seconds <= seconds);
        let point = before.checked_sub(1).map_or(0.0, |index| points[index].point);
        Interval::new((point - error).max(0.0), (point + error).min(1.0))
    }

    /// Unconditional probability of any answer by `at_ns`.
    fn answered_by(&self, at_ns: u64) -> Result<Interval> {
        let seconds = self.seconds(at_ns)?;
        match &self.law {
            CauseLaw::Incidences(causes) => {
                let mut total = Interval::point(0.0);
                for (_, points, error) in causes {
                    total = total.add(Self::incidence_at(points, seconds, *error)?)?;
                }
                total.probability()
            }
            CauseLaw::Resolution { answered, error, .. } => Self::incidence_at(answered, seconds, *error),
        }
    }

    fn unconditional_survival(&self, at_ns: u64) -> Result<Interval> {
        Interval::point(1.0).sub(self.answered_by(at_ns)?)?.probability()
    }

    /// S(t_in) over the incoming time support: S is nonincreasing.
    fn denominator(&self, incoming_ns: [u64; 2]) -> Result<Interval> {
        if incoming_ns[0] > incoming_ns[1] {
            return Err("invalid command clock conditioning support".into());
        }
        let late = self.unconditional_survival(incoming_ns[1])?;
        let early = self.unconditional_survival(incoming_ns[0])?;
        let denominator = Interval::new(late.lower, early.upper)?;
        if denominator.lower <= 0.0 {
            return Err("Unknown: in-flight command has no positive survival lower bound".into());
        }
        Ok(denominator)
    }

    /// P(no answer by `at_ns` | no answer at t_in), t_in in `incoming_ns`.
    pub(crate) fn survival_given(&self, incoming_ns: [u64; 2], at_ns: u64) -> Result<Interval> {
        let denominator = self.denominator(incoming_ns)?;
        let late = self.unconditional_survival(at_ns.max(incoming_ns[1]))?;
        let early = self.unconditional_survival(at_ns.max(incoming_ns[0]))?;
        ratio(Interval::new(late.lower, early.upper)?, denominator)
    }

    /// The conditional survival over a window [a, b]: between its values
    /// at the two ends.
    pub(crate) fn survival_over(&self, incoming_ns: [u64; 2], window_ns: [u64; 2]) -> Result<Interval> {
        let end = self.survival_given(incoming_ns, window_ns[1])?;
        let start = self.survival_given(incoming_ns, window_ns[0])?;
        Interval::new(end.lower, start.upper)
    }

    /// P(cause answers in (a, b] | no answer at t_in) for every possible
    /// cause, t_in in `incoming_ns` and a ≥ the first incoming time.
    pub(crate) fn causes_given(&self, incoming_ns: [u64; 2], window_ns: [u64; 2]) -> Result<Vec<(AnswerCause, Interval)>> {
        let [a, b] = window_ns;
        if b < a || a < incoming_ns[0] {
            return Err("invalid command clock window".into());
        }
        let denominator = self.denominator(incoming_ns)?;
        let (from_late, from_early, to) = (
            self.seconds(a.max(incoming_ns[1]).min(b))?,
            self.seconds(a)?,
            self.seconds(b)?,
        );
        // The answers after t_in up to b: at least F(b) − F(max(a, last
        // incoming)), at most F(b) − F(a).
        let increment = |points: &[ConfirmationLatencyPoint], error: f64| -> Result<Interval> {
            let end = Self::incidence_at(points, to, error)?;
            let least = end.lower - Self::incidence_at(points, from_late, error)?.upper;
            let most = end.upper - Self::incidence_at(points, from_early, error)?.lower;
            Interval::new(least.max(0.0), most.max(0.0))?.probability()
        };
        let mut out = Vec::new();
        match &self.law {
            CauseLaw::Incidences(causes) => {
                for (cause, points, error) in causes {
                    out.push((*cause, ratio(increment(points, *error)?, denominator)?));
                }
            }
            CauseLaw::Resolution { answered, error, causes, exact } => {
                let resolved = ratio(increment(answered, *error)?, denominator)?;
                for cause in causes {
                    let mass = if *exact { resolved } else { Interval::new(0.0, resolved.upper)? };
                    out.push((*cause, mass));
                }
            }
        }
        Ok(out)
    }
}

/// Enclosure of a conditional probability n/d with d > 0.
pub(crate) fn ratio(numerator: Interval, denominator: Interval) -> Result<Interval> {
    if denominator.lower <= 0.0 {
        return Err("conditional probability has no positive denominator".into());
    }
    let lower = numerator.lower.max(0.0) / denominator.upper;
    let upper = (numerator.upper / denominator.lower).min(1.0);
    Interval::new(lower.next_down().max(0.0), upper.next_up().min(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binomial_enclosure_contains_every_exact_law_and_unit_mass() {
        let survival = Interval::new(0.3, 0.6).unwrap();
        let law = binomial_outcomes(6, survival, 0.0).unwrap();
        assert_eq!(law.outcomes.len(), 7);
        for p in [0.3, 0.45, 0.6] {
            for outcome in &law.outcomes {
                let exact = binomial_mass(6, outcome.value, p);
                assert!(outcome.mass.contains(exact), "{p} {outcome:?} {exact}");
            }
        }
        let lower: f64 = law.outcomes.iter().map(|outcome| outcome.mass.lower).sum();
        let upper: f64 = law.outcomes.iter().map(|outcome| outcome.mass.upper).sum();
        assert!(lower <= 1.0 && upper >= 1.0);
        let estimate: f64 = law.outcomes.iter().map(|outcome| outcome.estimate).sum();
        assert!((estimate - 1.0).abs() < 1e-12);
    }

    #[test]
    fn negligible_binomial_mass_is_kept_in_the_residual() {
        let law = binomial_outcomes(40, Interval::point(0.5), 1e-6).unwrap();
        assert!(law.outcomes.len() < 41);
        assert!(law.residual.upper > 0.0);
        let upper: f64 = law.outcomes.iter().map(|outcome| outcome.mass.upper).sum::<f64>() + law.residual.upper;
        assert!(upper >= 1.0);
    }

    #[test]
    fn service_follows_fifo_and_keeps_class_mass() {
        // A = 3 ahead, Q = 2: V in {2} leaves 1 ahead, V in [4, 5] fills 1..2,
        // V ≥ 9 fills 2 (open tail).
        let classes = [
            ServiceClass { lower: 2, upper: Some(2), mass: Interval::point(0.5), estimate: 0.5 },
            ServiceClass { lower: 4, upper: Some(5), mass: Interval::point(0.3), estimate: 0.3 },
            ServiceClass { lower: 9, upper: None, mass: Interval::point(0.2), estimate: 0.2 },
        ];
        let law = service_outcomes(3, 2, &classes).unwrap();
        let find = |filled, ahead_after| law.outcomes.iter()
            .find(|outcome| outcome.value == ServiceResult { filled, ahead_after }).copied();
        assert_eq!(find(0, 1).unwrap().mass, Interval::point(0.5));
        let one = find(1, 0).unwrap();
        assert_eq!((one.mass.lower, one.mass.upper), (0.0, 0.3));
        let two = find(2, 0).unwrap();
        assert!(two.mass.contains(0.2 + 0.15) && two.mass.lower <= 0.2 && two.mass.upper >= 0.5);
        let estimate: f64 = law.outcomes.iter().map(|outcome| outcome.estimate).sum();
        assert!((estimate - 1.0).abs() < 1e-12, "{estimate}");
    }

    #[test]
    fn lot_survival_brackets_the_exposure() {
        let survival = lot_survival(Interval::new(1.0, 2.0).unwrap(), Interval::new(0.1, 0.2).unwrap()).unwrap();
        assert!(survival.contains((-0.4_f64).exp()) && survival.contains((-0.1_f64).exp()));
    }

    fn point(seconds: f64, point: f64) -> ConfirmationLatencyPoint {
        ConfirmationLatencyPoint { seconds, point, mean_seconds: seconds, variance: 0.0 }
    }

    #[test]
    fn in_flight_clock_uses_the_common_survival_denominator() {
        // Post with known shares: applied 0.3 by 1 s, 0.6 by 2 s; rejected
        // 0.1 by 1 s, 0.2 by 2 s. At age 1 s, S(1) = 0.6.
        let mut law = ConfirmationLatencyLaw::default();
        law.operations[0] = vec![point(1.0, 0.3), point(2.0, 0.6)];
        law.rejected[0] = Some(vec![point(1.0, 0.1), point(2.0, 0.2)]);
        law.answered[0] = vec![point(1.0, 0.4), point(2.0, 0.8)];
        law.basis[0].outcome_share_known = true;
        let clock = CommandClock::new(&law, CommandOperation::Post, [0; 2]).unwrap();
        let at = [1_000_000_000; 2];
        let causes = clock.causes_given(at, [1_000_000_000, 2_000_000_000]).unwrap();
        let applied = causes.iter().find(|cause| cause.0 == AnswerCause::Applied).unwrap().1;
        let rejected = causes.iter().find(|cause| cause.0 == AnswerCause::Rejected).unwrap().1;
        assert!(applied.contains(0.3 / 0.6) && rejected.contains(0.1 / 0.6), "{applied:?} {rejected:?}");
        assert!(clock.survival_given(at, 2_000_000_000).unwrap().contains(0.2 / 0.6));
    }

    #[test]
    fn unanswered_operation_keeps_outcome_support_but_structural_cancel_is_exact() {
        let mut law = ConfirmationLatencyLaw::default();
        law.answered[1] = vec![point(1.0, 0.5)];
        law.answered[0] = vec![point(1.0, 0.5)];
        law.basis[1].rejection_source = crate::control::model::ShareSource::StructuralNoCancelRefusal;
        law.basis[1].rejection_share = Some(0.0);
        let cancel = CommandClock::new(&law, CommandOperation::Cancel, [0; 2]).unwrap();
        let causes = cancel.causes_given([0; 2], [0, 1_000_000_000]).unwrap();
        assert_eq!(causes, vec![(AnswerCause::Applied, causes[0].1)]);
        assert!(causes[0].1.contains(0.5) && causes[0].1.lower > 0.0);
        let post = CommandClock::new(&law, CommandOperation::Post, [0; 2]).unwrap();
        for (_, mass) in post.causes_given([0; 2], [0, 1_000_000_000]).unwrap() {
            assert_eq!(mass.lower, 0.0);
            assert!(mass.upper >= 0.5);
        }
    }

    #[test]
    fn conditioning_over_an_incoming_support_encloses_both_ends() {
        // Resolution clock R: 0.2 by 1 s, 0.5 by 2 s, 0.9 by 3 s (Post, no
        // own answer: each outcome keeps [0, ΔR]).
        let mut law = ConfirmationLatencyLaw::default();
        law.answered[0] = vec![point(1.0, 0.2), point(2.0, 0.5), point(3.0, 0.9)];
        let clock = CommandClock::new(&law, CommandOperation::Post, [0; 2]).unwrap();
        let incoming = [1_000_000_000, 2_000_000_000];
        // No answer by 3 s given none at t_in ∈ [1, 2]: 0.1/0.8 or 0.1/0.5.
        let survival = clock.survival_given(incoming, 3_000_000_000).unwrap();
        assert!(survival.contains(0.1 / 0.8) && survival.contains(0.1 / 0.5), "{survival:?}");
        // Answers in (2, 3]: 0.4/0.8 at t_in = 1, 0.4/0.5 at t_in = 2.
        for (_, mass) in clock.causes_given(incoming, [2_000_000_000, 3_000_000_000]).unwrap() {
            assert!(mass.upper >= 0.4 / 0.5 && mass.lower == 0.0, "{mass:?}");
        }
        assert!(clock.survival_over(incoming, [2_000_000_000, 3_000_000_000]).unwrap().contains(1.0));
    }

    #[test]
    fn a_decision_support_encloses_every_decision_inside_it() {
        let mut law = ConfirmationLatencyLaw::default();
        law.answered[0] = vec![point(1.0, 0.2), point(2.0, 0.5), point(3.0, 0.9)];
        // Sent at some d in [1 s, 2 s], read at its own entry support.
        let support = [1_000_000_000, 2_000_000_000];
        let clock = CommandClock::new(&law, CommandOperation::Post, support).unwrap();
        // Exact decisions: by 3.5 s, S = 1 − F(2.5) = 0.5 at d = 1 and
        // 1 − F(1.5) = 0.8 at d = 2, conditioned on S(t_in − d) ∈ [0.8, 1].
        let survival = clock.survival_given(support, 3_500_000_000).unwrap();
        for exact in [0.5, 0.8, 0.5 / 0.8] {
            assert!(survival.contains(exact), "{survival:?} {exact}");
        }
        for (_, mass) in clock.causes_given(support, [2_000_000_000, 3_500_000_000]).unwrap() {
            assert!(mass.upper >= 0.5 && mass.lower == 0.0, "{mass:?}");
        }
        assert!(CommandClock::new(&law, CommandOperation::Post, [2, 1]).is_err());
    }
}
