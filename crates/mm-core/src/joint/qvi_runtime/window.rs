//! Fixed-T Bellman window rooted at the live joint posterior (#107 item 1).
//!
//! The exact alpha continuation is a finite graph of the states reachable
//! from the release seed. A live posterior (actual prices, Hawkes memory,
//! depth imbalance, resources, an arbitrary clock) is almost never one of its
//! nodes, so a decision there is `OutsideSupport`; and a graph from the seed
//! to a T hours away exceeds every depth bound. Here every decision solves
//! the same fixed-T problem from the actual posterior over [t, W],
//! W = min(t + seconds, T), with the same joint kernel K and, at and after T,
//! the same disposal policy g up to `dispose_until`. At a window end W < T
//! the continuation is the enclosure (final design §4.2, §7: a truncated
//! window must end in a continue value of the same T/g with an error bound)
//!
//!   J_g(W, S) <= V(W, S) <= J_g(W, S) + U (T - W),
//!
//! where J_g(W, S) is the value of disposing by g from W (a policy admissible
//! at every W, so a lower bound) and U is a certified upper bound on the rate
//! at which any admissible continuation can add expected net wealth. Without a
//! certified U the enclosure is unknown: the window value is the lower bound
//! with error None, never a filled-in number. A risk-adding action is selectable
//! only when its lower bound exceeds the upper bound of the policy that adds
//! no risk (the same gate as the alpha path).
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Full,
    Restricted,
}

struct WindowPolicy<'a> {
    artifact: &'a Artifact,
    runtime: &'a JointRuntime,
    contract: &'a JointExitContract,
    window: &'a RootedWindowContract,
    scope: Scope,
    /// Business window end W (<= T).
    end: f64,
}

impl<'a> WindowPolicy<'a> {
    fn kernel(&self) -> JointKernel<'a> {
        self.artifact.joint_kernel(self.runtime)
    }
    fn exit(&self) -> JointExitPolicy<'a> {
        JointExitPolicy {
            kernel: self.kernel(),
            artifact: self.artifact,
            contract: self.contract,
            tails: None,
        }
    }
    fn business_end(&self) -> f64 {
        self.runtime.options.end
    }
    /// J_g(t, S): dispose by the fixed g from t, under the same K, until
    /// `dispose_until`. Its finite numerical error is the exit solver's.
    fn disposal_value(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        let options = qvi::SparseOptions {
            end: self.contract.dispose_until,
            ..self.contract.options.clone()
        };
        let exit = self.exit();
        let solved = qvi::solve_sparse(&exit, time, state, &options)?;
        let root = solved
            .nodes
            .get(solved.root)
            .ok_or("missing disposal root")?;
        Ok(qvi::SparseTerminal {
            value: root.value,
            error: root.error,
        })
    }
}

impl qvi::SparseInformationModel for WindowPolicy<'_> {
    type State = JointPosterior;
    fn version(&self) -> Result<String> {
        controller::fingerprint(&(
            "joint-rooted-window-v1",
            self.artifact.time_origin_ns,
            self.kernel().version()?,
            self.contract,
            self.window.seconds.to_bits(),
            self.window.value_rate_upper.map(f64::to_bits),
            self.scope == Scope::Full,
            self.end.to_bits(),
        ))
    }
    fn state_key(&self, time: f64, state: &JointPosterior) -> Result<ExitKey> {
        self.kernel().state_key(time, state)
    }
    fn validate_state(&self, time: f64, state: &JointPosterior) -> Result<()> {
        self.kernel().validate_state(time, state)
    }
    fn intervention_rank(&self, state: &JointPosterior) -> Result<u64> {
        self.kernel().intervention_rank(state)
    }
    fn terminal(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        if time >= self.contract.dispose_until {
            return qvi::SparseInformationModel::terminal(&self.exit(), time, state);
        }
        if time >= self.business_end() || time != self.end {
            return Err("rooted window terminal off its fixed window end".into());
        }
        let lower = self.disposal_value(time, state)?;
        let remaining = self.business_end() - time;
        match (self.window.value_rate_upper, lower.error) {
            (Some(rate), Some(error)) if rate.is_finite() && rate >= 0.0 => {
                let width = rate * remaining;
                let value = lower.value + 0.5 * width;
                let error = 0.5 * width + error;
                if !value.is_finite() || !error.is_finite() {
                    return Err("rooted window continuation enclosure overflow".into());
                }
                Ok(qvi::SparseTerminal {
                    value,
                    error: Some(error),
                })
            }
            // No certified rate: only the disposal lower bound is known.
            _ => Ok(qvi::SparseTerminal {
                value: lower.value,
                error: None,
            }),
        }
    }
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
    ) -> Result<Vec<qvi::SparseAction<JointPosterior>>> {
        if time >= self.business_end() {
            return qvi::SparseInformationModel::actions(&self.exit(), time, remaining, state);
        }
        let remaining = remaining.min(self.business_end() - time);
        let actions = qvi::SparseInformationModel::actions(&self.kernel(), time, remaining, state)?;
        if self.scope == Scope::Full {
            return Ok(actions);
        }
        let mut kept = Vec::with_capacity(actions.len());
        for action in actions {
            if !self
                .artifact
                .adds_risk_offline(state.known_mode, &action.id)?
            {
                kept.push(action);
            }
        }
        Ok(kept)
    }
}

/// The joint decision at the live posterior: full and no-new-risk window
/// solves from the actual state, the gate between them, and the report.
pub(super) fn decision(
    artifact: &Artifact,
    state: &EngineState,
    information: &qvi::State,
    posterior: &JointPosterior,
    runtime: &JointRuntime,
    window: &RootedWindowContract,
    time: f64,
) -> Result<(qvi::Decision, String)> {
    let contract = artifact.validate_joint_exit_contract(runtime)?;
    let business_end = runtime.options.end;
    if !window.seconds.is_finite() || window.seconds <= 0.0 || time >= business_end {
        return Err("invalid rooted window or decision at/after the fixed T".into());
    }
    let end = (time + window.seconds).min(business_end);
    let options = qvi::SparseOptions {
        end: if end >= business_end {
            contract.dispose_until
        } else {
            end
        },
        ..window.options.clone()
    };
    let policy = |scope| WindowPolicy {
        artifact,
        runtime,
        contract,
        window,
        scope,
        end,
    };
    let full = qvi::solve_sparse(&policy(Scope::Full), time, posterior, &options)?;
    let safe = qvi::solve_sparse(&policy(Scope::Restricted), time, posterior, &options)?;
    let root = full
        .nodes
        .get(full.root)
        .ok_or("missing rooted window root")?;
    let safe_root = safe
        .nodes
        .get(safe.root)
        .ok_or("missing rooted safe root")?;
    let unidentified =
        artifact.has_unknown_value_error() || root.error.is_none() || safe_root.error.is_none();
    let safe_upper = safe_root.error.map(|e| safe_root.value + e);
    let mut eligible = Vec::new();
    for action in &root.actions {
        let risky = artifact.adds_risk_offline(posterior.known_mode, &action.id)?;
        if !risky
            || action
                .lower
                .zip(safe_upper)
                .is_some_and(|(lower, upper)| lower > upper)
        {
            eligible.push(action);
        }
    }
    let selectable: std::collections::BTreeSet<_> =
        eligible.iter().map(|action| action.id.as_str()).collect();
    let chosen = eligible
        .into_iter()
        .max_by(|a, b| {
            a.value
                .total_cmp(&b.value)
                .then_with(|| {
                    (a.id == artifact.baseline_action).cmp(&(b.id == artifact.baseline_action))
                })
                .then_with(|| b.id.cmp(&a.id))
        })
        .ok_or("no legal joint action in the rooted window")?;
    let mode = artifact
        .model
        .modes
        .get(information.mode)
        .ok_or("known joint mode missing")?;
    let choice = if mode.flows.iter().any(|flow| flow.id == chosen.id) {
        qvi::Choice::Wait(chosen.id.clone())
    } else if mode.interventions.iter().any(|a| a.id == chosen.id) {
        qvi::Choice::Intervene(chosen.id.clone())
    } else {
        return Err("joint chosen action absent from known execution mode".into());
    };
    let plan = artifact.plan_for(information.mode, &chosen.id, information, state)?;
    if Artifact::adds_risk(&plan) != artifact.adds_risk_offline(posterior.known_mode, &chosen.id)? {
        return Err("joint action risk differs from its executable command".into());
    }
    let continuation_value = root
        .actions
        .iter()
        .filter(|action| mode.flows.iter().any(|flow| flow.id == action.id))
        .map(|action| action.value)
        .max_by(f64::total_cmp)
        .unwrap_or(chosen.value);
    let rounded_advantage = chosen.value - safe_root.value;
    let advantage = (chosen.id != artifact.baseline_action).then_some(rounded_advantage);
    let epsilon_a = match (chosen.lower, chosen.upper, safe_root.error) {
        (Some(lower), Some(upper), Some(safe_error)) => {
            use qvi::cell_enclosure::Interval;
            let difference = Interval { lower, upper }.sub(Interval {
                lower: safe_root.value - safe_error,
                upper: safe_root.value + safe_error,
            })?;
            let distance = Interval::point(rounded_advantage).sub(difference)?;
            Some(distance.lower.abs().max(distance.upper.abs()))
        }
        _ => None,
    };
    if advantage.is_some_and(|v| !v.is_finite()) || epsilon_a.is_some_and(|v| !v.is_finite()) {
        return Err("rooted window paired action bound overflow".into());
    }
    let next_review = time
        + artifact
            .joint_kernel(runtime)
            .review_duration(posterior, business_end - time)?;
    if !next_review.is_finite() || next_review <= time {
        return Err("joint review does not advance physical time".into());
    }
    let hash = controller::fingerprint(&(
        &full.model_version,
        &safe.model_version,
        time.to_bits(),
        &root.actions,
        &safe_root.actions,
    ))?;
    let error_report = qvi::DecisionErrorReport::from_bounds(
        qvi::DecisionContinuation::JointRootedWindow,
        root.actions
            .iter()
            .map(|action| qvi::DecisionCandidateBound {
                key: action.id.clone(),
                estimate: Some(action.value),
                upper: action.upper,
                selectable: selectable.contains(action.id.as_str()),
            })
            .collect(),
        Some(chosen.id.clone()),
        chosen.lower,
        vec![
            format!(
                "fixed-T Bellman solved from the live joint posterior over [t, min(t + {} s, T)]; same K, same disposal g after T",
                window.seconds
            ),
            if window.value_rate_upper.is_some() {
                "window-end continuation enclosed by disposal value and a certified value-rate bound".into()
            } else {
                "window-end continuation is the disposal lower bound only: no certified value-rate bound, upper unknown".into()
            },
            "supplied price offsets, quantities, levels and management combinations have no verified full lawful-action cover or omitted-action Q upper bound".into(),
            "review durations come from the numerical schedule; other lawful review times remain outside the evaluated scope".into(),
        ],
    )?;
    Ok((
        qvi::Decision {
            time,
            state: information.clone(),
            choice,
            value: chosen.value,
            continuation_value,
            next_review,
            advantage,
            epsilon_a,
            error_report,
            residual: None,
            unidentified,
        },
        hash,
    ))
}
