//! Bounded improvement of observable policies on the existing joint tree.
//! No new market model, reward or per-node risk-budget reset is introduced.
use super::{
    connected::CompiledTree,
    controller::{ConstrainedPolicy, RiskLimits},
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    Deadline,
    EvaluationBudget,
    #[cfg(test)]
    NeighborhoodExhausted,
    DomainExhausted,
    RelaxationFeasible,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub policy: ConstrainedPolicy,
    pub stop: StopReason,
    /// Gap to the best *deterministic* observable policy over the actions
    /// admitted at each node of this tree (audit anytime.rs:195). `Some(0)`
    /// only when the search is complete over that class (relaxation
    /// feasible, or branch-and-bound exhausted) and no action was rejected.
    /// It is not a gap over randomized policies: values and the path hit
    /// probability are linear in the path law, so when the hit probability
    /// constraint binds a mixture of two deterministic policies
    /// (w·V_i + (1−w)·V_j with w = (h_j − ε)/(h_j − h_i), the form of
    /// `smdp::solve_constrained`) can be feasible and strictly better; how
    /// much better at most is `randomized_upper_bound − value`.
    /// `None` for a local search, or when an action was rejected (its value
    /// outside the searched domain is unknown).
    pub optimality_gap: Option<f64>,
    /// Lagrangian dual bound on the root value of every policy over the
    /// admitted actions, randomized ones included, that meets the path hit
    /// probability limit ε (the other limits relaxed, so it also bounds the
    /// fully feasible set):
    ///   U = min_{λ≥0} g(λ),  g(λ) = max_π [V(π) − λ·(h(π) − ε)],
    /// where h(π) = Σ P_π(leaf branch)·1{risk_hit} is the hit probability
    /// `policy_risk` checks. V and h are linear in the path law, so for every
    /// randomized π with h(π) ≤ ε and every λ ≥ 0, V(π) ≤ V(π) − λ(h(π) − ε)
    /// ≤ g(λ) (weak duality); g(λ) is one Bellman pass with leaf rewards
    /// r − λ·1{risk_hit}, plus λε. `U − value` (see
    /// [`SearchResult::randomized_gap`]) bounds what any policy, a mixture
    /// w·V_i + (1−w)·V_j included, could add. Valid for every λ, so it is a
    /// bound even after a deadline or budget stop. `None` when an action was
    /// rejected, for a local search, or when the deadline left no time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub randomized_upper_bound: Option<f64>,
}
impl SearchResult {
    /// U − value of the returned policy (at least 0): what randomization or
    /// a more complete search could add at most.
    pub fn randomized_gap(&self) -> Option<f64> {
        self.randomized_upper_bound
            .map(|u| (u - self.policy.solution.value_usdc[0]).max(0.0))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchReport {
    pub best: Option<SearchResult>,
    pub evaluated_policies: usize,
    pub stop: StopReason,
}

impl CompiledTree {
    /// Joint complete-policy candidates, evaluated lazily without calculating
    /// their Cartesian-product size. Returns an incumbent only after all session
    /// constraints have passed; finite-domain exhaustion is explicit.
    pub fn search_policies(
        &self,
        limits: &RiskLimits,
        maximum_evaluations: usize,
        deadline: Instant,
    ) -> Result<Option<SearchResult>> {
        Ok(self
            .search_report(limits, maximum_evaluations, deadline)?
            .best)
    }

    pub fn search_report(
        &self,
        limits: &RiskLimits,
        maximum_evaluations: usize,
        deadline: Instant,
    ) -> Result<SearchReport> {
        limits.validate()?;
        self.problem.validate()?;
        // A rejected action (some sampled path of it broke a hard prefix
        // constraint or left the support) is not in its node's action set:
        // it is excluded there, as Q = −∞ (audit anytime.rs:59). Removing a
        // whole action renormalizes no branch, so every remaining policy is
        // evaluated on its full scenario support and the result is a
        // feasible policy of the admissible class. A node left without
        // actions fails `problem.validate`/`solve` (fail closed). Only the
        // optimality claim is weakened: the gap is unknown (None).
        if maximum_evaluations == 0 {
            return Err("missing evaluation budget".into());
        }
        let complete = self.rejected.is_empty();
        if Instant::now() >= deadline {
            return Ok(SearchReport {
                best: None,
                evaluated_policies: 0,
                stop: StopReason::Deadline,
            });
        }
        // The unconstrained observable Bellman solution bounds every feasible
        // policy on this tree. If it passes the original session constraints,
        // no Cartesian policy enumeration is necessary.
        let relaxed = self.problem.solve()?;
        let relaxed_value = relaxed.value_usdc[0];
        let risk = self.policy_risk(&relaxed.action, limits.tail_alpha)?;
        if risk.permits(limits) {
            return Ok(SearchReport {
                best: Some(SearchResult {
                    policy: ConstrainedPolicy {
                        solution: relaxed,
                        risk,
                        evaluated_policies: 1,
                        feasible_policies: 1,
                    },
                    stop: StopReason::RelaxationFeasible,
                    optimality_gap: complete.then_some(0.0),
                    // The unconstrained maximum is feasible: g(0) = V.
                    randomized_upper_bound: complete.then_some(relaxed_value),
                }),
                evaluated_policies: 1,
                stop: StopReason::RelaxationFeasible,
            });
        }
        struct Frame {
            fixed: Vec<Option<String>>,
            upper: f64,
            node: usize,
            next: usize,
        }
        let branch_node =
            |fixed: &[Option<String>], policy: &[Option<String>]| -> Result<Option<usize>> {
                let mut pending = vec![0];
                let mut seen = vec![false; self.problem.nodes.len()];
                while let Some(i) = pending.pop() {
                    if seen[i] {
                        continue;
                    }
                    seen[i] = true;
                    let node = &self.problem.nodes[i];
                    if node.terminal_usdc.is_some() {
                        continue;
                    }
                    if fixed[i].is_none() {
                        return Ok(Some(i));
                    }
                    let action = node
                        .actions
                        .iter()
                        .find(|a| Some(&a.id) == policy[i].as_ref())
                        .ok_or("missing partial policy action")?;
                    pending.extend(action.branches.iter().map(|b| b.next));
                }
                Ok(None)
            };
        let fixed = vec![None; self.problem.nodes.len()];
        let first = branch_node(&fixed, &relaxed.action)?.ok_or("infeasible terminal policy")?;
        let mut stack = vec![Frame {
            fixed,
            upper: relaxed.value_usdc[0],
            node: first,
            next: 0,
        }];
        let mut best: Option<ConstrainedPolicy> = None;
        let mut evaluated = 1;
        let mut feasible = 0;
        let stop = loop {
            let Some(frame) = stack.last_mut() else {
                break StopReason::DomainExhausted;
            };
            // The relaxed Bellman value bounds every completion of this partial
            // observable policy. No concavity or independent-order assumption.
            if best
                .as_ref()
                .is_some_and(|b| frame.upper <= b.solution.value_usdc[0])
                || frame.next == self.problem.nodes[frame.node].actions.len()
            {
                stack.pop();
                continue;
            }
            if Instant::now() >= deadline {
                break StopReason::Deadline;
            }
            if evaluated == maximum_evaluations {
                break StopReason::EvaluationBudget;
            }
            let mut fixed = frame.fixed.clone();
            fixed[frame.node] = Some(
                self.problem.nodes[frame.node].actions[frame.next]
                    .id
                    .clone(),
            );
            frame.next += 1;
            let solution = self.problem.solve_partial(&fixed)?;
            let upper = solution.value_usdc[0];
            let risk = self.policy_risk(&solution.action, limits.tail_alpha)?;
            evaluated += 1;
            if risk.permits(limits) {
                feasible += 1;
                if best
                    .as_ref()
                    .is_none_or(|b| upper > b.solution.value_usdc[0])
                {
                    best = Some(ConstrainedPolicy {
                        solution,
                        risk,
                        evaluated_policies: 0,
                        feasible_policies: 0,
                    });
                }
            } else if best
                .as_ref()
                .is_none_or(|b| upper > b.solution.value_usdc[0])
                && let Some(node) = branch_node(&fixed, &solution.action)?
            {
                stack.push(Frame {
                    fixed,
                    upper,
                    node,
                    next: 0,
                });
            }
        };
        let upper = match &best {
            Some(_) if complete && Instant::now() < deadline => {
                self.hit_dual_bound(limits.path_hit_probability)?
            }
            _ => None,
        };
        let best = best.map(|mut policy| {
            policy.evaluated_policies = evaluated;
            policy.feasible_policies = feasible;
            SearchResult {
                policy,
                stop,
                optimality_gap: (complete && stop == StopReason::DomainExhausted).then_some(0.0),
                randomized_upper_bound: upper,
            }
        });
        Ok(SearchReport {
            best,
            evaluated_policies: evaluated,
            stop,
        })
    }

    /// g(λ) = max_π [V(π) − λ·h(π)] + λ·ε and h(π_λ) of its maximizer:
    /// one Bellman pass with every leaf branch's reward lowered by λ when
    /// it hits, and a forward pass of the maximizer's path law (the hit
    /// count of `policy_risk`).
    fn hit_lagrangian(&self, lambda: f64, limit: f64) -> Result<(f64, f64)> {
        let mut problem = self.problem.clone();
        let terminal: Vec<bool> = problem
            .nodes
            .iter()
            .map(|n| n.terminal_usdc.is_some())
            .collect();
        for node in &mut problem.nodes {
            for action in &mut node.actions {
                for branch in &mut action.branches {
                    if branch.risk_hit && terminal[branch.next] {
                        branch.reward_usdc -= lambda;
                    }
                }
            }
        }
        let solution = problem.solve()?;
        let mut mass = vec![0.0; problem.nodes.len()];
        mass[0] = 1.0;
        let mut order: Vec<usize> = (0..mass.len()).collect();
        order.sort_by_key(|&i| problem.nodes[i].time_ns);
        let mut hit = 0.0;
        for i in order {
            if mass[i] == 0.0 || terminal[i] {
                continue;
            }
            let chosen = solution.action[i]
                .as_ref()
                .ok_or("missing dual policy action")?;
            let action = self.problem.nodes[i]
                .actions
                .iter()
                .find(|a| &a.id == chosen)
                .ok_or("dual policy action missing")?;
            for branch in &action.branches {
                let p = mass[i] * branch.probability;
                if terminal[branch.next] {
                    hit += p * f64::from(branch.risk_hit);
                } else {
                    mass[branch.next] += p;
                }
            }
        }
        let value = solution.value_usdc[0] + lambda * limit;
        if !value.is_finite() || !hit.is_finite() {
            return Err("hit dual arithmetic overflow".into());
        }
        Ok((value, hit))
    }
    /// U = min over λ ≥ 0 of the convex piecewise-linear g (see
    /// `SearchResult::randomized_upper_bound`), searched along its
    /// subgradient ε − h(π_λ): g(0) when h(π_0) ≤ ε; otherwise λ doubles
    /// from 1 until h(π_λ) ≤ ε (at most 128 times) and the bracket is then
    /// bisected 48 times. Every evaluated g(λ) is an upper bound, so the
    /// smallest one is returned whatever the stopping point.
    fn hit_dual_bound(&self, limit: f64) -> Result<Option<f64>> {
        let (g0, h0) = self.hit_lagrangian(0.0, limit)?;
        if h0 <= limit {
            return Ok(Some(g0));
        }
        let mut upper = g0;
        let (mut low, mut high) = (0.0, 1.0);
        let mut bracketed = false;
        for _ in 0..128 {
            let (g, h) = self.hit_lagrangian(high, limit)?;
            upper = upper.min(g);
            if h <= limit {
                bracketed = true;
                break;
            }
            low = high;
            high *= 2.0;
        }
        if bracketed {
            for _ in 0..48 {
                let middle = low + (high - low) / 2.0;
                let (g, h) = self.hit_lagrangian(middle, limit)?;
                upper = upper.min(g);
                if h <= limit {
                    high = middle;
                } else {
                    low = middle;
                }
            }
        }
        Ok(Some(upper))
    }
    /// Seed must be a complete observable policy feasible for this exact tree.
    /// Deadline is cooperative: an individual tree evaluation is not preempted.
    /// Callers must bound tree construction/size and revalidate facts before use.
    #[cfg(test)]
    fn improve_policy(
        &self,
        seed: &[Option<String>],
        limits: &RiskLimits,
        maximum_evaluations: usize,
        deadline: Instant,
    ) -> Result<SearchResult> {
        self.improve_until(seed, limits, maximum_evaluations, || {
            Instant::now() >= deadline
        })
    }

    #[cfg(test)]
    fn improve_until(
        &self,
        seed: &[Option<String>],
        limits: &RiskLimits,
        maximum_evaluations: usize,
        mut expired: impl FnMut() -> bool,
    ) -> Result<SearchResult> {
        limits.validate()?;
        // Rejected actions are excluded from their nodes (see
        // `search_report`); a seed that uses one fails `evaluate_policy`.
        if maximum_evaluations == 0 {
            return Err("missing evaluation budget".into());
        }
        if expired() {
            return Err("deadline before feasible seed certification".into());
        }
        let solution = self.problem.evaluate_policy(seed)?;
        let risk = self.policy_risk(seed, limits.tail_alpha)?;
        if !risk.permits(limits) {
            return Err("initial policy violates session risk mandate".into());
        }
        let mut best = ConstrainedPolicy {
            solution,
            risk,
            evaluated_policies: 1,
            feasible_policies: 1,
        };
        let stop = 'search: loop {
            if expired() {
                break StopReason::Deadline;
            }
            let mut improved = false;
            for (node, state) in self.problem.nodes.iter().enumerate() {
                for action in &state.actions {
                    if best.solution.action[node].as_ref() == Some(&action.id) {
                        continue;
                    }
                    if expired() {
                        break 'search StopReason::Deadline;
                    }
                    if best.evaluated_policies >= maximum_evaluations {
                        break 'search StopReason::EvaluationBudget;
                    }
                    let mut candidate = best.solution.action.clone();
                    candidate[node] = Some(action.id.clone());
                    let solution = self.problem.evaluate_policy(&candidate)?;
                    let risk = self.policy_risk(&candidate, limits.tail_alpha)?;
                    best.evaluated_policies += 1;
                    if !risk.permits(limits) {
                        continue;
                    }
                    best.feasible_policies += 1;
                    if solution.value_usdc[0] > best.solution.value_usdc[0] {
                        best.solution = solution;
                        best.risk = risk;
                        improved = true;
                    }
                }
            }
            if expired() {
                break StopReason::Deadline;
            }
            if !improved {
                break StopReason::NeighborhoodExhausted;
            }
        };
        Ok(SearchResult {
            policy: best,
            stop,
            optimality_gap: None,
            randomized_upper_bound: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::{
        connected::LeafRisk,
        smdp::{Action, Branch, Node, Problem},
    };
    fn fixture() -> (CompiledTree, RiskLimits, Vec<Option<String>>) {
        let outcomes = [("keep", 0., 0.), ("post", 2., 1.), ("unsafe", 100., 20.)];
        let tree = CompiledTree {
            problem: Problem {
                horizon_ns: 100,
                nodes: vec![
                    Node {
                        time_ns: 0,
                        terminal_usdc: None,
                        actions: outcomes
                            .iter()
                            .map(|(id, reward, _)| Action {
                                id: id.to_string(),
                                branches: vec![Branch {
                                    probability: 1.,
                                    next: 1,
                                    observation: "timer".into(),
                                    reward_usdc: *reward,
                                    risk_hit: false,
                                }],
                            })
                            .collect(),
                    },
                    Node {
                        time_ns: 100,
                        terminal_usdc: Some(0.),
                        actions: vec![],
                    },
                ],
            },
            risks: outcomes
                .iter()
                .map(|(id, _, loss)| LeafRisk {
                    node: 0,
                    action: id.to_string(),
                    branch: 0,
                    maximum_loss: *loss,
                    minimum_margin: 10.,
                    requests: 1,
                })
                .collect(),
            rejected: vec![],
            rollouts: 0,
        };
        let limits = RiskLimits {
            path_hit_probability: 0.,
            tail_alpha: 0.95,
            maximum_loss_es: 2.,
            minimum_margin: 1.,
            maximum_requests: 2,
        };
        (tree, limits, vec![Some("keep".into()), None])
    }
    #[test]
    fn agrees_with_enumeration_and_rejects_high_reward_tail_loss() {
        let (tree, limits, seed) = fixture();
        let exact = tree.constrain(&limits, 3).unwrap();
        let result = tree.improve_until(&seed, &limits, 20, || false).unwrap();
        assert_eq!(
            result.policy.solution.value_usdc[0],
            exact.solution.value_usdc[0]
        );
        assert_eq!(result.policy.solution.action[0].as_deref(), Some("post"));
        assert_eq!(result.stop, StopReason::NeighborhoodExhausted);
        assert_eq!(result.optimality_gap, None);
    }
    #[test]
    fn budget_preserves_feasible_incumbent() {
        let (tree, limits, seed) = fixture();
        let r = tree.improve_until(&seed, &limits, 1, || false).unwrap();
        assert_eq!(r.policy.solution.action, seed);
        assert_eq!(r.policy.evaluated_policies, 1);
        assert_eq!(r.stop, StopReason::EvaluationBudget);
    }
    #[test]
    fn deadline_after_seed_returns_seed_without_starting_search() {
        let (tree, limits, seed) = fixture();
        let mut calls = 0;
        let r = tree
            .improve_until(&seed, &limits, 20, || {
                calls += 1;
                calls > 1
            })
            .unwrap();
        assert_eq!(r.stop, StopReason::Deadline);
        assert_eq!(r.policy.solution.action, seed);
        assert!(
            tree.improve_policy(&seed, &limits, 20, Instant::now())
                .is_err()
        );
    }
    #[test]
    fn invalid_seed_or_missing_risk_evidence_fails_closed() {
        let (mut tree, limits, _) = fixture();
        let unsafe_seed = vec![Some("unsafe".into()), None];
        assert!(
            tree.improve_until(&unsafe_seed, &limits, 10, || false)
                .is_err()
        );
        tree.risks.clear();
        assert!(
            tree.improve_until(&[Some("keep".into()), None], &limits, 10, || false)
                .is_err()
        );
    }
    #[test]
    fn huge_policy_product_does_not_require_enumeration() {
        let (mut tree, limits, _) = fixture();
        // Unreachable but valid nodes make the policy product 3^100. Their
        // inclusion must not overflow a product before returning a feasible seed.
        let template = tree.problem.nodes[0].clone();
        tree.problem.nodes.extend(std::iter::repeat_n(template, 99));
        let mut seed = vec![Some("keep".into()); 101];
        seed[1] = None;
        assert!(tree.constrain(&limits, usize::MAX).is_err());
        let r = tree.improve_until(&seed, &limits, 1, || false).unwrap();
        assert_eq!(r.policy.evaluated_policies, 1);
    }
    #[test]
    fn local_stall_is_not_reported_as_global_optimum() {
        let (mut tree, limits, _) = fixture();
        // Root keep exits with 0; switching costs 1, but the later post earns 4.
        // Improving the unreachable later node alone leaves value unchanged.
        tree.problem.horizon_ns = 200;
        tree.problem.nodes[1].time_ns = 200;
        tree.problem.nodes[0].actions.truncate(2);
        tree.problem.nodes[0].actions[1].branches[0].next = 2;
        tree.problem.nodes[0].actions[1].branches[0].reward_usdc = -1.;
        let mut later = tree.problem.nodes[0].clone();
        later.time_ns = 100;
        later.actions[1].branches[0].next = 1;
        later.actions[1].branches[0].reward_usdc = 4.;
        tree.problem.nodes.push(later);
        for id in ["keep", "post"] {
            tree.risks.push(LeafRisk {
                node: 2,
                action: id.into(),
                branch: 0,
                maximum_loss: 1.,
                minimum_margin: 10.,
                requests: 2,
            });
        }
        let seed = vec![Some("keep".into()), None, Some("keep".into())];
        let local = tree.improve_until(&seed, &limits, 20, || false).unwrap();
        let exact = tree.constrain(&limits, 4).unwrap();
        assert_eq!(local.policy.solution.value_usdc[0], 0.);
        assert_eq!(exact.solution.value_usdc[0], 3.);
        let joint = tree
            .search_policies(
                &limits,
                4,
                Instant::now() + std::time::Duration::from_secs(5),
            )
            .unwrap()
            .unwrap();
        assert_eq!(joint.policy.solution.value_usdc[0], 3.);
        assert_eq!(joint.stop, StopReason::RelaxationFeasible);
        assert_eq!(joint.optimality_gap, Some(0.));
        let bounded = tree
            .search_policies(
                &limits,
                1,
                Instant::now() + std::time::Duration::from_secs(5),
            )
            .unwrap()
            .unwrap();
        assert_eq!(bounded.policy.solution.value_usdc[0], 3.);
        assert_eq!(bounded.stop, StopReason::RelaxationFeasible);
        assert_eq!(bounded.optimality_gap, Some(0.));
        assert_eq!(local.stop, StopReason::NeighborhoodExhausted);
        assert_eq!(local.optimality_gap, None);
    }
    #[test]
    fn failed_relaxation_counts_against_budget_without_inventing_feasibility() {
        let (tree, limits, _) = fixture();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let report = tree.search_report(&limits, 1, deadline).unwrap();
        assert!(report.best.is_none());
        assert_eq!(report.evaluated_policies, 1);
        assert_eq!(report.stop, StopReason::EvaluationBudget);
        let report = tree.search_report(&limits, 2, deadline).unwrap();
        assert_eq!(report.best.unwrap().policy.solution.value_usdc[0], 0.);
        assert_eq!(report.evaluated_policies, 2);
    }
    /// An action rejected at a node (some sampled path broke a hard
    /// constraint or left the support) is excluded there, as Q = −∞: the
    /// tree compiler already left it out of the node's actions. The search
    /// still compares the others (one aggressive candidate does not void
    /// keep, post and every other schedule), and reports no optimality gap,
    /// since the value of the excluded action is unknown.
    #[test]
    fn a_rejected_action_is_excluded_not_fatal() {
        use crate::joint::connected::RejectedAction;
        let (mut tree, limits, seed) = fixture();
        tree.rejected.push(RejectedAction {
            node: 0,
            action: "aggressive".into(),
            reason: "exposure outside the mandate on one sampled path".into(),
        });
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let report = tree.search_report(&limits, 10, deadline).unwrap();
        let best = report.best.unwrap();
        assert_eq!(best.policy.solution.action[0].as_deref(), Some("post"));
        assert!(best.policy.risk.permits(&limits));
        assert_eq!(best.optimality_gap, None);
        let local = tree.improve_until(&seed, &limits, 20, || false).unwrap();
        assert_eq!(local.policy.solution.action[0].as_deref(), Some("post"));
        // A seed that uses a rejected action is not a feasible seed.
        let rejected_seed = vec![Some("aggressive".into()), None];
        assert!(
            tree.improve_until(&rejected_seed, &limits, 20, || false)
                .is_err()
        );
    }
    #[test]
    fn duplicate_risk_evidence_cannot_overwrite_a_loss() {
        let (mut tree, limits, seed) = fixture();
        let mut duplicate = tree.risks[2].clone();
        duplicate.maximum_loss = 0.;
        tree.risks.push(duplicate);
        assert!(tree.improve_until(&seed, &limits, 10, || false).is_err());
        assert!(
            tree.search_report(
                &limits,
                10,
                Instant::now() + std::time::Duration::from_secs(1)
            )
            .is_err()
        );
    }
    #[test]
    fn bellman_bounds_match_exhaustive_risk_constrained_policies() {
        use crate::joint::numeric::Random;
        for seed in 0..64 {
            let mut rng = Random::new(seed);
            let (mut tree, mut limits, _) = fixture();
            tree.problem.horizon_ns = 200;
            tree.problem.nodes[1].time_ns = 200;
            tree.problem.nodes[0].actions = (0..2)
                .map(|a| Action {
                    id: format!("root{a}"),
                    branches: vec![
                        Branch {
                            probability: 0.25 + a as f64 * 0.5,
                            next: 2,
                            observation: "left".into(),
                            reward_usdc: rng.uniform(),
                            risk_hit: false,
                        },
                        Branch {
                            probability: 0.75 - a as f64 * 0.5,
                            next: 3,
                            observation: "right".into(),
                            reward_usdc: rng.uniform(),
                            risk_hit: false,
                        },
                    ],
                })
                .collect();
            tree.risks.clear();
            for node in 2..4 {
                let actions = (0..2)
                    .map(|a| {
                        tree.risks.push(LeafRisk {
                            node,
                            action: format!("child{a}"),
                            branch: 0,
                            maximum_loss: if a == 0 { 0. } else { 3. },
                            minimum_margin: 10.,
                            requests: 2,
                        });
                        Action {
                            id: format!("child{a}"),
                            branches: vec![Branch {
                                probability: 1.,
                                next: 1,
                                observation: "end".into(),
                                reward_usdc: 10. * rng.uniform(),
                                risk_hit: a == 1,
                            }],
                        }
                    })
                    .collect();
                tree.problem.nodes.push(Node {
                    time_ns: 100,
                    terminal_usdc: None,
                    actions,
                });
            }
            limits.path_hit_probability = 0.5;
            limits.maximum_loss_es = 2.;
            let exact = tree.constrain(&limits, 8).unwrap();
            let bounded = tree
                .search_report(
                    &limits,
                    100,
                    Instant::now() + std::time::Duration::from_secs(5),
                )
                .unwrap()
                .best
                .unwrap();
            assert!(
                (exact.solution.value_usdc[0] - bounded.policy.solution.value_usdc[0]).abs()
                    < 1e-12
            );
            assert_eq!(bounded.optimality_gap, Some(0.));
            assert!(bounded.policy.risk.permits(&limits));
            // The dual bound equals the best mixture of deterministic
            // policies under the hit limit alone (strong LP duality; hits
            // are on leaf branches only, so both use the same h), and so
            // bounds the deterministic constrained value.
            let mixture = tree
                .problem
                .solve_constrained(0, limits.path_hit_probability, 64)
                .unwrap();
            let upper = bounded.randomized_upper_bound.unwrap();
            assert!(
                upper >= mixture.value_usdc - 1e-9,
                "{upper} {}",
                mixture.value_usdc
            );
            assert!(
                upper <= mixture.value_usdc + 1e-6,
                "{upper} {}",
                mixture.value_usdc
            );
            assert!(upper >= exact.solution.value_usdc[0] - 1e-12);
        }
    }
    /// Independent review (anytime.rs:25-36): `optimality_gap = Some(0)`
    /// holds only within deterministic policies. With a binding hit
    /// probability limit ε = 1/2, "safe" (reward 1, no hit) is the best
    /// deterministic policy, but the mixture ½·safe + ½·risky (reward 3,
    /// hit 1) has hit 1/2 and value 2. The Lagrangian dual bound
    ///   U = min_{λ≥0} max_π [V(π) − λ(h(π) − ε)] = min_λ max(1, 3 − λ) + λ/2 = 2
    /// (at λ = 2) bounds every randomized policy meeting the limit, so the
    /// reported randomization gap is U − V = 1, not 0.
    #[test]
    fn the_dual_bound_covers_randomized_policies_when_the_hit_limit_binds() {
        let (mut tree, mut limits, _) = fixture();
        tree.problem.nodes[0].actions = [("safe", 1.0, false), ("risky", 3.0, true)]
            .iter()
            .map(|(id, reward, hit)| Action {
                id: id.to_string(),
                branches: vec![Branch {
                    probability: 1.,
                    next: 1,
                    observation: "timer".into(),
                    reward_usdc: *reward,
                    risk_hit: *hit,
                }],
            })
            .collect();
        tree.risks = ["safe", "risky"]
            .iter()
            .map(|id| LeafRisk {
                node: 0,
                action: id.to_string(),
                branch: 0,
                maximum_loss: 0.,
                minimum_margin: 10.,
                requests: 1,
            })
            .collect();
        limits.path_hit_probability = 0.5;
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let best = tree
            .search_report(&limits, 10, deadline)
            .unwrap()
            .best
            .unwrap();
        assert_eq!(best.policy.solution.action[0].as_deref(), Some("safe"));
        assert_eq!(best.optimality_gap, Some(0.));
        let upper = best.randomized_upper_bound.unwrap();
        assert!((upper - 2.0).abs() < 1e-9, "{upper}");
        assert!((best.randomized_gap().unwrap() - 1.0).abs() < 1e-9);
        // Without a binding limit the bound is the value itself.
        limits.path_hit_probability = 1.0;
        let best = tree
            .search_report(&limits, 10, deadline)
            .unwrap()
            .best
            .unwrap();
        assert_eq!(best.policy.solution.action[0].as_deref(), Some("risky"));
        assert_eq!(best.randomized_gap(), Some(0.));
        // An excluded action leaves the bound unknown.
        tree.rejected.push(crate::joint::connected::RejectedAction {
            node: 0,
            action: "aggressive".into(),
            reason: "outside the mandate".into(),
        });
        let best = tree
            .search_report(&limits, 10, deadline)
            .unwrap()
            .best
            .unwrap();
        assert_eq!(best.randomized_upper_bound, None);
    }
}
