//! Exact finite protocol-prefix reference. Command effects and acknowledgements
//! are separate events; every legal partial fill is retained. Resource exhaustion
//! returns an error instead of treating unexplored prefixes as safe.
use super::{
    Budget,
    control::{Action, Command, Plan},
    market::{Market, OrderKey, Owner},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Live {
    pub key: OrderKey,
    pub side: i8,
    pub price: i64,
    pub remaining: i64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Pending,
    SuccessAwaitAck,
    RejectAwaitAck,
    Success,
    Rejected,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub inventory: i64,
    pub used_ids: BTreeSet<u64>,
    pub live: Vec<Live>,
    pub cumulative: BTreeMap<u64, i64>,
    pub commands: Vec<Status>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    pub lower_inventory: i64,
    pub upper_inventory: i64,
    pub maximum_live_orders: usize,
    pub examined: usize,
}
impl State {
    fn key(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|e| e.to_string())
    }
    fn fill(&self, index: usize, quantity: i64) -> Result<Self> {
        let mut n = self.clone();
        let order = &mut n.live[index];
        n.inventory = n
            .inventory
            .checked_add(
                i64::from(order.side)
                    .checked_mul(quantity)
                    .ok_or("reachable fill overflow")?,
            )
            .ok_or("reachable inventory overflow")?;
        let filled = n.cumulative.entry(order.key.id).or_default();
        *filled = filled
            .checked_add(quantity)
            .ok_or("reachable cumulative overflow")?;
        order.remaining -= quantity;
        n.live.retain(|o| o.remaining > 0);
        Ok(n)
    }
}
pub fn initial(market: &Market, inventory: i64, plan: &Plan) -> Result<State> {
    market.validate()?;
    plan.validate()?;
    let mut live = Vec::new();
    let mut cumulative = BTreeMap::new();
    for (side, book) in [(1, &market.bids), (-1, &market.asks)] {
        for (price, level) in book {
            for segment in &level.segments {
                if let Owner::Own(key) = &segment.owner {
                    live.push(Live {
                        key: key.clone(),
                        side,
                        price: *price,
                        remaining: segment.quantity,
                    });
                }
            }
        }
    }
    live.sort_by(|a, b| a.key.cmp(&b.key));
    for fill in &market.fills {
        let q = cumulative.entry(fill.key.id).or_insert(0_i64);
        *q = q
            .checked_add(fill.quantity)
            .ok_or("reachable cumulative overflow")?;
    }
    let used_ids = live
        .iter()
        .map(|o| o.key.id)
        .chain(cumulative.keys().copied())
        .collect();
    Ok(State {
        inventory,
        used_ids,
        live,
        cumulative,
        commands: vec![Status::Pending; plan.commands.len()],
    })
}
fn outcomes(state: &State, c: &Command, index: usize, budget: &Budget) -> Result<Vec<State>> {
    let mut result = Vec::new();
    let mut rejected = state.clone();
    rejected.commands[index] = Status::RejectAwaitAck;
    result.push(rejected);
    let mut next = state.clone();
    next.commands[index] = Status::SuccessAwaitAck;
    match &c.action {
        Action::Post {
            key,
            side,
            price,
            lots,
        } => {
            if next.used_ids.contains(&key.id) {
                return Ok(result);
            }
            next.used_ids.insert(key.id);
            next.live.push(Live {
                key: key.clone(),
                side: *side,
                price: *price,
                remaining: *lots,
            });
        }
        Action::Cancel { key } => next.live.retain(|o| o.key.id != key.id),
        Action::Amend {
            key,
            new_generation,
            price,
            total_lots,
        } => {
            let Some(old) = next.live.iter().find(|o| o.key == *key).cloned() else {
                return Ok(result);
            };
            next.live.retain(|o| o.key != *key);
            // GTX/partially-filled cancellation is a distinct possible outcome.
            result.push(next.clone());
            let remaining = total_lots
                .checked_sub(next.cumulative.get(&key.id).copied().unwrap_or(0))
                .ok_or("reachable amend overflow")?;
            if remaining > 0 {
                next.live.push(Live {
                    key: OrderKey {
                        id: key.id,
                        generation: *new_generation,
                    },
                    side: old.side,
                    price: *price,
                    remaining,
                });
            }
        }
        Action::Reduce { side, lots, .. } => {
            let available = if state.inventory.signum() == -i64::from(*side) {
                state
                    .inventory
                    .checked_abs()
                    .ok_or("reachable reduce overflow")?
                    .min(*lots)
            } else {
                0
            };
            for quantity in 0..=available {
                super::compute::checkpoint()?;
                if result.len() >= budget.states {
                    return Err("protocol prefix support exceeds state budget".into());
                }
                let mut n = next.clone();
                n.inventory = n
                    .inventory
                    .checked_add(i64::from(*side) * quantity)
                    .ok_or("reachable reduce overflow")?;
                result.push(n);
            }
            return Ok(result);
        }
    }
    next.live.sort_by(|a, b| a.key.cmp(&b.key));
    result.push(next);
    Ok(result)
}
/// `inspect` can check independent resources at every intermediate state. A
/// callback rejection aborts certification, never skips a dangerous branch.
pub fn enumerate(
    initial: State,
    plan: &Plan,
    budget: &Budget,
    mut inspect: impl FnMut(&State) -> Result<()>,
) -> Result<Summary> {
    budget.validate()?;
    plan.validate()?;
    if initial.commands.len() != plan.commands.len()
        || initial
            .live
            .iter()
            .any(|o| o.remaining <= 0 || ![-1, 1].contains(&o.side))
    {
        return Err("invalid initial reachable state".into());
    }
    let ids: BTreeMap<u64, usize> = plan
        .commands
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id, i))
        .collect();
    let mut seen = BTreeSet::new();
    seen.insert(initial.key()?);
    let mut queue = VecDeque::from([initial.clone()]);
    let mut summary = Summary {
        lower_inventory: initial.inventory,
        upper_inventory: initial.inventory,
        maximum_live_orders: initial.live.len(),
        examined: 0,
    };
    while let Some(state) = queue.pop_front() {
        super::compute::checkpoint()?;
        inspect(&state)?;
        summary.examined += 1;
        summary.lower_inventory = summary.lower_inventory.min(state.inventory);
        summary.upper_inventory = summary.upper_inventory.max(state.inventory);
        summary.maximum_live_orders = summary.maximum_live_orders.max(state.live.len());
        let mut offer = |mut next: State| -> Result<()> {
            next.live.sort_by(|a, b| a.key.cmp(&b.key));
            let key = next.key()?;
            if !seen.contains(&key) {
                if seen.len() >= budget.states {
                    return Err("protocol prefix support exceeds state budget".into());
                }
                seen.insert(key);
                queue.push_back(next);
            }
            Ok(())
        };
        for (i, order) in state.live.iter().enumerate() {
            for quantity in 1..=order.remaining {
                super::compute::checkpoint()?;
                offer(state.fill(i, quantity)?)?;
            }
        }
        for (i, c) in plan.commands.iter().enumerate() {
            super::compute::checkpoint()?;
            match state.commands[i] {
                Status::SuccessAwaitAck | Status::RejectAwaitAck => {
                    let mut n = state.clone();
                    n.commands[i] = if state.commands[i] == Status::SuccessAwaitAck {
                        Status::Success
                    } else {
                        Status::Rejected
                    };
                    offer(n)?;
                }
                Status::Pending => {
                    let prerequisites: Vec<Status> = c
                        .after_ack
                        .iter()
                        .map(|id| state.commands[ids[id]])
                        .collect();
                    if prerequisites.contains(&Status::Rejected) {
                        let mut n = state.clone();
                        n.commands[i] = Status::Rejected;
                        offer(n)?;
                    } else if prerequisites.iter().all(|s| *s == Status::Success) {
                        for n in outcomes(&state, c, i, budget)? {
                            offer(n)?;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(summary)
}
