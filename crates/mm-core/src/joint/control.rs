//! Shared order intents, delivered observations and physical execution semantics.
use super::market::{OrderKey, Owner};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegerAxis {
    pub lower: i64,
    pub upper: i64,
}
/// Shared effectiveness semantics for rollout and the continuous execution
/// compiler. A transport acknowledgement is not passed to this function.
pub fn apply_order_action(market: &mut super::market::Market, action: &Action) -> Result<bool> {
    match action {
        Action::Post {
            key,
            side,
            price,
            lots,
        } => {
            let (bid, ask) = market.best()?;
            if (*side == 1 && *price >= ask) || (*side == -1 && *price <= bid) {
                return Ok(false);
            }
            market.post(key.clone(), *side, *price, *lots)?;
            Ok(true)
        }
        Action::Cancel { key } => {
            market.cancel(key);
            Ok(true)
        }
        Action::Amend {
            key,
            new_generation,
            price,
            total_lots,
        } => {
            let side = market
                .bids
                .values()
                .chain(market.asks.values())
                .flat_map(|l| &l.segments)
                .find_map(|s| match &s.owner {
                    super::market::Owner::Own(k) if k == key => Some(
                        if market.bids.values().any(|l| {
                            l.segments
                                .iter()
                                .any(|s| matches!(&s.owner,super::market::Owner::Own(k)if k==key))
                        }) {
                            1
                        } else {
                            -1
                        },
                    ),
                    _ => None,
                });
            let Some(side) = side else {
                return Ok(false);
            };
            let remaining = total_lots
                .checked_sub(market.cumulative(key.id)?)
                .ok_or("amend remaining overflow")?;
            let (bid, ask) = market.best()?;
            market.cancel(key);
            if remaining > 0 && !((side == 1 && *price >= ask) || (side == -1 && *price <= bid)) {
                market.post(
                    super::market::OrderKey {
                        id: key.id,
                        generation: *new_generation,
                    },
                    side,
                    *price,
                    remaining,
                )?;
            }
            Ok(true)
        }
        Action::Reduce { .. } => {
            Err("reduce effect requires joint physical inventory/cash state".into())
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reduction {
    pub market: super::market::Market,
    pub quantity: i64,
    pub cash_delta: f64,
    pub fills: Vec<super::wealth::FillLeg>,
}
/// Physical reduction shared by the simulator and continuous execution lift.
/// Own visible liquidity is excluded; unsupported exit depth is never filled at
/// mark. Errors leave the supplied market untouched.
pub fn sweep_reduce(
    source: &super::market::Market,
    inventory: i64,
    side: i8,
    lots: i64,
    limit: Option<i64>,
    money: &Money,
) -> Result<Reduction> {
    if ![-1, 1].contains(&side)
        || lots <= 0
        || limit.is_some_and(|p| p <= 0)
        || !money.tick_lot_value.is_finite()
        || money.tick_lot_value <= 0.0
        || !money.taker_fee.is_finite()
        || money.taker_fee < 0.0
    {
        return Err("invalid reduction terms".into());
    }
    let mut market = source.clone();
    if inventory == 0 || inventory.signum() == i64::from(side) {
        return Ok(Reduction {
            market,
            quantity: 0,
            cash_delta: 0.0,
            fills: Vec::new(),
        });
    }
    let mut left = lots.min(inventory.checked_abs().ok_or("inventory overflow")?);
    let book = if side == -1 {
        &mut market.bids
    } else {
        &mut market.asks
    };
    let prices: Vec<_> = if side == -1 {
        book.keys().rev().copied().collect()
    } else {
        book.keys().copied().collect()
    };
    let mut quantity = 0i64;
    let mut cash_delta = 0.0;
    let mut fills = Vec::new();
    for price in prices {
        if limit.is_some_and(|p| if side == -1 { price < p } else { price > p }) {
            break;
        }
        let level = book.get_mut(&price).ok_or("exit level disappeared")?;
        for segment in &mut level.segments {
            if matches!(segment.owner, Owner::External { .. }) {
                let take = left.min(segment.quantity);
                if take > 0 {
                    segment.quantity -= take;
                    left -= take;
                    quantity = quantity.checked_add(take).ok_or("exit quantity overflow")?;
                    let notional = price as f64 * take as f64 * money.tick_lot_value;
                    let fee = notional * money.taker_fee;
                    cash_delta -= f64::from(side) * notional + fee;
                    fills.push(super::wealth::FillLeg {
                        liquidity: Some(super::wealth::Liquidity::Taker),
                        price_axis: None,
                        fee_rate: None,
                        side,
                        lots: take,
                        price_ticks: price as f64,
                        fee,
                    });
                }
            }
            if left == 0 {
                break;
            }
        }
        level.segments.retain(|s| s.quantity > 0);
        if left == 0 {
            break;
        }
    }
    book.retain(|_, l| !l.segments.is_empty());
    if left > 0 && limit.is_none() {
        return Err("market exit reaches unknown depth".into());
    }
    if !cash_delta.is_finite() {
        return Err("exit cash overflow".into());
    }
    Ok(Reduction {
        market,
        quantity,
        cash_delta,
        fills,
    })
}
