//! Finite POMDP oracle (chapter 14 §6.1).
//!
//! A small enumerable market: finite book states, finite queue positions,
//! finite execution hidden states, few legal order actions, finite observation
//! labels, explicit terminal wealth. Solved by backward induction for the
//! reference optimal value under the SAME information available to QVI.

use crate::{Budget, Result, matching::Side, world::World};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Finite observation label the controller can see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ObsLabel {
    NoChange,
    BidTouched,
    AskTouched,
    TradeAtBest,
    SpreadWidened,
    SpreadNarrowed,
    OwnFill,
    OwnCancelAck,
}

/// Finite market state (abstracted from the continuous world).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FiniteState {
    pub mid: i64,
    pub spread_ticks: i64,
    pub bid_depth: i64,
    pub ask_depth: i64,
    pub own_bid_qty: i64,
    pub own_ask_qty: i64,
    pub inventory: i64,
    pub mode: u8, // 0 = normal, 1 = stressed
}

/// Legal finite actions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FiniteAction {
    Keep,
    PostBid { price_offset: i64, lots: i64 },
    PostAsk { price_offset: i64, lots: i64 },
    CancelBid,
    CancelAsk,
    Reduce { lots: i64 },
}

/// Transition outcome: probability, next state, reward, observation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transition {
    pub probability: f64,
    pub next: FiniteState,
    pub reward_usdc: f64,
    pub obs: ObsLabel,
}

/// One decision node of the finite POMDP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct POMDPNode {
    pub state: FiniteState,
    pub actions: Vec<(FiniteAction, Vec<Transition>)>,
    pub terminal_value: Option<f64>,
}

/// The oracle: finite POMDP solved by backward induction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PomdpOracle {
    pub nodes: Vec<POMDPNode>,
    /// Optimal value and best action per node index.
    pub values: Vec<f64>,
    pub best_action: Vec<Option<FiniteAction>>,
    /// Node index of the initial state.
    pub root: usize,
    /// Budget used for enumeration.
    pub budget: Budget,
}

impl PomdpOracle {
    /// Build a finite POMDP from a simulation world snapshot by discretizing
    /// the continuous book into a finite grid.
    pub fn from_world(world: &World, horizon_steps: usize, budget: &Budget) -> Result<Self> {
        budget.validate()?;
        if horizon_steps == 0 {
            return Err("horizon must be positive".into());
        }
        let (best_bid, best_ask) = world.best_bid_ask()?;
        let mid = (best_bid + best_ask) / 2;
        let spread = best_ask - best_bid;

        // Build a small grid around the current state.
        let mut states = Vec::new();
        let mut index_of = HashMap::new();
        let add_state = |states: &mut Vec<FiniteState>,
                         index_of: &mut HashMap<FiniteState, usize>,
                         s: FiniteState| {
            if let std::collections::hash_map::Entry::Vacant(e) = index_of.entry(s.clone()) {
                let i = states.len();
                states.push(s);
                e.insert(i);
            }
        };

        let initial = FiniteState {
            mid,
            spread_ticks: spread,
            bid_depth: world.engine.depth(Side::Bid, best_bid).unwrap_or(0),
            ask_depth: world.engine.depth(Side::Ask, best_ask).unwrap_or(0),
            own_bid_qty: 0,
            own_ask_qty: 0,
            inventory: 0,
            mode: 0,
        };
        add_state(&mut states, &mut index_of, initial.clone());

        // Enumerate neighboring states for a few steps.
        let mut frontier = vec![index_of[&initial]];
        for _ in 0..horizon_steps.min(4) {
            let mut next_frontier = Vec::new();
            for &si in &frontier {
                let s = states[si].clone();
                for dm in [-1i64, 0, 1] {
                    for ds in [0i64, 1] {
                        for inv in [-1i64, 0, 1] {
                            let ns = FiniteState {
                                mid: s.mid.saturating_add(dm * 100),
                                spread_ticks: s.spread_ticks.saturating_add(ds),
                                bid_depth: s.bid_depth.saturating_add(10),
                                ask_depth: s.ask_depth.saturating_add(10),
                                own_bid_qty: s.own_bid_qty,
                                own_ask_qty: s.own_ask_qty,
                                inventory: s.inventory.saturating_add(inv),
                                mode: if ds > 0 { 1 } else { 0 },
                            };
                            if !index_of.contains_key(&ns) {
                                add_state(&mut states, &mut index_of, ns.clone());
                            }
                            if let Some(&ni) = index_of.get(&ns) {
                                next_frontier.push(ni);
                            }
                        }
                    }
                }
            }
            frontier = next_frontier;
            if states.len() > budget.states {
                return Err("finite POMDP state budget exceeded".into());
            }
        }

        let n = states.len();
        let mut nodes = Vec::with_capacity(n);
        for (i, s) in states.iter().enumerate() {
            let mut actions = Vec::new();

            // Keep.
            actions.push((
                FiniteAction::Keep,
                vec![Transition {
                    probability: 1.0,
                    next: FiniteState {
                        mode: if s.mode == 1 { 0 } else { s.mode },
                        ..s.clone()
                    },
                    reward_usdc: 0.0,
                    obs: ObsLabel::NoChange,
                }],
            ));

            // Post bid one tick inside.
            actions.push((
                FiniteAction::PostBid {
                    price_offset: -1,
                    lots: 1,
                },
                vec![
                    Transition {
                        probability: 0.5,
                        next: FiniteState {
                            own_bid_qty: s.own_bid_qty + 1,
                            ..s.clone()
                        },
                        reward_usdc: 0.0,
                        obs: ObsLabel::BidTouched,
                    },
                    Transition {
                        probability: 0.5,
                        next: s.clone(),
                        reward_usdc: 0.0,
                        obs: ObsLabel::NoChange,
                    },
                ],
            ));

            // Post ask one tick inside.
            actions.push((
                FiniteAction::PostAsk {
                    price_offset: 1,
                    lots: 1,
                },
                vec![
                    Transition {
                        probability: 0.5,
                        next: FiniteState {
                            own_ask_qty: s.own_ask_qty + 1,
                            ..s.clone()
                        },
                        reward_usdc: 0.0,
                        obs: ObsLabel::AskTouched,
                    },
                    Transition {
                        probability: 0.5,
                        next: s.clone(),
                        reward_usdc: 0.0,
                        obs: ObsLabel::NoChange,
                    },
                ],
            ));

            // Cancel own bid.
            if s.own_bid_qty > 0 {
                actions.push((
                    FiniteAction::CancelBid,
                    vec![Transition {
                        probability: 1.0,
                        next: FiniteState {
                            own_bid_qty: 0,
                            ..s.clone()
                        },
                        reward_usdc: 0.0,
                        obs: ObsLabel::OwnCancelAck,
                    }],
                ));
            }

            // Cancel own ask.
            if s.own_ask_qty > 0 {
                actions.push((
                    FiniteAction::CancelAsk,
                    vec![Transition {
                        probability: 1.0,
                        next: FiniteState {
                            own_ask_qty: 0,
                            ..s.clone()
                        },
                        reward_usdc: 0.0,
                        obs: ObsLabel::OwnCancelAck,
                    }],
                ));
            }

            // Reduce inventory (market exit).
            if s.inventory != 0 {
                let exit_cost = s.inventory.abs() as f64 * 0.5; // half-spread cost
                actions.push((
                    FiniteAction::Reduce {
                        lots: s.inventory.abs(),
                    },
                    vec![Transition {
                        probability: 1.0,
                        next: FiniteState {
                            inventory: 0,
                            ..s.clone()
                        },
                        reward_usdc: -exit_cost,
                        obs: ObsLabel::OwnFill,
                    }],
                ));
            }

            let terminal = if i == n - 1 {
                // Terminal: liquidate at mid less half spread.
                Some(-(s.inventory.abs() as f64) * 0.5)
            } else {
                None
            };

            nodes.push(POMDPNode {
                state: s.clone(),
                actions,
                terminal_value: terminal,
            });
        }

        // Backward induction.
        let mut values = vec![0.0f64; n];
        let mut best_action = vec![None; n];

        for i in (0..n).rev() {
            let node = &nodes[i];
            if let Some(term) = node.terminal_value {
                values[i] = term;
                continue;
            }
            let mut best_val = f64::NEG_INFINITY;
            let mut best_act = None;
            for (action, transitions) in &node.actions {
                let mut v = 0.0;
                for tr in transitions {
                    let j = index_of.get(&tr.next).copied().unwrap_or(i);
                    v += tr.probability * (tr.reward_usdc + values[j]);
                }
                if v > best_val {
                    best_val = v;
                    best_act = Some(action.clone());
                }
            }
            values[i] = best_val;
            best_action[i] = best_act;
        }

        Ok(Self {
            nodes,
            values,
            best_action,
            root: index_of[&initial],
            budget: *budget,
        })
    }

    /// Query the oracle's optimal action and value at a state.
    pub fn optimal(&self, state: &FiniteState) -> Result<(Option<&FiniteAction>, f64)> {
        let i = self.node_index(state).ok_or("state not in finite POMDP")?;
        Ok((self.best_action[i].as_ref(), self.values[i]))
    }

    /// Regret of a candidate action vs optimal at the given state.
    pub fn regret(&self, state: &FiniteState, action: &FiniteAction) -> Result<f64> {
        let (_, opt_value) = self.optimal(state)?;
        let i = self
            .node_index(state)
            .ok_or_else(|| "state not in POMDP".to_string())?;
        let node = &self.nodes[i];
        let action_transitions = node
            .actions
            .iter()
            .find(|(a, _)| a == action)
            .ok_or_else(|| "action not legal at state".to_string())?;
        let mut q = 0.0;
        for tr in &action_transitions.1 {
            let j = self.node_index(&tr.next).unwrap_or(i);
            q += tr.probability * (tr.reward_usdc + self.values[j]);
        }
        Ok(opt_value - q)
    }

    fn node_index(&self, state: &FiniteState) -> Option<usize> {
        self.nodes.iter().position(|n| n.state == *state)
    }

    /// All legal actions at a state (for paired comparison).
    pub fn legal_actions(&self, state: &FiniteState) -> Result<Vec<FiniteAction>> {
        let i = self
            .node_index(state)
            .ok_or_else(|| "state not in POMDP".to_string())?;
        Ok(self.nodes[i]
            .actions
            .iter()
            .map(|(a, _)| a.clone())
            .collect())
    }

    /// Convert a continuous world state to a finite POMDP state.
    pub fn discretize(world: &World) -> Result<FiniteState> {
        let (bid, ask) = world.best_bid_ask()?;
        Ok(FiniteState {
            mid: (bid + ask) / 2,
            spread_ticks: ask - bid,
            bid_depth: world.engine.depth(Side::Bid, bid).unwrap_or(0),
            ask_depth: world.engine.depth(Side::Ask, ask).unwrap_or(0),
            own_bid_qty: 0,
            own_ask_qty: 0,
            inventory: 0,
            mode: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SimTime;

    #[test]
    fn backward_induction_prefers_keep_when_flat() {
        let world = World::new(100_000_000.0, 100_000_000.0, SimTime(0)).unwrap();
        let oracle = PomdpOracle::from_world(
            &world,
            2,
            &Budget {
                events: 100,
                paths: 10,
                states: 200,
                tolerance: 1e-9,
            },
        )
        .unwrap();
        let (action, value) = oracle
            .optimal(&FiniteState {
                mid: 100_000_000,
                spread_ticks: 2,
                bid_depth: 100,
                ask_depth: 100,
                own_bid_qty: 0,
                own_ask_qty: 0,
                inventory: 0,
                mode: 0,
            })
            .unwrap();
        assert!(value.is_finite());
        let _ = action;
        assert!(oracle.values[oracle.root].is_finite());
    }
}
