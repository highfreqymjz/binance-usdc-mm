//! Residual bounds on a closed, fully observed constant finite
//! JointKernel, with fixed absolute T and disposal policy g.
//!
//! For predictable flow selection, bounded marked jump rates give non-explosion
//! and integrability. Compensating the marked rewards and applying Dynkin's
//! identity gives J-H(root) = E[∫(G^aH+r^a)ds + g-H(T)] for stationary H.
//! A constant generator row has a constant residual before its first jump.
//! Taking that hull over all rows therefore covers even randomized, history-
//! dependent switching, not just the best policy holding one flow throughout.
//! A review/switch has no reward or reset on this domain; impulses are excluded.
//! At T use the signed wealth interval of the fixed disposal jump chain
//! through absorption, conditional on the actual reachable state.

use super::{Artifact, Feature, FiniteJointProof, JointExitPolicy, JointPosterior};
use crate::Result;
use crate::joint::belief_qvi::{FiniteJointGeneratorRow, JointPotentialAtState};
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

type Verification<T> = Result<std::result::Result<T, Unavailable>>;

struct FiniteResidualDomain<'a> {
    policy: JointExitPolicy<'a>,
    graph: FiniteJointProof,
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
            || runtime.law.request_headroom_axis.is_some()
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
        if artifact
            .model
            .modes
            .iter()
            .any(|mode| !mode.interventions.is_empty())
            || artifact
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
            policy,
            graph,
            seconds,
        }))
    }
}

/// A decision-scoped value enclosure over all predictable flow switches
/// in the proved domain, including reoptimization after observations.
pub(super) struct FiniteReoptimizationEnvelope {
    operating_seconds: Interval,
    root_potential: Interval,
    root_rows: BTreeMap<String, FiniteJointGeneratorRow>,
    root_residuals: BTreeMap<String, Interval>,
    residual_rate: Interval,
    terminal_residual: Interval,
    root_value: Interval,
}

impl FiniteReoptimizationEnvelope {
    pub(super) fn build(
        artifact: &Artifact,
        start_ns: u64,
        root: &JointPosterior,
    ) -> Verification<Self> {
        let mut domain = match FiniteResidualDomain::build(artifact, start_ns, root)? {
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
        // Any finite potential gives a valid residual bound. Take the
        // representative from the fixed g at each physical state to absorb
        // differences in disposal wealth into the stopped calculation.
        let potential: Vec<_> = domain
            .graph
            .disposal
            .iter()
            .map(|g| Interval::point(0.5 * g.lower + 0.5 * g.upper))
            .collect();
        let mut terminal_residual = None;
        for (&g, &h) in domain.graph.disposal.iter().zip(&potential) {
            hull(&mut terminal_residual, g.sub(h)?);
        }
        let terminal_residual = terminal_residual.ok_or("empty fixed disposal closure")?;
        let mut residual_rate = None;
        let root_index = domain.graph.state_index(&domain.policy.kernel, root)?;
        let mut root_residuals = BTreeMap::new();
        for (index, (state, rows)) in domain
            .graph
            .states
            .iter()
            .zip(&domain.graph.rows)
            .enumerate()
        {
            if rows.is_empty()
                || rows.len()
                    != domain.policy.kernel.model.modes[state.known_mode]
                        .flows
                        .len()
            {
                return Ok(Err(Unavailable::IncompleteSafePolicyScope));
            }
            let at = |index| JointPotentialAtState {
                value: potential[index],
                time_derivative: Interval::point(0.0),
            };
            for (flow, row) in rows {
                domain.policy.check_action(state, flow)?;
                let Some((reward, generator)) = row.potential_rates(&at(index), &|successor| {
                    let next = domain.graph.state_index(&domain.policy.kernel, successor)?;
                    Ok(Some(at(next)))
                })?
                else {
                    return Ok(Err(Unavailable::UnsupportedDomain));
                };
                let residual = reward.add(generator)?;
                hull(&mut residual_rate, residual);
                if index == root_index {
                    root_residuals.insert(flow.clone(), residual);
                }
            }
        }
        let residual_rate = residual_rate.ok_or("empty residual closure")?;
        let root_value = potential[root_index]
            .add(residual_rate.mul(domain.seconds)?)?
            .add(terminal_residual)?;
        // The decision only needs the root rows and the verified hulls.
        // Drop the finite graph before scoring the review candidates.
        Ok(Ok(Self {
            operating_seconds: domain.seconds,
            root_potential: potential[root_index],
            root_rows: domain.graph.rows.swap_remove(root_index),
            root_residuals,
            residual_rate,
            terminal_residual,
            root_value,
        }))
    }

    pub(super) fn root_value(&self) -> Interval {
        self.root_value
    }

    pub(super) fn operating_seconds_lower(&self) -> f64 {
        self.operating_seconds.lower
    }

    /// Value of holding a flow up to its first observation or review, followed
    /// by arbitrary predictable in-scope flow selection. The same K supplies
    /// the holding-time law, compensated reward, and fixed disposal residual.
    pub(super) fn held_wait_value(&self, flow: &str, duration: f64) -> Result<Interval> {
        if !duration.is_finite() || duration <= 0.0 || duration > self.operating_seconds.lower {
            return Err("finite residual review lies outside the operating clock".into());
        }
        let row = self
            .root_rows
            .get(flow)
            .ok_or("held flow absent from finite residual closure")?;
        let elapsed = row.expected_stopped_duration(duration)?;
        let mut residual_seconds = self.operating_seconds.sub(elapsed)?;
        residual_seconds.lower = residual_seconds.lower.max(0.0);
        let residual = self
            .root_residuals
            .get(flow)
            .ok_or("missing certified held-flow residual")?;
        self.root_potential
            .add(elapsed.mul(*residual)?)?
            .add(self.residual_rate.mul(residual_seconds)?)?
            .add(self.terminal_residual)
    }
}
