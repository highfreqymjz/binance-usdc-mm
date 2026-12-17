//! Finite-state projection of the stationary, no-receipt part of the joint kernel.
//!
//! The returned mass is unnormalized. A separate absorbing state records the
//! first exit from the chosen support and another records the first receipt.
//! Continuous motion and rate/reset arithmetic that cannot be enclosed are
//! outside this operator's domain.
use super::*;
use qvi::cell_enclosure::Interval;
use std::collections::BTreeMap;

/// The notification state used by the Markov generator. Physical occurrence
/// times are deliberately excluded because the projection integrates them out.
#[derive(Debug, Clone)]
pub struct ConditionalCmeNotification {
    pub event: usize,
    pub phase: usize,
    pub public_range: Option<(u64, u64)>,
    pub public_received: bool,
    pub public_lost: bool,
    pub completion: Option<PendingCommandCompletion>,
    pub fills: Vec<PendingFillLeg>,
}

#[derive(Debug, Clone)]
pub struct ConditionalCmeState {
    pub theta: ThetaMeasure,
    pub path_risk: Option<crate::risk::PathRiskState>,
    pub state: State,
    pub pending: Vec<ConditionalCmeNotification>,
    pub order_keys: Vec<Option<JointOrderBinding>>,
    pub commands: Vec<JointCommandBinding>,
    pub command_effects: Vec<CommandEffect>,
    pub order_priority: Vec<Option<u64>>,
    pub next_priority: u64,
    pub accrued_wealth: f64,
    pub wealth_is_mean: bool,
    pub accrued_wealth_bounds: Interval,
    pub covariance: Option<BranchCovariance>,
    pub unnotified: Vec<UnnotifiedPublic>,
    pub mass: Interval,
}

impl ConditionalCmeState {
    /// Restore the Markov sufficient state after integrating occurrence times.
    /// Delivery rates use the phase. The occurrence timestamp is diagnostic.
    fn into_branch(self, mass: f64, diagnostic_time: f64) -> JointBranch {
        JointBranch {
            mass,
            theta: self.theta,
            path_risk: self.path_risk,
            state: self.state,
            pending: self
                .pending
                .into_iter()
                .map(|pending| PendingNotification {
                    event: pending.event,
                    phase: pending.phase,
                    occurred_at: diagnostic_time,
                    public_range: pending.public_range,
                    public_received: pending.public_received,
                    public_lost: pending.public_lost,
                    completion: pending.completion,
                    fills: pending.fills,
                })
                .collect(),
            order_keys: self.order_keys,
            commands: self.commands,
            command_effects: self.command_effects,
            order_priority: self.order_priority,
            next_priority: self.next_priority,
            accrued_wealth: self.accrued_wealth,
            wealth_is_mean: self.wealth_is_mean,
            accrued_wealth_bounds: self.accrued_wealth_bounds,
            covariance: self.covariance,
            unnotified: self.unnotified,
        }
    }

    fn from_branch(branch: JointBranch, mass: Interval) -> Self {
        Self {
            theta: branch.theta,
            path_risk: branch.path_risk,
            state: branch.state,
            pending: branch
                .pending
                .into_iter()
                .map(|pending| ConditionalCmeNotification {
                    event: pending.event,
                    phase: pending.phase,
                    public_range: pending.public_range,
                    public_received: pending.public_received,
                    public_lost: pending.public_lost,
                    completion: pending.completion,
                    fills: pending.fills,
                })
                .collect(),
            order_keys: branch.order_keys,
            commands: branch.commands,
            command_effects: branch.command_effects,
            order_priority: branch.order_priority,
            next_priority: branch.next_priority,
            accrued_wealth: branch.accrued_wealth,
            wealth_is_mean: branch.wealth_is_mean,
            accrued_wealth_bounds: branch.accrued_wealth_bounds,
            covariance: branch.covariance,
            unnotified: branch.unnotified,
            mass,
        }
    }
}

/// Probability of reaching a declared Markov boundary before the first receipt
/// or review horizon. The boundary is evaluated on every reachable state and
/// is absorbing, so a later return to a safe state cannot erase the event.
#[derive(Debug, Clone)]
pub struct ConditionalCmeFirstHit {
    pub kernel_version: String,
    pub boundary_version: String,
    pub hit: Interval,
    pub escaped: Interval,
    pub receipt_before_hit: Interval,
    pub poisson_tail_upper: f64,
}

impl ConditionalCmeFirstHit {
    /// Escaped paths may cross the boundary before their next receipt.
    pub fn probability_bound(&self) -> Result<Interval> {
        probability(self.hit.add(Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        })?)
    }
}

/// First receipt mass by pre-receipt state and observable source.
#[derive(Debug, Clone)]
pub struct ConditionalCmeArrivalMass {
    pub public: Interval,
    pub private: Interval,
    pub other: Interval,
}

#[derive(Debug, Clone)]
pub struct ConditionalCmeFsp {
    pub kernel_version: String,
    pub states: Vec<ConditionalCmeState>,
    pub escaped: Interval,
    /// Arrival mass before any escape. Use `arrival_probability_bound` to
    /// include paths whose subsequent behavior is outside the support.
    pub first_arrival: Interval,
    /// First-arrival mass indexed by the pre-receipt state in `states`.
    pub first_arrival_by_state: Vec<Interval>,
    pub first_arrival_by_source: Vec<ConditionalCmeArrivalMass>,
    pub poisson_tail_upper: f64,
}

impl ConditionalCmeFsp {
    /// Convert the enclosed killed law into the production filtering measure.
    /// Lower masses provide a positive numerical posterior. Its total-variation
    /// distance from the exact conditional law includes interval widths,
    /// Poisson truncation and every path escaping the reachable support.
    pub(super) fn into_silent_transition(
        self,
        prior: &JointPosterior,
        end: f64,
    ) -> Result<Option<JointTransition>> {
        let mut survival = Interval::point(0.0);
        for state in &self.states {
            survival = survival.add(state.mass)?;
        }
        if survival.lower <= 0.0 {
            return Ok(None);
        }
        let omitted = Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        };
        let evidence = probability(survival.add(omitted)?)?;
        let mut branches = Vec::new();
        for state in &self.states {
            if state.mass.lower > 0.0 {
                branches.push(state.clone().into_branch(state.mass.lower, prior.time));
            }
        }
        let mut posterior = prior.with_branches(branches);
        posterior.time = end;
        let represented = normalize_joint(&mut posterior)?;
        let log_likelihood = represented.min(1.0).ln();
        if !log_likelihood.is_finite() {
            return Ok(None);
        }
        let nominal_sum = evolution::represented_mass(&posterior.branches)?;
        let mut distance = Interval::point(0.0);
        let mut nominal_branches = posterior.branches.iter();
        for state in &self.states {
            let exact = probability(state.mass.div_positive(evidence)?)?;
            let nominal = if state.mass.lower > 0.0 {
                let mass = nominal_branches
                    .next()
                    .ok_or("CME posterior support alignment failed")?
                    .mass;
                Interval::point(mass).div_positive(nominal_sum)?
            } else {
                Interval::point(0.0)
            };
            let difference = exact.sub(nominal)?;
            distance = distance.add(Interval::point(
                difference.lower.abs().max(difference.upper.abs()),
            ))?;
        }
        drop(nominal_branches);
        // Escaped paths form a separate labelled component before projection
        // back onto physical states, which cannot increase total variation.
        let escaped_posterior = probability(omitted.div_positive(evidence)?)?;
        let transition_error = distance
            .add(escaped_posterior)?
            .mul(Interval::point(0.5))?
            .upper
            .min(1.0);
        let (reported_evidence, _) =
            first_arrival::stopped_clock(Interval::point(-log_likelihood), 1.0)?;
        let evidence_difference = evidence.sub(reported_evidence)?;
        let likelihood_error = evidence_difference
            .lower
            .abs()
            .max(evidence_difference.upper.abs())
            .min(1.0);
        let support_projection = (self.escaped.upper > 0.0)
            .then(|| {
                Ok::<_, String>(JointSupportProjection {
                    upper_odds: Some(omitted.div_positive(survival)?.upper),
                    public_count_ceiling: None,
                })
            })
            .transpose()?;
        Ok(Some(JointTransition {
            expected_wealth: joint_wealth(&posterior),
            posterior,
            log_likelihood,
            operator_error: JointOperatorError {
                observation_likelihood: Some(likelihood_error),
                transition: Some(transition_error),
                escaped_tail: Some(escaped_posterior.upper),
                kernel_version: Some(self.kernel_version),
                // The local enclosure does not certify upstream observations,
                // an arbitrary payoff, a policy or continuous path risk.
                certified: false,
            },
            support_projection,
        }))
    }

    /// Enclose the probability of a first receipt, including all paths that
    /// escaped before receipt. Their later dynamics are unknown.
    pub fn arrival_probability_bound(&self) -> Result<Interval> {
        let upper = self.first_arrival.add(Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        })?;
        probability(upper)
    }

    /// Enclose an event under the posterior conditioned on no receipt.
    /// Escaped paths may either satisfy or fail the predicate.
    pub fn conditional_probability_bound(
        &self,
        mut predicate: impl FnMut(&ConditionalCmeState) -> bool,
    ) -> Result<Option<Interval>> {
        let mut selected = Interval::point(0.0);
        let mut other = Interval::point(0.0);
        for state in &self.states {
            state.mass.validate()?;
            if predicate(state) {
                selected = selected.add(state.mass)?;
            } else {
                other = other.add(state.mass)?;
            }
        }
        let survival = selected.add(other)?;
        if survival.lower <= 0.0 {
            return Ok(None);
        }
        let escaped = Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        };
        let total = survival.add(escaped)?;
        let lower = selected.div_positive(total)?.lower.max(0.0);
        let upper = selected
            .add(escaped)?
            .div_positive(survival)?
            .upper
            .min(1.0);
        Ok(Some(probability(Interval { lower, upper })?))
    }

    /// Bound an expectation conditional on no receipt through the horizon.
    /// The payoff must be invariant under the timestamp quotient used by this
    /// projection. `escaped_payoff` must enclose the payoff for every escaped
    /// path that can remain unobserved, including its subsequent evolution.
    /// Return None when no positive lower bound on survival is available.
    pub fn conditional_expectation_bound(
        &self,
        escaped_payoff: Interval,
        mut payoff: impl FnMut(&ConditionalCmeState) -> Result<Interval>,
    ) -> Result<Option<Interval>> {
        if self.states.iter().any(|state| {
            state.wealth_is_mean
                || state.accrued_wealth_bounds != Interval::point(state.accrued_wealth)
        }) {
            return Ok(None);
        }
        self.expectation_with_rewards(escaped_payoff, false, &mut payoff)
    }

    /// Add the conditional first moment of accrued wealth to a continuation
    /// evaluated on the physical state. The continuation must be invariant
    /// under historical accrued wealth. The escape interval covers the total
    /// wealth and continuation on all omitted no-receipt paths.
    pub fn conditional_value_bound(
        &self,
        escaped_value: Interval,
        mut continuation: impl FnMut(&ConditionalCmeState) -> Result<Interval>,
    ) -> Result<Option<Interval>> {
        self.expectation_with_rewards(escaped_value, true, &mut continuation)
    }

    fn expectation_with_rewards(
        &self,
        escaped_payoff: Interval,
        include_reward: bool,
        payoff: &mut impl FnMut(&ConditionalCmeState) -> Result<Interval>,
    ) -> Result<Option<Interval>> {
        escaped_payoff.validate()?;
        let mut represented = Interval::point(0.0);
        let mut numerator = Interval::point(0.0);
        for state in &self.states {
            state.mass.validate()?;
            represented = represented.add(state.mass)?;
            let mut value = payoff(state)?;
            if include_reward {
                value = value.add(state.accrued_wealth_bounds)?;
            }
            numerator = numerator.add(state.mass.mul(value)?)?;
        }
        if represented.lower <= 0.0 {
            return Ok(None);
        }
        let omitted = Interval {
            lower: 0.0,
            upper: self.escaped.upper,
        };
        let denominator = represented.add(omitted)?;
        numerator = numerator.add(omitted.mul(escaped_payoff)?)?;
        Ok(Some(numerator.div_positive(denominator)?))
    }
}

#[derive(Clone)]
struct Row {
    edges: Vec<(usize, Interval)>,
    escape: Interval,
    arrival: [Interval; 3],
    total: Interval,
}

fn probability(mut x: Interval) -> Result<Interval> {
    x.lower = x.lower.max(0.0);
    x.upper = x.upper.min(1.0);
    x.validate()?;
    Ok(x)
}

fn exact_field(field: &Affine, coordinates: &[f64]) -> Result<Option<f64>> {
    let point: Vec<_> = coordinates.iter().copied().map(Interval::point).collect();
    let value = field.at(coordinates)?;
    Ok(
        matches!(field.enclose(&point)?, enclosure::FieldEnclosure::Known(i)
        if i == Interval::point(value))
        .then_some(value),
    )
}

fn key(branch: &JointBranch) -> Result<Vec<u8>> {
    let mut branch = branch.clone();
    branch.mass = 1.0;
    // This diagnostic timestamp does not enter any released event hazard.
    for pending in &mut branch.pending {
        pending.occurred_at = 0.0;
    }
    serde_json::to_vec(&branch).map_err(|error| error.to_string())
}

impl JointKernel<'_> {
    /// Apply the finite-state operator to a previously projected posterior.
    /// Incoming omitted paths are carried into the escape account because
    /// their later transitions and observation likelihoods are unknown.
    /// This only accounts for the support projection, not any unproved
    /// continuous discretization or likelihood error in the prior transition.
    pub fn conditional_cme_fsp_from_transition(
        &self,
        prior: &JointTransition,
        flow: &str,
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
    ) -> Result<Option<ConditionalCmeFsp>> {
        if let Some(projection) = prior.support_projection {
            projection.validate()?;
        }
        let Some(mut result) = self.conditional_cme_fsp(
            &prior.posterior,
            flow,
            duration,
            maximum_states,
            maximum_terms,
        )?
        else {
            return Ok(None);
        };
        let omitted = match prior.support_projection {
            None => 0.0,
            Some(projection) => projection.probability_upper()?,
        };
        if omitted > 0.0 {
            let retained = Interval {
                lower: (1.0 - omitted).next_down().max(0.0),
                upper: 1.0,
            };
            let unknown = Interval {
                lower: 0.0,
                upper: omitted,
            };
            for state in &mut result.states {
                state.mass = probability(state.mass.mul(retained)?)?;
            }
            result.first_arrival = probability(result.first_arrival.mul(retained)?)?;
            for mass in &mut result.first_arrival_by_state {
                *mass = probability(mass.mul(retained)?)?;
            }
            for mass in &mut result.first_arrival_by_source {
                mass.public = probability(mass.public.mul(retained)?)?;
                mass.private = probability(mass.private.mul(retained)?)?;
                mass.other = probability(mass.other.mul(retained)?)?;
            }
            result.escaped = probability(result.escaped.mul(retained)?.add(unknown)?)?;
        }
        Ok(Some(result))
    }

    /// Solve the finite killed CME until `duration`, retaining at most
    /// `maximum_states` states. `None` indicates a model outside the proved
    /// stationary domain. `maximum_terms` bounds each Poisson series and the
    /// propagation step budget bounds exact dyadic subdivisions. The support
    /// is chosen by reachability, independent
    /// of branch probability. Initial theta probabilities are interval ratios.
    pub fn conditional_cme_fsp(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
    ) -> Result<Option<ConditionalCmeFsp>> {
        self.conditional_cme_fsp_with_boundary(
            prior,
            flow,
            duration,
            maximum_states,
            maximum_terms,
            &|_| false,
        )
    }

    /// Enclose a genuine first-hit event on the stationary discrete support.
    /// The predicate must depend only on the sufficient physical state and be
    /// invariant under diagnostic timestamps and mean-only historical reward.
    /// Continuous path risk requires a continuous boundary-crossing solver.
    #[allow(clippy::too_many_arguments)]
    pub fn conditional_cme_first_hit(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
        boundary_version: &str,
        boundary: impl Fn(&ConditionalCmeState) -> bool,
    ) -> Result<Option<ConditionalCmeFirstHit>> {
        if boundary_version.trim().is_empty() {
            return Err("missing CME boundary identity".into());
        }
        let predicate = |branch: &JointBranch| {
            boundary(&ConditionalCmeState::from_branch(
                branch.clone(),
                Interval::point(1.0),
            ))
        };
        let Some(stopped) = self.conditional_cme_fsp_with_boundary(
            prior,
            flow,
            duration,
            maximum_states,
            maximum_terms,
            &predicate,
        )?
        else {
            return Ok(None);
        };
        let mut hit = Interval::point(0.0);
        for state in &stopped.states {
            if boundary(state) {
                hit = hit.add(state.mass)?;
            }
        }
        Ok(Some(ConditionalCmeFirstHit {
            kernel_version: stopped.kernel_version,
            boundary_version: boundary_version.into(),
            hit: probability(hit)?,
            escaped: stopped.escaped,
            receipt_before_hit: stopped.first_arrival,
            poisson_tail_upper: stopped.poisson_tail_upper,
        }))
    }

    fn conditional_cme_fsp_with_boundary(
        &self,
        prior: &JointPosterior,
        flow: &str,
        duration: f64,
        maximum_states: usize,
        maximum_terms: usize,
        boundary: &dyn Fn(&JointBranch) -> bool,
    ) -> Result<Option<ConditionalCmeFsp>> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, prior)?;
        if !duration.is_finite() || duration < 0.0 || maximum_states == 0 || maximum_terms == 0 {
            return Err("invalid conditional CME capacity or duration".into());
        }
        if self.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
            || !self.observation.clock_axes.is_empty()
            || self.mark_wealth.is_some()
            || self.law.events.iter().any(|event| event.sweep.is_some())
            || self.law.delivery.private_sizes.len() != 1
            || self.law.delivery.private_sizes[0].weight != 1.0
            || self
                .law
                .events
                .iter()
                .any(|event| event.completion.is_some())
        {
            return Ok(None);
        }
        let mut states = Vec::<JointBranch>::new();
        let mut initial = Vec::<Interval>::new();
        let mut keys = BTreeMap::<Vec<u8>, usize>::new();
        let mut initial_escape = Interval::point(0.0);
        let mut prior_sum = Interval::point(0.0);
        for branch in &prior.branches {
            if branch.covariance.is_some() {
                return Ok(None);
            }
            prior_sum = prior_sum.add(Interval::point(branch.mass))?;
        }
        if prior_sum.lower <= 0.0 {
            return Err("zero CME prior mass".into());
        }
        for branch in &prior.branches {
            let mut theta_sum = Interval::point(0.0);
            for &mass in &branch.theta.masses {
                theta_sum = theta_sum.add(Interval::point(mass))?;
            }
            for (i, &mass) in branch.theta.masses.iter().enumerate() {
                if mass == 0.0 {
                    continue;
                }
                let weight = Interval::point(branch.mass)
                    .div_positive(prior_sum)?
                    .mul(Interval::point(mass).div_positive(theta_sum)?)?;
                let atom = self.model.joint_point(branch, i, 1.0)?;
                let atom_key = key(&atom)?;
                if let Some(&index) = keys.get(&atom_key) {
                    initial[index] = initial[index].add(weight)?;
                } else if states.len() < maximum_states {
                    keys.insert(atom_key, states.len());
                    states.push(atom);
                    initial.push(weight);
                } else {
                    initial_escape = initial_escape.add(weight)?;
                }
            }
        }
        let mut rows = Vec::new();
        let mut index = 0;
        while index < states.len() {
            let source = states[index].clone();
            if boundary(&source) {
                rows.push(Row {
                    edges: Vec::new(),
                    escape: Interval::point(0.0),
                    arrival: [Interval::point(0.0); 3],
                    total: Interval::point(0.0),
                });
                index += 1;
                continue;
            }
            if source.unnotified.iter().any(|u| u.presence() != 1.0) {
                return Ok(None);
            }
            let theta = source
                .theta
                .masses
                .iter()
                .position(|&m| m > 0.0)
                .ok_or("missing CME theta")?;
            let spec = self.model.joint_flow(&source.state, flow)?;
            if spec.scheduled.is_some() || source.covariance.is_some() {
                return Ok(None);
            }
            // A stationary point of a nonlinear field need not have a unique
            // evolution. Only affine drift and structural zero diffusion are
            // admitted until the hybrid continuous solver supplies a proof.
            if spec.drift.iter().any(|field| !field.nonlinear.is_empty()) {
                return Ok(None);
            }
            for field in spec.drift.iter().chain(&spec.wealth_rate) {
                if exact_field(field, &source.state.coordinates)? != Some(0.0) {
                    return Ok(None);
                }
            }
            let zero_field = |field: &Affine| {
                field.intercept == 0.0
                    && field
                        .coefficients
                        .iter()
                        .all(|&coefficient| coefficient == 0.0)
                    && field.nonlinear.is_empty()
            };
            if spec.variance.iter().any(|field| !zero_field(field))
                || spec.factors.iter().any(|factor| {
                    factor.loadings.iter().any(|&loading| loading != 0.0)
                        && !zero_field(&factor.variance)
                })
            {
                return Ok(None);
            }
            for field in spec
                .hidden_rates
                .iter()
                .flatten()
                .chain(spec.hidden_wealth.iter().flatten())
                .chain(
                    spec.observations
                        .iter()
                        .flat_map(|mark| mark.kernel.iter().flatten()),
                )
                .chain(
                    spec.observations
                        .iter()
                        .flat_map(|mark| mark.wealth.iter().flatten()),
                )
            {
                if exact_field(field, &source.state.coordinates)?.is_none() {
                    return Ok(None);
                }
            }
            // Wealth is part of the state key. Nonzero jumps need an interval
            // representation of cumulative wealth, which this operator lacks.
            for field in spec.hidden_wealth.iter().flatten().chain(
                spec.observations
                    .iter()
                    .flat_map(|mark| mark.wealth.iter().flatten()),
            ) {
                if exact_field(field, &source.state.coordinates)? != Some(0.0) {
                    return Ok(None);
                }
            }
            // Point resets must coincide with their outward interval image.
            let point: Vec<_> = source
                .state
                .coordinates
                .iter()
                .copied()
                .map(Interval::point)
                .collect();
            for mark in &spec.observations {
                let image = mark.reset.enclose(&point)?;
                let reset = mark.reset.apply(&source.state)?;
                if image
                    .coordinates
                    .iter()
                    .zip(&reset.coordinates)
                    .any(|(a, b)| *a != Interval::point(*b))
                {
                    return Ok(None);
                }
            }
            let mut edges = Vec::new();
            let mut escape = Interval::point(0.0);
            self.model.joint_hidden_jumps(
                self.law,
                flow,
                &source,
                &source,
                theta,
                1.0,
                prior.time,
                |mut next, _, rate, phase| {
                    next.mass = 1.0;
                    next.pending.retain(pending_notification_unresolved);
                    let rate = Interval::point(rate).mul(Interval::point(phase))?;
                    let next_key = key(&next)?;
                    let target = if let Some(&target) = keys.get(&next_key) {
                        Some(target)
                    } else if states.len() < maximum_states
                        && next.pending.len() <= self.law.maximum_pending
                    {
                        let target = states.len();
                        keys.insert(next_key, target);
                        states.push(next);
                        initial.push(Interval::point(0.0));
                        Some(target)
                    } else {
                        None
                    };
                    if let Some(target) = target {
                        edges.push((target, rate));
                    } else {
                        escape = escape.add(rate)?;
                    }
                    Ok(())
                },
            )?;
            let mut arrival = [Interval::point(0.0); 3];
            let phases = &self.law.delivery.hypotheses[theta];
            for item in &source.unnotified {
                arrival[0] = arrival[0].add(
                    Interval::point(phases.public_rates[0])
                        .mul(Interval::point(f64::from(item.count)))?,
                )?;
            }
            for pending in &source.pending {
                if !pending.public_received && !pending.public_lost {
                    arrival[0] =
                        arrival[0].add(Interval::point(phases.public_rates[pending.phase]))?;
                }
                for event in private_arrivals(self.law, pending)? {
                    arrival[1] = arrival[1].add(Interval::point(event.rates[theta]))?;
                }
            }
            for mark in &spec.observations {
                if self
                    .law
                    .events_of(source.state.mode)
                    .any(|(_, event)| event.flow == flow && event.label == mark.label)
                    || !self
                        .model
                        .joint_mark_enabled(self.law, &source, flow, &mark.label)?
                {
                    continue;
                }
                for field in &mark.kernel[theta] {
                    arrival[2] = arrival[2].add(Interval::point(nonnegative_joint(
                        field.at(&source.state.coordinates)?,
                    )?))?;
                }
            }
            let mut total = escape;
            for &source_rate in &arrival {
                total = total.add(source_rate)?;
            }
            for (_, rate) in &edges {
                total = total.add(*rate)?;
            }
            rows.push(Row {
                edges,
                escape,
                arrival,
                total,
            });
            index += 1;
        }
        let rate = rows
            .iter()
            .map(|row| row.total.upper)
            .fold(0.0_f64, f64::max);
        let size = states.len();
        let mut current = initial;
        current.push(initial_escape);
        current.extend(vec![Interval::point(0.0); size * 3]);
        if rate == 0.0 || duration == 0.0 {
            return Ok(Some(ConditionalCmeFsp {
                kernel_version: qvi::SparseInformationModel::version(self)?,
                states: states
                    .into_iter()
                    .zip(current.iter().copied())
                    .map(|(branch, mass)| ConditionalCmeState::from_branch(branch, mass))
                    .collect(),
                escaped: current[size],
                first_arrival: Interval::point(0.0),
                first_arrival_by_state: vec![Interval::point(0.0); size],
                first_arrival_by_source: vec![
                    ConditionalCmeArrivalMass {
                        public: Interval::point(0.0),
                        private: Interval::point(0.0),
                        other: Interval::point(0.0),
                    };
                    size
                ],
                poisson_tail_upper: 0.0,
            }));
        }
        // Dyadic subdivision preserves the requested binary duration exactly.
        // Reapplying the same semigroup has no time-discretization error and
        // keeps the initial Poisson weight away from exponential underflow.
        let mut step = duration;
        let mut slices = 1_usize;
        while rate * step > 16.0 {
            step *= 0.5;
            slices = slices.checked_mul(2).ok_or(qvi::COMPUTE_DEADLINE)?;
            if slices > self.propagation.maximum_steps || step == 0.0 {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
        }
        if step * slices as f64 != duration {
            return Err("CME time subdivision loses duration".into());
        }
        let mut result = current;
        let mut tail = Interval::point(0.0);
        for _ in 0..slices {
            let (next, local_tail) = uniformization_step(
                &rows,
                result,
                rate,
                step,
                maximum_terms,
                self.propagation.tolerance,
            )?;
            result = next;
            tail = tail.add(Interval::point(local_tail))?;
        }
        let tail = tail.upper.min(1.0);
        let mut first_arrival_by_source = Vec::with_capacity(size);
        let mut first_arrival_by_state = Vec::with_capacity(size);
        let mut first_arrival = Interval::point(0.0);
        for masses in result[size + 1..].chunks_exact(3) {
            let state_mass = probability(masses[0].add(masses[1])?.add(masses[2])?)?;
            first_arrival = first_arrival.add(state_mass)?;
            first_arrival_by_state.push(state_mass);
            first_arrival_by_source.push(ConditionalCmeArrivalMass {
                public: masses[0],
                private: masses[1],
                other: masses[2],
            });
        }
        Ok(Some(ConditionalCmeFsp {
            kernel_version: qvi::SparseInformationModel::version(self)?,
            states: states
                .into_iter()
                .zip(result.iter().copied())
                .map(|(branch, mass)| ConditionalCmeState::from_branch(branch, mass))
                .collect(),
            escaped: result[size],
            first_arrival: probability(first_arrival)?,
            first_arrival_by_state,
            first_arrival_by_source,
            poisson_tail_upper: tail,
        }))
    }
}

/// Matrix-free action of one stationary killed semigroup, with independent
/// absorbing coordinates for support escape and each receipt source/state.
fn uniformization_step(
    rows: &[Row],
    mut current: Vec<Interval>,
    rate: f64,
    duration: f64,
    maximum_terms: usize,
    tolerance: f64,
) -> Result<(Vec<Interval>, f64)> {
    let size = rows.len();
    let z = Interval::point(rate).mul(Interval::point(duration))?;
    let (mut poisson, _) = first_arrival::stopped_clock(Interval::point(rate), duration)?;
    let mut sum_poisson = Interval::point(0.0);
    let mut result = vec![Interval::point(0.0); current.len()];
    for term in 0..maximum_terms {
        sum_poisson = sum_poisson.add(poisson)?;
        for (out, mass) in result.iter_mut().zip(&current) {
            *out = out.add(poisson.mul(*mass)?)?;
        }
        let remaining = (1.0 - sum_poisson.lower).next_up().clamp(0.0, 1.0);
        if remaining <= tolerance || term + 1 == maximum_terms {
            break;
        }
        let mut next = vec![Interval::point(0.0); size * 4 + 1];
        next[size..].copy_from_slice(&current[size..]);
        for (i, row) in rows.iter().enumerate() {
            let stay = probability(
                Interval::point(1.0).sub(row.total.div_positive(Interval::point(rate))?)?,
            )?;
            next[i] = next[i].add(current[i].mul(stay)?)?;
            for &(target, edge) in &row.edges {
                next[target] =
                    next[target].add(current[i].mul(edge.div_positive(Interval::point(rate))?)?)?;
            }
            next[size] =
                next[size].add(current[i].mul(row.escape.div_positive(Interval::point(rate))?)?)?;
            for (source, &source_rate) in row.arrival.iter().enumerate() {
                let target = size + 1 + i * 3 + source;
                next[target] = next[target]
                    .add(current[i].mul(source_rate.div_positive(Interval::point(rate))?)?)?;
            }
        }
        for value in &mut next {
            *value = probability(*value)?;
        }
        current = next;
        poisson = poisson
            .mul(z)?
            .div_positive(Interval::point((term + 1) as f64))?;
    }
    let tail = (1.0 - sum_poisson.lower).next_up().clamp(0.0, 1.0);
    for value in &mut result {
        *value = probability(value.add(Interval {
            lower: 0.0,
            upper: tail,
        })?)?;
    }
    Ok((result, tail))
}
