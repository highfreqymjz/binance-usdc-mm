//! Bounded finite integer-domain compilation and action-domain dependencies.
//! Kept as a bounded search/test tool only; never the physical maximum nor
//! inferred from the largest historical fill. Legacy MPC trading entry
//! (Request/Proposal/solve/continuation policies) removed per design sections 8
//! and 17.
use super::{
    control::{Action, Command, IntegerAxis, Plan},
    market::OrderKey,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use trading_types::{Result, rules::LimitRules};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slot {
    pub side: i8,
    pub existing: Option<OrderKey>,
    pub replacement_id: u64,
    pub minimum_price_tick: i64,
    pub maximum_price_tick: i64,
    pub maximum_lots: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Domain {
    pub rules: LimitRules,
    pub command_id_start: u64,
    pub slots: Vec<Slot>,
}
impl Domain {
    pub fn axes(&self) -> Result<Vec<IntegerAxis>> {
        self.rules.validate()?;
        if self.slots.is_empty() {
            return Err("empty action domain".into());
        }
        let mut ids = BTreeSet::new();
        let mut existing = BTreeSet::new();
        let mut axes = Vec::new();
        for s in &self.slots {
            if ![-1, 1].contains(&s.side)
                || s.minimum_price_tick <= 0
                || s.maximum_price_tick < s.minimum_price_tick
                || s.maximum_lots <= 0
                || !ids.insert(s.replacement_id)
                || s.existing
                    .as_ref()
                    .is_some_and(|k| !existing.insert(k.clone()))
            {
                return Err("invalid action slot/support".into());
            }
            axes.extend([
                IntegerAxis {
                    lower: 0,
                    upper: if s.existing.is_some() { 4 } else { 1 },
                },
                IntegerAxis {
                    lower: s.minimum_price_tick,
                    upper: s.maximum_price_tick,
                },
                IntegerAxis {
                    lower: 0,
                    upper: s.maximum_lots,
                },
            ]);
        }
        if existing.iter().any(|k| ids.contains(&k.id)) {
            return Err("replacement must use a distinct order identity".into());
        }
        Ok(axes)
    }
    /// Slot mode: keep/absent, cancel/post, native amend, serial replace, overlap
    /// replace. All integer prices and quantities in the declared domain remain
    /// searchable, including non-concave and jointly beneficial combinations.
    pub fn compile(&self, point: &[i64]) -> Result<Option<Plan>> {
        let axes = self.axes()?;
        if point.len() != axes.len()
            || point
                .iter()
                .zip(&axes)
                .any(|(x, a)| *x < a.lower || *x > a.upper)
        {
            return Err("candidate outside declared integer domain".into());
        }
        let mut commands = Vec::new();
        for (i, s) in self.slots.iter().enumerate() {
            let (mode, price, lots) = (point[3 * i], point[3 * i + 1], point[3 * i + 2]);
            if mode == 0 {
                continue;
            }
            let command_id = self
                .command_id_start
                .checked_add((i as u64).checked_mul(2).ok_or("command id overflow")?)
                .ok_or("command id overflow")?;
            if mode == 1 && s.existing.is_some() {
                commands.push(Command {
                    id: command_id,
                    after_ack: vec![],
                    action: Action::Cancel {
                        key: s.existing.clone().ok_or("missing existing order")?,
                    },
                });
                continue;
            }
            let price_atoms = price
                .checked_mul(self.rules.units.tick)
                .ok_or("price conversion overflow")?;
            let quantity_atoms = lots
                .checked_mul(self.rules.units.lot)
                .ok_or("quantity conversion overflow")?;
            if self
                .rules
                .check(price_atoms, quantity_atoms, false)
                .is_err()
            {
                return Ok(None);
            }
            let post = Action::Post {
                key: OrderKey {
                    id: s.replacement_id,
                    generation: 0,
                },
                side: s.side,
                price,
                lots,
            };
            match (&s.existing, mode) {
                (None, 1) => commands.push(Command {
                    id: command_id,
                    after_ack: vec![],
                    action: post,
                }),
                (Some(key), 2) => commands.push(Command {
                    id: command_id,
                    after_ack: vec![],
                    action: Action::Amend {
                        key: key.clone(),
                        new_generation: key
                            .generation
                            .checked_add(1)
                            .ok_or("generation overflow")?,
                        price,
                        total_lots: lots,
                    },
                }),
                (Some(key), 3 | 4) => {
                    let next = command_id.checked_add(1).ok_or("command id overflow")?;
                    if mode == 3 {
                        commands.push(Command {
                            id: command_id,
                            after_ack: vec![],
                            action: Action::Cancel { key: key.clone() },
                        });
                        commands.push(Command {
                            id: next,
                            after_ack: vec![command_id],
                            action: post,
                        });
                    } else {
                        commands.push(Command {
                            id: command_id,
                            after_ack: vec![],
                            action: post,
                        });
                        commands.push(Command {
                            id: next,
                            after_ack: vec![],
                            action: Action::Cancel { key: key.clone() },
                        });
                    }
                }
                _ => return Ok(None),
            }
        }
        let plan = Plan { commands };
        plan.validate()?;
        Ok(Some(plan))
    }
}

/// Action-domain dependencies for bounded decision search. Not a trading
/// proposal; the shared Bellman controller remains the source of decisions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Dependencies {
    pub book: u64,
    pub private: u64,
    pub account: u64,
    pub rules: u64,
    pub model: u64,
    pub mandate: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_axes_are_bounded() {
        // Domain axes must always be finite per-slot bounds, never open-ended.
        let units = trading_types::Units {
            price_decimals: 4,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        };
        let rules = trading_types::rules::LimitRules {
            symbol: "TEST".into(),
            version: 0,
            units,
            min_price: 0,
            max_price: 0,
            min_quantity: 1,
            max_quantity: 1,
            min_notional_product_atoms: 0,
        };
        assert!(
            Domain {
                rules,
                command_id_start: 1,
                slots: vec![],
            }
            .axes()
            .is_err()
        );
    }
}
