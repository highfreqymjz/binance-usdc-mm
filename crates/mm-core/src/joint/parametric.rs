//! Finite executable action templates use the same observed coordinates and
//! self-financing fill prices as the compiled action-conditioned model.
use super::{
    compile::Program,
    control::{Action, Command, Plan},
    market::OrderKey,
    qvi,
    qvi_runtime::Feature,
};
use crate::{
    Result,
    engine::{CommandStatus, State},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub side: i8,
    pub index: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub axis: usize,
    pub offset_ticks: i64,
}
impl Price {
    fn at(&self, state: &qvi::State) -> Result<i64> {
        let x = *state
            .coordinates
            .get(self.axis)
            .ok_or("template price coordinate absent")?;
        if !x.is_finite() || x.fract() != 0. || x.abs() > 9_007_199_254_740_991. {
            return Err("template price coordinate is not an exact integer tick".into());
        }
        let price = (x as i64)
            .checked_add(self.offset_ticks)
            .ok_or("template price overflow")?;
        if price <= 0 {
            return Err("nonpositive instantiated template price".into());
        }
        Ok(price)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TemplateAction {
    Post {
        side: i8,
        price: Price,
        lots: i64,
    },
    Cancel {
        slot: Slot,
    },
    Amend {
        slot: Slot,
        price: Price,
        total_lots: i64,
    },
    Reduce {
        side: i8,
        lots: i64,
        price: Price,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WealthLink {
    pub mode: usize,
    pub flow: String,
    pub label: String,
    pub path: usize,
    pub fill: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateCommand {
    pub action: TemplateAction,
    pub wealth_links: Vec<WealthLink>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub mode: usize,
    pub action_id: String,
    pub commands: Vec<TemplateCommand>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub maximum_slots: usize,
    pub templates: Vec<Template>,
}
impl Slot {
    pub fn order<'a>(&self, state: &'a State) -> Result<(u64, &'a crate::engine::ManagedOrder)> {
        if ![-1, 1].contains(&self.side) {
            return Err("invalid logical slot side".into());
        }
        state
            .orders
            .iter()
            .filter(|(_, o)| !o.order.terminal && o.order.side == i64::from(self.side))
            .nth(self.index)
            .map(|(id, o)| (*id, o))
            .ok_or_else(|| "active logical order slot absent".into())
    }
}
impl Execution {
    pub fn validate(&self, program: &Program) -> Result<()> {
        if self.maximum_slots == 0 || self.templates.is_empty() {
            return Err("missing finite execution template domain".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for template in &self.templates {
            if !seen.insert((template.mode, &template.action_id))
                || template.commands.is_empty()
                || template.commands.len() > self.maximum_slots
            {
                return Err("duplicate or unbounded action template".into());
            }
            let mode = program
                .modes
                .get(template.mode)
                .ok_or("template mode missing")?;
            let plan = mode
                .flows
                .iter()
                .find(|f| f.id == template.action_id)
                .map(|f| &f.plan)
                .or_else(|| {
                    mode.interventions
                        .iter()
                        .find(|i| i.id == template.action_id)
                        .map(|i| &i.plan)
                })
                .ok_or("template action absent from joint model")?;
            if !plan.commands.is_empty() {
                return Err("template action must not retain a second absolute plan".into());
            }
            for command in &template.commands {
                let economic = match &command.action {
                    TemplateAction::Post { side, price, lots }
                    | TemplateAction::Reduce { side, price, lots } => Some((*side, price, *lots)),
                    TemplateAction::Amend {
                        slot,
                        price,
                        total_lots,
                    } => Some((slot.side, price, *total_lots)),
                    TemplateAction::Cancel { slot } => {
                        if slot.index >= self.maximum_slots || ![-1, 1].contains(&slot.side) {
                            return Err("invalid template cancel slot".into());
                        }
                        None
                    }
                };
                if let Some((side, price, lots)) = economic {
                    if ![-1, 1].contains(&side) || lots <= 0 || command.wealth_links.is_empty() {
                        return Err("template lacks self-financing execution price proof".into());
                    }
                    let feature = price
                        .axis
                        .checked_sub(program.hidden_states - 1)
                        .and_then(|i| program.binding.features.get(i));
                    if !matches!(
                        feature,
                        Some(Feature::BestBid | Feature::BestAsk | Feature::SlotPrice { .. })
                    ) {
                        return Err(
                            "template price must use an authoritative integer tick coordinate"
                                .into(),
                        );
                    }
                    for link in &command.wealth_links {
                        let attachment = program
                            .joint_wealth
                            .iter()
                            .find(|a| {
                                a.mode == link.mode && a.flow == link.flow && a.label == link.label
                            })
                            .ok_or("template wealth attachment missing")?;
                        let fill = attachment
                            .paths
                            .get(link.path)
                            .and_then(|p| p.fills.get(link.fill))
                            .ok_or("template wealth fill missing")?;
                        if fill.side != side
                            || fill.lots != lots
                            || fill.price_axis != Some(price.axis)
                            || fill.price_ticks != price.offset_ticks as f64
                        {
                            return Err(
                                "execution template and joint wealth kernel disagree".into()
                            );
                        }
                    }
                } else if !command.wealth_links.is_empty() {
                    return Err("cancel template cannot invent a fill reward".into());
                }
            }
        }
        Ok(())
    }
    pub fn signature(&self, state: &State, features: &[Feature]) -> Result<String> {
        let active: Vec<_> = state
            .orders
            .iter()
            .filter(|(_, o)| !o.order.terminal)
            .collect();
        if active.len() > self.maximum_slots {
            return Err("active execution slots outside released domain".into());
        }
        // Slot rank is deterministic within side. Economic prices/inventory must
        // bind continuous coordinates, so administrative ids do not multiply modes.
        let mut slots = Vec::new();
        for side in [-1, 1] {
            for (rank, (_, o)) in active
                .iter()
                .filter(|(_, o)| o.order.side == side)
                .enumerate()
            {
                if !features.iter().any(|f|matches!(f,Feature::SlotPrice{side:s,index} if i64::from(*s)==side && *index==rank)) {
                    return Err("active template slot lacks an authoritative price coordinate".into());
                }
                slots.push((
                    side,
                    rank,
                    o.order.total,
                    o.order.filled,
                    o.order.pending,
                    o.reduce_only,
                ));
            }
        }
        let inventory = if features.iter().any(|f| matches!(f, Feature::Inventory)) {
            None
        } else {
            Some(state.ledger.position)
        };
        let mut pending = Vec::new();
        for c in state.commands.values().filter(|c| {
            !matches!(
                c.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        }) {
            let category = match c.command.action {
                Action::Post { .. } => "post",
                Action::Cancel { .. } => "cancel",
                Action::Amend { .. } => "amend",
                Action::Reduce { .. } => "reduce",
            };
            pending.push((category, c.status));
        }
        pending.sort_by_key(|(category, status)| format!("{category}{status:?}"));
        super::controller::fingerprint(&(inventory, slots, pending))
    }
    pub fn instantiate(
        &self,
        mode: usize,
        id: &str,
        information: &qvi::State,
        state: &State,
    ) -> Result<Option<Plan>> {
        let Some(template) = self
            .templates
            .iter()
            .find(|t| t.mode == mode && t.action_id == id)
        else {
            return Ok(None);
        };
        let mut next = state
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("template command identity exhausted")?;
        let mut next_order = state
            .orders
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("template order identity exhausted")?;
        let mut plan = Plan::default();
        let mut touched = std::collections::BTreeSet::new();
        for command in &template.commands {
            let action = match &command.action {
                TemplateAction::Post { side, price, lots } => {
                    let live = state.orders.values().filter(|o| !o.order.terminal).count();
                    if live + plan.commands.len() >= self.maximum_slots {
                        return Err("template live slot capacity exceeded".into());
                    }
                    let order_id = next_order;
                    next_order = next_order
                        .checked_add(1)
                        .ok_or("template order identity exhausted")?;
                    Action::Post {
                        key: OrderKey {
                            id: order_id,
                            generation: 1,
                        },
                        side: *side,
                        price: price.at(information)?,
                        lots: *lots,
                    }
                }
                TemplateAction::Cancel { slot } => {
                    let (id, o) = slot.order(state)?;
                    if !touched.insert(id) {
                        return Err("template commands overlap the same slot".into());
                    }
                    Action::Cancel {
                        key: OrderKey {
                            id,
                            generation: o.generation,
                        },
                    }
                }
                TemplateAction::Amend {
                    slot,
                    price,
                    total_lots,
                } => {
                    let (id, o) = slot.order(state)?;
                    if !touched.insert(id) {
                        return Err("template commands overlap the same slot".into());
                    }
                    Action::Amend {
                        key: OrderKey {
                            id,
                            generation: o.generation,
                        },
                        new_generation: o
                            .generation
                            .checked_add(1)
                            .ok_or("order generation exhausted")?,
                        price: price.at(information)?,
                        total_lots: *total_lots,
                    }
                }
                TemplateAction::Reduce { side, lots, price } => Action::Reduce {
                    side: *side,
                    lots: *lots,
                    limit: Some(price.at(information)?),
                },
            };
            plan.commands.push(Command {
                id: next,
                after_ack: vec![],
                action,
            });
            next = next
                .checked_add(1)
                .ok_or("template command identity exhausted")?;
        }
        plan.validate()?;
        Ok(Some(plan))
    }
}
