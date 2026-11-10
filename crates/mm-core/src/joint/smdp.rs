//! Observable finite semi-Markov reference. Nodes are information states at
//! physical times, never simulator truth states. A supplied kernel still needs
//! separate statistical, causal-support, and compression certification.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Branch {
    pub probability: f64,
    pub next: usize,
    /// All information received since the current node, including timer expiry.
    pub observation: String,
    /// Latent path reward is integrated, never made an observation implicitly.
    pub reward_usdc: f64,
    /// First passage within the interval, even if the endpoint recovers.
    pub risk_hit: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Action {
    pub id: String,
    pub branches: Vec<Branch>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub time_ns: u64,
    pub actions: Vec<Action>,
    /// Resolved incremental exit value at the declared physical horizon.
    pub terminal_usdc: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Problem {
    pub horizon_ns: u64,
    pub nodes: Vec<Node>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Solution {
    pub value_usdc: Vec<f64>,
    pub action: Vec<Option<String>>,
    /// Union upper bound for path risk of the selected policy; not a feasibility proof.
    pub path_hit_probability_upper_bound: Vec<f64>,
}
impl Problem {
    pub fn validate(&self) -> Result<()> {
        if self.nodes.is_empty() || self.horizon_ns == 0 {
            return Err("empty or zero-horizon observable SMDP".into());
        }
        for node in &self.nodes {
            if node.time_ns > self.horizon_ns {
                return Err("node beyond physical horizon".into());
            }
            if node.time_ns == self.horizon_ns {
                if !node.actions.is_empty() || !node.terminal_usdc.is_some_and(f64::is_finite) {
                    return Err("horizon requires resolved terminal value and no actions".into());
                }
                continue;
            }
            if node.terminal_usdc.is_some() || node.actions.is_empty() {
                return Err("nonterminal requires executable actions, not early exit value".into());
            }
            let mut ids = BTreeSet::new();
            for action in &node.actions {
                if action.id.is_empty() || !ids.insert(&action.id) || action.branches.is_empty() {
                    return Err("empty or duplicate action".into());
                }
                let mut mass = 0.0;
                let mut observed = BTreeMap::new();
                for branch in &action.branches {
                    let next = self.nodes.get(branch.next).ok_or("invalid destination")?;
                    if !branch.probability.is_finite()
                        || branch.probability <= 0.0
                        || !branch.reward_usdc.is_finite()
                        || branch.observation.is_empty()
                        || next.time_ns <= node.time_ns
                    {
                        return Err("invalid branch or nonadvancing physical clock".into());
                    }
                    // Local elapsed time is observable. Hidden rewards/risk flags
                    // cannot distinguish posterior states with the same received evidence.
                    let key = (next.time_ns, &branch.observation);
                    if observed
                        .insert(key, branch.next)
                        .is_some_and(|old| old != branch.next)
                    {
                        return Err(
                            "same observable evidence leads to different information states".into(),
                        );
                    }
                    mass += branch.probability;
                }
                if !mass.is_finite() || (mass - 1.0).abs() > 1e-12 {
                    return Err(
                        "branch probabilities must sum to one without renormalization".into(),
                    );
                }
            }
        }
        Ok(())
    }
    pub fn solve(&self) -> Result<Solution> {
        self.recurse(None, false)
    }
    /// Evaluate one observable continuation policy without reoptimizing it for
    /// a particular latent model. Terminal entries must be None.
    pub fn evaluate_policy(&self, policy: &[Option<String>]) -> Result<Solution> {
        self.recurse(Some(policy), false)
    }
    /// Bellman upper bound with some information-state actions fixed. None at
    /// a nonterminal is free, never a hidden-state decision or a missing branch.
    pub fn solve_partial(&self, policy: &[Option<String>]) -> Result<Solution> {
        self.recurse(Some(policy), true)
    }
    fn recurse(&self, policy: Option<&[Option<String>]>, partial: bool) -> Result<Solution> {
        self.validate()?;
        if let Some(policy) = policy {
            if policy.len() != self.nodes.len() {
                return Err("policy dimension mismatch".into());
            }
            for (node, choice) in self.nodes.iter().zip(policy) {
                if node.terminal_usdc.is_some() {
                    if choice.is_some() {
                        return Err("terminal policy must not act".into());
                    }
                } else if !(partial && choice.is_none())
                    && !node.actions.iter().any(|a| Some(&a.id) == choice.as_ref())
                {
                    return Err("policy action outside common feasible domain".into());
                }
            }
        }
        let n = self.nodes.len();
        let mut result = Solution {
            value_usdc: vec![0.0; n],
            action: vec![None; n],
            path_hit_probability_upper_bound: vec![0.0; n],
        };
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.nodes[i].time_ns));
        for i in order {
            let node = &self.nodes[i];
            if let Some(exit) = node.terminal_usdc {
                result.value_usdc[i] = exit;
                continue;
            }
            let mut best = f64::NEG_INFINITY;
            for action in &node.actions {
                if policy.is_some_and(|p| {
                    (!partial || p[i].is_some()) && p[i].as_ref() != Some(&action.id)
                }) {
                    continue;
                }
                let mut value = 0.0;
                let mut hit = 0.0;
                for branch in &action.branches {
                    value +=
                        branch.probability * (branch.reward_usdc + result.value_usdc[branch.next]);
                    hit += branch.probability
                        * (f64::from(branch.risk_hit)
                            + result.path_hit_probability_upper_bound[branch.next]);
                }
                if !value.is_finite() || !hit.is_finite() {
                    return Err("observable SMDP arithmetic overflow".into());
                }
                if value > best {
                    best = value;
                    result.value_usdc[i] = value;
                    result.action[i] = Some(action.id.clone());
                    result.path_hit_probability_upper_bound[i] = hit.min(1.0);
                }
            }
        }
        Ok(result)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConstrainedSolution {
    /// Draw once at session start; follow that complete observable policy.
    pub policies: Vec<Vec<Option<String>>>,
    pub probabilities: Vec<f64>,
    pub value_usdc: f64,
    pub path_hit_upper_bound: f64,
    pub evaluated_policies: usize,
}
impl Problem {
    /// Exhaustive finite reference with one session path-risk upper-bound
    /// constraint. The mixture is selected before observing latent state.
    /// Optimal only within mixtures of this graph's deterministic policies and
    /// its conservative risk bound, not the unrestricted continuous problem.
    pub fn solve_constrained(
        &self,
        root: usize,
        risk_limit: f64,
        maximum_policies: usize,
    ) -> Result<ConstrainedSolution> {
        self.validate()?;
        if root >= self.nodes.len()
            || !risk_limit.is_finite()
            || !(0.0..=1.0).contains(&risk_limit)
            || maximum_policies == 0
        {
            return Err("invalid finite risk mandate or policy budget".into());
        }
        let mut count = 1usize;
        for node in &self.nodes {
            count = count
                .checked_mul(node.actions.len().max(1))
                .ok_or("policy count overflow")?;
            if count > maximum_policies {
                return Err("policy enumeration capacity exceeded; optimality unknown".into());
            }
        }
        let mut policies = Vec::with_capacity(count);
        let mut scores = Vec::with_capacity(count);
        for index in 0..count {
            let mut digits = index;
            let policy: Vec<_> = self
                .nodes
                .iter()
                .map(|node| {
                    if node.actions.is_empty() {
                        None
                    } else {
                        let action = digits % node.actions.len();
                        digits /= node.actions.len();
                        Some(node.actions[action].id.clone())
                    }
                })
                .collect();
            let s = self.evaluate_policy(&policy)?;
            scores.push((s.value_usdc[root], s.path_hit_probability_upper_bound[root]));
            policies.push(policy);
        }
        let mut best: Option<(f64, f64, usize, usize, f64)> = None;
        for (i, &(value, risk)) in scores.iter().enumerate() {
            if risk <= risk_limit && best.is_none_or(|b| value > b.0) {
                best = Some((value, risk, i, i, 1.0));
            }
        }
        // With one linear expectation constraint, an optimum over finite policy
        // mixtures has support on at most two policies (a segment or a vertex).
        for (i, &(vi, ri)) in scores.iter().enumerate() {
            if ri > risk_limit {
                continue;
            }
            for (j, &(vj, rj)) in scores.iter().enumerate() {
                if rj <= risk_limit {
                    continue;
                }
                let wi = (rj - risk_limit) / (rj - ri);
                let value = wi * vi + (1.0 - wi) * vj;
                let risk = wi * ri + (1.0 - wi) * rj;
                if !value.is_finite() || !risk.is_finite() {
                    return Err("policy mixture overflow".into());
                }
                // Fail conservatively if floating arithmetic crosses the mandate.
                if risk <= risk_limit && best.is_none_or(|b| value > b.0) {
                    best = Some((value, risk, i, j, wi));
                }
            }
        }
        let (value, risk, i, j, wi) = best.ok_or("no certified feasible finite policy")?;
        let (chosen, weights) = if i == j {
            (vec![policies[i].clone()], vec![1.0])
        } else {
            (
                vec![policies[i].clone(), policies[j].clone()],
                vec![wi, 1.0 - wi],
            )
        };
        Ok(ConstrainedSolution {
            policies: chosen,
            probabilities: weights,
            value_usdc: value,
            path_hit_upper_bound: risk,
            evaluated_policies: count,
        })
    }
}
