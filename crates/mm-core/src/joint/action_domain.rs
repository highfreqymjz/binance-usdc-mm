//! Finite legal integer action domains and their state dependencies.
//! Candidate bounds are explicit resource limits, not economic optima.
use super::{
    control::{Action, Command, IntegerAxis, Plan},
    market::OrderKey,
};
use crate::{Result, rules::LimitRules};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Changes in the resting portfolio implied by a command prefix. Protocol
/// ordering stays on the Plan and each candidate is revalued jointly.
pub(super) fn portfolio_distance(a: &Plan, b: &Plan) -> (usize, u128, u128) {
    fn legs(plan: &Plan) -> Vec<(i8, u64, i64, i64)> {
        let mut legs: Vec<_> = plan.commands.iter().map(|cmd| match &cmd.action {
            Action::Post { side, price, lots, .. } => (*side, 0, *price, *lots),
            Action::Amend { key, price, total_lots, .. } => (2, key.id, *price, *total_lots),
            Action::Cancel { key } => (3, key.id, 0, 0),
            Action::Reduce { side, lots, limit } => (4 * side, 0, limit.unwrap_or(0), *lots),
        }).collect();
        legs.sort_unstable();
        legs
    }
    let (a, b) = (legs(a), legs(b));
    let mut changed = a.len().abs_diff(b.len());
    let (mut prices, mut quantities) = (0u128, 0u128);
    for (left, right) in a.iter().zip(&b) {
        changed += usize::from(left != right);
        prices += u128::from(left.2.abs_diff(right.2));
        quantities += u128::from(left.3.abs_diff(right.3));
    }
    (changed, prices, quantities)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub side: i8,
    pub existing: Option<OrderKey>,
    pub replacement_id: u64,
    pub minimum_price_tick: i64,
    pub maximum_price_tick: i64,
    pub maximum_lots: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Domain {
    pub rules: LimitRules,
    pub command_id_start: u64,
    pub slots: Vec<Slot>,
}
impl Domain {
    pub fn axes(&self) -> Result<Vec<IntegerAxis>> {
        self.rules.validate()?;
        let mut ids = BTreeSet::new();
        let mut existing = BTreeSet::new();
        let mut axes = Vec::new();
        axes.try_reserve_exact(
            self.slots
                .len()
                .checked_mul(3)
                .ok_or("action axis cardinality overflow")?,
        )
        .map_err(|_| "action axis allocation failed")?;
        for s in &self.slots {
            if ![-1, 1].contains(&s.side)
                || s.minimum_price_tick <= 0
                || s.maximum_price_tick < s.minimum_price_tick
                || s.maximum_lots < 0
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
                .checked_add(
                    u64::try_from(i)
                        .map_err(|_| "command index overflow")?
                        .checked_mul(2)
                        .ok_or("command id overflow")?,
                )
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
                    generation: 1,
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
