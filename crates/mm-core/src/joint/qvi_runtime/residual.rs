//! Residual bounds on a closed, fully observed constant finite
//! JointKernel, with fixed absolute T and disposal policy g.
//!
//! For predictable flow selection, bounded marked jump rates give non-explosion
//! and integrability. Compensating the marked rewards and applying Dynkin's
//! identity gives J-H(root) = E[∫(∂tH+G^aH+r^a)ds + g-H(T)]. For affine H and
//! constant generator rows, the endpoint hull bounds each row at every time.
//! Taking that hull over all rows therefore covers even randomized, history-
//! dependent switching, not just the best policy holding one flow throughout.
//! A review/switch has no reward or reset on this domain; impulses are excluded.
//! At T use the signed wealth interval of the fixed disposal jump chain
//! through absorption, conditional on the actual reachable state.

use super::{Artifact, Feature, FiniteJointProof, JointExitPolicy, JointPosterior};
use crate::Result;
use crate::joint::belief_qvi::{JointGeneratorOnPotential, JointPotentialAtState};
use crate::joint::qvi::{SparseInformationModel, cell_enclosure::Interval};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    OutsideOperatingWindow,
    UnsupportedDomain,
    MissingDisposalTail,
    IncompleteSafePolicyScope,
}

fn hull(acc: &mut Option<Interval>, next: Interval) {
    *acc = Some(acc.map_or(next, |prev| Interval {
        lower: prev.lower.min(next.lower),
        upper: prev.upper.max(next.upper),
    }));
}

fn value_at(map: &BTreeMap<usize, f64>, state: &JointPosterior) -> Interval {
    Interval::point(map[&state.known_mode])
}

fn residual_rate(
    policy: &JointExitPolicy<'_>,
    kernel_version: &str,
    state: &JointPosterior,
    flow: &str,
    potential: &dyn Fn(&JointPosterior) -> Result<Option<JointPotentialAtState>>,
) -> Result<Option<Interval>> {
    let Some(evaluation) = policy
        .kernel
        .generator_on_potential(state, flow, potential)?
    else {
        return Ok(None);
    };
    if evaluation.kernel_version != kernel_version {
        return Err("residual kernel version mismatch".into());
    }
    evaluation.residual_rate.validate()?;
    Ok(Some(evaluation.residual_rate))
}

type Verification<T> = Result<std::result::Result<T, Unavailable>>;

struct FiniteResidualDomain<'a> {
    policy: JointExitPolicy<'a>,
    graph: FiniteJointProof,
    kernel_version: String,
    start_time: f64,
    terminal_time: f64,
    seconds: Interval,
}

impl<'a> FiniteResidualDomain<'a> {
    fn build(artifact: &'a Artifact, start_ns: u64, root: &JointPosterior) -> Verification<Self> {
        if start_ns >= artifact.expires_ns {
            return Ok(Err(Unavailable::OutsideOperatingWindow));
        }
        let runtime = &artifact.joint;
        if root.time != artifact.model_time(start_ns)?
            || artifact.model_time(artifact.expires_ns)? != runtime.options.end
        {
            return Err("residual clock or fixed T mismatch".into());
        }
        if artifact.model.hidden_states != 1
            || root.branches.len() != 1
            || runtime.mark_wealth.is_some()
            || runtime.law.path_risk.is_some()
            || !artifact.model.risk_budgets.is_empty()
            || artifact.binding.features.iter().any(|feature| {
                matches!(
                    feature,
                    Feature::Time
                        | Feature::MarketAge
                        | Feature::MarkReceiptAge
                        | Feature::IntentAge { .. }
                        | Feature::RemainingRequests
                        | Feature::RiskBudget { .. }
                )
            })
        {
            return Ok(Err(Unavailable::UnsupportedDomain));
        }
        // No caller-supplied subset is allowed. If the release can express a
        // command or impulse, it is not this scope, even if it seems dominated
        // or is absent from a candidate list. In-flight exogenous events are
        // covered only if the same K can extract every reachable row.
        if artifact.model.modes.iter().any(|mode| {
            !mode.interventions.is_empty()
                || mode.flows.iter().any(|flow| !flow.plan.commands.is_empty())
        }) || artifact
            .execution
            .as_ref()
            .is_some_and(|e| !e.templates.is_empty())
            || !runtime.law.interventions.is_empty()
            || !runtime.law.local_execution.is_empty()
        {
            return Ok(Err(Unavailable::IncompleteSafePolicyScope));
        }
        if runtime.exit.is_none() {
            return Ok(Err(Unavailable::MissingDisposalTail));
        }
        let policy = JointExitPolicy {
            kernel: artifact.joint_kernel(runtime),
            artifact,
            contract: artifact.validate_joint_exit_contract(runtime)?,
        };
        policy.kernel.validate_state(root.time, root)?;
        if !policy.resolved(root)? && policy.contract.tail.is_none() {
            return Ok(Err(Unavailable::MissingDisposalTail));
        }
        let Some(graph) = FiniteJointProof::build(&policy, root)? else {
            return Ok(Err(Unavailable::UnsupportedDomain));
        };

        // Both timestamps were checked against the fixed model origin (offset
        // at most 2^52 ns), so the integer conversion is exact. Enclose the
        // division, not the difference of two rounded model-time floats.
        let seconds = Interval::point((artifact.expires_ns - start_ns) as f64)
            .div_positive(Interval::point(1_000_000_000.0))?;
        Ok(Ok(Self {
            kernel_version: policy.kernel.version()?,
            policy,
            graph,
            start_time: root.time,
            terminal_time: runtime.options.end,
            seconds,
        }))
    }

    fn operating_rates(
        &self,
        at_start: &BTreeMap<usize, f64>,
        at_terminal: &BTreeMap<usize, f64>,
    ) -> Verification<(Interval, usize)> {
        let mut rate_hull = None;
        let mut row_count = 0_usize;
        for (state, row) in self.graph.states.iter().zip(&self.graph.rows) {
            if row.is_empty()
                || row.len() != self.policy.kernel.model.modes[state.known_mode].flows.len()
            {
                return Ok(Err(Unavailable::IncompleteSafePolicyScope));
            }
            for flow in row.keys() {
                self.policy.check_action(state, flow)?;
                // A stationary potential needs only one point evaluation per row.
                let endpoints = if std::ptr::eq(at_start, at_terminal) {
                    1
                } else {
                    2
                };
                for endpoint in [at_start, at_terminal].into_iter().take(endpoints) {
                    let Some(rate) =
                        residual_rate(&self.policy, &self.kernel_version, state, flow, &|next| {
                            self.graph.state_index(&self.policy.kernel, next)?;
                            Ok(Some(JointPotentialAtState {
                                value: value_at(endpoint, next),
                                time_derivative: value_at(at_terminal, next)
                                    .sub(value_at(at_start, next))?
                                    .div_positive(self.seconds)?,
                            }))
                        })?
                    else {
                        return Ok(Err(Unavailable::UnsupportedDomain));
                    };
                    hull(&mut rate_hull, rate);
                }
                row_count = row_count
                    .checked_add(1)
                    .ok_or("residual row count overflow")?;
            }
        }
        Ok(Ok((rate_hull.ok_or("empty residual closure")?, row_count)))
    }
}

/// A decision-scoped numeric enclosure for every continuation inside the
/// proved model, not a commitment to a graph policy. With H=0 the same
/// bounds apply to the next freshly optimized flow and review, not just to
/// the greedy choices computed by the current window. No proof is cached
/// across actual observations or changes of authority.
pub(super) struct FiniteReoptimizationEnvelope<'a> {
    domain: FiniteResidualDomain<'a>,
    operating_rate: Interval,
    disposal: Interval,
    root_value: Interval,
}

impl<'a> FiniteReoptimizationEnvelope<'a> {
    pub(super) fn build(
        artifact: &'a Artifact,
        start_ns: u64,
        root: &JointPosterior,
    ) -> Verification<Self> {
        let domain = match FiniteResidualDomain::build(artifact, start_ns, root)? {
            Ok(domain) => domain,
            Err(reason) => return Ok(Err(reason)),
        };
        // Unlike the abstract comparison, a live wait can still be held
        // while an observation is processed and the next decision commits.
        // Do not use this envelope online if that same flow could disappear.
        for row in &domain.graph.rows {
            for (flow, generator) in row {
                for edge in &generator.rates {
                    let next = domain
                        .graph
                        .state_index(&domain.policy.kernel, &edge.state)?;
                    if !domain.graph.rows[next].contains_key(flow) {
                        return Ok(Err(Unavailable::UnsupportedDomain));
                    }
                }
            }
        }
        let zero = domain
            .graph
            .states
            .iter()
            .map(|s| (s.known_mode, 0.0))
            .collect();
        let (operating_rate, _) = match domain.operating_rates(&zero, &zero)? {
            Ok(rates) => rates,
            Err(reason) => return Ok(Err(reason)),
        };
        let mut hull_g = None;
        for &value in &domain.graph.disposal {
            hull(&mut hull_g, value);
        }
        let disposal = hull_g.ok_or("empty fixed disposal closure")?;
        let root_value = operating_rate.mul(domain.seconds)?.add(disposal)?;
        Ok(Ok(Self {
            domain,
            operating_rate,
            disposal,
            root_value,
        }))
    }

    pub(super) fn graph(&self) -> &FiniteJointProof {
        &self.domain.graph
    }

    pub(super) fn root_value(&self) -> Interval {
        self.root_value
    }

    /// Compare the continuous stopped reward and continuation against the actual
    /// normalized sparse row. For each possible first receipt time u, the
    /// residual proof bounds future operating wealth by (T-t-u) times its
    /// uniform rate hull. This also covers decisions that depend on u.
    pub(super) fn wait_error(
        &self,
        state: &JointPosterior,
        duration: f64,
        action: &super::qvi::SparseAction<JointPosterior>,
    ) -> Result<Option<f64>> {
        let domain = &self.domain;
        let kernel = &domain.policy.kernel;
        if !duration.is_finite() || duration <= 0.0 || state.time < domain.start_time {
            return Ok(None);
        }
        // Compare t+h with T without losing the sign of the addition error
        // when t+h rounds to T (Knuth TwoSum).
        let end = state.time + duration;
        let part = end - state.time;
        let roundoff = (state.time - (end - part)) + (duration - part);
        if !end.is_finite() || end <= state.time || end > domain.terminal_time
            || (end == domain.terminal_time && roundoff > 0.0)
        {
            return Ok(None);
        }
        let Some(index) = domain.graph.lookup_state(kernel, state)? else {
            return Ok(None);
        };
        let Some(row) = domain.graph.rows[index].get(&action.id) else {
            return Ok(None);
        };
        let (_, elapsed, reward) = row.stopped_reward(duration)?;
        let remaining = Interval::point(domain.terminal_time).sub(Interval::point(state.time))?;
        let mut residual_seconds = remaining.sub(elapsed)?;
        residual_seconds.lower = residual_seconds.lower.max(0.0);
        let physical = reward.add(self.operating_rate.mul(residual_seconds)?)?.add(self.disposal)?;

        let weights = super::qvi::SparseWeights::new(&action.outcomes)?;
        let mut mesh = Interval::point(0.0);
        for out in &action.outcomes {
            if out.duration <= 0.0 || out.duration > duration || out.state.time != state.time + out.duration
                || out.state.time > end || out.state.time <= state.time
            {
                return Ok(None);
            }
            let Some(future) = self.at_cut(out.state.time, domain.terminal_time, &out.state)? else {
                return Ok(None);
            };
            let wealth = Interval::point(out.reward).add(future)?;
            mesh = mesh.add(weights.mass_bounds(out.probability).mul(wealth)?)?;
        }
        let defect = physical.sub(mesh)?;
        Ok(Some(defect.lower.abs().max(defect.upper.abs())))
    }

    /// At a model window/budget cut, use the represented model clock; the
    /// real root duration instead comes from the absolute nanosecond clock.
    /// A post-T cut has only g left, with no operating rewards after T.
    pub(super) fn at_cut(
        &self,
        time: f64,
        terminal: f64,
        state: &JointPosterior,
    ) -> Result<Option<Interval>> {
        if !time.is_finite()
            || terminal != self.domain.terminal_time
            || time < self.domain.start_time
            || time != state.time
        {
            return Ok(None);
        }
        let Some(at) = self
            .domain
            .graph
            .lookup_state(&self.domain.policy.kernel, state)?
        else {
            return Ok(None);
        };
        if time >= terminal {
            return Ok(Some(self.domain.graph.disposal[at]));
        }
        let remaining = Interval::point(terminal).sub(Interval::point(time))?;
        Ok(Some(
            self.operating_rate.mul(remaining)?.add(self.disposal)?,
        ))
    }
}
