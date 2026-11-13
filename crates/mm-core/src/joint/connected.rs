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
    /// Path loss limit R. It is enforced as the hard stop of every rollout:
    /// `simulation.path_bounds` must be declared with stop_loss_usdc = R.
    pub risk_loss_usdc: f64,
    /// Largest admissible holdout probability of a risk hit for a root that
    /// replaces the status quo (`select_root` hit limit).
    pub path_hit_probability: f64,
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
    /// Gap of the solved tree to the best policy on the declared candidate
    /// domain: 0 when no candidate was rejected (the finite tree is solved
    /// exactly), None when some action was rejected at its node. A rejected
    /// action is removed only there (its Q is taken as -infinity), so the
    /// solution is a feasible policy and its value a lower bound on the
    /// declared domain; how far below is not known.
    #[serde(default)]
    pub optimality_gap: Option<f64>,
    /// No sampled upper bound on the unrestricted value is computed: None.
    #[serde(default)]
    pub randomized_upper_bound: Option<f64>,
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
/// most this. The simulation enforces the range [-R, R], R = F + U, only on
/// the paths it draws (`control::PathBounds`: hard stop, loss floor F, gain
/// cap U; a drawn path below -F makes the pair not comparable). An undrawn
/// path can still end below -F, down to -L_max
/// (`control::PathBounds::worst_path_loss`), so the bound charges that
/// excess L_max - F with a Clopper-Pearson bound on its probability
/// (`tail_adjusted_lower_bound`). Bonferroni over the K - 1 challengers and
/// over the hypotheses of each challenger; no normal approximation.
pub const SELECTION_FAMILY_ERROR: f64 = 0.025;
/// Fewest holdout paths per hypothesis for a paired comparison (the
/// empirical Bernstein bound needs S - 1 >= 1; below 4 it never certifies a
/// gain smaller than the range anyway).
pub const MINIMUM_HOLDOUT_PATHS: usize = 4;
/// Lower confidence bound at level delta on E[d] for S i.i.d. paired
/// differences whose drawn values all lie in [-R, R] but whose law reaches
/// down to -(R + excess) (excess = L_max - F >= 0; a drawn challenger value
/// below -F is refused before this). With d_c = max(d, -R) (d above R is
/// already clipped down, which only lowers the mean) and
/// q = P(challenger path below -F),
///   E[d] >= E[d_c] - q * excess,
/// because d - d_c >= -(L_max + U) + (F + U) = -excess on that event and 0
/// otherwise. E[d_c] gets the empirical Bernstein bound at delta/2 (the drawn
/// values are draws of d_c) and q the Clopper-Pearson upper bound of 0 hits
/// in S at delta/2, so with probability at least 1 - delta
///   E[d] >= bernstein(delta/2) - q_upper(0, S, delta/2) * excess.
/// With excess = 0 the range holds for the whole law and this is the
/// Bernstein bound at delta. None when the Bernstein bound certifies nothing.
pub(crate) fn tail_adjusted_lower_bound(
    values: &[f64],
    range: f64,
    excess: f64,
    delta: f64,
) -> Result<Option<f64>> {
    if !(excess.is_finite() && excess >= 0.0) || !(delta > 0.0 && delta < 1.0) {
        return Err("invalid tail excess or comparison level".into());
    }
    if excess == 0.0 {
        return Ok(bernstein_lower_bound(values, range, delta));
    }
    let Some(lower) = bernstein_lower_bound(values, range, delta / 2.0) else {
        return Ok(None);
    };
    Ok(Some(
        lower - clopper_pearson_upper(0, values.len(), delta / 2.0)? * excess,
    ))
}
/// One-sided empirical Bernstein lower confidence bound (Maurer and Pontil
/// 2009, Theorem 4, applied to (R - x)/(2R) in [0, 1]) for the mean of S
/// i.i.d. values in [-R, R]: with probability at least 1 - delta,
///   E[x] >= mean - sqrt(2 V ln(2/delta) / S) - 7 (2R) ln(2/delta) / (3 (S - 1)),
/// V the sample variance with S - 1 in the denominator. Unlike
/// mean - z SE it holds for every law on the range, including skewed ones
/// where SE = 0 because no rare large loss was drawn. None (nothing is
/// certified) with fewer than two values, a value outside the range, or a
/// zero sample variance: identical values certify no spread of the law.
pub(crate) fn bernstein_lower_bound(values: &[f64], range: f64, delta: f64) -> Option<f64> {
    let n = values.len();
    if n < 2
        || !(range.is_finite() && range > 0.0)
        || !(delta > 0.0 && delta < 1.0)
        || values.iter().any(|y| y.is_nan() || y.abs() > range)
    {
        return None;
    }
    let s = n as f64;
    let mean = values.iter().sum::<f64>() / s;
    let variance = values.iter().map(|y| (y - mean).powi(2)).sum::<f64>() / (s - 1.0);
    if variance.is_nan() || variance <= 0.0 {
        return None;
    }
    let log = (2.0 / delta).ln();
    let width = 2.0 * range;
    Some(mean - (2.0 * variance * log / s).sqrt() - 7.0 * width * log / (3.0 * (s - 1.0)))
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
/// One-sided Clopper-Pearson upper bound for a binomial probability: the p
/// with P(Bin(n, p) <= k) = delta (1 when k = n). For every true p,
/// P(p > U) <= delta. Solved by bisection on the binomial CDF, which is
/// strictly decreasing in p.
fn clopper_pearson_upper(hits: usize, n: usize, delta: f64) -> Result<f64> {
    if n == 0 || hits > n || !(delta > 0.0 && delta < 1.0) {
        return Err("invalid binomial confidence bound".into());
    }
    if hits == n {
        return Ok(1.0);
    }
    let ln_choose: Vec<f64> = {
        let mut out = vec![0.0; hits + 1];
        for k in 1..=hits {
            out[k] = out[k - 1] + ((n - k + 1) as f64).ln() - (k as f64).ln();
        }
        out
    };
    let cdf = |p: f64| -> f64 {
        (0..=hits)
            .map(|k| (ln_choose[k] + k as f64 * p.ln() + (n - k) as f64 * (-p).ln_1p()).exp())
            .sum()
    };
    let (mut lo, mut hi) = (hits as f64 / n as f64, 1.0_f64);
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        if mid <= lo || mid >= hi {
            break;
        }
        if cdf(mid) > delta { lo = mid } else { hi = mid }
    }
    Ok(hi)
}
/// Upper confidence bound on the holdout risk-hit probability
/// sum_h w_h p_h of a frozen policy: Clopper-Pearson per hypothesis at level
/// delta/H and U = sum_h w_h U_h, so P(sum_h w_h p_h > U) <= delta (union
/// bound). None when the holdout is not fully supported or has no paths.
pub fn risk_upper_bound(holdout: &Holdout, delta: f64) -> Result<Option<f64>> {
    if holdout.unsupported_paths != 0 || holdout.paths.is_empty() {
        return Ok(None);
    }
    let mut groups: BTreeMap<usize, (f64, usize, usize)> = BTreeMap::new();
    for p in &holdout.paths {
        let g = groups.entry(p.hypothesis).or_insert((0.0, 0, 0));
        g.0 += p.weight;
        g.1 += 1;
        g.2 += usize::from(p.risk_hit);
    }
    let level = delta / groups.len() as f64;
    let mut upper = 0.0;
    for (weight, n, hits) in groups.values() {
        upper += weight * clopper_pearson_upper(*hits, *n, level)?;
    }
    Ok(Some(upper.min(1.0)))
}
/// Paired improvement of `challenger` over `baseline` on common holdout
/// paths (same hypothesis, seed and weight in the same order).
///
/// The paired differences d_i = y_i^c - y_i^b are i.i.d. over seeds within
/// a hypothesis h whatever the coupling between the two rollouts, and the
/// target is D = sum_h w_h E[d | h]. A difference above the declared range R
/// is clipped to R (`E[min(d, R)] <= E[d]`, so a lower bound on the clipped
/// mean bounds D from below); a drawn path below the floor or a difference
/// below -R makes the pair not comparable. Undrawn paths may reach `excess`
/// below the range (L_max - F, `control::PathBounds::tail_excess`). Each
/// hypothesis gets the bound L_h of `tail_adjusted_lower_bound` at level
/// delta/H, and
///   L = sum_h w_h L_h <= D   with probability >= 1 - delta
/// (union bound over the H hypotheses). Returns (weighted mean, paired
/// standard error, L); None when either holdout is not fully supported, a
/// hypothesis has fewer than MINIMUM_HOLDOUT_PATHS paths, or the range is
/// violated.
pub fn paired_improvement(
    challenger: &Holdout,
    baseline: &Holdout,
    range: f64,
    excess: f64,
    delta: f64,
) -> Result<Option<(f64, f64, f64)>> {
    if !(range.is_finite() && range > 0.0) || !(delta > 0.0 && delta < 1.0) {
        return Err("invalid paired comparison range or level".into());
    }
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
    if challenger
        .paths
        .iter()
        .chain(&baseline.paths)
        .any(|p| p.outside_bounds)
    {
        return Ok(None);
    }
    let mut d = Vec::with_capacity(baseline.paths.len());
    let mut groups: BTreeMap<usize, (f64, Vec<f64>)> = BTreeMap::new();
    let mut mean = 0.0;
    for (c, b) in challenger.paths.iter().zip(&baseline.paths) {
        if c.hypothesis != b.hypothesis || c.seed != b.seed || c.weight != b.weight {
            return Err("holdout paths are not paired".into());
        }
        let diff = c.objective_usdc - b.objective_usdc;
        if !diff.is_finite() || diff < -range {
            return Ok(None);
        }
        mean += b.weight * diff;
        d.push((b.hypothesis, b.weight, diff));
        let g = groups.entry(b.hypothesis).or_insert((0.0, Vec::new()));
        g.0 += b.weight;
        g.1.push(diff.min(range));
    }
    let Some(se) = weighted_standard_error(&d) else {
        return Ok(None);
    };
    let level = delta / groups.len() as f64;
    let mut lower = 0.0;
    for (weight, values) in groups.values() {
        if values.len() < MINIMUM_HOLDOUT_PATHS {
            return Ok(None);
        }
        let Some(l) = tail_adjusted_lower_bound(values, range, excess, level)? else {
            return Ok(None);
        };
        lower += weight * l;
    }
    Ok(Some((mean, se, lower)))
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Improvement {
    pub baseline: String,
    /// Holdout mean of (selected - baseline) on common paths.
    pub difference_usdc: f64,
    pub standard_error_usdc: f64,
    /// Distribution-free lower confidence bound on the improvement at level
    /// SELECTION_FAMILY_ERROR / (K - 1); the replacement rule is bound > 0.
    pub lower_bound_usdc: f64,
    /// Declared per-path range R of the paired difference used by the bound.
    pub range_usdc: f64,
    /// L_max - F charged for undrawn paths below the range
    /// (`tail_adjusted_lower_bound`). Required: an improvement reported
    /// without it was not charged for undrawn paths.
    pub tail_excess_usdc: f64,
    /// Upper confidence bound (same level) on the selected root's holdout
    /// risk-hit probability; at most the declared hit limit.
    #[serde(default)]
    pub risk_upper_bound: f64,
}
/// Choose between the status quo `roots[baseline]` and the other roots.
///
/// Selecting the maximum of K noisy holdout means is itself biased:
/// `E[max_k V_hat_k] >= max_k E[V_hat_k]`, so the winner's reported value is
/// optimistic and a worse root wins often when holdout samples are few. A
/// challenger therefore replaces the baseline only when the empirical
/// Bernstein lower bound on its paired improvement at level
/// delta = SELECTION_FAMILY_ERROR / (K - 1) is positive (`paired_improvement`
/// with the declared range `range_usdc` and the excess `tail_excess_usdc`
/// of undrawn paths below it); among those, the largest lower bound wins. The earlier rule D_hat - z SE > 0 with a normal quantile was
/// not valid: with few paths the t tail is heavier, and for the typical
/// "small gain, rare large loss" law it passed whenever no loss was drawn
/// (SE = 0). A challenger with any unsupported holdout path, too few paths or
/// a difference outside the range is not comparable and never wins.
///
/// Risk: the in-sample tree risk is as optimistic as the in-sample value (a
/// continuation that sees its scenario's future can always cancel before a
/// loss). A challenger is also admissible only when the Clopper-Pearson
/// upper bound of its holdout hit probability at the same level delta
/// (`risk_upper_bound`) is at most `hit_limit`, so a challenger whose true
/// hit probability exceeds the limit replaces the baseline with probability
/// at most delta. `hit_limit = 1` declares no hit limit.
/// Returns the selected index and its improvement (None: baseline kept).
pub fn select_root(
    roots: &[RootValue],
    baseline: usize,
    range_usdc: f64,
    tail_excess_usdc: f64,
    hit_limit: f64,
) -> Result<(usize, Option<Improvement>)> {
    let base = roots.get(baseline).ok_or("missing baseline root")?;
    if !(range_usdc.is_finite() && range_usdc > 0.0) || !(0.0..=1.0).contains(&hit_limit) {
        return Err("invalid paired comparison range or hit limit".into());
    }
    if roots.len() == 1 {
        return Ok((baseline, None));
    }
    let delta = SELECTION_FAMILY_ERROR / (roots.len() - 1) as f64;
    let mut best: Option<(f64, usize, Improvement)> = None;
    for (i, r) in roots.iter().enumerate() {
        if i == baseline {
            continue;
        }
        let Some((mean, se, lower)) = paired_improvement(
            &r.holdout,
            &base.holdout,
            range_usdc,
            tail_excess_usdc,
            delta,
        )?
        else {
            continue;
        };
        let Some(risk) = risk_upper_bound(&r.holdout, delta)? else {
            continue;
        };
        if risk > hit_limit {
            continue;
        }
        if lower > 0.0 && best.as_ref().is_none_or(|(b, _, _)| lower > *b) {
            best = Some((
                lower,
                i,
                Improvement {
                    baseline: base.action.clone(),
                    difference_usdc: mean,
                    standard_error_usdc: se,
                    lower_bound_usdc: lower,
                    range_usdc,
                    tail_excess_usdc,
                    risk_upper_bound: risk,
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
    /// Paths settled adversely on leaving the modelled depth
    /// (`control::PathValue::left_depth_support`), counted in `paths`.
    #[serde(default)]
    pub depth_support_exits: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldoutPath {
    pub hypothesis: usize,
    pub seed: u64,
    /// Posterior weight of the hypothesis divided by the holdout seed count.
    pub weight: f64,
    pub objective_usdc: f64,
    /// The path breached the declared loss or margin limit (counted in
    /// `Holdout.risk_frequency`).
    pub risk_hit: bool,
    /// The path ended below the declared loss floor
    /// (`control::PathValue::outside_bounds`): no range-based comparison.
    #[serde(default)]
    pub outside_bounds: bool,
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
            || !(0.0..=1.0).contains(&self.path_hit_probability)
            || self
                .simulation
                .path_bounds
                .as_ref()
                .is_none_or(|b| b.stop_loss_usdc != self.risk_loss_usdc)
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
            if work.stage + 1 == r.actions.len() && (!groups.is_empty() || leaf.is_empty()) {
                return Err("unresolved connected leaf".into());
            }
            // A path resolved before the next review (the session's last
            // stage, or a path settled early on leaving the modelled depth)
            // ends in a terminal node; the others continue by observation.
            if !leaf.is_empty() {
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
            }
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
    // Range of drawn paired differences enforced by the simulation (hard
    // stop at -risk_loss_usdc, loss floor, gain cap), the excess of undrawn
    // paths below it, and the declared hit limit.
    let bounds = r
        .simulation
        .path_bounds
        .as_ref()
        .ok_or("connected request without enforced path bounds")?;
    let excess = bounds.tail_excess(&r.simulation, belief.hypotheses.iter().map(|h| &h.market))?;
    let (index, improvement) = select_root(
        &roots,
        base,
        bounds.difference_range(),
        excess,
        r.path_hit_probability,
    )?;
    let selected = &roots[index];
    let (solution, holdout) = (selected.solution.clone(), selected.holdout.clone());
    Ok(Report {
        kernel_sha256: model.fingerprint()?, belief_sha256: hash(belief)?,
        request_sha256: hash(r)?, problem: tree.problem, solution,
        optimality_gap: tree.rejected.is_empty().then_some(0.0),
        randomized_upper_bound: None,
        rejected: tree.rejected, rollouts, holdout, roots, baseline, improvement,
        semantics: "empirical scheduled-observation tree; status-quo root replaced only when a distribution-free (empirical Bernstein on the simulation-enforced range, Clopper-Pearson charge for undrawn paths below it) lower bound on the paired holdout improvement of a frozen continuation is positive; in-sample values are optimistic; no statistical certificate".into(),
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
    let mut result = Holdout::default();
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
            result.depth_support_exits += usize::from(path.left_depth_support);
            let weight = h.weight / r.holdout_seeds.len() as f64;
            objective += weight * path.objective;
            let risk_hit =
                path.maximum_loss > r.risk_loss_usdc || path.minimum_margin_headroom < 0.0;
            result.paths.push(HoldoutPath {
                hypothesis,
                seed: *seed,
                weight,
                objective_usdc: path.objective,
                risk_hit,
                outside_bounds: path.outside_bounds,
            });
            if risk_hit {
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
    ///
    /// Rejected actions do not block the plan: each was removed only at its
    /// own node, so the solution is still a feasible policy of the declared
    /// domain and is reported as a lower bound (`optimality_gap` and
    /// `randomized_upper_bound` None), as in `anytime`.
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
            || (!self.rejected.is_empty() && self.optimality_gap.is_some())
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
                risk_hit: false,
                outside_bounds: false,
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
            depth_support_exits: 0,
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
            depth_support_exits: 0,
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
    /// check: 23.2%, +0.0469). The paired lower-bound gate (range R = 1.5
    /// covers every difference) must pick post in under 2% of draws, with
    /// selection bias `E[V_hat_sel - V_sel]` below 0.01.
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
            let (i, improvement) = select_root(&roots, 0, 1.5, 0.0, 1.0).unwrap();
            counted += 1;
            if i == 1 {
                wrong += 1;
                bias += roots[1].holdout.objective_usdc.unwrap() - truth;
                let d = improvement.unwrap();
                assert!(d.lower_bound_usdc > 0.0);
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

    /// Review counterexample for #14: in sample the policy always cancels
    /// before a loss (hit frequency 0, so search_report admits it), but on
    /// the holdout paths of the frozen policy half the paths breach the loss
    /// limit. A challenger must not replace the status quo when the upper
    /// confidence bound of its holdout hit frequency exceeds the mandate.
    #[test]
    fn holdout_risk_above_the_mandate_blocks_a_challenger() {
        let s = 256;
        let mut risky = sampled(&vec![0.9; s]);
        for (i, p) in risky.paths.iter_mut().enumerate() {
            p.risk_hit = i % 2 == 0;
        }
        risky.risk_frequency = Some(0.5);
        let roots = vec![
            root("keep", 0.0, sampled(&vec![0.0; s])),
            root("post", 0.0, risky),
        ];
        assert_eq!(select_root(&roots, 0, 1.0, 0.0, 0.05).unwrap().0, 0);
        // Same challenger without hits is admitted under the same limit, and
        // its reported bound is the one-hypothesis Clopper-Pearson bound
        // 1 - delta^(1/S) for zero hits.
        let mut safe = roots[1].holdout.clone();
        for p in &mut safe.paths {
            p.risk_hit = false;
        }
        let roots = vec![roots[0].clone(), root("post", 0.0, safe)];
        let (i, d) = select_root(&roots, 0, 1.0, 0.0, 0.05).unwrap();
        assert_eq!(i, 1);
        let u = d.unwrap().risk_upper_bound;
        let exact = 1.0 - SELECTION_FAMILY_ERROR.powf(1.0 / s as f64);
        assert!((u - exact).abs() < 1e-9, "{u} vs {exact}");
        // Clopper-Pearson for k hits: P(Bin(n, U) <= k) = delta.
        let u = clopper_pearson_upper(3, 40, 0.05).unwrap();
        let cdf: f64 = (0..=3u32)
            .map(|k| {
                let c: f64 = (0..k)
                    .map(|i| (40.0 - i as f64) / (i as f64 + 1.0))
                    .product();
                c * u.powi(k as i32) * (1.0 - u).powi(40 - k as i32)
            })
            .sum();
        assert!((cdf - 0.05).abs() < 1e-9, "{cdf}");
    }

    /// Review counterexample for the normal-quantile rule: a challenger that
    /// gains +0.01 on 99% of paths and loses 5 on 1% has true mean -0.0401 < 0
    /// (strictly worse than keep). When no losing path is drawn all paired
    /// differences equal 0.01, SE = 0 and mean - z SE > 0 passes; with S = 16
    /// that happens with probability 0.99^16 = 85%. The declared family error
    /// SELECTION_FAMILY_ERROR must hold for this bounded, skewed law too.
    #[test]
    fn skewed_small_gain_large_loss_challenger_is_not_selected() {
        let mut rng = Random::new(23);
        for s in [2usize, 4, 16, 64, 256] {
            let reps = 2000;
            let mut wrong = 0usize;
            for _ in 0..reps {
                let values: Vec<f64> = (0..s)
                    .map(|_| if rng.uniform() < 0.99 { 0.01 } else { -5.0 })
                    .collect();
                let roots = vec![
                    root("keep", 0.0, sampled(&vec![0.0; s])),
                    root("post", 0.5, sampled(&values)),
                ];
                // Declared range 5: every paired difference lies in [-5, 5].
                if select_root(&roots, 0, 5.0, 0.0, 1.0).unwrap().0 == 1 {
                    wrong += 1;
                }
            }
            let rate = wrong as f64 / reps as f64;
            assert!(
                rate <= SELECTION_FAMILY_ERROR,
                "S={s}: post selected in {rate}"
            );
        }
    }

    /// Review counterexample for the enforced range: the hard stop bounds
    /// only the paths that are drawn. Range F + U = 250 (F = 150, U = 100),
    /// delta = 0.025. The challenger gains about 1 on every path but with
    /// probability p = 1.05 / L one event takes it straight to -L, far below
    /// the floor (as `control` settles a path that leaves the modelled depth
    /// at the worst supported price), so E[d] = (1 - p) - p L < 0. Such a
    /// path is flagged only when drawn; with n = 12 000 holdout paths none is
    /// drawn in about exp(-n p) of the trials, the in-range values pass the
    /// empirical Bernstein bound, and the reviewer's simulation selects it in
    /// 75% of the trials at L = 20 000. With the worst path loss L declared
    /// (excess L - F), the bound subtracts the Clopper-Pearson upper bound of
    /// the out-of-range probability times L - F and the rate is below delta.
    #[test]
    fn a_rare_one_step_loss_beyond_the_floor_does_not_win() {
        let (floor, gap) = (150.0, 250.0);
        let big = 20_000.0;
        let p = 1.05 / big;
        let n = 12_000;
        let mut rng = Random::new(41);
        let (mut wrong, trials) = (0usize, 100usize);
        for _ in 0..trials {
            let mut flagged = false;
            let mut challenger = Vec::with_capacity(n);
            let mut baseline = Vec::with_capacity(n);
            for _ in 0..n {
                let y = if rng.uniform() < p {
                    flagged = true;
                    -big
                } else {
                    1.0 + 0.6 * (rng.uniform() - 0.5)
                };
                challenger.push(y);
                baseline.push(0.1 * (rng.uniform() - 0.5));
            }
            let mut c = sampled(&challenger);
            for path in &mut c.paths {
                path.outside_bounds = path.objective_usdc < -floor;
            }
            assert_eq!(c.paths.iter().any(|x| x.outside_bounds), flagged);
            let roots = vec![root("keep", 0.0, sampled(&baseline)), root("post", 1.0, c)];
            if select_root(&roots, 0, gap, big - floor, 1.0).unwrap().0 == 1 {
                wrong += 1;
            }
        }
        let rate = wrong as f64 / trials as f64;
        assert!(rate <= SELECTION_FAMILY_ERROR, "selected in {rate}");
    }

    /// Two challengers whose in-sample order is the reverse of their holdout
    /// order: `a` looks best in sample, `b` is clearly best on holdout. The
    /// choice must follow the paired holdout improvement, and the reported
    /// bound must be the empirical Bernstein bound of the paired differences.
    #[test]
    fn root_choice_follows_paired_holdout_not_in_sample_order() {
        let pattern = [0.0, 0.1, -0.1, 0.05, -0.05, 0.0, 0.1, -0.1];
        let s = 64;
        let base = sampled(&(0..s).map(|i| pattern[i % 8]).collect::<Vec<_>>());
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
        let (i, improvement) = select_root(&roots, 0, 1.0, 0.0, 1.0).unwrap();
        assert_eq!(roots[i].action, "b");
        let d = improvement.unwrap();
        assert!((d.difference_usdc - 0.5).abs() < 1e-12);
        // Paired differences are 0.5 +- 0.01 (32 each): V = 64 * 1e-4 / 63,
        // delta = 0.025 / 2 challengers, one hypothesis, width 2R = 2.
        let v = 64.0 * 0.01_f64.powi(2) / 63.0;
        let log = (2.0 / 0.0125_f64).ln();
        let lower = 0.5 - (2.0 * v * log / 64.0).sqrt() - 7.0 * 2.0 * log / (3.0 * 63.0);
        assert!(
            (d.lower_bound_usdc - lower).abs() < 1e-12,
            "{}",
            d.lower_bound_usdc
        );
        assert!(d.lower_bound_usdc > 0.0);
        assert!((d.standard_error_usdc - (v / 64.0).sqrt()).abs() < 1e-12);
        // The same gain on 8 paths cannot be certified on a range of 1.
        let few = vec![
            root("keep", 0.0, sampled(&pattern)),
            root("b", 1.0, sampled(&pattern.map(|x| x + 0.5))),
        ];
        assert_eq!(select_root(&few, 0, 1.0, 0.0, 1.0).unwrap().0, 0);
        // A difference below -R contradicts the declared range: not comparable.
        let mut outside = shift(0.5);
        outside.paths[0].objective_usdc = -2.0;
        let roots = vec![root("keep", 0.0, base.clone()), root("c", 0.0, outside)];
        assert_eq!(select_root(&roots, 0, 1.0, 0.0, 1.0).unwrap().0, 0);
        // An unsupported challenger never wins, however large its mean.
        let mut broken = shift(10.0);
        broken.unsupported_paths = 1;
        broken.objective_usdc = None;
        let roots = vec![root("keep", 0.0, base), root("c", 0.0, broken)];
        assert_eq!(select_root(&roots, 0, 1.0, 0.0, 1.0).unwrap().0, 0);
    }

    /// Power check: a challenger with a real gain on a declared range is
    /// selected once enough holdout paths exist.
    #[test]
    fn bounded_real_gain_is_selected_with_enough_paths() {
        let mut rng = Random::new(31);
        let s = 256;
        let gains: Vec<f64> = (0..s).map(|_| 0.5 + rng.uniform()).collect();
        let roots = vec![
            root("keep", 0.0, sampled(&vec![0.0; s])),
            root("post", 0.0, sampled(&gains)),
        ];
        let (i, d) = select_root(&roots, 0, 2.0, 0.0, 1.0).unwrap();
        assert_eq!(i, 1);
        let d = d.unwrap();
        assert!(d.lower_bound_usdc > 0.0 && d.lower_bound_usdc < d.difference_usdc);
    }

    /// Review supplement: a path flagged below the declared loss floor
    /// (`control::PathBounds`) makes the pair not comparable, on either
    /// side, even when every drawn difference lies inside the range: the
    /// flag says the law is not confined to the range the bound assumes.
    #[test]
    fn a_path_below_the_loss_floor_is_not_comparable() {
        let gains: Vec<f64> = (0..200).map(|i| 0.5 + 0.01 * (i % 3) as f64).collect();
        let zeros = vec![0.0; 200];
        let clean =
            paired_improvement(&sampled(&gains), &sampled(&zeros), 1.0, 0.0, 0.025).unwrap();
        assert!(clean.unwrap().2 > 0.0);
        let mut challenger = sampled(&gains);
        challenger.paths[7].outside_bounds = true;
        assert!(
            paired_improvement(&challenger, &sampled(&zeros), 1.0, 0.0, 0.025)
                .unwrap()
                .is_none()
        );
        let mut baseline = sampled(&zeros);
        baseline.paths[7].outside_bounds = true;
        assert!(
            paired_improvement(&sampled(&gains), &baseline, 1.0, 0.0, 0.025)
                .unwrap()
                .is_none()
        );
        let roots = [
            root("keep", 0.0, sampled(&zeros)),
            root("post", 0.5, challenger),
        ];
        assert_eq!(select_root(&roots, 0, 1.0, 0.0, 1.0).unwrap().0, 0);
    }

    /// Identical values have zero sample variance; the bound certifies
    /// nothing from them (mean - 0 penalty would otherwise pass).
    #[test]
    fn zero_sample_variance_certifies_nothing() {
        assert_eq!(bernstein_lower_bound(&[0.5; 400], 1.0, 0.01), None);
        let spread: Vec<f64> = (0..400).map(|i| 0.5 + 0.01 * (i % 2) as f64).collect();
        assert!(bernstein_lower_bound(&spread, 1.0, 0.01).unwrap() > 0.4);
        // A value outside the declared range is not admitted either.
        assert_eq!(bernstein_lower_bound(&[0.5, 2.0, 0.4], 1.0, 0.01), None);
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
        let (best, _) = select_root(&roots, 0, 1.0, 0.0, 1.0).unwrap();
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
