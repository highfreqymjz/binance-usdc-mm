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
/// (unbiased for the frozen policy); the best holdout value wins. A frozen
/// policy whose holdout paths leave its support is not comparable and is
/// skipped (no partial mean).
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
            || request.risk_loss_usdc != first.risk_loss_usdc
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
    let mut best: Option<Proposal> = None;
    let mut used_rollouts = 0usize;
    let mut used_policies = 0usize;
    for request in schedules {
        if used_policies >= maximum_policies || std::time::Instant::now() >= deadline {
            break;
        }
        let mut bounded = request.clone();
        bounded.maximum_rollouts = bounded
            .maximum_rollouts
            .min(first.maximum_rollouts.saturating_sub(used_rollouts));
        if bounded.maximum_rollouts == 0 {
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
        for root in tree.problem.nodes[0].actions.clone() {
            let remaining = maximum_policies.saturating_sub(used_policies);
            if remaining == 0 || std::time::Instant::now() >= deadline {
                break;
            }
            let mut fixed = tree.clone();
            fixed.problem.nodes[0].actions.retain(|a| a.id == root.id);
            let report = fixed.search_report(limits, remaining, deadline)?;
            used_policies += report.evaluated_policies;
            let Some(result) = report.best else {
                continue;
            };
            let policy = result.policy;
            let holdout = match connected::assess(
                model,
                belief,
                &bounded,
                budget,
                &fixed.problem,
                &policy.solution,
                &mut holdout_rollouts,
            ) {
                Ok(h) => h,
                Err(e) if e == "holdout rollout capacity exceeded" => break,
                Err(e) => return Err(e),
            };
            let Some(value) = holdout
                .objective_usdc
                .filter(|_| holdout.unsupported_paths == 0)
            else {
                continue;
            };
            if best.as_ref().is_none_or(|b| {
                b.holdout
                    .objective_usdc
                    .is_none_or(|incumbent| value > incumbent)
            }) {
                best = Some(Proposal {
                    identity: identity.clone(),
                    model_hash: model.fingerprint()?,
                    belief_hash: fingerprint(belief)?,
                    request_hash: fingerprint(request)?,
                    limits: limits.clone(),
                    tree: fixed,
                    policy,
                    request: request.clone(),
                    search_stop: result.stop,
                    finite_tree_gap: result.optimality_gap,
                    holdout,
                });
            }
        }
        used_rollouts = used_rollouts
            .checked_add(holdout_rollouts - tree.rollouts)
            .ok_or("rollout budget overflow")?;
    }
    best.ok_or_else(|| "no feasible schedule in declared control domain".into())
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
