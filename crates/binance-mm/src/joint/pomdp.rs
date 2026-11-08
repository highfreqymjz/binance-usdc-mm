//! Finite, observation-adapted POMDP continuation reference. This enumerates
//! complete contingent policies, including their joint loss laws; no hidden-state
//! action oracle or independently optimized marginal fill processes are used.
use super::Budget;
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub parameter_group: usize,
    pub terminal_increment: f64,
    pub exit_loss: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub next: usize,
    pub observation: u64,
    pub probability: f64,
    pub wealth_delta: f64,
    pub duration: f64,
    pub path_loss: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Kernel {
    pub states: Vec<State>,
    /// [action][latent state][joint outcome]. An empty row is infeasible.
    pub actions: Vec<Vec<Vec<Edge>>>,
    pub average_reward_rate: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyTree {
    pub action: Option<usize>,
    pub nodes: Vec<PolicyNode>,
    pub root: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyNode {
    pub action: Option<usize>,
    pub branches: BTreeMap<String, usize>,
}
pub struct PolicyCursor<'a> {
    pub action: Option<usize>,
    tree: &'a PolicyTree,
    node: usize,
}
impl PolicyTree {
    fn leaf(action: Option<usize>) -> Self {
        Self {
            action,
            nodes: vec![PolicyNode {
                action,
                branches: BTreeMap::new(),
            }],
            root: 0,
        }
    }
    pub fn delivered(&self, observation: u64, duration: f64) -> Result<PolicyCursor<'_>> {
        self.advance(self.root, observation, duration)
    }
    fn advance(&self, node: usize, observation: u64, duration: f64) -> Result<PolicyCursor<'_>> {
        if !duration.is_finite() || duration < 0.0 {
            return Err("invalid delivered POMDP duration".into());
        }
        let parent = self.nodes.get(node).ok_or("invalid POMDP policy cursor")?;
        let child = *parent
            .branches
            .get(&observation_key(observation, duration))
            .ok_or("delivered observation outside continuation support")?;
        let next = self.nodes.get(child).ok_or("invalid POMDP policy edge")?;
        Ok(PolicyCursor {
            action: next.action,
            tree: self,
            node: child,
        })
    }
    fn attach(&mut self, key: String, child: &PolicyTree, budget: &Budget) -> Result<()> {
        let offset = self.nodes.len();
        if offset
            .checked_add(child.nodes.len())
            .is_none_or(|n| n > budget.events)
        {
            return Err("POMDP policy arena exceeds budget".into());
        }
        for node in &child.nodes {
            super::compute::checkpoint()?;
            self.nodes.push(PolicyNode {
                action: node.action,
                branches: node
                    .branches
                    .iter()
                    .map(|(k, v)| (k.clone(), v + offset))
                    .collect(),
            });
        }
        self.nodes[self.root]
            .branches
            .insert(key, child.root + offset);
        Ok(())
    }
}
impl<'a> PolicyCursor<'a> {
    pub fn delivered(&self, observation: u64, duration: f64) -> Result<PolicyCursor<'a>> {
        self.tree.advance(self.node, observation, duration)
    }
}
fn observation_key(observation: u64, duration: f64) -> String {
    format!(
        "{observation}:{}",
        if duration == 0.0 {
            0
        } else {
            duration.to_bits()
        }
    )
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LossAtom {
    pub starting_state: usize,
    pub loss: f64,
    pub probability: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Solution {
    pub value: f64,
    pub policy: PolicyTree,
    pub losses: Vec<LossAtom>,
    pub worst_parameter_es: f64,
    pub enumerated_policies: usize,
    pub complete: bool,
}
#[derive(Clone)]
struct Candidate {
    value: f64,
    tree: PolicyTree,
    losses: Vec<LossAtom>,
}
impl Kernel {
    pub fn validate(&self) -> Result<()> {
        let n = self.states.len();
        if n == 0
            || self.actions.is_empty()
            || !self.average_reward_rate.is_finite()
            || self.states.iter().any(|s| {
                !s.terminal_increment.is_finite() || !s.exit_loss.is_finite() || s.exit_loss < 0.0
            })
        {
            return Err("invalid finite POMDP state contract".into());
        }
        for action in &self.actions {
            super::compute::checkpoint()?;
            if action.len() != n {
                return Err("finite POMDP dimensions".into());
            }
            for (i, row) in action.iter().enumerate() {
                super::compute::checkpoint()?;
                if row.is_empty() {
                    continue;
                }
                if row.iter().any(|e| {
                    e.next >= n
                        || !e.probability.is_finite()
                        || e.probability < 0.0
                        || !e.wealth_delta.is_finite()
                        || !e.duration.is_finite()
                        || e.duration < 0.0
                        || !e.path_loss.is_finite()
                        || e.path_loss < 0.0
                }) || (row.iter().map(|e| e.probability).sum::<f64>() - 1.0).abs() > 1e-12
                {
                    return Err("invalid finite POMDP joint transition".into());
                }
                if row
                    .iter()
                    .any(|e| self.states[e.next].parameter_group != self.states[i].parameter_group)
                {
                    return Err("parameter uncertainty group must be conserved; hidden regime is part of state".into());
                }
            }
        }
        Ok(())
    }
}
struct Branch {
    mass: f64,
    posterior: Vec<f64>,
    edges: Vec<(usize, Edge, f64)>,
}
struct PlannedAction {
    index: usize,
    immediate: f64,
    branches: Vec<(String, Branch, usize)>,
}
struct Node {
    belief: Vec<f64>,
    steps: usize,
    actions: Vec<PlannedAction>,
}
fn belief_key(steps: usize, belief: &[f64]) -> String {
    format!(
        "{steps}:{:?}",
        belief.iter().map(|p| p.to_bits()).collect::<Vec<_>>()
    )
}
fn frontier(
    kernel: &Kernel,
    belief: &[f64],
    steps: usize,
    budget: &Budget,
    examined: &mut usize,
) -> Result<Vec<Candidate>> {
    // Iterative belief DAG avoids an unbounded native stack or recursive JSON
    // policy. Exact posterior duplicates share subproblems, never marginal fills.
    let mut nodes = vec![Node {
        belief: belief.to_vec(),
        steps,
        actions: vec![],
    }];
    let mut memo = BTreeMap::from([(belief_key(steps, belief), 0_usize)]);
    let mut cursor = 0;
    while cursor < nodes.len() {
        super::compute::checkpoint()?;
        if nodes[cursor].steps == 0 {
            cursor += 1;
            continue;
        }
        let b = nodes[cursor].belief.clone();
        let remaining = nodes[cursor].steps - 1;
        let mut plans = Vec::new();
        for (action_index, action) in kernel.actions.iter().enumerate() {
            super::compute::checkpoint()?;
            if action
                .iter()
                .zip(&b)
                .any(|(row, p)| *p > 0.0 && row.is_empty())
            {
                continue;
            }
            let mut branches: BTreeMap<String, Branch> = BTreeMap::new();
            let mut immediate = 0.0;
            for (i, row) in action.iter().enumerate() {
                if b[i] == 0.0 {
                    continue;
                }
                for e in row {
                    super::compute::checkpoint()?;
                    let mass = b[i] * e.probability;
                    if mass == 0.0 {
                        continue;
                    }
                    immediate += mass * (e.wealth_delta - kernel.average_reward_rate * e.duration);
                    let branch = branches
                        .entry(observation_key(e.observation, e.duration))
                        .or_insert(Branch {
                            mass: 0.0,
                            posterior: vec![0.0; b.len()],
                            edges: vec![],
                        });
                    branch.mass += mass;
                    branch.posterior[e.next] += mass;
                    branch.edges.push((i, e.clone(), mass));
                }
            }
            let mut children = Vec::new();
            for (key, mut branch) in branches {
                super::compute::checkpoint()?;
                for p in &mut branch.posterior {
                    *p /= branch.mass;
                }
                let identity = belief_key(remaining, &branch.posterior);
                let child = if let Some(id) = memo.get(&identity) {
                    *id
                } else {
                    if nodes.len() >= budget.states {
                        return Err("finite POMDP belief support exceeds budget".into());
                    }
                    let id = nodes.len();
                    memo.insert(identity, id);
                    nodes.push(Node {
                        belief: branch.posterior.clone(),
                        steps: remaining,
                        actions: vec![],
                    });
                    id
                };
                children.push((key, branch, child));
            }
            plans.push(PlannedAction {
                index: action_index,
                immediate,
                branches: children,
            });
        }
        if plans.is_empty() {
            return Err("no action feasible for the entire information state".into());
        }
        nodes[cursor].actions = plans;
        cursor += 1;
    }
    let mut order: Vec<usize> = (0..nodes.len()).collect();
    order.sort_by_key(|i| nodes[*i].steps);
    let mut values: Vec<Vec<Candidate>> = vec![vec![]; nodes.len()];
    for index in order {
        super::compute::checkpoint()?;
        let node = &nodes[index];
        if node.steps == 0 {
            values[index] = vec![Candidate {
                value: node
                    .belief
                    .iter()
                    .zip(&kernel.states)
                    .map(|(p, s)| p * s.terminal_increment)
                    .sum(),
                tree: PolicyTree::leaf(None),
                losses: node
                    .belief
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| **p > 0.0)
                    .map(|(i, p)| LossAtom {
                        starting_state: i,
                        loss: kernel.states[i].exit_loss,
                        probability: *p,
                    })
                    .collect(),
            }];
            continue;
        }
        let mut policies = Vec::new();
        for plan in &node.actions {
            let mut combinations = vec![Candidate {
                value: plan.immediate,
                tree: PolicyTree::leaf(Some(plan.index)),
                losses: vec![],
            }];
            for (key, branch, child_index) in &plan.branches {
                let mut next = Vec::new();
                for partial in &combinations {
                    for child in &values[*child_index] {
                        super::compute::checkpoint()?;
                        if next.len() >= budget.states {
                            return Err("finite POMDP policy support exceeds budget".into());
                        }
                        let mut c = partial.clone();
                        c.value += branch.mass * child.value;
                        c.tree.attach(key.clone(), &child.tree, budget)?;
                        for (start, e, mass) in &branch.edges {
                            for atom in &child.losses {
                                super::compute::checkpoint()?;
                                if atom.starting_state != e.next {
                                    continue;
                                }
                                if c.losses.len() >= budget.events {
                                    return Err("finite POMDP loss support exceeds budget".into());
                                }
                                c.losses.push(LossAtom {
                                    starting_state: *start,
                                    loss: e.path_loss.max(atom.loss),
                                    probability: mass * atom.probability / branch.posterior[e.next],
                                });
                            }
                        }
                        next.push(c);
                    }
                }
                combinations = next;
            }
            for c in combinations {
                *examined = examined
                    .checked_add(1)
                    .ok_or("POMDP search counter overflow")?;
                if *examined > budget.iterations || policies.len() >= budget.states {
                    return Err("finite POMDP exhaustive search exceeds budget".into());
                }
                if !c.value.is_finite() {
                    return Err("finite POMDP value overflow".into());
                }
                policies.push(c);
            }
        }
        values[index] = policies;
    }
    Ok(std::mem::take(&mut values[0]))
}
pub fn solve(
    kernel: &Kernel,
    prior: &[f64],
    steps: usize,
    tail_alpha: f64,
    remaining_tail_budget: f64,
    budget: &Budget,
) -> Result<Solution> {
    budget.validate()?;
    kernel.validate()?;
    if prior.len() != kernel.states.len()
        || prior.iter().any(|p| !p.is_finite() || *p < 0.0)
        || (prior.iter().sum::<f64>() - 1.0).abs() > budget.tolerance
        || !tail_alpha.is_finite()
        || !(0.0..1.0).contains(&tail_alpha)
        || !remaining_tail_budget.is_finite()
        || remaining_tail_budget < 0.0
        || steps > budget.events
    {
        return Err("invalid finite POMDP belief or mandate".into());
    }
    let mut examined = 0;
    let candidates = frontier(kernel, prior, steps, budget, &mut examined)?;
    let mut best = None;
    for c in candidates {
        super::compute::checkpoint()?;
        let mut groups: BTreeMap<usize, Vec<(f64, f64)>> = BTreeMap::new();
        for atom in &c.losses {
            groups
                .entry(kernel.states[atom.starting_state].parameter_group)
                .or_default()
                .push((atom.loss, atom.probability));
        }
        let mut worst = 0.0_f64;
        for law in groups.values() {
            worst = worst.max(crate::risk::expected_shortfall(law, tail_alpha)?);
        }
        if worst <= remaining_tail_budget
            && best.as_ref().is_none_or(|b: &Solution| c.value > b.value)
        {
            best = Some(Solution {
                value: c.value,
                policy: c.tree,
                losses: c.losses,
                worst_parameter_es: worst,
                enumerated_policies: examined,
                complete: true,
            });
        }
    }
    best.ok_or("no observation-adapted finite policy satisfies the risk mandate".into())
}
