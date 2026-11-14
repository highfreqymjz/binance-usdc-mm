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
    /// Stable identity used by offline latency calibration plans.
    pub id: String,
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
    /// Largest money difference between the self-financing ledger sum of
    /// a settlement (or reduce) and the destination's booked cash that is
    /// taken as floating-point rounding. Declared by the lift, finite,
    /// non-negative and below half the value of one tick on one lot, so a
    /// fill booked one tick off is never absorbed.
    pub cash_tolerance: f64,
}
impl Lift {
    pub fn attach(&self, flow: &mut FlowSpec) -> Result<()> {
        let n = self.states.len();
        if n == 0 || flow.hidden_rates.len() != n || flow.hidden_wealth.len() != n {
            return Err("delayed execution dimension mismatch".into());
        }
        self.budget.validate()?;
        if !self.cash_tolerance.is_finite()
            || self.cash_tolerance < 0.0
            || self.cash_tolerance >= self.wealth.tick_lot_value / 2.0
        {
            return Err(
                "settlement cash tolerance must be finite, non-negative and below half a tick-lot value"
                    .into(),
            );
        }
        let tolerance = self.cash_tolerance;
        // A NaN difference is never within tolerance.
        let agrees = |a: f64, b: f64| (a - b).abs() <= tolerance;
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
                        || !agrees(source.cash + result.cash_delta, destination.cash)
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
                    // Same cash law as the reward (wealth.rs):
                    //   cash' = cash + settled - sum (side*lots + fee_rate*lots) u p - fee.
                    // A leg priced off a state coordinate (price_axis) has a
                    // state-dependent cash change that a constant booked cash
                    // cannot represent, so it is refused here.
                    let mut inventory = source.inventory;
                    let mut account_cash = source.cash + cash;
                    for fill in fills {
                        if fill.price_axis.is_some() {
                            return Err(
                                "settlement leg priced off a coordinate has no constant cash"
                                    .into(),
                            );
                        }
                        inventory = inventory
                            .checked_add(
                                i64::from(fill.side)
                                    .checked_mul(fill.lots)
                                    .ok_or("settlement inventory overflow")?,
                            )
                            .ok_or("settlement inventory overflow")?;
                        account_cash -= (f64::from(fill.side) + fill.fee_rate.unwrap_or(0.0))
                            * fill.lots as f64
                            * fill.price_ticks
                            * self.wealth.tick_lot_value
                            + fill.fee;
                    }
                    if inventory != destination.inventory || !agrees(account_cash, destination.cash)
                    {
                        return Err("execution settlement violates self-financing ledger".into());
                    }
                    value
                }
            };
            let rate = Affine {
                intercept: 0.0,
                coefficients: vec![0.0; self.dimension],
                nonlinear: vec![Nonlinear::Hazard {
                    id: edge.id.clone(),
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
#[cfg(test)]
mod tests {
    use super::*;

    fn market() -> Market {
        serde_json::from_value(serde_json::json!({
            "time": 0.0, "bids": {}, "asks": {}, "bid_floor": 0, "ask_ceiling": 0,
            "reference": 100.0, "mark_price": 100.0, "fills": [], "trades": {}
        }))
        .unwrap()
    }
    fn state(inventory: i64, cash: f64) -> LatentExecution {
        LatentExecution {
            market: market(),
            inventory,
            cash,
            delivered_inventory: 0,
            delivered_cash: 0.0,
        }
    }
    /// One sell of one lot at 0.2 ticks from 0.1 cash: in f64 the ledger
    /// sum is 0.30000000000000004, the destination books 0.3.
    fn lift(destination_cash: f64) -> Lift {
        Lift {
            source_mode: 0,
            destination_mode: 0,
            states: vec![state(1, 0.1), state(0, destination_cash)],
            edges: vec![Edge {
                id: "test-match-private".into(),
                source: 0,
                destination: 1,
                clock: Clock::MatchPrivate,
                hazard: Hazard {
                    knots: vec![0.0],
                    log_rates: vec![0.0],
                    coefficients: vec![],
                },
                age_axis: 0,
                features: vec![],
                effect: Effect::Settlement {
                    fills: vec![FillLeg {
                        liquidity: None,
                        price_axis: None,
                        fee_rate: None,
                        side: -1,
                        lots: 1,
                        price_ticks: 0.2,
                        fee: 0.0,
                    }],
                    cash: 0.0,
                },
                received_label: Some("fill".into()),
                reset: Some(Reset {
                    couplings: vec![],
                    mode: 0,
                    scale: vec![1.0],
                    shift: vec![0.0],
                }),
            }],
            wealth: LinearWealth {
                tick_lot_value: 1.0,
                mark_axis: 0,
                inventory: vec![vec![1, 0]],
            },
            dimension: 1,
            budget: Budget {
                events: 1,
                states: 2,
                iterations: 1,
                tolerance: 0.1,
            },
            cash_tolerance: 1e-9,
        }
    }
    fn flow() -> FlowSpec {
        let zero = Affine {
            intercept: 0.0,
            coefficients: vec![0.0],
            nonlinear: vec![],
        };
        FlowSpec {
            scheduled: None,
            id: "keep".into(),
            plan: Default::default(),
            hidden_rates: vec![vec![zero.clone(); 2]; 2],
            hidden_wealth: vec![vec![zero.clone(); 2]; 2],
            drift: vec![zero.clone()],
            variance: vec![zero.clone()],
            wealth_rate: vec![zero.clone(); 2],
            observations: vec![],
        }
    }

    #[test]
    fn settlement_cash_is_compared_within_the_declared_tolerance() {
        // Rounding of the f64 sum is not a ledger violation.
        lift(0.3).attach(&mut flow()).unwrap();
        // A difference beyond the tolerance is.
        let refused = lift(0.3 + 1e-6).attach(&mut flow()).unwrap_err();
        assert!(refused.contains("self-financing"), "{refused}");
        // The tolerance is declared, finite, and below half a tick-lot value.
        for tolerance in [f64::NAN, -1e-9, 0.5] {
            let mut invalid = lift(0.3);
            invalid.cash_tolerance = tolerance;
            assert!(invalid.attach(&mut flow()).is_err(), "{tolerance}");
        }
    }

    /// The ledger check must use the same cash law as the reward
    /// (wealth.rs): cash change = -(side*lots + fee_rate*lots)*u*price - fee.
    /// Buying 1 lot at 100 ticks, u = 0.01, fee_rate 0.0004 costs 1.0004; a
    /// destination booked without the proportional fee (-1.0) disagrees with
    /// the value function and must be refused. A leg priced off a state
    /// coordinate has no constant cash to compare and is refused too.
    #[test]
    fn settlement_check_includes_proportional_fees_and_refuses_coordinate_prices() {
        let make = |destination_cash: f64, price_axis: Option<usize>| {
            let mut l = lift(0.0);
            l.states = vec![state(0, 10.0), state(1, destination_cash)];
            l.wealth = LinearWealth {
                tick_lot_value: 0.01,
                mark_axis: 0,
                inventory: vec![vec![0, 1]],
            };
            l.edges[0].effect = Effect::Settlement {
                fills: vec![FillLeg {
                    liquidity: None,
                    price_axis,
                    fee_rate: Some(0.0004),
                    side: 1,
                    lots: 1,
                    price_ticks: 100.0,
                    fee: 0.0,
                }],
                cash: 0.0,
            };
            l
        };
        make(10.0 - 1.0004, None).attach(&mut flow()).unwrap();
        assert!(make(10.0 - 1.0, None).attach(&mut flow()).is_err());
        assert!(make(10.0 - 1.0004, Some(0)).attach(&mut flow()).is_err());
    }
}
