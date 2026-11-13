//! One constrained controller over the shared market/execution scenario tree.
//! All optimality statements are restricted to the declared finite domain.
use super::{
    Budget,
    connected::{self, CompiledTree, Request},
    inference::{Belief, HiddenModel},
    smdp::Solution,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub fn fingerprint(value: &impl Serialize) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).map_err(|e| e.to_string())?)
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskLimits {
    pub path_hit_probability: f64,
    pub tail_alpha: f64,
    pub maximum_loss_es: f64,
    pub minimum_margin: f64,
    pub maximum_requests: usize,
}
impl RiskLimits {
    pub fn validate(&self) -> Result<()> {
        if !self.path_hit_probability.is_finite()
            || !(0.0..=1.0).contains(&self.path_hit_probability)
            || !self.tail_alpha.is_finite()
            || !(0.0..1.0).contains(&self.tail_alpha)
            || !self.maximum_loss_es.is_finite()
            || self.maximum_loss_es < 0.0
            || !self.minimum_margin.is_finite()
            || self.minimum_margin < 0.0
            || self.maximum_requests == 0
        {
            return Err("invalid controller path-risk mandate".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskScore {
    pub hit_probability: f64,
    pub maximum_loss_es: f64,
    pub minimum_margin: f64,
    pub maximum_requests: usize,
}
impl RiskScore {
    pub(super) fn permits(&self, limit: &RiskLimits) -> bool {
        self.hit_probability <= limit.path_hit_probability
            && self.maximum_loss_es <= limit.maximum_loss_es
            && self.minimum_margin >= limit.minimum_margin
            && self.maximum_requests <= limit.maximum_requests
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConstrainedPolicy {
    pub solution: Solution,
    pub risk: RiskScore,
    pub evaluated_policies: usize,
    pub feasible_policies: usize,
}

impl CompiledTree {
    /// Exact enumeration of deterministic policies on this empirical tree.
    /// No per-node reset of a session risk budget and no hidden-state action choice.
    #[cfg(test)]
    pub(crate) fn constrain(
        &self,
        limits: &RiskLimits,
        maximum_policies: usize,
    ) -> Result<ConstrainedPolicy> {
        limits.validate()?;
        self.problem.validate()?;
        if maximum_policies == 0 || !self.rejected.is_empty() {
            return Err("incomplete action support or missing policy capacity".into());
        }
        let mut count = 1usize;
        for node in &self.problem.nodes {
            count = count
                .checked_mul(node.actions.len().max(1))
                .ok_or("policy count overflow")?;
            if count > maximum_policies {
                return Err("policy capacity exceeded; no partial optimum".into());
            }
        }
        let mut best: Option<ConstrainedPolicy> = None;
        let mut feasible = 0;
        for index in 0..count {
            let mut digits = index;
            let policy: Vec<_> = self
                .problem
                .nodes
                .iter()
                .map(|node| {
                    if node.actions.is_empty() {
                        None
                    } else {
                        let choice = digits % node.actions.len();
                        digits /= node.actions.len();
                        Some(node.actions[choice].id.clone())
                    }
                })
                .collect();
            let solution = self.problem.evaluate_policy(&policy)?;
            let risk = self.policy_risk(&policy, limits.tail_alpha)?;
            if !risk.permits(limits) {
                continue;
            }
            feasible += 1;
            if best
                .as_ref()
                .is_none_or(|b| solution.value_usdc[0] > b.solution.value_usdc[0])
            {
                best = Some(ConstrainedPolicy {
                    solution,
                    risk,
                    evaluated_policies: count,
                    feasible_policies: 0,
                });
            }
        }
        let mut best = best.ok_or("no feasible policy within declared session risk mandate")?;
        best.feasible_policies = feasible;
        Ok(best)
    }
    pub(super) fn policy_risk(&self, policy: &[Option<String>], alpha: f64) -> Result<RiskScore> {
        let mut mass = vec![0.0; self.problem.nodes.len()];
        mass[0] = 1.0;
        let mut order: Vec<_> = (0..mass.len()).collect();
        order.sort_by_key(|&i| self.problem.nodes[i].time_ns);
        let mut losses = Vec::new();
        let mut hit = 0.0;
        let mut minimum_margin = f64::INFINITY;
        let mut maximum_requests = 0;
        let mut lookup = BTreeMap::new();
        for record in &self.risks {
            if lookup
                .insert((record.node, record.action.as_str(), record.branch), record)
                .is_some()
            {
                return Err("duplicate full-path risk evidence".into());
            }
        }
        for node in order {
            if mass[node] == 0.0 || self.problem.nodes[node].terminal_usdc.is_some() {
                continue;
            }
            let selected = policy[node]
                .as_ref()
                .ok_or("missing observable policy action")?;
            let action = self.problem.nodes[node]
                .actions
                .iter()
                .find(|a| &a.id == selected)
                .ok_or("policy action missing")?;
            for (i, branch) in action.branches.iter().enumerate() {
                let probability = mass[node] * branch.probability;
                if probability == 0.0 {
                    return Err("positive policy mass underflow".into());
                }
                if self.problem.nodes[branch.next].terminal_usdc.is_some() {
                    let leaf = lookup
                        .get(&(node, action.id.as_str(), i))
                        .ok_or("missing full-path risk evidence")?;
                    if !leaf.maximum_loss.is_finite()
                        || leaf.maximum_loss < 0.0
                        || !leaf.minimum_margin.is_finite()
                    {
                        return Err("invalid full-path risk evidence".into());
                    }
                    losses.push((leaf.maximum_loss, probability));
                    hit += probability * f64::from(branch.risk_hit);
                    minimum_margin = minimum_margin.min(leaf.minimum_margin);
                    maximum_requests = maximum_requests.max(leaf.requests);
                } else {
                    mass[branch.next] += probability;
                }
            }
        }
        let total: f64 = losses.iter().map(|x| x.1).sum();
        if !total.is_finite() || (total - 1.0).abs() > 1e-10 || !hit.is_finite() {
            return Err("incomplete policy path distribution".into());
        }
        Ok(RiskScore {
            hit_probability: hit,
            maximum_loss_es: crate::risk::expected_shortfall(&losses, alpha)?,
            minimum_margin,
            maximum_requests,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub venue: String,
    pub account: String,
    pub instrument: String,
    pub settlement_currency: String,
    pub rules_version: u64,
    pub model_version: u64,
    pub mandate_version: u64,
}
impl Identity {
    /// Strategy parameter versions do not change exchange/account/rule facts.
    pub fn same_market_rules(&self, other: &Self) -> bool {
        self.venue == other.venue
            && self.account == other.account
            && self.instrument == other.instrument
            && self.settlement_currency == other.settlement_currency
            && self.rules_version == other.rules_version
            && self.mandate_version == other.mandate_version
    }
    pub fn validate(&self) -> Result<()> {
        if [
            &self.venue,
            &self.account,
            &self.instrument,
            &self.settlement_currency,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
        {
            return Err("incomplete core market identity".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub identity: Identity,
    pub model_hash: String,
    pub belief_hash: String,
    pub request_hash: String,
    pub limits: RiskLimits,
    pub tree: CompiledTree,
    pub policy: ConstrainedPolicy,
    pub request: Request,
    pub search_stop: super::anytime::StopReason,
    /// Only within this schedule's supplied finite tree; not a model error bound.
    pub finite_tree_gap: Option<f64>,
    /// Value of the frozen policy on the request's independent holdout seeds.
    /// Schedules and root actions are compared on this, never on the
    /// optimistic in-sample tree value `policy.solution.value_usdc[0]`.
    pub holdout: connected::Holdout,
    /// Holdout of the incumbent: the status-quo root of the first schedule.
    #[serde(default)]
    pub baseline_holdout: connected::Holdout,
    /// Paired holdout improvement over the incumbent with its lower
    /// confidence bound; None when the incumbent is retained.
    #[serde(default)]
    pub improvement: Option<connected::Improvement>,
    /// Number of leading schedules whose every root action was compared.
    #[serde(default)]
    pub compared_schedules: usize,
}
/// Candidate schedules share one economic horizon. Review/TTL timing is selected
/// by the same value objective as price/quantity/cancel actions.
///
/// Selection bias: on the empirical tree the continuation at an information
/// node with m scenarios is max_a of m-sample means, so the tree value is
/// `E[max_a Q_hat] >= max_a E[Q]` (about sd(D)/sqrt(2 pi m) per node for two
/// equal actions with paired difference D, i.e. sd(D) sqrt(G/(2 pi S)) for S
/// scenarios in G equal groups) and grows with the number of review nodes.
/// Comparing those values across schedules and root actions systematically
/// favours denser review schedules and continuation-rich roots. Therefore,
/// per schedule and per root action, the continuation is searched in-sample
/// with the root fixed, frozen, and valued on the disjoint `holdout_seeds`
/// (unbiased for the frozen policy). The maximum of those holdout means is
/// still optimistic, so the incumbent (the status-quo root of the first
/// schedule) is replaced only when a distribution-free lower confidence
/// bound on the paired holdout improvement is positive
/// (`connected::select_root`, range `risk_loss_usdc`), on holdout seeds
/// common to every schedule.
///
/// Completeness: a schedule counts only when every root action has been
/// searched and valued; each root reserves at least one policy evaluation
/// for every later root. If the budget, deadline or rollout capacity ends
/// inside the first schedule no proposal is made; inside a later schedule
/// the search stops and that schedule is discarded as a whole. A root whose
/// search exhausted its domain without a feasible policy is evaluated (and
/// infeasible); a search stopped by budget or deadline without an incumbent
/// is not.
pub fn solve(
    identity: &Identity,
    model: &HiddenModel,
    belief: &Belief,
    schedules: &[Request],
    limits: &RiskLimits,
    maximum_policies: usize,
    budget: &Budget,
) -> Result<Proposal> {
    identity.validate()?;
    limits.validate()?;
    let first = schedules.first().ok_or("missing scheduling domain")?;
    let mut common = first.simulation.clone();
    common.horizon = common.continuation_end;
    let economics = fingerprint(&common)?;
    if maximum_policies == 0 {
        return Err("missing controller evaluation budget".into());
    }
    let baseline = connected::status_quo_root(first)?.to_owned();
    let mut expires_at = first.expires_at;
    // Validate the complete declared comparison domain before a deadline or
    // budget can stop searching it. Unsearched entries cannot change economics.
    for request in schedules {
        request.validate(model, belief, budget)?;
        let mut simulation = request.simulation.clone();
        simulation.horizon = simulation.continuation_end;
        if fingerprint(&simulation)? != economics
            || fingerprint(&request.execution)? != fingerprint(&first.execution)?
            || request.seeds != first.seeds
            || request.holdout_seeds != first.holdout_seeds
            || request.risk_loss_usdc != first.risk_loss_usdc
            || request.path_hit_probability != first.path_hit_probability
            || fingerprint(&request.observation_grid)? != fingerprint(&first.observation_grid)?
        {
            return Err(
                "schedule comparison changes objective, posterior or observation contract".into(),
            );
        }
        expires_at = expires_at.min(request.expires_at);
    }
    let duration = std::time::Duration::try_from_secs_f64(expires_at - belief.available_at)
        .map_err(|_| "invalid controller expiry interval")?;
    let deadline = std::time::Instant::now()
        .checked_add(duration)
        .ok_or("controller deadline overflow")?;
    struct Entry {
        schedule: usize,
        tree: CompiledTree,
        result: super::anytime::SearchResult,
        root: connected::RootValue,
    }
    let incomplete = |schedule: usize| -> Result<()> {
        if schedule == 0 {
            return Err("controller budget, deadline or rollout capacity ended before every root action of the first schedule was compared; no proposal".into());
        }
        Ok(())
    };
    let mut entries: Vec<Entry> = Vec::new();
    let mut compared_schedules = 0usize;
    let mut used_rollouts = 0usize;
    let mut used_policies = 0usize;
    for (index, request) in schedules.iter().enumerate() {
        if used_policies >= maximum_policies || std::time::Instant::now() >= deadline {
            incomplete(index)?;
            break;
        }
        let mut bounded = request.clone();
        bounded.maximum_rollouts = bounded
            .maximum_rollouts
            .min(first.maximum_rollouts.saturating_sub(used_rollouts));
        if bounded.maximum_rollouts == 0 {
            incomplete(index)?;
            break;
        }
        let tree = match connected::compile_interruptible(model, belief, &bounded, budget, || {
            std::time::Instant::now() >= deadline
        }) {
            Ok(tree) => tree,
            Err(e)
                if [
                    "connected compilation cancelled",
                    "connected rollout capacity exceeded",
                    "connected node capacity exceeded",
                ]
                .contains(&e.as_str()) =>
            {
                incomplete(index)?;
                break;
            }
            Err(e) => return Err(e),
        };
        used_rollouts = used_rollouts
            .checked_add(tree.rollouts)
            .ok_or("rollout budget overflow")?;
        if used_rollouts > first.maximum_rollouts {
            return Err("total schedule rollout capacity exceeded".into());
        }
        let mut holdout_rollouts = tree.rollouts;
        let compared = compare_roots(
            &tree,
            limits,
            maximum_policies,
            &mut used_policies,
            deadline,
            |fixed, solution| match connected::assess(
                model,
                belief,
                &bounded,
                budget,
                &fixed.problem,
                solution,
                &mut holdout_rollouts,
            ) {
                Ok(h) => Ok(Some(h)),
                Err(e) if e == "holdout rollout capacity exceeded" => Ok(None),
                Err(e) => Err(e),
            },
        )?;
        used_rollouts = used_rollouts
            .checked_add(holdout_rollouts - tree.rollouts)
            .ok_or("rollout budget overflow")?;
        let Some(found) = compared else {
            incomplete(index)?;
            break;
        };
        entries.extend(found.into_iter().map(|r| Entry {
            schedule: index,
            tree: r.tree,
            result: r.result,
            root: r.root,
        }));
        compared_schedules += 1;
    }
    let base = entries
        .iter()
        .position(|e| e.schedule == 0 && e.root.action == baseline)
        .ok_or("status-quo root has no feasible policy within the declared session risk mandate")?;
    let baseline_holdout = entries[base].root.holdout.clone();
    if baseline_holdout.unsupported_paths != 0 || baseline_holdout.objective_usdc.is_none() {
        return Err(
            "status-quo holdout leaves its frozen policy's support; no paired comparison".into(),
        );
    }
    let values: Vec<connected::RootValue> = entries.iter().map(|e| e.root.clone()).collect();
    // The in-sample search_report(limits) check is as optimistic as the
    // in-sample value; the holdout hit bound must also meet the mandate.
    // Range enforced by the rollouts (hard stop, loss floor, gain cap; all
    // schedules share the simulation economics, checked above).
    let bounds = first
        .simulation
        .path_bounds
        .as_ref()
        .ok_or("controller schedule without enforced path bounds")?;
    // Undrawn paths can end below the floor (`PathBounds::worst_path_loss`);
    // the largest excess over the compared schedules.
    let mut excess = 0.0_f64;
    for schedule in schedules {
        excess = excess.max(bounds.tail_excess(
            &schedule.simulation,
            belief.hypotheses.iter().map(|h| &h.market),
        )?);
    }
    let (chosen, improvement) = connected::select_root(
        &values,
        base,
        bounds.difference_range(),
        excess,
        limits.path_hit_probability.min(first.path_hit_probability),
    )?;
    let entry = entries.swap_remove(chosen);
    let request = &schedules[entry.schedule];
    Ok(Proposal {
        identity: identity.clone(),
        model_hash: model.fingerprint()?,
        belief_hash: fingerprint(belief)?,
        request_hash: fingerprint(request)?,
        limits: limits.clone(),
        tree: entry.tree,
        policy: entry.result.policy,
        request: request.clone(),
        search_stop: entry.result.stop,
        finite_tree_gap: entry.result.optimality_gap,
        holdout: entry.root.holdout,
        baseline_holdout,
        improvement,
        compared_schedules,
    })
}

/// One root action of a schedule: its fixed-root tree, constrained search
/// result and holdout value.
struct RootSearch {
    tree: CompiledTree,
    result: super::anytime::SearchResult,
    root: connected::RootValue,
}
/// Search and value every root action of one compiled schedule. Each root
/// reserves one policy evaluation for every later root of the schedule, so
/// an earlier root cannot starve a later one. A root whose search exhausted
/// its domain without a feasible policy counts as compared (infeasible); a
/// root whose search was stopped by the evaluation budget or the deadline
/// without an incumbent, or whose holdout ran out of rollout capacity
/// (`assess` returning None), was not compared and makes the schedule
/// incomplete (Ok(None)).
fn compare_roots(
    tree: &CompiledTree,
    limits: &RiskLimits,
    maximum_policies: usize,
    used_policies: &mut usize,
    deadline: std::time::Instant,
    mut assess: impl FnMut(&CompiledTree, &Solution) -> Result<Option<connected::Holdout>>,
) -> Result<Option<Vec<RootSearch>>> {
    let roots = tree.problem.nodes[0].actions.clone();
    let mut found = Vec::with_capacity(roots.len());
    for (k, root) in roots.iter().enumerate() {
        // Reserve one evaluation for each later root of this schedule.
        let later = roots.len() - k - 1;
        let remaining = maximum_policies
            .saturating_sub(*used_policies)
            .saturating_sub(later);
        if remaining == 0 || std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        let mut fixed = tree.clone();
        fixed.problem.nodes[0].actions.retain(|a| a.id == root.id);
        let report = fixed.search_report(limits, remaining, deadline)?;
        *used_policies += report.evaluated_policies;
        let Some(result) = report.best else {
            if matches!(report.stop, super::anytime::StopReason::DomainExhausted) {
                continue; // searched completely: no feasible policy
            }
            return Ok(None);
        };
        let Some(holdout) = assess(&fixed, &result.policy.solution)? else {
            return Ok(None);
        };
        found.push(RootSearch {
            root: connected::RootValue {
                action: root.id.clone(),
                in_sample_usdc: result.policy.solution.value_usdc[0],
                holdout,
                solution: result.policy.solution.clone(),
            },
            tree: fixed,
            result,
        });
    }
    Ok(Some(found))
}

/// Exact finite integer-domain compilation. This only constructs legal plans;
/// the shared Bellman controller remains the source of economic decisions.
pub fn compile_candidates(
    domain: &super::mpc::Domain,
    maximum_points: usize,
) -> Result<Vec<super::connected::Candidate>> {
    let axes = domain.axes()?;
    if maximum_points == 0 {
        return Err("missing candidate compilation capacity".into());
    }
    let mut count = 1usize;
    for axis in &axes {
        let width = usize::try_from(i128::from(axis.upper) - i128::from(axis.lower) + 1)
            .map_err(|_| "integer action cardinality overflow")?;
        count = count
            .checked_mul(width)
            .ok_or("integer action cardinality overflow")?;
        if count > maximum_points {
            return Err("candidate compilation capacity exceeded".into());
        }
    }
    let mut candidates = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for index in 0..count {
        let mut digits = index;
        let point = axes
            .iter()
            .map(|axis| {
                let width = usize::try_from(i128::from(axis.upper) - i128::from(axis.lower) + 1)
                    .map_err(|_| "integer action cardinality overflow")?;
                let value = i128::from(axis.lower) + (digits % width) as i128;
                digits /= width;
                i64::try_from(value).map_err(|_| "integer candidate overflow".into())
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(plan) = domain.compile(&point)? {
            let id = fingerprint(&plan)?;
            if seen.insert(id.clone()) {
                candidates.push(super::connected::Candidate { id, plan });
            }
        }
    }
    Ok(candidates)
}

#[cfg(test)]
mod root_budget_tests {
    use super::*;
    use crate::joint::{
        anytime::StopReason,
        connected::{Holdout, LeafRisk},
        smdp::{Action, Branch, Node, Problem},
    };
    use std::time::{Duration, Instant};

    fn branch(next: usize, observation: &str, reward: f64, risk_hit: bool) -> Branch {
        Branch {
            probability: 1.0,
            next,
            observation: observation.into(),
            reward_usdc: reward,
            risk_hit,
        }
    }
    /// Root 0 offers `post` (listed first) and the status quo `keep`. After
    /// `post`, m equally likely review nodes each choose `hold` (reward 1,
    /// risk hit) or `cancel` (reward 0.1, no hit when `cancel_safe`). The
    /// unconstrained relaxation holds everywhere (hit probability 1), so
    /// under a hit limit below 1 the post root needs a branch-and-bound
    /// search; keep is feasible at its relaxation (one evaluation).
    fn tree(m: usize, cancel_safe: bool) -> CompiledTree {
        let terminal = 1;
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
        let mut risks = vec![LeafRisk {
            node: 0,
            action: "keep".into(),
            branch: 0,
            maximum_loss: 0.0,
            minimum_margin: 1.0,
            requests: 0,
        }];
        let mut post = Vec::new();
        for i in 0..m {
            let node = nodes.len();
            nodes.push(Node {
                time_ns: 1,
                actions: vec![
                    Action {
                        id: "hold".into(),
                        branches: vec![branch(terminal, "end", 1.0, true)],
                    },
                    Action {
                        id: "cancel".into(),
                        branches: vec![branch(terminal, "end", 0.1, !cancel_safe)],
                    },
                ],
                terminal_usdc: None,
            });
            for action in ["hold", "cancel"] {
                risks.push(LeafRisk {
                    node,
                    action: action.into(),
                    branch: 0,
                    maximum_loss: 0.0,
                    minimum_margin: 1.0,
                    requests: 1,
                });
            }
            let mut b = branch(node, &format!("key{i}"), 0.0, false);
            b.probability = 1.0 / m as f64;
            post.push(b);
        }
        nodes[0].actions = vec![
            Action {
                id: "post".into(),
                branches: post,
            },
            Action {
                id: "keep".into(),
                branches: vec![branch(terminal, "end", 0.0, false)],
            },
        ];
        CompiledTree {
            problem: Problem {
                horizon_ns: 2,
                nodes,
            },
            risks,
            rejected: vec![],
            rollouts: 0,
        }
    }
    fn limits(hit: f64) -> RiskLimits {
        RiskLimits {
            path_hit_probability: hit,
            tail_alpha: 0.95,
            maximum_loss_es: 1.0,
            minimum_margin: 0.0,
            maximum_requests: 10,
        }
    }
    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(600)
    }
    fn fixed(t: &CompiledTree, id: &str) -> CompiledTree {
        let mut f = t.clone();
        f.problem.nodes[0].actions.retain(|a| a.id == id);
        f
    }
    fn compare(t: &CompiledTree, l: &RiskLimits, budget: usize) -> Option<Vec<String>> {
        let mut used = 0;
        compare_roots(t, l, budget, &mut used, deadline(), |_, _| {
            Ok(Some(Holdout::default()))
        })
        .unwrap()
        .map(|v| v.into_iter().map(|r| r.root.action).collect())
    }

    /// Reservation: with a budget M where the post search finds a feasible
    /// incumbent within M - 1 evaluations but would need more than M to
    /// exhaust its domain, post keeps an incumbent from M - 1 evaluations
    /// and keep still gets its one evaluation. Without the reservation post
    /// would take all M and keep would be left with none (no comparison).
    #[test]
    fn each_root_reserves_one_evaluation_for_every_later_root() {
        let t = tree(4, true);
        let l = limits(0.5);
        let post = fixed(&t, "post");
        let full = post.search_report(&l, 10_000, deadline()).unwrap();
        assert_eq!(full.stop, StopReason::DomainExhausted);
        let first_feasible = (1..full.evaluated_policies)
            .find(|b| {
                post.search_report(&l, *b, deadline())
                    .unwrap()
                    .best
                    .is_some()
            })
            .unwrap();
        let m = first_feasible + 1;
        // Preconditions of the fixture: post alone would use all M.
        assert!(
            m < full.evaluated_policies,
            "{m} vs {}",
            full.evaluated_policies
        );
        let greedy = post.search_report(&l, m, deadline()).unwrap();
        assert_eq!(greedy.evaluated_policies, m);
        assert_eq!(
            compare(&t, &l, m),
            Some(vec!["post".to_string(), "keep".to_string()])
        );
    }

    /// A root whose search was stopped by the evaluation budget before any
    /// feasible policy was found was not compared: the schedule is
    /// incomplete, even though the later status-quo root could be valued. A
    /// root whose search exhausted its domain without a feasible policy was
    /// compared (infeasible) and the others proceed.
    #[test]
    fn budget_stopped_root_without_incumbent_is_not_compared() {
        let t = tree(4, true);
        let l = limits(0.0);
        let post = fixed(&t, "post");
        let short = post.search_report(&l, 1, deadline()).unwrap();
        assert!(short.best.is_none());
        assert_eq!(short.stop, StopReason::EvaluationBudget);
        assert_eq!(compare(&t, &l, 2), None);
        // Cancel also hits the limit: post's domain has no feasible policy.
        let t = tree(2, false);
        let exhausted = fixed(&t, "post")
            .search_report(&l, 10_000, deadline())
            .unwrap();
        assert!(exhausted.best.is_none());
        assert_eq!(exhausted.stop, StopReason::DomainExhausted);
        assert_eq!(compare(&t, &l, 10_000), Some(vec!["keep".to_string()]));
    }
}
