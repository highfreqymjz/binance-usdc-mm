//! Same-K weak first-arrival enclosures for stationary jumps and exact timer
//! endpoints. A weak enclosure is not in itself a mesh-action error bound.
use super::{Affine, JointKernel, JointPosterior, enclosure::FieldEnclosure};
use crate::{
    Result,
    joint::{
        parametric::SideState,
        qvi::{SparseOutcome, cell_enclosure::Interval},
    },
};

pub(super) const WAIT_PROOF_VERSION: &str = "joint-wait-deterministic-clock-timer-v5";

pub(super) struct StationaryFirstArrival {
    pub(super) survival: Interval,
    pub(super) expected_elapsed_seconds: Interval,
    pub(super) reward: Interval,
    pub(super) potential_increment: Interval,
    pub(super) weak_increment: Interval,
}

struct DeterministicTimer {
    // Exact endpoint except for accrued wealth, which is integrated separately.
    endpoint: JointPosterior,
    reward: Interval,
}

impl JointKernel<'_> {
    /// For a constant flow until the first observable jump or `duration`,
    /// enclose E[accrued reward + H(S_stop) - H(S_start)]. H must be invariant
    /// to the posterior timestamp, accrued wealth and receipt/audit metadata
    /// (it may depend on explicit state coordinates, including clock axes). The
    /// caller must separately guarantee the flow can remain in force until
    /// that stop (including external guards, review and fixed T/g).
    ///
    /// The finite same-K row establishes no silent state motion and hazards
    /// λ_i with immediate rewards w_i. With λ = Σ λ_i, survival is e^{-λh}
    /// and the expected stopped time L is ∫_0^h e^{-λu} du. Mark i has first
    /// arrival probability λ_i L. Thus the running reward contributes r L,
    /// and each jump contributes λ_i L (w_i + H(S_i) - H(S_start)). No
    /// continuation *after* a jump or economic/risk tail is included. If the
    /// stationary row is unavailable, a certified deterministic, jump-free
    /// timer may also be used: H is then evaluated at its actual clock image.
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
        if self.law.path_risk.is_some() || !self.model.risk_budgets.is_empty() {
            return Ok(None);
        }
        let row = if self.observation.clock_axes.is_empty() {
            self.finite_generator_row(state, flow)?
        } else {
            None
        };
        let Some(row) = row else {
            let Some(timer) = self.deterministic_timer(state, flow, duration)? else {
                return Ok(None);
            };
            let Some(source) = potential(state)? else {
                return Ok(None);
            };
            let Some(target) = potential(&timer.endpoint)? else {
                return Ok(None);
            };
            let potential_increment = target.sub(source)?;
            return Ok(Some(StationaryFirstArrival {
                survival: Interval::point(1.0),
                expected_elapsed_seconds: Interval::point(duration),
                reward: timer.reward,
                potential_increment,
                weak_increment: timer.reward.add(potential_increment)?,
            }));
        };
        // The finite row has zero drift and diffusion on every coordinate
        // and identity coordinate resets at every positive-rate mark. Thus
        // continuous mark wealth is zero up to the first arrival, regardless
        // of inventory. Validate its configured axis and price support.
        if let Some(mark) = self.mark_wealth {
            mark.validate(self.model)?;
            let price = state.branches[0].state.coordinates[mark.mark_axis];
            if !price.is_finite() || price <= 0.0 {
                return Ok(None);
            }
        }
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
    ///
    /// A positive-rate certificate needs a continuation enclosure supplied by
    /// the owner of the fixed terminal and disposal contract. It must cover
    /// optimized and fixed-policy values at every reachable continuous stop
    /// time and every mesh successor, with matching kernel, posterior, flow,
    /// authorization and terminal identities. The operator error must also
    /// enclose reward, probability, projection and numerical discrepancies.
    /// The runtime continuation bound is not available through this kernel
    /// interface, and a bound at only the source or mesh times is insufficient.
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
        if outcome.probability != 1.0 || outcome.duration != duration {
            return Ok(None);
        }
        let Some(mut timer) = self.deterministic_timer(state, flow, duration)? else {
            return Ok(None);
        };
        if timer.reward != Interval::point(outcome.reward) {
            return Ok(None);
        }
        let Some(wealth) = exact_sum(timer.endpoint.branches[0].accrued_wealth, outcome.reward)
        else {
            return Ok(None);
        };
        timer.endpoint.branches[0].accrued_wealth = wealth;
        // Match the entire successor (clock, physical coordinates, posterior,
        // and cash), not just its projection. This is valid for arbitrary
        // continuations, without a continuity or Lipschitz assumption on V.
        let encode = |state: &JointPosterior| serde_json::to_vec(state).map_err(|e| e.to_string());
        Ok((encode(&timer.endpoint)? == encode(&outcome.state)?).then_some(0.0))
    }

    /// No orders, commands, claims, risk resources or pending deliveries.
    /// Inventory is permitted when its continuous mark wealth is zero on
    /// the entire path. Running wealth is enclosed over the swept tube.
    /// The physical path stays fixed except on explicit unit-speed clocks.
    /// Check zero hazards over the whole swept box, not just the timer or
    /// the observed mesh row: either can miss an earlier physical event.
    fn deterministic_timer(
        &self,
        state: &JointPosterior,
        flow: &str,
        duration: f64,
    ) -> Result<Option<DeterministicTimer>> {
        let ([branch], Some(mode)) = (
            state.branches.as_slice(),
            self.law.catalog.get(state.known_mode),
        ) else {
            return Ok(None);
        };
        if !duration.is_finite()
            || duration <= 0.0
            || self.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
            || !mode.commands.is_empty()
            || !mode
                .sides
                .iter()
                .all(|(_, side)| matches!(side, SideState::Empty))
            || !state.known_commands.is_empty()
            || state.known_order_keys.iter().any(Option::is_some)
            || !state.terminal_claims.is_empty()
            || branch.mass != 1.0
            || !branch.pending.is_empty()
            || branch.state.mode != state.known_mode
            || branch.state.coordinates != state.known_coordinates
            || branch.order_keys != state.known_order_keys
            || !branch.commands.is_empty()
            || !branch.command_effects.is_empty()
        {
            return Ok(None);
        }
        let Some(end) = exact_sum(state.time, duration) else {
            return Ok(None);
        };
        // The production continuous step evaluates fields on delta-theta
        // atoms, including their diagnostic simplex prefix. Certify only a
        // canonical point theta, not a mixture at its averaged prefix.
        let mut support = branch
            .theta
            .masses
            .iter()
            .enumerate()
            .filter(|(_, m)| m.to_bits() != 0);
        let Some((hidden, &theta_mass)) = support.next() else {
            return Ok(None);
        };
        if theta_mass != 1.0 || support.next().is_some() {
            return Ok(None);
        }
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, state)?;
        self.observation.axes(self.model, state)?;
        let f = self.model.joint_flow(&branch.state, flow)?;
        if f.scheduled.is_some() || !f.plan.commands.is_empty() {
            return Ok(None);
        }
        let clocks = &self.observation.clock_axes;
        let mut tube: Vec<_> = branch
            .state
            .coordinates
            .iter()
            .copied()
            .map(Interval::point)
            .collect();
        for &axis in clocks {
            let Some(next) = exact_sum(branch.state.coordinates[axis], duration) else {
                return Ok(None);
            };
            tube[axis].upper = next;
        }
        // Affine drift is Lipschitz, so checking it along this candidate
        // path identifies the unique ODE solution. Require structural zero
        // diffusion (not just zero volatility at a point).
        let dim = tube.len();
        let constant = |field: &Affine, value| {
            field.intercept == value
                && field.coefficients.len() == dim
                && field.coefficients.iter().all(|c| *c == 0.0)
                && field.nonlinear.is_empty()
        };
        if f.drift.len() != dim
            || f.variance.len() != dim
            || f.variance.iter().any(|v| !constant(v, 0.0))
            || f.factors.iter().any(|factor| {
                let variance = &factor.variance;
                factor.loadings.len() != dim
                    || factor.loadings.iter().any(|v| !v.is_finite())
                    || !(constant(variance, 0.0)
                        || (factor.loadings.iter().all(|v| *v == 0.0)
                            && variance.intercept.is_finite()
                            && variance.intercept >= 0.0
                            && constant(variance, variance.intercept)))
            })
        {
            return Ok(None);
        }
        for (axis, drift) in f.drift.iter().enumerate() {
            let follows_path = if clocks.contains(&axis) {
                // Same contract as advance_known_clocks.
                constant(drift, 1.0)
            } else {
                drift.nonlinear.is_empty() && point_field(drift, &tube)? == Some(0.0)
            };
            if !follows_path {
                return Ok(None);
            }
        }
        if let Some(mark) = self.mark_wealth {
            mark.validate(self.model)?;
            if tube[mark.mark_axis].lower <= 0.0 {
                return Ok(None);
            }
            // A fixed mark or flat inventory makes continuous mark wealth
            // identically zero, including at every production mesh step.
            if mode.inventory_lots != 0
                && tube[mark.mark_axis].lower != tube[mark.mark_axis].upper
            {
                return Ok(None);
            }
        }
        // Empty commands/pending remove activation and delivery hazards.
        // Zero off-diagonal theta rates keep the point atom fixed; diagonal
        // hidden rates are not transitions in the joint kernel.
        let Some(hidden_row) = f.hidden_rates.get(hidden) else {
            return Err("missing joint hidden rate row".into());
        };
        if hidden_row.len() != self.model.hidden_states {
            return Err("invalid joint hidden rate row".into());
        }
        for (j, field) in hidden_row.iter().enumerate() {
            if hidden != j && point_field(field, &tube)? != Some(0.0) {
                return Ok(None);
            }
        }
        for mark in &f.observations {
            // A disabled mark can be excluded at a fixed source. With moving
            // clocks do not extrapolate the guard's value at t=0.
            if clocks.is_empty()
                && !self
                    .model
                    .joint_mark_enabled(self.law, branch, flow, &mark.label)?
            {
                continue;
            }
            let Some(row) = mark.kernel.get(hidden) else {
                return Err("missing joint mark rate row".into());
            };
            if row.len() != self.model.hidden_states {
                return Err("invalid joint mark rate row".into());
            }
            for field in row {
                if point_field(field, &tube)? != Some(0.0) {
                    return Ok(None);
                }
            }
        }
        let Some(wealth_rate) = f.wealth_rate.get(hidden) else {
            return Err("missing joint running wealth rate".into());
        };
        let FieldEnclosure::Known(running) = wealth_rate.enclose(&tube)? else {
            return Ok(None);
        };
        running.validate()?;
        // The integral of a rate enclosed throughout the tube lies within
        // duration times that enclosure. Keep its width as explicit error.
        let reward = Interval::point(duration).mul(running)?;
        let mut endpoint = state.clone();
        endpoint.time = end;
        for &axis in clocks {
            endpoint.known_coordinates[axis] = tube[axis].upper;
            endpoint.branches[0].state.coordinates[axis] = tube[axis].upper;
        }
        self.refresh_known_quote_edges(state, &mut endpoint)?;
        if endpoint.known_coordinates != endpoint.branches[0].state.coordinates {
            return Ok(None);
        }
        Ok(Some(DeterministicTimer { endpoint, reward }))
    }
}

fn point_field(field: &Affine, tube: &[Interval]) -> Result<Option<f64>> {
    Ok(match field.enclose(tube)? {
        FieldEnclosure::Known(value) if value.lower.is_finite() && value.lower == value.upper => {
            Some(value.lower)
        }
        _ => None,
    })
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
