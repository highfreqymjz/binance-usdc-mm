//! Delayed execution graph compiled from shared order mechanics and fitted
//! conditional hazards. Effectiveness, ACK and private delivery are separate.
use super::{
    Budget,
    belief_qvi::{Affine, FlowSpec, MarkedObservation, Nonlinear, Reset},
    control::{self, Action},
    latency::{Clock, Hazard},
    market::Market,
    wealth::{FillLeg, LinearWealth},
};
use crate::Result;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatentExecution {
    pub market: Market,
    pub inventory: i64,
    pub cash: f64,
    pub delivered_inventory: i64,
    pub delivered_cash: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Effect {
    Order(Action),
    Reduce {
        side: i8,
        lots: i64,
        limit: Option<i64>,
        money: control::Money,
    },
    /// A notification only. Physical inventory/cash must not change here.
    Delivery,
    /// Already validated self-financing physical trade/cash flow.
    Settlement {
        fills: Vec<FillLeg>,
        cash: f64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub source: usize,
    pub destination: usize,
    pub clock: Clock,
    pub hazard: Hazard,
    pub age_axis: usize,
    pub features: Vec<Affine>,
    pub effect: Effect,
    /// None for an unreceived effect. Received labels share a single joint
    /// observation matrix even when their latent source/outcomes differ.
    pub received_label: Option<String>,
    pub reset: Option<Reset>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lift {
    pub source_mode: usize,
    pub destination_mode: usize,
    pub states: Vec<LatentExecution>,
    pub edges: Vec<Edge>,
    pub wealth: LinearWealth,
    pub dimension: usize,
    pub budget: Budget,
}
impl Lift {
    pub fn attach(&self, flow: &mut FlowSpec) -> Result<()> {
        let n = self.states.len();
        if n == 0 || flow.hidden_rates.len() != n || flow.hidden_wealth.len() != n {
            return Err("delayed execution dimension mismatch".into());
        }
        self.budget.validate()?;
        let constant = |value| Affine {
            intercept: value,
            coefficients: vec![0.0; self.dimension],
            nonlinear: Vec::new(),
        };
        for edge in &self.edges {
            if edge.source >= n || edge.destination >= n || edge.age_axis >= self.dimension {
                return Err("delayed execution edge outside support".into());
            }
            edge.hazard.validate()?;
            let source = &self.states[edge.source];
            let destination = &self.states[edge.destination];
            let reward = match &edge.effect {
                Effect::Order(action) => {
                    if !matches!(edge.clock, Clock::SendEffective) {
                        return Err("order effect is bound to a delivery clock".into());
                    }
                    let mut market = source.market.clone();
                    let _accepted = control::apply_order_action(&mut market, action)?;
                    if super::queue_lift::topology_key(&market)?
                        != super::queue_lift::topology_key(&destination.market)?
                        || source.inventory != destination.inventory
                        || source.cash != destination.cash
                    {
                        return Err(
                            "execution destination disagrees with shared order mechanics".into(),
                        );
                    }
                    if source.delivered_inventory != destination.delivered_inventory
                        || source.delivered_cash != destination.delivered_cash
                    {
                        return Err("unreceived order effect leaked account facts".into());
                    }
                    constant(0.0)
                }
                Effect::Reduce {
                    side,
                    lots,
                    limit,
                    money,
                } => {
                    if !matches!(edge.clock, Clock::SendEffective) {
                        return Err("reduce effect is bound to a delivery clock".into());
                    }
                    let result = control::sweep_reduce(
                        &source.market,
                        source.inventory,
                        *side,
                        *lots,
                        *limit,
                        money,
                    )?;
                    if super::queue_lift::topology_key(&result.market)?
                        != super::queue_lift::topology_key(&destination.market)?
                        || source
                            .inventory
                            .checked_add(i64::from(*side) * result.quantity)
                            != Some(destination.inventory)
                        || source.cash + result.cash_delta != destination.cash
                        || source.delivered_inventory != destination.delivered_inventory
                        || source.delivered_cash != destination.delivered_cash
                    {
                        return Err(
                            "reduce destination disagrees with shared execution path".into()
                        );
                    }
                    self.wealth.transition(
                        self.dimension,
                        (self.source_mode, edge.source),
                        (self.destination_mode, edge.destination),
                        destination.market.mark_price - source.market.mark_price,
                        &result.fills,
                        0.0,
                    )?
                }
                Effect::Delivery => {
                    if !matches!(
                        edge.clock,
                        Clock::SendAck | Clock::MatchPrivate | Clock::MarketPublic
                    ) || source.inventory != destination.inventory
                        || source.cash != destination.cash
                        || super::queue_lift::topology_key(&source.market)?
                            != super::queue_lift::topology_key(&destination.market)?
                    {
                        return Err("delivery rebooks a physical effect".into());
                    }
                    if edge.received_label.is_none() {
                        return Err("delivered notification lacks observation label".into());
                    }
                    constant(0.0)
                }
                Effect::Settlement { fills, cash } => {
                    let value = self.wealth.transition(
                        self.dimension,
                        (self.source_mode, edge.source),
                        (self.destination_mode, edge.destination),
                        destination.market.mark_price - source.market.mark_price,
                        fills,
                        *cash,
                    )?;
                    let mut inventory = source.inventory;
                    let mut account_cash = source.cash + cash;
                    for fill in fills {
                        inventory = inventory
                            .checked_add(
                                i64::from(fill.side)
                                    .checked_mul(fill.lots)
                                    .ok_or("settlement inventory overflow")?,
                            )
                            .ok_or("settlement inventory overflow")?;
                        account_cash -= f64::from(fill.side)
                            * fill.lots as f64
                            * fill.price_ticks
                            * self.wealth.tick_lot_value
                            + fill.fee;
                    }
                    if inventory != destination.inventory || account_cash != destination.cash {
                        return Err("execution settlement violates self-financing ledger".into());
                    }
                    value
                }
            };
            let rate = Affine {
                intercept: 0.0,
                coefficients: vec![0.0; self.dimension],
                nonlinear: vec![Nonlinear::Hazard {
                    hazard: Box::new(edge.hazard.clone()),
                    age_axis: edge.age_axis,
                    features: edge.features.clone(),
                }],
            };
            if let Some(label) = &edge.received_label {
                let reset = edge
                    .reset
                    .as_ref()
                    .ok_or("observed execution edge lacks canonical reset")?;
                let at = if let Some(i) = flow.observations.iter().position(|m| &m.label == label) {
                    if serde_json::to_value(&flow.observations[i].reset)
                        .map_err(|e| e.to_string())?
                        != serde_json::to_value(reset).map_err(|e| e.to_string())?
                    {
                        return Err("same observation has inconsistent observable reset".into());
                    }
                    i
                } else {
                    flow.observations.push(MarkedObservation {
                        label: label.clone(),
                        kernel: vec![vec![constant(0.0); n]; n],
                        wealth: vec![vec![constant(0.0); n]; n],
                        reset: reset.clone(),
                    });
                    flow.observations.len() - 1
                };
                let observation = &mut flow.observations[at];
                super::belief_qvi::combine_transition(
                    &mut observation.kernel[edge.source][edge.destination],
                    &mut observation.wealth[edge.source][edge.destination],
                    rate,
                    reward,
                )?;
            } else {
                if edge.source == edge.destination {
                    return Err(
                        "unobserved self transition must retain changed clocks/resources as state"
                            .into(),
                    );
                }
                if edge.reset.is_some() {
                    return Err("hidden effect cannot reset a globally observable clock; augment latent clock state".into());
                }
                super::belief_qvi::combine_transition(
                    &mut flow.hidden_rates[edge.source][edge.destination],
                    &mut flow.hidden_wealth[edge.source][edge.destination],
                    rate,
                    reward,
                )?;
            }
        }
        Ok(())
    }
}
