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
//! For g, apply the same identity to the stationary H(T) up to absorption. The
//! uniform E[τ] bound and bounded residuals justify passing to that stopping
//! time. The resolved boundary discrepancy and disposal drift are separate.

use super::{Artifact, Feature, FiniteJointProof, JointExitPolicy, JointPosterior};
use crate::Result;
use crate::joint::belief_qvi::{JointGeneratorOnPotential, JointPotentialAtState};
use crate::joint::controller::fingerprint;
use crate::joint::qvi::{SparseInformationModel, cell_enclosure::Interval};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    OutsideOperatingWindow,
    UnsupportedDomain,
    MissingDisposalTail,
    MissingPotential,
    IncompleteSafePolicyScope,
}

/// Signed contributions, in incremental model money except for the rate
/// (money/second) and elapsed/absorption times (seconds). Rounding is included
/// in the intervals, not a separately added zero error. The proof uses no
/// posterior projection, weak operator discretization, or omitted-domain
/// truncation; statistical and real path-risk errors are not bounded here.
#[derive(Debug, Clone, Copy)]
pub struct Ledger {
    pub root_potential: f64,
    pub operating_seconds: Interval,
    pub operating_residual_rate: Interval,
    pub operating_residual: Interval,
    pub terminal_boundary: Interval,
    pub disposal_expected_seconds_upper: f64,
    pub disposal_residual_rate: Interval,
    pub disposal_tail: Interval,
}

/// V_safe <= upper for the complete command-free flow scope of this finite
/// model at this root. Neither the report nor its identities establish real
/// action coverage, statistical support, path safety, or send permission.
#[derive(Debug, Clone)]
pub struct SafePolicyUpperBound {
    pub artifact_sha256: String,
    pub kernel_version: String,
    pub exit_version: String,
    pub root_sha256: String,
    pub potential_sha256: String,
    pub start_ns: u64,
    pub terminal_ns: u64,
    pub reachable_states: usize,
    pub state_flow_rows: usize,
    pub ledger: Ledger,
    pub upper: f64,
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

/// Pathwise zero incremental wealth in the model's flat no-new-risk
/// subproblem, not an upper on Q with unrestricted continuation. This
/// argument is structural: public marks, unobserved theta transitions and
/// coordinate motion need no rate/first-arrival approximation when none can
/// change exposure, produce a claim or move wealth.
pub(super) struct FlatSafeClosure {
    online_flows: Option<BTreeSet<String>>,
    modes: usize,
}

impl FlatSafeClosure {
    pub(super) fn verify(
        policy: &JointExitPolicy<'_>,
        rooted: &JointPosterior,
    ) -> Verification<Self> {
        use super::super::{belief_qvi::Affine, parametric::SideState};

        let artifact = policy.artifact;
        let kernel = &policy.kernel;
        let runtime = artifact.joint.as_ref().ok_or("joint runtime missing")?;
        if kernel.law.path_risk.is_some()
            || !kernel.model.risk_budgets.is_empty()
            || !policy.resolved(rooted)?
            || rooted.branches.iter().any(|b| !b.pending.is_empty())
        {
            return Ok(Err(Unavailable::UnsupportedDomain));
        }
        kernel.validate_state(rooted.time, rooted)?;
        // JointMarkWealth is inventory × price change; the catalog check
        // below makes it exactly zero on every physical branch (not a
        // martingale or diffusion-accuracy claim).

        let zero = |f: &Affine| {
            f.intercept == 0.0 && f.nonlinear.is_empty() && f.coefficients.iter().all(|&c| c == 0.0)
        };
        let mut pending: Vec<_> = std::iter::once(rooted.known_mode)
            .chain(rooted.branches.iter().map(|b| b.state.mode))
            .collect();
        let mut seen = BTreeSet::new();
        let mut common_flows = None;
        let mut online_closed = true;
        let mut outcomes = 0usize;
        while let Some(index) = pending.pop() {
            if !seen.insert(index) {
                continue;
            }
            let mode = kernel.model.modes.get(index).ok_or(super::qvi::OUTSIDE_SUPPORT)?;
            if seen.len() > runtime.options.maximum_states
                || mode.flows.len().saturating_add(mode.interventions.len())
                    > runtime.options.maximum_actions
            {
                return Err(super::qvi::COMPUTE_DEADLINE.into());
            }
            let law = kernel.law;
            let physical = law.catalog.get(index).ok_or(super::qvi::OUTSIDE_SUPPORT)?;
            if physical.inventory_lots != 0
                || !physical.commands.is_empty()
                || physical.sides.iter().any(|(_, s)| !matches!(s, SideState::Empty))
                || law.events.iter().any(|event| event.mode == index)
                || law.command_activations.iter().any(|event| event.mode == index)
                || law.local_execution.iter().any(|event| event.mode == index)
                || !mode.terminal.iter().all(zero)
                || mode.resolved_boundary.as_ref().is_some_and(|values| !values.iter().all(zero))
            {
                return Ok(Err(Unavailable::UnsupportedDomain));
            }
            for impulse in &mode.interventions {
                // Only remove genuinely risk-adding impulses, which the
                // online rooted controller refuses at every future decision.
                if !artifact.adds_risk_offline(index, &impulse.id)? {
                    return Ok(Err(Unavailable::IncompleteSafePolicyScope));
                }
            }
            let mut flows = BTreeSet::new();
            for flow in &mode.flows {
                if !flow.plan.commands.is_empty()
                    || artifact.execution.as_ref().is_some_and(|execution| {
                        execution.templates.iter().any(|t| t.mode == index && t.action_id == flow.id)
                    })
                    || law.interventions.iter().any(|a| a.mode == index && a.action == flow.id)
                    || !flow.wealth_rate.iter().all(zero)
                    || !flow.hidden_wealth.iter().flatten().all(zero)
                {
                    return Ok(Err(Unavailable::UnsupportedDomain));
                }
                flows.insert(flow.id.clone());
                for mark in flow.observations.iter().chain(
                    flow.scheduled.iter().flat_map(|scheduled| scheduled.observations.iter()),
                ) {
                    outcomes = outcomes.checked_add(1).ok_or(super::qvi::COMPUTE_DEADLINE)?;
                    if outcomes > runtime.options.maximum_outcomes {
                        return Err(super::qvi::COMPUTE_DEADLINE.into());
                    }
                    if !mark.wealth.iter().flatten().all(zero) {
                        return Ok(Err(Unavailable::UnsupportedDomain));
                    }
                    // Include even zero-rate or currently disabled edges;
                    // coordinate motion can enable them after the root.
                    pending.push(mark.reset.mode);
                }
            }
            // A receipt can move the observed mode before the next proposal
            // commits. Any previously selected flow (or baseline fallback)
            // must still exist there. No assumed immediate graph policy switch.
            online_closed &= flows.contains(&artifact.baseline_action)
                && common_flows.as_ref().is_none_or(|previous| previous == &flows);
            common_flows.get_or_insert(flows);
        }
        Ok(Ok(Self {
            online_flows: common_flows.filter(|_| online_closed),
            modes: seen.len(),
        }))
    }

    pub(super) fn covers_held_flow(&self, id: &str) -> bool {
        self.online_flows.as_ref().is_some_and(|flows| flows.contains(id))
    }

    pub(super) fn reachable_modes(&self) -> usize {
        self.modes
    }
}

struct FiniteResidualDomain<'a> {
    policy: JointExitPolicy<'a>,
    graph: FiniteJointProof,
    kernel_version: String,
    start_time: f64,
    terminal_time: f64,
    seconds: Interval,
}

struct DisposalLedger {
    boundary: Interval,
    residual_rate: Interval,
    tail: Interval,
}

impl<'a> FiniteResidualDomain<'a> {
    fn build(artifact: &'a Artifact, start_ns: u64, root: &JointPosterior) -> Verification<Self> {
        if start_ns >= artifact.expires_ns {
            return Ok(Err(Unavailable::OutsideOperatingWindow));
        }
        let Some(runtime) = &artifact.joint else {
            return Ok(Err(Unavailable::UnsupportedDomain));
        };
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
            tails: None,
        };
        policy.kernel.validate_state(root.time, root)?;
        if !policy.resolved(root)? && policy.contract.tail.is_none() {
            return Ok(Err(Unavailable::MissingDisposalTail));
        }
        let Some(graph) = FiniteJointProof::build_for_residual(&policy, root)? else {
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

    fn verify_potentials(
        &self,
        at_start: &BTreeMap<usize, f64>,
        at_terminal: &BTreeMap<usize, f64>,
    ) -> Verification<()> {
        let maps = [at_start, at_terminal];
        if maps
            .iter()
            .flat_map(|map| map.values())
            .any(|v| !v.is_finite())
        {
            return Err("invalid residual potential".into());
        }
        if self
            .graph
            .states
            .iter()
            .any(|state| maps.iter().any(|map| !map.contains_key(&state.known_mode)))
        {
            return Ok(Err(Unavailable::MissingPotential));
        }
        Ok(Ok(()))
    }

    fn disposal_ledger(&self, at_terminal: &BTreeMap<usize, f64>) -> Verification<DisposalLedger> {
        let mut boundary = None;
        let mut tail_rate = None;
        for state in &self.graph.states {
            if self.policy.resolved(state)? {
                // g stops with zero further incremental wealth once resolved.
                hull(
                    &mut boundary,
                    Interval::point(-value_at(at_terminal, state).lower),
                );
                continue;
            }
            if self.policy.contract.tail.is_none() {
                return Ok(Err(Unavailable::MissingDisposalTail));
            }
            let rule = self
                .policy
                .contract
                .rules
                .iter()
                .find(|r| r.mode == state.known_mode)
                .ok_or("fixed residual disposal rule missing")?;
            self.policy.check_action(state, &rule.action_id)?;
            let Some(rate) = residual_rate(
                &self.policy,
                &self.kernel_version,
                state,
                &rule.action_id,
                &|next| {
                    self.graph.state_index(&self.policy.kernel, next)?;
                    Ok(Some(JointPotentialAtState {
                        value: value_at(at_terminal, next),
                        time_derivative: Interval::point(0.0),
                    }))
                },
            )?
            else {
                return Ok(Err(Unavailable::UnsupportedDomain));
            };
            hull(&mut tail_rate, rate);
        }
        let boundary = boundary.ok_or("finite residual closure has no resolved state")?;
        let residual_rate = tail_rate.unwrap_or(Interval::point(0.0));
        // If the residual is negative, the upper bound on E[τ] cannot be
        // multiplied into its upper endpoint as if it were a lower bound.
        let tail = residual_rate.mul(Interval {
            lower: 0.0,
            upper: self.graph.absorption_time,
        })?;
        Ok(Ok(DisposalLedger {
            boundary,
            residual_rate,
            tail,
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

    fn operating_ledger(
        &self,
        root: &JointPosterior,
        at_start: &BTreeMap<usize, f64>,
        at_terminal: &BTreeMap<usize, f64>,
        disposal: DisposalLedger,
    ) -> Verification<(Ledger, Interval, usize)> {
        let (operating_residual_rate, row_count) =
            match self.operating_rates(at_start, at_terminal)? {
                Ok(rates) => rates,
                Err(reason) => return Ok(Err(reason)),
            };
        let operating_residual = operating_residual_rate.mul(self.seconds)?;
        let root_potential = at_start[&root.known_mode];
        let value = Interval::point(root_potential)
            .add(operating_residual)?
            .add(disposal.boundary)?
            .add(disposal.tail)?;
        let ledger = Ledger {
            root_potential,
            operating_seconds: self.seconds,
            operating_residual_rate,
            operating_residual,
            terminal_boundary: disposal.boundary,
            disposal_expected_seconds_upper: self.graph.absorption_time,
            disposal_residual_rate: disposal.residual_rate,
            disposal_tail: disposal.tail,
        };
        Ok(Ok((ledger, value, row_count)))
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
        let disposal = match domain.disposal_ledger(&zero)? {
            Ok(ledger) => ledger.boundary.add(ledger.tail)?,
            Err(reason) => return Ok(Err(reason)),
        };
        let root_value = operating_rate.mul(domain.seconds)?.add(disposal)?;
        Ok(Ok(Self {
            domain,
            operating_rate,
            disposal,
            root_value,
        }))
    }

    pub(super) fn root_value(&self) -> Interval {
        self.root_value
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
            || self
                .domain
                .graph
                .lookup_state(&self.domain.policy.kernel, state)?
                .is_none()
        {
            return Ok(None);
        }
        if time >= terminal {
            return Ok(Some(if self.domain.policy.resolved(state)? {
                Interval::point(0.0)
            } else {
                self.disposal
            }));
        }
        let remaining = Interval::point(terminal).sub(Interval::point(time))?;
        Ok(Some(
            self.operating_rate.mul(remaining)?.add(self.disposal)?,
        ))
    }
}

impl Artifact {
    /// Upper bound over every predictable switching policy of the closed
    /// command-free model, an outer bound even if reviews or other admissibility
    /// restrictions remove some of those switches. No early invocation of g.
    /// Both potentials are arbitrary finite candidate values by observed mode.
    /// The upper endpoint sums H(root), (T-t) times the all-row residual
    /// enclosure, the resolved boundary discrepancy, and the fixed-g tail.
    /// Unsupported scopes return `Unavailable`; malformed inputs, arithmetic
    /// failures and exhausted proof budgets return errors, never a partial bound.
    pub fn bound_finite_safe_policies(
        &self,
        start_ns: u64,
        root: &JointPosterior,
        at_start: &BTreeMap<usize, f64>,
        at_terminal: &BTreeMap<usize, f64>,
    ) -> Result<std::result::Result<SafePolicyUpperBound, Unavailable>> {
        let domain = match FiniteResidualDomain::build(self, start_ns, root)? {
            Ok(domain) => domain,
            Err(reason) => return Ok(Err(reason)),
        };
        if let Err(reason) = domain.verify_potentials(at_start, at_terminal)? {
            return Ok(Err(reason));
        }
        let disposal = match domain.disposal_ledger(at_terminal)? {
            Ok(disposal) => disposal,
            Err(reason) => return Ok(Err(reason)),
        };
        let (ledger, value, state_flow_rows) =
            match domain.operating_ledger(root, at_start, at_terminal, disposal)? {
                Ok(bound) => bound,
                Err(reason) => return Ok(Err(reason)),
            };
        Ok(Ok(SafePolicyUpperBound {
            artifact_sha256: self.identity()?.0,
            exit_version: domain.policy.version()?,
            kernel_version: domain.kernel_version,
            root_sha256: fingerprint(root)?,
            potential_sha256: fingerprint(&(at_start, at_terminal))?,
            start_ns,
            terminal_ns: self.expires_ns,
            reachable_states: domain.graph.states.len(),
            state_flow_rows,
            ledger,
            upper: value.upper,
        }))
    }
}
