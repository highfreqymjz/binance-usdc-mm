//! Offline residual verification for two fixed held flows of one closed,
//! fully observed constant finite JointKernel. Not a trading qualification or
//! an upper bound on all legal no-new-risk policies.
//!
//! On this domain bounded rates give non-explosion and bounded finite-horizon
//! expected absolute rewards. There are no interventions. For affine-in-time
//! H, Dynkin's identity gives J-H(root) = E[∫(∂tH+GH+r)ds + g-H(T)].
//! Each row is constant, so its residual is affine and the endpoint hull is
//! uniform over the entire time interval, not a sampled time-grid estimate.
//! For g, apply the same identity to the stationary H(T) up to absorption.
//! The finite-generator bound on E[τ] justifies stopping by integrability of
//! rewards and bounded H; terminal boundary and disposal drift are distinct.

use super::{Artifact, Feature, FiniteJointProof, JointExitPolicy, JointPosterior};
use crate::Result;
use crate::joint::belief_qvi::{JointGeneratorOnPotential, JointPotentialAtState};
use crate::joint::controller::fingerprint;
use crate::joint::qvi::{SparseInformationModel, cell_enclosure::Interval};
use std::collections::BTreeMap;

/// A fixed model flow and its candidate H at the start (by observed mode).
/// The potential is interpolated to the shared terminal potential; none of
/// the supplied numbers are trusted as bounds on the economic value.
#[derive(Debug, Clone)]
pub struct HeldFlowPotential {
    pub flow: String,
    pub at_start: BTreeMap<usize, f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    OutsideOperatingWindow,
    UnsupportedDomain,
    MissingDisposalTail,
    MissingPotential,
    FlowNotClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ordering {
    LeftStrictlyBetter,
    RightStrictlyBetter,
    Unresolved,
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

#[derive(Debug, Clone)]
pub struct HeldFlowBound {
    pub flow: String,
    pub ledger: Ledger,
    pub value: Interval,
}

#[derive(Debug, Clone)]
pub struct Comparison {
    /// Diagnostic identities, not evidence of statistical or execution support.
    pub kernel_version: String,
    pub exit_version: String,
    pub root_sha256: String,
    pub potential_sha256: String,
    pub start_ns: u64,
    pub terminal_ns: u64,
    pub reachable_states: usize,
    pub left: HeldFlowBound,
    pub right: HeldFlowBound,
    pub left_minus_right: Interval,
    pub ordering: Ordering,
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

impl Artifact {
    /// Rebuild the exact finite closure from K, checking both fixed flows on
    /// every reachable row. Results are conditional on this model, not a claim
    /// of support for Binance orders, all safe policies, or any omitted action.
    /// An unsupported scope is distinct from an inconclusive comparison of two
    /// valid intervals; malformed inputs or exhausted proof budgets are errors.
    pub fn compare_finite_held_flows(
        &self,
        start_ns: u64,
        root: &JointPosterior,
        left: &HeldFlowPotential,
        right: &HeldFlowPotential,
        at_terminal: &BTreeMap<usize, f64>,
    ) -> Result<std::result::Result<Comparison, Unavailable>> {
        if start_ns >= self.expires_ns {
            return Ok(Err(Unavailable::OutsideOperatingWindow));
        }
        let Some(runtime) = &self.joint else {
            return Ok(Err(Unavailable::UnsupportedDomain));
        };
        if root.time != self.model_time(start_ns)?
            || self.model_time(self.expires_ns)? != runtime.options.end
        {
            return Err("residual comparison clock or fixed T mismatch".into());
        }
        if left.flow.is_empty()
            || right.flow.is_empty()
            || left
                .at_start
                .values()
                .chain(right.at_start.values())
                .chain(at_terminal.values())
                .any(|v| !v.is_finite())
        {
            return Err("invalid residual potential or flow".into());
        }
        if runtime.mark_wealth.is_some()
            || runtime.law.path_risk.is_some()
            || !self.model.risk_budgets.is_empty()
            || self.binding.features.iter().any(|feature| {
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
        if runtime.exit.is_none() {
            return Ok(Err(Unavailable::MissingDisposalTail));
        }
        let policy = JointExitPolicy {
            kernel: self.joint_kernel(runtime),
            artifact: self,
            contract: self.validate_joint_exit_contract(runtime)?,
            tails: None,
        };
        policy.kernel.validate_state(root.time, root)?;
        if !policy.resolved(root)? && policy.contract.tail.is_none() {
            return Ok(Err(Unavailable::MissingDisposalTail));
        }
        let Some(domain) = FiniteJointProof::build(&policy, root)? else {
            return Ok(Err(Unavailable::UnsupportedDomain));
        };
        if domain
            .rows
            .iter()
            .any(|row| !row.contains_key(&left.flow) || !row.contains_key(&right.flow))
        {
            return Ok(Err(Unavailable::FlowNotClosed));
        }
        for state in &domain.states {
            let mode = state.known_mode;
            if !left.at_start.contains_key(&mode)
                || !right.at_start.contains_key(&mode)
                || !at_terminal.contains_key(&mode)
            {
                return Ok(Err(Unavailable::MissingPotential));
            }
            policy.check_action(state, &left.flow)?;
            policy.check_action(state, &right.flow)?;
        }

        // Both timestamps were checked against the fixed model origin (offset
        // at most 2^52 ns), so the integer conversion is exact. Enclose the
        // division, not the difference of two rounded model-time floats.
        let seconds = Interval::point((self.expires_ns - start_ns) as f64)
            .div_positive(Interval::point(1_000_000_000.0))?;
        let kernel_version = policy.kernel.version()?;
        let mut boundary = None;
        let mut tail_rate = None;
        for state in &domain.states {
            if policy.resolved(state)? {
                hull(
                    &mut boundary,
                    Interval::point(-value_at(at_terminal, state).lower),
                );
                continue;
            }
            if policy.contract.tail.is_none() {
                return Ok(Err(Unavailable::MissingDisposalTail));
            }
            let rule = policy
                .contract
                .rules
                .iter()
                .find(|r| r.mode == state.known_mode)
                .ok_or("fixed residual disposal rule missing")?;
            policy.check_action(state, &rule.action_id)?;
            let Some(rate) =
                residual_rate(&policy, &kernel_version, state, &rule.action_id, &|next| {
                    domain.state_index(&policy.kernel, next)?;
                    Ok(Some(JointPotentialAtState {
                        value: value_at(at_terminal, next),
                        time_derivative: Interval::point(0.0),
                    }))
                })?
            else {
                return Ok(Err(Unavailable::UnsupportedDomain));
            };
            hull(&mut tail_rate, rate);
        }
        let terminal_boundary = boundary.ok_or("finite residual closure has no resolved state")?;
        let disposal_residual_rate = tail_rate.unwrap_or(Interval::point(0.0));
        let disposal_tail = disposal_residual_rate.mul(Interval {
            lower: 0.0,
            upper: domain.absorption_time,
        })?;

        let bound = |held: &HeldFlowPotential| -> Result<Option<HeldFlowBound>> {
            let mut operating_rate = None;
            for state in &domain.states {
                for endpoint in [&held.at_start, at_terminal] {
                    let Some(rate) =
                        residual_rate(&policy, &kernel_version, state, &held.flow, &|next| {
                            domain.state_index(&policy.kernel, next)?;
                            let derivative = value_at(at_terminal, next)
                                .sub(value_at(&held.at_start, next))?
                                .div_positive(seconds)?;
                            Ok(Some(JointPotentialAtState {
                                value: value_at(endpoint, next),
                                time_derivative: derivative,
                            }))
                        })?
                    else {
                        return Ok(None);
                    };
                    hull(&mut operating_rate, rate);
                }
            }
            let operating_residual_rate = operating_rate.ok_or("empty residual closure")?;
            let operating_residual = operating_residual_rate.mul(seconds)?;
            let root_potential = held.at_start[&root.known_mode];
            let value = Interval::point(root_potential)
                .add(operating_residual)?
                .add(terminal_boundary)?
                .add(disposal_tail)?;
            Ok(Some(HeldFlowBound {
                flow: held.flow.clone(),
                value,
                ledger: Ledger {
                    root_potential,
                    operating_seconds: seconds,
                    operating_residual_rate,
                    operating_residual,
                    terminal_boundary,
                    disposal_expected_seconds_upper: domain.absorption_time,
                    disposal_residual_rate,
                    disposal_tail,
                },
            }))
        };
        let potential_sha256 = fingerprint(&(
            left.flow.as_str(),
            &left.at_start,
            right.flow.as_str(),
            &right.at_start,
            at_terminal,
        ))?;
        let (Some(left), Some(right)) = (bound(left)?, bound(right)?) else {
            return Ok(Err(Unavailable::UnsupportedDomain));
        };
        let left_minus_right = left.value.sub(right.value)?;
        let ordering = if left_minus_right.lower > 0.0 {
            Ordering::LeftStrictlyBetter
        } else if left_minus_right.upper < 0.0 {
            Ordering::RightStrictlyBetter
        } else {
            Ordering::Unresolved
        };
        Ok(Ok(Comparison {
            kernel_version,
            exit_version: policy.version()?,
            root_sha256: fingerprint(root)?,
            potential_sha256,
            start_ns,
            terminal_ns: self.expires_ns,
            reachable_states: domain.states.len(),
            left,
            right,
            left_minus_right,
            ordering,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::qvi_runtime::runtime_invariants::recurrent_cancel_fixture;

    fn potential(flow: &str, pending: f64) -> HeldFlowPotential {
        HeldFlowPotential {
            flow: flow.into(),
            at_start: BTreeMap::from([(0, 0.0), (1, pending)]),
        }
    }

    fn fixture() -> (Artifact, JointPosterior) {
        let (mut artifact, mut root) = recurrent_cancel_fixture();
        root.time = 0.0;
        for (mode, spec) in artifact.model.modes.iter_mut().enumerate() {
            let mut alternative = spec.flows[0].clone();
            alternative.id = "costlier".into();
            if mode == 1 {
                alternative.wealth_rate[0].intercept = -4.0;
            } else {
                // The flat row is absorbing; do not copy an unbound mark.
                alternative.observations.clear();
            }
            spec.flows.push(alternative);
        }
        let runtime = artifact.joint.as_mut().unwrap();
        let mut transition = runtime.law.other_events[0].clone();
        transition.flow = "costlier".into();
        runtime.law.other_events.push(transition);
        (artifact, root)
    }

    fn covers(interval: Interval, x: f64) -> bool {
        interval.lower <= x && x <= interval.upper
    }

    #[test]
    fn encloses_known_values_and_strictly_orders_fixed_flows() {
        let (artifact, root) = fixture();
        let left = potential("wait", -2.0);
        let right = potential("costlier", -3.0);
        let terminal = left.at_start.clone();
        let report = artifact
            .compare_finite_held_flows(0, &root, &left, &right, &terminal)
            .unwrap()
            .unwrap();
        // Exit time Exp(1); the first flow costs 2 per second until exit.
        // The right flow incurs an extra 2 before T only. For T=1 its
        // value lies strictly between -4 and -3 (2 < e < 3).
        assert_eq!(report.reachable_states, 2);
        assert_eq!(report.terminal_ns, 1_000_000_000);
        assert!(covers(report.left.value, -2.0));
        assert!(report.right.value.lower <= -4.0);
        assert!(report.right.value.upper >= -3.0);
        assert!(report.left_minus_right.lower > 0.99);
        assert_eq!(report.ordering, Ordering::LeftStrictlyBetter);
        assert_eq!(report.left.ledger.terminal_boundary, Interval::point(0.0));
        assert!(report.left.ledger.disposal_expected_seconds_upper >= 1.0);
        let reversed = artifact
            .compare_finite_held_flows(0, &root, &right, &left, &terminal)
            .unwrap()
            .unwrap();
        assert_eq!(reversed.ordering, Ordering::RightStrictlyBetter);
    }

    #[test]
    fn includes_nonzero_tail_and_does_not_certify_overlapping_intervals() {
        let (artifact, root) = fixture();
        let left = potential("wait", 0.0);
        let right = potential("costlier", 0.0);
        let report = artifact
            .compare_finite_held_flows(0, &root, &left, &right, &left.at_start)
            .unwrap()
            .unwrap();
        assert!(covers(report.left.ledger.disposal_tail, -2.0));
        assert!(covers(report.left.ledger.disposal_tail, 0.0));
        assert!(covers(report.left.value, -2.0));
        assert!(covers(report.left_minus_right, 0.0));
        assert_eq!(report.ordering, Ordering::Unresolved);
    }

    #[test]
    fn refuses_missing_evidence_and_rejects_clock_mismatch() {
        let (mut artifact, mut root) = fixture();
        let left = potential("wait", -2.0);
        let right = potential("costlier", -3.0);
        let check = |artifact: &Artifact, root: &JointPosterior| {
            artifact.compare_finite_held_flows(0, root, &left, &right, &left.at_start)
        };
        assert!(matches!(
            artifact
                .compare_finite_held_flows(0, &root, &left, &right, &BTreeMap::from([(1, -2.0)]))
                .unwrap(),
            Err(Unavailable::MissingPotential)
        ));
        assert!(matches!(
            artifact
                .compare_finite_held_flows(
                    0,
                    &root,
                    &left,
                    &potential("unknown", 0.0),
                    &left.at_start
                )
                .unwrap(),
            Err(Unavailable::FlowNotClosed)
        ));
        assert!(matches!(
            artifact
                .compare_finite_held_flows(1_000_000_000, &root, &left, &right, &left.at_start)
                .unwrap(),
            Err(Unavailable::OutsideOperatingWindow)
        ));
        root.time = 0.1;
        assert!(check(&artifact, &root).unwrap_err().contains("clock"));
        root.time = 0.0;
        artifact.model.modes[1].flows[0].drift[0].intercept = 0.1;
        assert!(matches!(
            check(&artifact, &root).unwrap(),
            Err(Unavailable::UnsupportedDomain)
        ));
        artifact.model.modes[1].flows[0].drift[0].intercept = 0.0;
        artifact.joint.as_mut().unwrap().exit.as_mut().unwrap().tail = None;
        assert!(matches!(
            check(&artifact, &root).unwrap(),
            Err(Unavailable::MissingDisposalTail)
        ));
    }
}
