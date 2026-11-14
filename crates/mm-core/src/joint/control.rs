//! The command vocabulary of a release: orders a decision sends (`Action`,
//! `Command`, `Plan`) and what the kernel delivers to the model
//! (`Delivered`).
use super::market::OrderKey;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    pub id: u64,
    pub after_ack: Vec<u64>,
    pub action: Action,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Plan {
    pub commands: Vec<Command>,
}
impl Plan {
    pub fn validate(&self) -> Result<()> {
        self.validate_after(&BTreeSet::new())
    }
    pub(crate) fn validate_after(&self, prior: &BTreeSet<u64>) -> Result<()> {
        let mut seen = prior.clone();
        for c in &self.commands {
            if !c.after_ack.iter().all(|id| seen.contains(id)) || !seen.insert(c.id) {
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
pub struct Delivered {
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
impl Delivered {
    /// Delivery can be permuted relative to venue effectiveness. Lifetime fills
    /// still update inventory; stale order snapshots cannot revive a terminal
    /// generation or overwrite a newer amend's remaining quantity.
    pub fn acknowledge_order(
        &mut self,
        id: u64,
        generation: u64,
        total: i64,
        terminal: bool,
    ) -> Result<()> {
        if total < 0 {
            return Err("negative acknowledged quantity".into());
        }
        if self
            .order_generations
            .get(&id)
            .is_some_and(|g| generation < *g)
        {
            return Ok(());
        }
        let filled = self.cumulative_fills.get(&id).copied().unwrap_or(0);
        if filled < 0 {
            return Err("negative delivered cumulative quantity".into());
        }
        self.order_generations.insert(id, generation);
        let key = OrderKey { id, generation };
        if terminal {
            self.terminal_orders.insert(key.clone());
        }
        self.remaining.insert(
            id,
            if self.terminal_orders.contains(&key) {
                0
            } else {
                (total - filled).max(0)
            },
        );
        Ok(())
    }
}
