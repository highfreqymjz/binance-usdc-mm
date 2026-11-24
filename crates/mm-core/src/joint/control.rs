//! Shared order intents, delivered observations and physical execution semantics.
use super::market::OrderKey;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Post {
        key: OrderKey,
        side: i8,
        price: i64,
        lots: i64,
    },
    Cancel {
        key: OrderKey,
    },
    /// Exchange total quantity includes previous fills; amendment loses priority.
    Amend {
        key: OrderKey,
        new_generation: u64,
        price: i64,
        total_lots: i64,
    },
    Reduce {
        side: i8,
        lots: i64,
        limit: Option<i64>,
    },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub id: u64,
    pub after_ack: Vec<u64>,
    pub action: Action,
}
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Plan {
    pub commands: Vec<Command>,
}
impl Plan {
    pub fn validate(&self) -> Result<()> {
        self.validate_after(&BTreeSet::new())
    }
    /// Identity-independent binding of one concrete ordered command DAG.
    /// Existing order identities/generations remain authoritative. New order
    /// and command identities are relative to this plan, so allocating fresh
    /// ids cannot detach a calibrated template from its legal integer action.
    pub fn binding_key(&self) -> Result<String> {
        self.validate()?;
        #[derive(Serialize)]
        enum Target {
            Existing(OrderKey),
            New {
                index: usize,
                generation_delta: i128,
            },
        }
        #[derive(Serialize)]
        enum BoundAction {
            Post {
                index: usize,
                side: i8,
                price: i64,
                lots: i64,
            },
            Cancel {
                target: Target,
            },
            Amend {
                target: Target,
                generation_delta: i128,
                price: i64,
                total_lots: i64,
            },
            Reduce {
                side: i8,
                lots: i64,
                limit: Option<i64>,
            },
        }
        let ids: BTreeMap<_, _> = self
            .commands
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id, i))
            .collect();
        let mut new_orders = BTreeMap::<u64, (usize, u64)>::new();
        let mut bound = Vec::with_capacity(self.commands.len());
        for command in &self.commands {
            let target = |key: &OrderKey| match new_orders.get(&key.id) {
                Some((index, generation)) => Target::New {
                    index: *index,
                    generation_delta: i128::from(key.generation) - i128::from(*generation),
                },
                None => Target::Existing(key.clone()),
            };
            let action = match &command.action {
                Action::Post {
                    key,
                    side,
                    price,
                    lots,
                } => {
                    let index = new_orders.len();
                    if new_orders.insert(key.id, (index, key.generation)).is_some() {
                        return Err("plan reuses a new order identity".into());
                    }
                    BoundAction::Post {
                        index,
                        side: *side,
                        price: *price,
                        lots: *lots,
                    }
                }
                Action::Cancel { key } => BoundAction::Cancel {
                    target: target(key),
                },
                Action::Amend {
                    key,
                    new_generation,
                    price,
                    total_lots,
                } => BoundAction::Amend {
                    target: target(key),
                    generation_delta: i128::from(*new_generation) - i128::from(key.generation),
                    price: *price,
                    total_lots: *total_lots,
                },
                Action::Reduce { side, lots, limit } => BoundAction::Reduce {
                    side: *side,
                    lots: *lots,
                    limit: *limit,
                },
            };
            let mut dependencies = command
                .after_ack
                .iter()
                .map(|id| {
                    ids.get(id)
                        .copied()
                        .ok_or_else(|| "plan dependency outside binding".to_string())
                })
                .collect::<Result<Vec<_>>>()?;
            dependencies.sort_unstable();
            bound.push((dependencies, action));
        }
        super::controller::fingerprint(&bound)
    }

    /// Return a concrete copy with the quantity of exactly one Maker leg
    /// replaced. The command graph and all order identities remain intact.
    pub(crate) fn with_maker_lots(&self, lots: i64) -> Result<Self> {
        if lots <= 0 {
            return Err("Maker quantity must be positive".into());
        }
        let mut plan = self.clone();
        let mut found = false;
        for command in &mut plan.commands {
            match &mut command.action {
                Action::Post { lots: current, .. } => {
                    if found {
                        return Err("plan contains multiple Maker legs".into());
                    }
                    *current = lots;
                    found = true;
                }
                Action::Amend { total_lots, .. } => {
                    if found {
                        return Err("plan contains multiple Maker legs".into());
                    }
                    *total_lots = lots;
                    found = true;
                }
                Action::Cancel { .. } | Action::Reduce { .. } => {}
            }
        }
        if !found {
            return Err("plan has no Maker leg".into());
        }
        plan.validate()?;
        Ok(plan)
    }
    pub(crate) fn validate_after(&self, prior: &BTreeSet<u64>) -> Result<()> {
        let mut seen = prior.clone();
        for c in &self.commands {
            if !c.after_ack.iter().all(|id| seen.contains(id))
                || c.after_ack.iter().collect::<BTreeSet<_>>().len() != c.after_ack.len()
                || !seen.insert(c.id)
            {
                return Err("command DAG is cyclic, unordered or duplicates ids".into());
            }
            match &c.action {
                Action::Post {
                    side, price, lots, ..
                } => {
                    if ![-1, 1].contains(side) || *price <= 0 || *lots <= 0 {
                        return Err("invalid post".into());
                    }
                }
                Action::Amend {
                    key,
                    new_generation,
                    price,
                    total_lots,
                } => {
                    if *new_generation <= key.generation || *price <= 0 || *total_lots <= 0 {
                        return Err("invalid amendment".into());
                    }
                }
                Action::Reduce { side, lots, limit } => {
                    if ![-1, 1].contains(side) || *lots <= 0 || limit.is_some_and(|p| p <= 0) {
                        return Err("invalid reduce action".into());
                    }
                }
                Action::Cancel { .. } => {}
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Money {
    /// One price tick times one quantity lot, expressed in settlement currency.
    pub tick_lot_value: f64,
    pub maker_fee: f64,
    pub taker_fee: f64,
    pub operating_cost_per_second: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delivered {
    /// Authoritative absolute receipt clock; numerical time uses the release origin.
    pub received_ns: u64,
    pub time: f64,
    pub bids: BTreeMap<i64, i64>,
    pub asks: BTreeMap<i64, i64>,
    pub reference: f64,
    pub inventory: i64,
    pub cash: f64,
    pub remaining: BTreeMap<u64, i64>,
    pub acknowledged: BTreeSet<u64>,
    pub cumulative_fills: BTreeMap<u64, i64>,
    pub order_generations: BTreeMap<u64, u64>,
    pub terminal_orders: BTreeSet<OrderKey>,
    pub market_source_time: f64,
}
impl Delivered {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegerAxis {
    pub lower: i64,
    pub upper: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reduction {
    pub market: super::market::Market,
    pub quantity: i64,
    pub cash_delta: f64,
    pub fills: Vec<super::wealth::FillLeg>,
}
