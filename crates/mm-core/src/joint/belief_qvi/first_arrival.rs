//! Weak first-arrival enclosures for the finite same-K domain. These are
//! not mesh-action error bounds without a separate continuation argument.
use super::{JointKernel, JointPosterior};
use crate::{
    Result,
    joint::{
        parametric::SideState,
        qvi::{SparseOutcome, cell_enclosure::Interval},
    },
};

pub(super) const WAIT_PROOF_VERSION: &str = "joint-wait-stationary-timer-v1";

pub(super) struct StationaryFirstArrival {
    pub(super) survival: Interval,
    pub(super) expected_elapsed_seconds: Interval,
    pub(super) reward: Interval,
    pub(super) potential_increment: Interval,
    pub(super) weak_increment: Interval,
}

impl JointKernel<'_> {
    /// For a constant flow until the first observable jump or `duration`,
    /// enclose E[accrued reward + H(S_stop) - H(S_start)]. H must be invariant
    /// to absolute time, cumulative wealth and receipt/audit metadata. The
    /// caller must separately guarantee the flow can remain in force until
    /// that stop (including external guards, review and fixed T/g).
    ///
    /// The finite same-K row establishes no silent state motion and hazards
    /// λ_i with immediate rewards w_i. With λ = Σ λ_i, survival is e^{-λh}
    /// and the expected stopped time L is ∫_0^h e^{-λu} du. Mark i has first
    /// arrival probability λ_i L. Thus the running reward contributes r L,
    /// and each jump contributes λ_i L (w_i + H(S_i) - H(S_start)). No
    /// continuation *after* a jump or economic/risk tail is included.
    pub(super) fn stationary_first_arrival(
        &self,
        state: &JointPosterior,
        flow: &str,
        duration: f64,
        potential: &dyn Fn(&JointPosterior) -> Result<Option<Interval>>,
    ) -> Result<Option<StationaryFirstArrival>> {
        if !duration.is_finite() || duration < 0.0 {
            return Err("invalid stationary first-arrival duration".into());
        }
        if self.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
            || !self.observation.clock_axes.is_empty()
            || self.mark_wealth.is_some()
        {
            return Ok(None);
        }
        let Some(row) = self.finite_generator_row(state, flow)? else {
            return Ok(None);
        };
        let Some(source) = potential(state)? else {
            return Ok(None);
        };
        source.validate()?;
        let mut hazard = Interval::point(0.0);
        let mut reward_rate = Interval::point(row.operating_rate);
        let mut potential_rate = Interval::point(0.0);
        reward_rate.validate()?;
        for jump in row.rates {
            let Some(next) = potential(&jump.state)? else {
                return Ok(None);
            };
            let rate = Interval::point(jump.rate);
            hazard = hazard.add(rate)?;
            reward_rate = reward_rate.add(rate.mul(Interval::point(jump.reward))?)?;
            potential_rate = potential_rate.add(rate.mul(next.sub(source)?)?)?;
        }
        let (survival, elapsed) = stopped_clock(hazard, duration)?;
        let reward = elapsed.mul(reward_rate)?;
        let potential_increment = elapsed.mul(potential_rate)?;
        Ok(Some(StationaryFirstArrival {
            survival,
            expected_elapsed_seconds: elapsed,
            reward,
            potential_increment,
            weak_increment: reward.add(potential_increment)?,
        }))
    }

    /// Certify the existing production row only when its entire stopped law
    /// agrees with the analytic law. Positive-rate rows have continuously
    /// distributed receipt times; exact mark mass or cash alone cannot bound
    /// the continuation at the mesh's representative time for every policy.
    pub(super) fn stationary_wait_local_error(
        &self,
        state: &JointPosterior,
        flow: &str,
        duration: f64,
        outcomes: &[SparseOutcome<JointPosterior>],
    ) -> Result<Option<f64>> {
        let [outcome] = outcomes else {
            return Ok(None);
        };
        // Stay within resolved flat timer-only flows; do not assume an
        // outstanding order/command/claim can legally wait until the timer.
        let Some(mode) = self.law.catalog.get(state.known_mode) else {
            return Ok(None);
        };
        if self.model.hidden_states != 1
            || state.branches.len() != 1
            || mode.inventory_lots != 0
            || !mode.commands.is_empty()
            || !mode
                .sides
                .iter()
                .all(|(_, side)| matches!(side, SideState::Empty))
            || !state.known_commands.is_empty()
            || state.known_order_keys.iter().any(Option::is_some)
            || !state.terminal_claims.is_empty()
            || outcome.probability != 1.0
            || outcome.duration != duration
            || duration <= 0.0
        {
            return Ok(None);
        }
        let Some(end) = exact_sum(state.time, duration) else {
            return Ok(None);
        };
        if outcome.state.time != end
            || !self
                .model
                .joint_flow(&state.branches[0].state, flow)?
                .plan
                .commands
                .is_empty()
        {
            return Ok(None);
        }
        let Some(stopped) = self
            .stationary_first_arrival(state, flow, duration, &|_| Ok(Some(Interval::point(0.0))))?
        else {
            return Ok(None);
        };
        // With h > 0 and nonnegative rates, S(h) = 1 proves zero hazard.
        // The finite row already excludes silent motion. At the timer the
        // sole posterior is the source with its clock and accrued cash updated.
        if stopped.survival != Interval::point(1.0)
            || stopped.expected_elapsed_seconds != Interval::point(duration)
            || stopped.reward != Interval::point(outcome.reward)
        {
            return Ok(None);
        }
        let Some(wealth) = exact_sum(state.branches[0].accrued_wealth, outcome.reward) else {
            return Ok(None);
        };
        let mut exact = state.clone();
        exact.time = end;
        exact.branches[0].accrued_wealth = wealth;
        // Require the full successor, not just its known coordinates, to
        // match. This proves zero error for arbitrary continuations at the
        // same model timer (not terminal g, external guards or qualification).
        let encode = |state: &JointPosterior| serde_json::to_vec(state).map_err(|e| e.to_string());
        Ok((encode(&exact)? == encode(&outcome.state)?).then_some(0.0))
    }
}

/// TwoSum: a rounded binary64 sum plus its exact rounding residual. Reject
/// overflow/nonfinite intermediate results as well as any nonzero residual.
fn exact_sum(a: f64, b: f64) -> Option<f64> {
    let sum = a + b;
    let b_virtual = sum - a;
    let residual = (a - (sum - b_virtual)) + (b - b_virtual);
    (sum.is_finite() && residual == 0.0).then_some(sum)
}

/// Uses only outward-rounded basic operations, not a platform `exp` or log.
fn stopped_clock(mut hazard: Interval, duration: f64) -> Result<(Interval, Interval)> {
    // The hazard is a sum of nonnegative rates. Remove only artificial
    // negative endpoints from outward rounding near the subnormal range.
    hazard.lower = hazard.lower.max(0.0);
    let h = Interval::point(duration);
    let one = Interval::point(1.0);
    if hazard.upper == 0.0 || duration == 0.0 {
        return Ok((one, h));
    }
    let mut z = hazard.mul(h)?;
    z.lower = z.lower.max(0.0);
    if z.upper <= 0.5 {
        // L/h = sum (-z)^k/(k+1)!, with no cancellation of 1-exp(-z).
        return Ok((alternating(z, 0)?, h.mul(alternating(z, 1)?)?));
    }

    // Scale and square for large hazards. No hazard-dependent time mesh or
    // assumption about what happens to rates after the first jump.
    let two = Interval::point(2.0);
    let mut squares = 0;
    while z.upper > 0.5 {
        z = z.div_positive(two)?;
        z.lower = z.lower.max(0.0);
        squares += 1;
    }
    let mut survival = alternating(z, 0)?;
    for _ in 0..squares {
        survival = intersect_probability(survival.mul(survival)?)?;
    }
    // Avoid dividing by a hazard interval containing zero. The fallback [0,h]
    // is valid but deliberately not a point estimate or a zero error claim.
    let elapsed = if hazard.lower > 0.0 {
        let t = one.sub(survival)?.div_positive(hazard)?;
        let t = Interval {
            lower: t.lower.max(0.0),
            upper: t.upper.min(duration),
        };
        t.validate()?;
        t
    } else {
        Interval {
            lower: 0.0,
            upper: duration,
        }
    };
    Ok((survival, elapsed))
}

/// At 0 <= z <= 1/2 the terms of both series decrease to zero. The 11th
/// partial sum is a lower bound and the 12th is an upper bound, pointwise;
/// interval evaluation of these two sums also covers uncertainty in z.
fn alternating(z: Interval, denominator_offset: u32) -> Result<Interval> {
    let mut term = Interval::point(1.0);
    let mut sum = term;
    let mut lower = 0.0;
    for k in 1..=12 {
        term = term
            .mul(z)?
            .div_positive(Interval::point(f64::from(k + denominator_offset)))?;
        sum = if k % 2 == 0 {
            sum.add(term)?
        } else {
            sum.sub(term)?
        };
        if k == 11 {
            lower = sum.lower;
        }
    }
    intersect_probability(Interval {
        lower,
        upper: sum.upper,
    })
}

fn intersect_probability(x: Interval) -> Result<Interval> {
    let x = Interval {
        lower: x.lower.max(0.0),
        upper: x.upper.min(1.0),
    };
    x.validate()?;
    Ok(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::{
        Affine, JointLaw, JointObservationMap, JointOtherBinding, JointSourceAxes, Model,
        Propagation, joint_notification_invariants::fixture,
    };

    fn test_kernel<'a>(
        model: &'a Model,
        law: &'a JointLaw,
        propagation: &'a Propagation,
    ) -> JointKernel<'a> {
        JointKernel {
            model,
            law,
            propagation,
            maximum_review_seconds: 1.0,
            observation: JointObservationMap {
                source_axes: ["public:trade", "other:receipt"]
                    .map(|label| JointSourceAxes {
                        label: label.into(),
                        axes: vec![],
                    })
                    .into(),
                clock_axes: vec![],
                direct_axes: vec![0],
                order_relative_axes: vec![],
                quote_edges: vec![],
            },
            mark_wealth: None,
        }
    }

    #[test]
    fn stationary_first_arrival_uses_joint_jump_and_stops_wealth_at_the_jump() {
        let (mut model, mut law, prior, propagation) = fixture();
        let scalar = |intercept| Affine {
            intercept,
            coefficients: vec![0.0],
            nonlinear: vec![],
        };
        let potential = |state: &JointPosterior| {
            Ok(Some(Interval::point(if state.known_mode == 0 {
                7.0
            } else {
                2.0
            })))
        };
        // The original K delivers a physical fill only after hidden motion.
        assert!(
            test_kernel(&model, &law, &propagation)
                .stationary_first_arrival(&prior, "wait", 0.75, &potential)
                .unwrap()
                .is_none()
        );

        // Use an immediate, observed mode transition in the released catalog.
        model.modes[1].flows[0].observations = model.modes[0].flows[0].observations.clone();
        law.events[0].mode = 1;
        law.other_events.push(JointOtherBinding {
            mode: 0,
            flow: "wait".into(),
            label: "receipt".into(),
            destination_slots: vec![None],
            destination_commands: vec![],
            effect_guard: vec![],
        });
        let f = &mut model.modes[0].flows[0];
        f.observations[0].label = "receipt".into();
        f.observations[0].reset.shift[0] = 0.0;
        f.wealth_rate[0] = scalar(3.0);
        let kernel = test_kernel(&model, &law, &propagation);
        let out = kernel
            .stationary_first_arrival(&prior, "wait", 0.75, &potential)
            .unwrap()
            .unwrap();
        let expected_survival = (-1.5_f64).exp();
        let expected_elapsed = (1.0 - expected_survival) / 2.0;
        contains(out.survival, expected_survival);
        contains(out.expected_elapsed_seconds, expected_elapsed);
        contains(out.reward, 17.0 * expected_elapsed);
        contains(out.potential_increment, -10.0 * expected_elapsed);
        contains(out.weak_increment, 7.0 * expected_elapsed);
        assert!(out.weak_increment.upper - out.weak_increment.lower < 1e-11);
        assert!(
            kernel
                .stationary_first_arrival(&prior, "wait", 0.75, &|state| Ok((state.known_mode
                    == 0)
                    .then_some(Interval::point(0.0))))
                .unwrap()
                .is_none()
        );
        assert!(
            kernel
                .stationary_first_arrival(&prior, "wait", f64::NAN, &potential)
                .is_err()
        );
    }

    fn contains(interval: Interval, value: f64) {
        assert!(
            interval.lower <= value && value <= interval.upper,
            "{interval:?} vs {value}"
        );
    }

    #[test]
    fn stationary_clock_covers_zero_tiny_ordinary_and_high_hazard() {
        for (rate, h) in [
            (0.0, 0.25),
            (3.0, 0.0),
            (1e-25, 0.25),
            (2.0, 0.25),
            (2.0, 1.0),
            (1e6, 3.0),
        ] {
            let z: f64 = rate * h;
            let (survival, elapsed) = stopped_clock(Interval::point(rate), h).unwrap();
            // Platform transcendentals are reference values in the test only.
            contains(survival, (-z).exp());
            contains(elapsed, if z == 0.0 { h } else { -(-z).exp_m1() / rate });
            assert!(survival.upper - survival.lower < 1e-11);
            assert!(elapsed.upper - elapsed.lower < 1e-11);
        }
    }

    #[test]
    fn stationary_clock_covers_uncertain_sum_and_subnormal_hazard() {
        let rate = Interval {
            lower: 1.0,
            upper: 3.0,
        };
        let (survival, elapsed) = stopped_clock(rate, 0.5).unwrap();
        for z in [0.5_f64, 1.0, 1.5] {
            contains(survival, (-z).exp());
            contains(elapsed, -(-z).exp_m1() / (2.0 * z));
        }
        let (survival, elapsed) = stopped_clock(Interval::point(0.0_f64.next_up()), 0.5).unwrap();
        contains(survival, 1.0);
        contains(elapsed, 0.5);
        assert!(stopped_clock(Interval::point(f64::MAX), 2.0).is_err());
    }
}
