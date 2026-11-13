//! Scenario-tree controller using the SAME Hawkes/queue/delayed execution
//! rollout as validation. Prefix replay preserves in-flight commands and RNG
//! state without inventing a second transition mechanism. Empirical tree values
//! are not out-of-sample guarantees or exact belief-state QVI solutions.
use super::{
    Budget,
    control::{self, Decision, Delivered, Plan, Simulation},
    inference::{Belief, HiddenModel},
    mpc::Domain,
    smdp::{Action, Branch, Node, Problem, Solution},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::Result;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub id: String,
    pub plan: Plan,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationGrid {
    pub reference_tick: f64,
    pub source_age_seconds: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub simulation: Simulation,
    /// Joint execution states aligned with posterior hypotheses, never exposed to policies.
    #[serde(default)]
    pub execution: Vec<control::ExecutionState>,
    #[serde(default)]
    pub observation_grid: Option<ObservationGrid>,
    /// First entry is the current belief time. Last action is followed by the
    /// simulation's declared session-end cancellation and delayed resolution.
    pub review_times: Vec<f64>,
    pub actions: Vec<Vec<Candidate>>,
    /// Optional MPC integer domain used to auto-expand per-review-time candidate
    /// actions. When set, `expand_actions()` materializes every legal plan in the
    /// declared domain instead of relying on a manually supplied static list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_domain: Option<Domain>,
    pub seeds: Vec<u64>,
    pub holdout_seeds: Vec<u64>,
    pub maximum_nodes: usize,
    pub maximum_rollouts: usize,
    pub risk_loss_usdc: f64,
    pub expires_at: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RejectedAction {
    pub node: usize,
    pub action: String,
    pub reason: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub kernel_sha256: String,
    pub request_sha256: String,
    pub belief_sha256: String,
    pub problem: Problem,
    pub solution: Solution,
    pub rejected: Vec<RejectedAction>,
    pub rollouts: usize,
    pub semantics: String,
    /// Holdout of the selected root action's frozen policy.
    pub holdout: Holdout,
    /// Every root action with its in-sample continuation and the independent
    /// holdout value of that frozen policy; the root is chosen on the latter.
    #[serde(default)]
    pub roots: Vec<RootValue>,
    /// The status-quo root (empty plan) every other root is compared with.
    #[serde(default)]
    pub baseline: String,
    /// Paired holdout improvement of the selected root over `baseline`;
    /// None when the baseline is retained.
    #[serde(default)]
    pub improvement: Option<Improvement>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootValue {
    pub action: String,
    /// Empirical-tree value of the root with its in-sample continuation: an
    /// optimistic (anticipative) estimate, `E[max_a Q_hat] >= max_a E[Q]`.
    pub in_sample_usdc: f64,
    pub holdout: Holdout,
    pub solution: Solution,
}
/// Root actions with their continuation policies.
///
/// The tree groups the (hypothesis, seed) scenarios by observation key and
/// takes max_a of the group mean, so its value is Sum_o p(o) max_a Q_hat(o,a)
/// with E[max_a Q_hat] >= max_a E[Q|o]: with one scenario per key the
/// continuation sees that scenario's own future (non-anticipativity fails in
/// valuation). Each root action's continuation policy is therefore solved on
/// the tree with the root fixed, FROZEN, and valued by `evaluate` on
/// independent samples, where a frozen observable policy can only use
/// information up to each review time; its estimate is unbiased for that
/// policy's value.
pub(crate) fn root_values(
    problem: &Problem,
    mut evaluate: impl FnMut(&Problem, &Solution) -> Result<Holdout>,
) -> Result<Vec<RootValue>> {
    let mut out = Vec::new();
    for action in &problem.nodes[0].actions {
        let mut fixed = problem.clone();
        fixed.nodes[0].actions.retain(|a| a.id == action.id);
        let solution = fixed.solve()?;
        let holdout = evaluate(&fixed, &solution)?;
        out.push(RootValue {
            action: action.id.clone(),
            in_sample_usdc: solution.value_usdc[0],
            holdout,
            solution,
        });
    }
    Ok(out)
}
/// Family-wise one-sided error of replacing the status quo: the probability
/// that some challenger with true paired improvement <= 0 is selected is at
/// most this (Bonferroni over the declared challengers, normal approximation
/// to the paired mean).
pub const SELECTION_FAMILY_ERROR: f64 = 0.025;
/// Standard normal quantile (Acklam's rational approximation, relative error
/// below 1.2e-9 on (0, 1)).
fn normal_quantile(p: f64) -> Result<f64> {
    if !p.is_finite() || p <= 0.0 || p >= 1.0 {
        return Err("normal quantile outside (0, 1)".into());
    }
    const A: [f64; 6] = [
        -3.969683028665376e1,
        2.209460984245205e2,
        -2.759285104469687e2,
        1.38357751867269e2,
        -3.066479806614716e1,
        2.506628277459239,
    ];
    const B: [f64; 5] = [
        -5.447609879822406e1,
        1.615858368580409e2,
        -1.556989798598866e2,
        6.680131188771972e1,
        -1.328068155288572e1,
    ];
    const C: [f64; 6] = [
        -7.784894002430293e-3,
        -3.223964580411365e-1,
        -2.400758277161838,
        -2.549732539343734,
        4.374664141464968,
        2.938163982698783,
    ];
    const D: [f64; 4] = [
        7.784695709041462e-3,
        3.224671290700398e-1,
        2.445134137142996,
        3.754408661907416,
    ];
    let tail = |q: f64| {
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    Ok(if p < 0.02425 {
        tail((-2.0 * p.ln()).sqrt())
    } else if p > 1.0 - 0.02425 {
        -tail((-2.0 * (-p).ln_1p()).sqrt())
    } else {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    })
}
/// z such that a challenger replaces the status quo only when its paired
/// holdout improvement exceeds z standard errors:
/// z = Phi^-1(1 - SELECTION_FAMILY_ERROR / challengers).
pub fn standard_errors_required(challengers: usize) -> Result<f64> {
    if challengers == 0 {
        return Err("no challenger to compare".into());
    }
    normal_quantile(1.0 - SELECTION_FAMILY_ERROR / challengers as f64)
}
/// Standard error of the weighted holdout mean sum_i w_i y_i, where the paths
/// of hypothesis h are S_h i.i.d. seeds of equal weight w_h / S_h:
///   Var = sum_h w_h^2 sigma_h^2 / S_h,  sigma_h^2 estimated with S_h - 1.
/// None when some hypothesis has fewer than two paths (not estimable).
fn weighted_standard_error(paths: &[(usize, f64, f64)]) -> Option<f64> {
    let mut groups: BTreeMap<usize, (f64, Vec<f64>)> = BTreeMap::new();
    for (h, w, y) in paths {
        let g = groups.entry(*h).or_insert((*w, Vec::new()));
        if (g.0 - w).abs() > 1e-12 * w.abs().max(1.0) {
            return None;
        }
        g.1.push(*y);
    }
    let mut variance = 0.0;
    for (w, ys) in groups.values() {
        let n = ys.len() as f64;
        if ys.len() < 2 {
            return None;
        }
        let mean = ys.iter().sum::<f64>() / n;
        let s2 = ys.iter().map(|y| (y - mean).powi(2)).sum::<f64>() / (n - 1.0);
        // w = w_h / S_h, so w_h^2 sigma^2 / S_h = (n w)^2 s2 / n.
        variance += (n * w).powi(2) * s2 / n;
    }
    (variance.is_finite() && !groups.is_empty()).then(|| variance.sqrt())
}
/// Paired improvement of `challenger` over `baseline` on common holdout
/// paths (same hypothesis, seed and weight in the same order), as
/// (mean, standard error). The paired differences d_i = y_i^c - y_i^b are
/// i.i.d. over seeds within a hypothesis whatever the coupling between the two
/// rollouts, so `weighted_standard_error` applies to them. None when either is
/// not fully supported or the error is not estimable.
pub fn paired_improvement(challenger: &Holdout, baseline: &Holdout) -> Result<Option<(f64, f64)>> {
    if challenger.unsupported_paths != 0
        || baseline.unsupported_paths != 0
        || challenger.objective_usdc.is_none()
        || baseline.objective_usdc.is_none()
    {
        return Ok(None);
    }
    if challenger.paths.len() != baseline.paths.len() {
        return Err("holdout paths are not paired".into());
    }
    let mut d = Vec::with_capacity(baseline.paths.len());
    let mut mean = 0.0;
    for (c, b) in challenger.paths.iter().zip(&baseline.paths) {
        if c.hypothesis != b.hypothesis || c.seed != b.seed || c.weight != b.weight {
            return Err("holdout paths are not paired".into());
        }
        mean += b.weight * (c.objective_usdc - b.objective_usdc);
        d.push((b.hypothesis, b.weight, c.objective_usdc - b.objective_usdc));
    }
    Ok(weighted_standard_error(&d).map(|se| (mean, se)))
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Improvement {
    pub baseline: String,
    /// Holdout mean of (selected - baseline) on common paths.
    pub difference_usdc: f64,
    pub standard_error_usdc: f64,
    /// The replacement rule: difference > standard_errors_required * SE.
    pub standard_errors_required: f64,
}
/// Choose between the status quo `roots[baseline]` and the other roots.
///
/// Selecting the maximum of K noisy holdout means is itself biased:
/// `E[max_k V_hat_k] >= max_k E[V_hat_k]`, so the winner's reported value is
/// optimistic and a worse root wins often when holdout samples are few. A
/// challenger therefore replaces the baseline only when its paired
/// improvement D_hat over the baseline satisfies D_hat - z SE(D_hat) > 0
/// with z = `standard_errors_required(K - 1)`; among those, the largest
/// lower bound D_hat - z SE wins. A challenger with any unsupported holdout
/// path, or without an estimable error, is not comparable and never wins.
/// Returns the selected index and its improvement (None: baseline kept).
pub fn select_root(roots: &[RootValue], baseline: usize) -> Result<(usize, Option<Improvement>)> {
    let base = roots.get(baseline).ok_or("missing baseline root")?;
    if roots.len() == 1 {
        return Ok((baseline, None));
    }
    let z = standard_errors_required(roots.len() - 1)?;
    let mut best: Option<(f64, usize, Improvement)> = None;
    for (i, r) in roots.iter().enumerate() {
        if i == baseline {
            continue;
        }
        let Some((mean, se)) = paired_improvement(&r.holdout, &base.holdout)? else {
            continue;
        };
        let lower = mean - z * se;
        if lower > 0.0 && best.as_ref().is_none_or(|(b, _, _)| lower > *b) {
            best = Some((
                lower,
                i,
                Improvement {
                    baseline: base.action.clone(),
                    difference_usdc: mean,
                    standard_error_usdc: se,
                    standard_errors_required: z,
                },
            ));
        }
    }
    Ok(match best {
        Some((_, i, improvement)) => (i, Some(improvement)),
        None => (baseline, None),
    })
}
/// The status-quo root: the first root candidate whose plan sends nothing.
pub fn status_quo_root(r: &Request) -> Result<&str> {
    r.actions
        .first()
        .and_then(|a| a.iter().find(|c| c.plan.commands.is_empty()))
        .map(|c| c.id.as_str())
        .ok_or_else(|| "missing status-quo root (empty plan) for paired selection".into())
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Holdout {
    pub supported_paths: usize,
    pub unsupported_paths: usize,
    /// None if any validation path has missing policy support. No selective mean.
    pub objective_usdc: Option<f64>,
    pub risk_frequency: Option<f64>,
    /// Standard error of `objective_usdc` (see `weighted_standard_error`).
    #[serde(default)]
    pub standard_error_usdc: Option<f64>,
    /// Every supported path, in (hypothesis, seed) order, for paired
    /// comparisons on common random numbers.
    #[serde(default)]
    pub paths: Vec<HoldoutPath>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldoutPath {
    pub hypothesis: usize,
    pub seed: u64,
    /// Posterior weight of the hypothesis divided by the holdout seed count.
    pub weight: f64,
    pub objective_usdc: f64,
}
#[derive(Clone)]
struct Scenario {
    hypothesis: usize,
    seed: u64,
    weight: f64,
}
struct Pending {
    stage: usize,
    prefix: Vec<usize>,
    scenarios: Vec<Scenario>,
}
fn ns(time: f64, origin: f64) -> Result<u64> {
    let n = (time - origin) * 1e9;
    if !n.is_finite() || n < 0.0 || n >= u64::MAX as f64 || (n - n.round()).abs() > 1e-3 {
        return Err("review time not representable on nanosecond clock".into());
    }
    Ok(n.round() as u64)
}
impl Request {
    pub fn validate(&self, model: &HiddenModel, belief: &Belief, budget: &Budget) -> Result<()> {
        model.validate(budget)?;
        belief.validate(model, budget)?;
        self.simulation.validate(model, belief.available_at)?;
        if self.review_times.is_empty()
            || self.review_times[0] != belief.available_at
            || self.review_times.len() != self.actions.len()
            || self
                .review_times
                .iter()
                .any(|t| !t.is_finite() || *t >= self.simulation.continuation_end)
            || self.review_times.windows(2).any(|w| w[0] >= w[1])
            || self.seeds.is_empty()
            || self.holdout_seeds.is_empty()
            || self.holdout_seeds.iter().any(|s| self.seeds.contains(s))
            || self
                .holdout_seeds
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
                .len()
                != self.holdout_seeds.len()
            || self.seeds.iter().copied().collect::<BTreeSet<_>>().len() != self.seeds.len()
            || self.maximum_nodes == 0
            || self.maximum_rollouts == 0
            || !self.risk_loss_usdc.is_finite()
            || self.risk_loss_usdc <= 0.0
            || !self.expires_at.is_finite()
            || self.expires_at <= belief.available_at
            || self.maximum_nodes > budget.states
            || self.simulation.average_reward_rate.is_some()
            || self.simulation.horizon
                != self
                    .review_times
                    .get(1)
                    .copied()
                    .unwrap_or(self.simulation.continuation_end)
        {
            return Err("invalid connected finite-session control contract".into());
        }
        if self.observation_grid.as_ref().is_some_and(|g| {
            !g.reference_tick.is_finite()
                || g.reference_tick <= 0.0
                || !g.source_age_seconds.is_finite()
                || g.source_age_seconds <= 0.0
        }) {
            return Err("invalid explicit observation grid".into());
        }
        ns(self.simulation.continuation_end, belief.available_at)?;
        for t in &self.review_times {
            ns(*t, belief.available_at)?;
        }
        if !self.execution.is_empty() && self.execution.len() != belief.hypotheses.len() {
            return Err("execution posterior dimension mismatch".into());
        }
        let mut prior = self
            .execution
            .first()
            .map(|e| e.commands.iter().map(|c| c.id).collect())
            .unwrap_or_default();
        for e in &self.execution {
            let first = &self.execution[0];
            if serde_json::to_value(&e.commands).map_err(|e| e.to_string())?
                != serde_json::to_value(&first.commands).map_err(|e| e.to_string())?
                || e.waiting != first.waiting
                || e.acknowledged != first.acknowledged
                || e.requests != first.requests
            {
                return Err("command/ACK history must be common observable information".into());
            }
        }
        for actions in &self.actions {
            let mut ids = BTreeSet::new();
            if actions.is_empty() {
                return Err("missing candidate domain".into());
            }
            for a in actions {
                if a.id.is_empty() || !ids.insert(&a.id) {
                    return Err("duplicate action identity".into());
                }
                a.plan.validate_after(&prior)?;
            }
            prior.extend(
                actions
                    .iter()
                    .flat_map(|a| a.plan.commands.iter().map(|c| c.id)),
            );
        }
        for (i, h) in belief.hypotheses.iter().enumerate() {
            if let Some(e) = self.execution.get(i) {
                e.validate(h, &self.simulation, budget)?;
                continue;
            }
            if h.market.time != belief.available_at {
                return Err("posterior time mismatch".into());
            }
            let bootstrap = control::observed(
                &h.market,
                self.simulation.initial_inventory,
                self.simulation.initial_cash,
            )?;
            if bootstrap.remaining != self.simulation.initial_delivered.remaining
                || bootstrap.cumulative_fills != self.simulation.initial_delivered.cumulative_fills
            {
                return Err("initial pending execution or undelivered fills unsupported by rollout bootstrap".into());
            }
        }
        Ok(())
    }

    /// Auto-expand per-review-time candidate actions from the declared MPC integer
    /// domain. Every legal plan becomes a `Candidate`; infeasible points (rule
    /// violations, unreachable points) are skipped without failing. The caller
    /// must bind the expanded `actions` back into `Request.actions` before
    /// `compile()` so the controller searches the full legal domain.
    pub fn expand_actions(&mut self) -> Result<usize> {
        let Some(domain) = &self.action_domain else {
            return Ok(0);
        };
        let axes = domain.axes()?;
        if axes.is_empty() {
            return Err("action domain has no axes".into());
        }
        let mut total = 0usize;
        for _ in 0..self.review_times.len() {
            let mut candidates = Vec::new();
            let mut seen = BTreeSet::new();
            let mut point: Vec<i64> = axes.iter().map(|a| a.lower).collect();
            loop {
                match domain.compile(&point) {
                    Ok(Some(plan)) => {
                        let id = crate::joint::controller::fingerprint(&plan)?;
                        if seen.insert(id.clone()) {
                            candidates.push(Candidate { id, plan });
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {}
                }
                // Advance the odometer to the next combination.
                let mut advanced = false;
                for i in (0..point.len()).rev() {
                    if point[i] < axes[i].upper {
                        point[i] += 1;
                        for j in i + 1..point.len() {
                            point[j] = axes[j].lower;
                        }
                        advanced = true;
                        break;
                    }
                }
                if !advanced {
                    break;
                }
            }
            if candidates.is_empty() {
                return Err("action domain produced no legal candidate".into());
            }
            total += candidates.len();
            self.actions.push(candidates);
        }
        Ok(total)
    }
}
/// Returns only actually delivered information, or the fully resolved total
/// objective at a leaf. Never conditions a node on reward or hidden path state.
enum Replay {
    Observed(Box<Delivered>),
    Resolved {
        value: f64,
        risk: bool,
        maximum_loss: f64,
        minimum_margin: f64,
        requests: usize,
    },
}
fn replay(
    model: &HiddenModel,
    belief: &Belief,
    r: &Request,
    budget: &Budget,
    scenario: &Scenario,
    prefix: &[usize],
) -> Result<Replay> {
    let mut next = 1usize;
    let mut received = None;
    let mut policy = |d: &Delivered| -> Result<Decision> {
        if next == prefix.len() {
            received = Some(d.clone());
            return Err("connected internal observation boundary".into());
        }
        let plan = r.actions[next][prefix[next]].plan.clone();
        next += 1;
        Ok(Decision {
            plan,
            next_review: r.review_times.get(next).copied(),
        })
    };
    let value = control::rollout_from(
        model,
        control::RolloutStart {
            hypothesis: &belief.hypotheses[scenario.hypothesis],
            execution: r.execution.get(scenario.hypothesis),
        },
        r.actions[0][prefix[0]].plan.clone(),
        &r.simulation,
        &mut policy,
        scenario.seed,
        budget,
    );
    if let Some(d) = received {
        return Ok(Replay::Observed(Box::new(d)));
    }
    let path = value?;
    Ok(Replay::Resolved {
        value: path.objective,
        risk: path.maximum_loss > r.risk_loss_usdc || path.minimum_margin_headroom < 0.0,
        maximum_loss: path.maximum_loss,
        minimum_margin: path.minimum_margin_headroom,
        requests: path.requests,
    })
}
pub fn compile(
    model: &HiddenModel,
    belief: &Belief,
    r: &Request,
    budget: &Budget,
) -> Result<CompiledTree> {
    compile_interruptible(model, belief, r, budget, || false)
}

/// Cancellation is checked between bounded path evaluations. Partial trees
/// never become proposals: missing branches cannot be silently renormalized.
pub fn compile_interruptible(
    model: &HiddenModel,
    belief: &Belief,
    r: &Request,
    budget: &Budget,
    mut cancelled: impl FnMut() -> bool,
) -> Result<CompiledTree> {
    if cancelled() {
        return Err("connected compilation cancelled".into());
    }
    r.validate(model, belief, budget)?;
    let horizon = ns(r.simulation.continuation_end, belief.available_at)?;
    let mut scenarios = Vec::new();
    for (i, h) in belief.hypotheses.iter().enumerate() {
        if h.weight == 0.0 {
            continue;
        }
        for seed in &r.seeds {
            scenarios.push(Scenario {
                hypothesis: i,
                seed: *seed,
                weight: h.weight / r.seeds.len() as f64,
            });
        }
    }
    let mut p = Problem {
        horizon_ns: horizon,
        nodes: vec![Node {
            time_ns: 0,
            actions: Vec::new(),
            terminal_usdc: None,
        }],
    };
    let mut pending = vec![Some(Pending {
        stage: 0,
        prefix: Vec::new(),
        scenarios,
    })];
    let mut rejected = Vec::new();
    let mut risks = Vec::new();
    let mut rollouts = 0usize;
    let mut node = 0;
    while node < pending.len() {
        let Some(work) = pending[node].take() else {
            node += 1;
            continue;
        };
        for (a, candidate) in r.actions[work.stage].iter().enumerate() {
            let mut prefix = work.prefix.clone();
            prefix.push(a);
            let mut groups: BTreeMap<String, Vec<Scenario>> = BTreeMap::new();
            let mut leaf = Vec::new();
            let mut failure = None;
            for s in &work.scenarios {
                if cancelled() {
                    return Err("connected compilation cancelled".into());
                }
                rollouts = rollouts.checked_add(1).ok_or("rollout count overflow")?;
                if rollouts > r.maximum_rollouts {
                    return Err("connected rollout capacity exceeded".into());
                }
                match replay(model, belief, r, budget, s, &prefix) {
                    Ok(Replay::Observed(d)) => {
                        if d.time != r.review_times[work.stage + 1] {
                            return Err("unexpected observable boundary".into());
                        }
                        let key = observation_key(r, &d)?;
                        groups.entry(key).or_default().push(s.clone());
                    }
                    Ok(Replay::Resolved {
                        value,
                        risk,
                        maximum_loss,
                        minimum_margin,
                        requests,
                    }) => leaf.push((
                        s.weight,
                        value,
                        risk,
                        maximum_loss,
                        minimum_margin,
                        requests,
                    )),
                    Err(e) => {
                        failure = Some(e);
                        break;
                    }
                }
            }
            if let Some(reason) = failure {
                rejected.push(RejectedAction {
                    node,
                    action: candidate.id.clone(),
                    reason,
                });
                continue;
            }
            let mut branches = Vec::new();
            if work.stage + 1 == r.actions.len() {
                if !groups.is_empty() || leaf.is_empty() {
                    return Err("unresolved connected leaf".into());
                }
                if p.nodes.len() >= r.maximum_nodes {
                    return Err("connected node capacity exceeded".into());
                }
                let dest = p.nodes.len();
                p.nodes.push(Node {
                    time_ns: horizon,
                    actions: Vec::new(),
                    terminal_usdc: Some(0.0),
                });
                pending.push(None);
                for (probability, reward_usdc, risk_hit, maximum_loss, minimum_margin, requests) in
                    leaf
                {
                    risks.push(LeafRisk {
                        node,
                        action: candidate.id.clone(),
                        branch: branches.len(),
                        maximum_loss,
                        minimum_margin,
                        requests,
                    });
                    branches.push(Branch {
                        probability,
                        next: dest,
                        observation: "resolved_session".into(),
                        reward_usdc,
                        risk_hit,
                    });
                }
            } else {
                for (obs, mut samples) in groups {
                    if p.nodes.len() >= r.maximum_nodes {
                        return Err("connected node capacity exceeded".into());
                    }
                    let mass = samples.iter().map(|s| s.weight).sum::<f64>();
                    if !mass.is_finite() || mass <= 0.0 {
                        return Err("invalid posterior mass".into());
                    }
                    for s in &mut samples {
                        s.weight /= mass;
                    }
                    let dest = p.nodes.len();
                    p.nodes.push(Node {
                        time_ns: ns(r.review_times[work.stage + 1], belief.available_at)?,
                        actions: Vec::new(),
                        terminal_usdc: None,
                    });
                    pending.push(Some(Pending {
                        stage: work.stage + 1,
                        prefix: prefix.clone(),
                        scenarios: samples,
                    }));
                    branches.push(Branch {
                        probability: mass,
                        next: dest,
                        observation: obs,
                        reward_usdc: 0.0,
                        risk_hit: false,
                    });
                }
            }
            p.nodes[node].actions.push(Action {
                id: candidate.id.clone(),
                branches,
            });
        }
        if p.nodes[node].actions.is_empty() {
            return Err("no supported connected action; see kernel/feasibility domain".into());
        }
        node += 1;
    }
    if cancelled() {
        return Err("connected compilation cancelled".into());
    }
    p.validate()?;
    Ok(CompiledTree {
        problem: p,
        risks,
        rejected,
        rollouts,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeafRisk {
    pub node: usize,
    pub action: String,
    pub branch: usize,
    pub maximum_loss: f64,
    pub minimum_margin: f64,
    pub requests: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledTree {
    pub problem: Problem,
    pub risks: Vec<LeafRisk>,
    pub rejected: Vec<RejectedAction>,
    pub rollouts: usize,
}

pub fn solve(model: &HiddenModel, belief: &Belief, r: &Request, budget: &Budget) -> Result<Report> {
    let tree = compile(model, belief, r, budget)?;
    let mut rollouts = tree.rollouts;
    let roots = root_values(&tree.problem, |p, s| {
        assess(model, belief, r, budget, p, s, &mut rollouts)
    })?;
    // The status quo is kept unless a challenger is significantly better on
    // paired holdout paths. An unsupported baseline holdout is reported as
    // such and root_plan refuses the report.
    let baseline = status_quo_root(r)?.to_owned();
    let base = roots
        .iter()
        .position(|v| v.action == baseline)
        .ok_or("status-quo root rejected by the tree")?;
    let (index, improvement) = select_root(&roots, base)?;
    let selected = &roots[index];
    let (solution, holdout) = (selected.solution.clone(), selected.holdout.clone());
    Ok(Report {
        kernel_sha256: model.fingerprint()?, belief_sha256: hash(belief)?,
        request_sha256: hash(r)?, problem: tree.problem, solution,
        rejected: tree.rejected, rollouts, holdout, roots, baseline, improvement,
        semantics: "empirical scheduled-observation tree; status-quo root replaced only by a significant paired holdout improvement of a frozen continuation; in-sample values are optimistic; no statistical certificate".into(),
    })
}

pub(crate) fn assess(
    model: &HiddenModel,
    belief: &Belief,
    r: &Request,
    budget: &Budget,
    p: &Problem,
    solution: &Solution,
    rollouts: &mut usize,
) -> Result<Holdout> {
    let mut result = Holdout {
        supported_paths: 0,
        unsupported_paths: 0,
        objective_usdc: None,
        risk_frequency: None,
        standard_error_usdc: None,
        paths: Vec::new(),
    };
    let mut objective = 0.0;
    let mut risk = 0.0;
    for (hypothesis, h) in belief.hypotheses.iter().enumerate() {
        if h.weight == 0.0 {
            continue;
        }
        for seed in &r.holdout_seeds {
            *rollouts = rollouts.checked_add(1).ok_or("rollout count overflow")?;
            if *rollouts > r.maximum_rollouts {
                return Err("holdout rollout capacity exceeded".into());
            }
            let mut current = 0usize;
            let mut stage = 0usize;
            let mut unsupported = false;
            let selected = solution.action[0].as_ref().ok_or("no root policy")?;
            let root = r.actions[0]
                .iter()
                .find(|a| &a.id == selected)
                .ok_or("root action mismatch")?;
            let mut policy = |d: &Delivered| -> Result<Decision> {
                let chosen = solution.action[current]
                    .as_ref()
                    .ok_or("no continued action")?;
                let action = p.nodes[current]
                    .actions
                    .iter()
                    .find(|a| &a.id == chosen)
                    .ok_or("action mismatch")?;
                let obs = observation_key(r, d)?;
                let Some(branch) = action.branches.iter().find(|b| b.observation == obs) else {
                    unsupported = true;
                    return Err("holdout observation outside frozen policy support".into());
                };
                current = branch.next;
                stage += 1;
                let chosen = solution.action[current]
                    .as_ref()
                    .ok_or("missing continued policy")?;
                let plan = r.actions[stage]
                    .iter()
                    .find(|a| &a.id == chosen)
                    .ok_or("continued candidate mismatch")?
                    .plan
                    .clone();
                Ok(Decision {
                    plan,
                    next_review: r.review_times.get(stage + 1).copied(),
                })
            };
            let value = control::rollout_from(
                model,
                control::RolloutStart {
                    hypothesis: h,
                    execution: r.execution.get(hypothesis),
                },
                root.plan.clone(),
                &r.simulation,
                &mut policy,
                *seed,
                budget,
            );
            if unsupported {
                result.unsupported_paths += 1;
                continue;
            }
            let path = value?;
            result.supported_paths += 1;
            let weight = h.weight / r.holdout_seeds.len() as f64;
            objective += weight * path.objective;
            result.paths.push(HoldoutPath {
                hypothesis,
                seed: *seed,
                weight,
                objective_usdc: path.objective,
            });
            if path.maximum_loss > r.risk_loss_usdc || path.minimum_margin_headroom < 0.0 {
                risk += weight;
            }
        }
    }
    if result.unsupported_paths == 0 {
        result.objective_usdc = Some(objective);
        result.risk_frequency = Some(risk);
        let paths: Vec<_> = result
            .paths
            .iter()
            .map(|p| (p.hypothesis, p.weight, p.objective_usdc))
            .collect();
        result.standard_error_usdc = weighted_standard_error(&paths);
    }
    Ok(result)
}

fn hash(value: &impl Serialize) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).map_err(|e| e.to_string())?)
    ))
}
impl Report {
    /// Advisory plan only: caller still needs exchange rules, resource, WAL and
    /// independent live safety authorization. Any changed input invalidates it.
    pub fn root_plan(
        &self,
        model: &HiddenModel,
        belief: &Belief,
        r: &Request,
        now: f64,
    ) -> Result<Plan> {
        if !now.is_finite()
            || now < belief.available_at
            || now > r.expires_at
            || self.kernel_sha256 != model.fingerprint()?
            || self.request_sha256 != hash(r)?
            || self.belief_sha256 != hash(belief)?
            || self.holdout.unsupported_paths != 0
            || self.holdout.objective_usdc.is_none()
            || !self.rejected.is_empty()
        {
            return Err("stale, incomplete or unsupported connected proposal".into());
        }
        let id = self
            .solution
            .action
            .first()
            .and_then(Option::as_ref)
            .ok_or("no selected action")?;
        Ok(r.actions[0]
            .iter()
            .find(|a| &a.id == id)
            .ok_or("selected action absent")?
            .plan
            .clone())
    }
}

/// Explicit policy information restriction. Account/order facts stay exact;
/// only reference price and source age are bucketed, never hidden state/reward.
pub fn observation_key(r: &Request, d: &Delivered) -> Result<String> {
    let Some(grid) = &r.observation_grid else {
        return serde_json::to_string(d).map_err(|e| e.to_string());
    };
    let mut projected = d.clone();
    let bucket = |x: f64, step: f64| -> Result<f64> {
        let b = (x / step).floor();
        if !x.is_finite()
            || !step.is_finite()
            || step <= 0.0
            || !b.is_finite()
            || b.abs() > 9_007_199_254_740_991.0
        {
            return Err("observation grid overflow or invalid input".into());
        }
        Ok(if b == 0.0 { 0.0 } else { b })
    };
    if d.market_source_time > d.time {
        return Err("future delivered source time".into());
    }
    projected.reference = bucket(d.reference, grid.reference_tick)?;
    projected.market_source_time = bucket(d.time - d.market_source_time, grid.source_age_seconds)?;
    serde_json::to_string(&projected).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::numeric::Random;

    /// A holdout with S paths of one hypothesis and the given objectives.
    fn sampled(values: &[f64]) -> Holdout {
        let w = 1.0 / values.len() as f64;
        let paths: Vec<HoldoutPath> = values
            .iter()
            .enumerate()
            .map(|(i, y)| HoldoutPath {
                hypothesis: 0,
                seed: 1000 + i as u64,
                weight: w,
                objective_usdc: *y,
            })
            .collect();
        let objective = values.iter().sum::<f64>() * w;
        let triples: Vec<_> = paths
            .iter()
            .map(|p| (p.hypothesis, p.weight, p.objective_usdc))
            .collect();
        Holdout {
            supported_paths: values.len(),
            unsupported_paths: 0,
            objective_usdc: Some(objective),
            risk_frequency: Some(0.0),
            standard_error_usdc: weighted_standard_error(&triples),
            paths,
        }
    }
    /// An exactly known value (no sampling error is estimable).
    fn exact(value: f64) -> Holdout {
        Holdout {
            supported_paths: 1,
            unsupported_paths: 0,
            objective_usdc: Some(value),
            risk_frequency: Some(0.0),
            standard_error_usdc: None,
            paths: vec![],
        }
    }
    fn root(action: &str, in_sample: f64, holdout: Holdout) -> RootValue {
        RootValue {
            action: action.into(),
            in_sample_usdc: in_sample,
            holdout,
            solution: Solution {
                value_usdc: vec![in_sample],
                action: vec![Some(action.into())],
                path_hit_probability_upper_bound: vec![0.0],
            },
        }
    }

    /// Review counterexample for the residual winner's curse. Keep is worth
    /// exactly 0. Post is followed by a review whose key (8 groups, 64
    /// in-sample scenarios) is independent of the holding payoff
    /// X in {+1 (0.45), -1.3 (0.55)}; the frozen continuation holds in the
    /// groups whose in-sample mean exceeds the cancel value -0.05, so its true
    /// value is mean_g (hold_g ? -0.265 : -0.05) < 0. With S = 16 holdout
    /// paths, taking the larger holdout mean picks post in about 23% of draws
    /// and its reported value is biased up by about +0.047 (independent python
    /// check: 23.2%, +0.0469). The paired gate D_hat > z SE (z = 1.96 for one
    /// challenger) must pick post in under 2% of draws, with selection bias
    /// `E[V_hat_sel - V_sel]` below 0.01 (python: 0.44%, +0.002).
    #[test]
    fn paired_gate_removes_the_holdout_winners_curse() {
        let mut rng = Random::new(17);
        let draw = |rng: &mut Random| if rng.uniform() < 0.45 { 1.0 } else { -1.3 };
        let (s, groups, reps) = (16usize, 8usize, 4000usize);
        let (mut wrong, mut bias, mut counted) = (0usize, 0.0, 0usize);
        for _ in 0..reps {
            let mut sums = vec![(0.0, 0usize); groups];
            for _ in 0..64 {
                let g = (rng.uniform() * groups as f64) as usize;
                sums[g].0 += draw(&mut rng);
                sums[g].1 += 1;
            }
            if sums.iter().any(|g| g.1 == 0) {
                continue;
            }
            let hold: Vec<bool> = sums.iter().map(|g| g.0 / g.1 as f64 > -0.05).collect();
            let truth: f64 = hold
                .iter()
                .map(|h| if *h { -0.265 } else { -0.05 })
                .sum::<f64>()
                / groups as f64;
            let values: Vec<f64> = (0..s)
                .map(|_| {
                    let g = (rng.uniform() * groups as f64) as usize;
                    let x = draw(&mut rng);
                    if hold[g] { x } else { -0.05 }
                })
                .collect();
            let roots = vec![
                root("keep", 0.0, sampled(&vec![0.0; s])),
                root("post", 0.4, sampled(&values)),
            ];
            let (i, improvement) = select_root(&roots, 0).unwrap();
            counted += 1;
            if i == 1 {
                wrong += 1;
                bias += roots[1].holdout.objective_usdc.unwrap() - truth;
                let d = improvement.unwrap();
                assert!(d.difference_usdc > d.standard_errors_required * d.standard_error_usdc);
            } else {
                assert!(improvement.is_none());
            }
        }
        let rate = wrong as f64 / counted as f64;
        let bias = bias / counted as f64;
        assert!(counted > reps / 2);
        assert!(rate < 0.02, "post selected in {rate} of draws");
        assert!(bias.abs() < 0.01, "selection bias {bias}");
    }

    /// Two challengers whose in-sample order is the reverse of their holdout
    /// order: `a` looks best in sample, `b` is clearly best on holdout. The
    /// choice must follow the paired holdout improvement, and the reported
    /// standard error must be the paired one.
    #[test]
    fn root_choice_follows_paired_holdout_not_in_sample_order() {
        let base = sampled(&[0.0, 0.1, -0.1, 0.05, -0.05, 0.0, 0.1, -0.1]);
        let shift = |by: f64| {
            sampled(
                &base
                    .paths
                    .iter()
                    .enumerate()
                    .map(|(i, p)| p.objective_usdc + by + if i % 2 == 0 { 0.01 } else { -0.01 })
                    .collect::<Vec<_>>(),
            )
        };
        let roots = vec![
            root("keep", 0.0, base.clone()),
            root("a", 5.0, shift(0.02)),
            root("b", 1.0, shift(0.5)),
        ];
        let (i, improvement) = select_root(&roots, 0).unwrap();
        assert_eq!(roots[i].action, "b");
        let d = improvement.unwrap();
        assert!((d.difference_usdc - 0.5).abs() < 1e-12);
        // Paired differences are 0.5 +- 0.01: SE = sqrt(s2 / 8).
        let s2 = 8.0 * 0.01_f64.powi(2) / 7.0;
        assert!((d.standard_error_usdc - (s2 / 8.0).sqrt()).abs() < 1e-12);
        assert!((d.standard_errors_required - standard_errors_required(2).unwrap()).abs() < 1e-15);
        // z for two challengers: Phi^-1(1 - 0.0125) = 2.2414.
        assert!((d.standard_errors_required - 2.241_402_727).abs() < 1e-6);
        assert!((standard_errors_required(1).unwrap() - 1.959_963_985).abs() < 1e-6);
        // An unsupported challenger never wins, however large its mean.
        let mut broken = shift(10.0);
        broken.unsupported_paths = 1;
        broken.objective_usdc = None;
        let roots = vec![root("keep", 0.0, base), root("c", 0.0, broken)];
        assert_eq!(select_root(&roots, 0).unwrap().0, 0);
    }

    /// Review counterexample. Root: keep (value 0) or post. After posting,
    /// a review observes a key independent of the holding payoff
    /// X in {+1 (0.45), -1.3 (0.55)}, E[X] = -0.265, and may hold (X) or
    /// cancel (-0.05). Non-anticipative truth: Q(post) = max(-0.265, -0.05)
    /// = -0.05 < Q(keep) = 0. With one scenario per information node the
    /// in-sample tree takes max over the scenario's own future,
    /// E[max(X, -0.05)] ~ 0.42, and selects post. Root selection must use the
    /// frozen continuation's value on independent samples.
    #[test]
    fn root_action_is_chosen_on_independent_samples_not_in_sample_max() {
        let mut rng = super::super::numeric::Random::new(4);
        let m = 32;
        let mut nodes = vec![
            Node {
                time_ns: 0,
                actions: vec![],
                terminal_usdc: None,
            },
            Node {
                time_ns: 2,
                actions: vec![],
                terminal_usdc: Some(0.0),
            },
        ];
        let mut post = Vec::new();
        for i in 0..m {
            let x = if rng.uniform() < 0.45 { 1.0 } else { -1.3 };
            nodes.push(Node {
                time_ns: 1,
                actions: vec![
                    Action {
                        id: "hold".into(),
                        branches: vec![Branch {
                            probability: 1.0,
                            next: 1,
                            observation: "resolved".into(),
                            reward_usdc: x,
                            risk_hit: false,
                        }],
                    },
                    Action {
                        id: "cancel".into(),
                        branches: vec![Branch {
                            probability: 1.0,
                            next: 1,
                            observation: "resolved".into(),
                            reward_usdc: -0.05,
                            risk_hit: false,
                        }],
                    },
                ],
                terminal_usdc: None,
            });
            post.push(Branch {
                probability: 1.0 / m as f64,
                next: nodes.len() - 1,
                observation: format!("key{i}"),
                reward_usdc: 0.0,
                risk_hit: false,
            });
        }
        nodes[0].actions = vec![
            Action {
                id: "keep".into(),
                branches: vec![Branch {
                    probability: 1.0,
                    next: 1,
                    observation: "resolved".into(),
                    reward_usdc: 0.0,
                    risk_hit: false,
                }],
            },
            Action {
                id: "post".into(),
                branches: post,
            },
        ];
        let problem = Problem {
            horizon_ns: 2,
            nodes,
        };
        let in_sample = problem.solve().unwrap();
        assert_eq!(in_sample.action[0].as_deref(), Some("post"));
        assert!(in_sample.value_usdc[0] > 0.2);
        // Independent evaluation of a frozen policy: every review key is
        // independent of X, so hold is worth E[X] and cancel -0.05.
        let truth = |p: &Problem, s: &Solution| -> Result<Holdout> {
            let root = s.action[0].as_deref().unwrap();
            let value = if root == "keep" {
                0.0
            } else {
                p.nodes[0]
                    .actions
                    .iter()
                    .find(|a| a.id == "post")
                    .unwrap()
                    .branches
                    .iter()
                    .map(|b| {
                        b.probability
                            * match s.action[b.next].as_deref() {
                                Some("hold") => -0.265,
                                _ => -0.05,
                            }
                    })
                    .sum()
            };
            Ok(exact(value))
        };
        let roots = root_values(&problem, truth).unwrap();
        let (best, _) = select_root(&roots, 0).unwrap();
        assert_eq!(roots[best].action, "keep");
        // Without the paired gate the highest holdout value wins; that is
        // still keep here because the values are exact.
        let by_value = roots
            .iter()
            .max_by(|a, b| {
                a.holdout
                    .objective_usdc
                    .unwrap()
                    .total_cmp(&b.holdout.objective_usdc.unwrap())
            })
            .unwrap();
        assert_eq!(by_value.action, "keep");
        let post = roots.iter().find(|r| r.action == "post").unwrap();
        assert!(post.in_sample_usdc > 0.2 && post.holdout.objective_usdc.unwrap() < 0.0);
    }
}
