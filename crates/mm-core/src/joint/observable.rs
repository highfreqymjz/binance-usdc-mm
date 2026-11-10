//! Exact finite Bayesian reference compiler. The hidden transition model must
//! already include execution, inventory, delivery and path-risk mechanisms.
//! This does not infer a market model from public data.
use super::smdp::{Action, Branch, Node, Problem};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use trading_types::Result;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub next_hidden: usize,
    pub observation: String,
    pub probability: f64,
    pub reward_usdc: f64,
    pub risk_hit: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HiddenAction {
    pub id: String,
    /// One normalized outcome law for each current hidden state.
    pub rows: Vec<Vec<Outcome>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FiniteModel {
    pub times_ns: Vec<u64>,
    pub prior: Vec<f64>,
    /// Per-interval action laws; actions must be feasible for all supported states.
    pub intervals: Vec<Vec<HiddenAction>>,
    pub terminal_usdc: Vec<f64>,
    pub maximum_nodes: usize,
    pub maximum_branches: usize,
}
impl FiniteModel {
    pub fn compile(&self) -> Result<Problem> {
        let n = self.prior.len();
        if n == 0
            || self.maximum_nodes == 0
            || self.maximum_branches == 0
            || self.times_ns.len() < 2
            || self.times_ns[0] != 0
            || self.times_ns.windows(2).any(|w| w[0] >= w[1])
            || self.intervals.len() + 1 != self.times_ns.len()
            || self.terminal_usdc.len() != n
            || self.terminal_usdc.iter().any(|x| !x.is_finite())
            || self.prior.iter().any(|p| !p.is_finite() || *p < 0.0)
            || (self.prior.iter().sum::<f64>() - 1.0).abs() > 1e-12
        {
            return Err("invalid finite hidden model dimensions, time or prior".into());
        }
        for actions in &self.intervals {
            let mut ids = std::collections::BTreeSet::new();
            if actions.is_empty() {
                return Err("missing feasible action".into());
            }
            for a in actions {
                if a.id.is_empty() || !ids.insert(&a.id) || a.rows.len() != n {
                    return Err("invalid finite action dimensions or identity".into());
                }
                for row in &a.rows {
                    if row.is_empty()
                        || row.iter().any(|o| {
                            o.next_hidden >= n
                                || o.observation.is_empty()
                                || !o.probability.is_finite()
                                || o.probability <= 0.0
                                || !o.reward_usdc.is_finite()
                        })
                        || (row.iter().map(|o| o.probability).sum::<f64>() - 1.0).abs() > 1e-12
                    {
                        return Err("invalid hidden transition law".into());
                    }
                }
            }
        }
        let mut p = Problem {
            horizon_ns: *self.times_ns.last().ok_or("missing horizon")?,
            nodes: Vec::new(),
        };
        // Breadth-first expansion avoids recursion depth tied to physical horizon.
        let mut pending = vec![(0usize, self.prior.clone())];
        let mut branches = 0usize;
        p.nodes.push(Node {
            time_ns: 0,
            actions: Vec::new(),
            terminal_usdc: None,
        });
        let mut i = 0;
        while i < pending.len() {
            let (k, b) = pending[i].clone();
            if k == self.intervals.len() {
                let v = b
                    .iter()
                    .zip(&self.terminal_usdc)
                    .map(|(w, v)| w * v)
                    .sum::<f64>();
                if !v.is_finite() {
                    return Err("terminal expectation overflow".into());
                }
                p.nodes[i].terminal_usdc = Some(v);
                i += 1;
                continue;
            }
            let mut compiled = Vec::new();
            for a in &self.intervals[k] {
                // Posterior conditions only on received observation, never reward/risk.
                let mut groups: BTreeMap<&str, Vec<(f64, &Outcome)>> = BTreeMap::new();
                for (weight, row) in b.iter().zip(&a.rows) {
                    if *weight == 0.0 {
                        continue;
                    }
                    for o in row {
                        branches = branches.checked_add(1).ok_or("branch count overflow")?;
                        if branches > self.maximum_branches {
                            return Err("observable branch capacity exceeded".into());
                        }
                        let mass = weight * o.probability;
                        if mass == 0.0 {
                            return Err("positive posterior mass underflow".into());
                        }
                        groups.entry(&o.observation).or_default().push((mass, o));
                    }
                }
                let mut out = Vec::new();
                for (obs, events) in groups {
                    if p.nodes.len() >= self.maximum_nodes {
                        return Err("observable state capacity exceeded".into());
                    }
                    let mass = events.iter().map(|(m, _)| *m).sum::<f64>();
                    let mut posterior = vec![0.0; n];
                    for (m, o) in &events {
                        posterior[o.next_hidden] += m / mass;
                    }
                    let next = p.nodes.len();
                    p.nodes.push(Node {
                        time_ns: self.times_ns[k + 1],
                        actions: Vec::new(),
                        terminal_usdc: None,
                    });
                    pending.push((k + 1, posterior));
                    for (probability, o) in events {
                        out.push(Branch {
                            probability,
                            next,
                            observation: obs.into(),
                            reward_usdc: o.reward_usdc,
                            risk_hit: o.risk_hit,
                        });
                    }
                }
                compiled.push(Action {
                    id: a.id.clone(),
                    branches: out,
                });
            }
            p.nodes[i].actions = compiled;
            i += 1;
        }
        p.validate()?;
        Ok(p)
    }
}
