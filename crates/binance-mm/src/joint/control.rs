//! Common-path joint stochastic control, executable continuations and finite
//! Bellman reference. Search gaps are unknown until the stated finite domain
//! has been exhausted; no concavity assumption or unproved pruning is used.
use super::{
    Budget,
    inference::{Belief, HiddenModel, Hypothesis},
    latency::{Clock, LatencyModel},
    market::{Market, OrderKey, Owner},
    numeric::{Random, positive_mass},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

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
        let mut seen = BTreeSet::new();
        for c in &self.commands {
            super::compute::checkpoint()?;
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
pub struct Money {
    /// One price tick times one quantity lot, expressed in settlement currency.
    pub tick_lot_value: f64,
    pub maker_fee: f64,
    pub taker_fee: f64,
    pub operating_cost_per_second: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarginTier {
    pub floor: f64,
    pub cap: f64,
    pub rate: f64,
    pub cumulative: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Constraints {
    pub max_absolute_inventory: i64,
    pub max_live_orders: usize,
    pub protected_wealth: f64,
    pub tail_alpha: f64,
    pub remaining_tail_budget: f64,
    pub isolated_equity: f64,
    pub initial_margin_rate: f64,
    pub margin_tiers: Vec<MarginTier>,
    pub maximum_requests: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Funding {
    pub time: f64,
    pub rates: Vec<(f64, f64)>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForecastSupport {
    pub minimum_spread_ticks: i64,
    pub maximum_spread_ticks: i64,
    pub maximum_order_lots: i64,
    pub maximum_inventory_lots: i64,
    pub minimum_reference: f64,
    pub maximum_reference: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Simulation {
    pub horizon: f64,
    pub continuation_end: f64,
    pub resolution_end: f64,
    pub initial_inventory: i64,
    pub initial_cash: f64,
    /// Facts already delivered at the decision boundary; identical across hypotheses.
    pub initial_delivered: Delivered,
    pub money: Money,
    pub constraints: Constraints,
    pub latency: Vec<LatencyModel>,
    pub latency_features: Vec<Vec<f64>>,
    pub funding: Vec<Funding>,
    /// Continuing operation subtracts g*elapsed; None means a finite session.
    pub average_reward_rate: Option<f64>,
    #[serde(default)]
    pub support: Option<ForecastSupport>,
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
    pub market_source_time: f64,
    #[serde(default)]
    pub order_views: BTreeMap<u64, OrderView>,
    #[serde(default)]
    pub command_results: BTreeMap<u64, bool>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderView {
    pub id: u64,
    pub generation: u64,
    pub source_time: f64,
    pub total: i64,
    pub terminal: bool,
}
impl Delivered {
    pub fn merge_ack(&mut self, id: u64, success: bool, view: Option<OrderView>) -> Result<()> {
        if !self.time.is_finite() {
            return Err("invalid delivered clock".into());
        }
        if self
            .command_results
            .get(&id)
            .is_some_and(|old| *old != success)
        {
            return Err("conflicting command ACK evidence".into());
        }
        if let Some(v) = &view
            && (!v.source_time.is_finite() || v.source_time > self.time || v.total < 0)
        {
            return Err("invalid order ACK view".into());
        }
        self.acknowledged.insert(id);
        self.command_results.insert(id, success);
        if success && let Some(v) = view {
            let newer = self.order_views.get(&v.id).is_none_or(|old| {
                (v.generation > old.generation)
                    || (v.generation == old.generation && v.source_time >= old.source_time)
            });
            if newer {
                let filled = self.cumulative_fills.get(&v.id).copied().unwrap_or(0);
                self.remaining.insert(
                    v.id,
                    if v.terminal {
                        0
                    } else {
                        v.total.saturating_sub(filled).max(0)
                    },
                );
                self.order_views.insert(v.id, v);
            }
        }
        Ok(())
    }
    pub fn merge_private(
        &mut self,
        side: i8,
        quantity: i64,
        cash_delta: f64,
        id: u64,
    ) -> Result<()> {
        if ![-1, 1].contains(&side) || quantity < 0 || !cash_delta.is_finite() {
            return Err("invalid private delivery".into());
        }
        let position = self
            .inventory
            .checked_add(
                i64::from(side)
                    .checked_mul(quantity)
                    .ok_or("private position overflow")?,
            )
            .ok_or("private position overflow")?;
        let cash = self.cash + cash_delta;
        if !cash.is_finite() {
            return Err("private cash overflow".into());
        }
        let cumulative = self
            .cumulative_fills
            .get(&id)
            .copied()
            .unwrap_or(0)
            .checked_add(quantity)
            .ok_or("delivered fill overflow")?;
        self.inventory = position;
        self.cash = cash;
        if id != u64::MAX {
            self.cumulative_fills.insert(id, cumulative);
            if let Some(view) = self.order_views.get(&id) {
                self.remaining.insert(
                    id,
                    if view.terminal {
                        0
                    } else {
                        view.total.saturating_sub(cumulative).max(0)
                    },
                );
            } else if let Some(remaining) = self.remaining.get_mut(&id) {
                *remaining = remaining.saturating_sub(quantity).max(0);
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone)]
pub struct Decision {
    pub plan: Plan,
    pub next_review: Option<f64>,
}
/// Policies receive only delivered information, never hidden queue positions,
/// future paths or truth inventory before private messages arrive.
pub trait Policy {
    fn decide(&mut self, state: &Delivered) -> Result<Decision>;
}
impl<F: FnMut(&Delivered) -> Result<Decision>> Policy for F {
    fn decide(&mut self, s: &Delivered) -> Result<Decision> {
        self(s)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathValue {
    pub wealth_delta: f64,
    pub continuation_value: f64,
    pub objective: f64,
    pub maximum_loss: f64,
    pub minimum_margin_headroom: f64,
    pub requests: usize,
    pub fills: BTreeMap<u64, i64>,
    pub inventory_at_horizon: i64,
    pub conditional_markout: BTreeMap<u64, f64>,
}
#[derive(Debug, Clone)]
enum Scheduled {
    Effective {
        command: Command,
        sent_at: f64,
    },
    Ack {
        id: u64,
        success: bool,
        order: Option<OrderView>,
    },
    Public(Market),
    Private {
        side: i8,
        quantity: i64,
        cash_delta: f64,
        id: u64,
    },
}
#[derive(Debug, Clone)]
struct Due {
    time: f64,
    sequence: u64,
    event: Scheduled,
}
struct World<'a> {
    h: Hypothesis,
    config: &'a Simulation,
    budget: &'a Budget,
    inventory: i64,
    cash: f64,
    initial_wealth: f64,
    delivered: Delivered,
    due: Vec<Due>,
    waiting: Vec<Command>,
    submitted: BTreeSet<u64>,
    command_history: Vec<Command>,
    used_order_ids: BTreeSet<u64>,
    ack: BTreeMap<u64, bool>,
    market_rng: Random,
    queue_rng: Random,
    latency_rng: Random,
    sequence: u64,
    requests: usize,
    maximum_loss: f64,
    minimum_margin: f64,
    fill_cursor: usize,
    terminal: bool,
}
impl Simulation {
    pub fn validate(&self, model: &HiddenModel, start: f64) -> Result<()> {
        if self.initial_delivered.time > start
            || !self.initial_delivered.time.is_finite()
            || self.initial_delivered.market_source_time > start
            || self.initial_delivered.inventory != self.initial_inventory
            || self.initial_delivered.cash != self.initial_cash
        {
            return Err("initial policy information must match delivered account facts".into());
        }
        let m = &self.money;
        let c = &self.constraints;
        if [
            self.horizon,
            self.continuation_end,
            self.resolution_end,
            self.initial_cash,
            m.tick_lot_value,
            m.maker_fee,
            m.taker_fee,
            m.operating_cost_per_second,
            c.protected_wealth,
            c.tail_alpha,
            c.remaining_tail_budget,
            c.isolated_equity,
            c.initial_margin_rate,
        ]
        .iter()
        .any(|x| !x.is_finite())
            || self.horizon <= start
            || self.continuation_end < self.horizon
            || self.resolution_end <= self.continuation_end
            || m.tick_lot_value <= 0.0
            || m.taker_fee < 0.0
            || m.operating_cost_per_second < 0.0
            || c.max_absolute_inventory <= 0
            || c.max_live_orders == 0
            || c.maximum_requests == 0
            || !(0.0..1.0).contains(&c.tail_alpha)
            || c.remaining_tail_budget < 0.0
            || c.isolated_equity < 0.0
            || c.initial_margin_rate <= 0.0
            || self.latency.len() != model.parameters.len()
            || self.latency_features.len() != self.latency.len()
            || self.average_reward_rate.is_some_and(|g| !g.is_finite())
        {
            return Err("invalid simulation/risk contract".into());
        }
        let mut floor = 0.0;
        for tier in &c.margin_tiers {
            super::compute::checkpoint()?;
            if [tier.floor, tier.cap, tier.rate, tier.cumulative]
                .iter()
                .any(|x| !x.is_finite())
                || tier.floor != floor
                || tier.cap <= floor
                || tier.rate < 0.0
                || tier.cumulative < 0.0
            {
                return Err("invalid simulated margin schedule".into());
            }
            floor = tier.cap;
        }
        if c.margin_tiers.is_empty() {
            return Err("missing actual margin tiers".into());
        }
        for l in &self.latency {
            super::compute::checkpoint()?;
            l.validate()?;
        }
        let mut last = start;
        for f in &self.funding {
            super::compute::checkpoint()?;
            if !f.time.is_finite() || f.time <= last || f.rates.iter().any(|(r, _)| !r.is_finite())
            {
                return Err("invalid funding settlement schedule".into());
            }
            positive_mass(&f.rates.iter().map(|x| x.1).collect::<Vec<_>>())?;
            last = f.time;
        }
        Ok(())
    }
}
pub fn observed(m: &Market, inventory: i64, cash: f64) -> Result<Delivered> {
    let mut remaining = BTreeMap::new();
    for l in m.bids.values().chain(m.asks.values()) {
        super::compute::checkpoint()?;
        for s in &l.segments {
            super::compute::checkpoint()?;
            if let Owner::Own(k) = &s.owner {
                *remaining.entry(k.id).or_insert(0_i64) += s.quantity;
            }
        }
    }
    Ok(Delivered {
        time: m.time,
        bids: m
            .bids
            .iter()
            .map(|(p, l)| Ok((*p, l.quantity()?)))
            .collect::<Result<_>>()?,
        asks: m
            .asks
            .iter()
            .map(|(p, l)| Ok((*p, l.quantity()?)))
            .collect::<Result<_>>()?,
        reference: m.reference,
        inventory,
        cash,
        remaining,
        acknowledged: BTreeSet::new(),
        cumulative_fills: BTreeMap::new(),
        market_source_time: m.time,
        order_views: BTreeMap::new(),
        command_results: BTreeMap::new(),
    })
}
impl<'a> World<'a> {
    fn delay(&mut self, clock: Clock) -> Result<f64> {
        let i = self.h.parameter;
        self.config.latency[i].get(clock)?.sample(
            0.0,
            &self.config.latency_features[i],
            &mut self.latency_rng,
        )
    }
    fn enqueue(&mut self, time: f64, event: Scheduled) -> Result<()> {
        if !time.is_finite() || time < self.h.market.time {
            return Err("invalid scheduled delivery".into());
        }
        if self.due.len() >= self.budget.events {
            return Err("delivery queue capacity exceeded".into());
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("delivery sequence overflow")?;
        self.due.push(Due {
            time,
            sequence: self.sequence,
            event,
        });
        Ok(())
    }
    fn submit(&mut self, plan: Plan) -> Result<()> {
        plan.validate()?;
        for c in plan.commands {
            super::compute::checkpoint()?;
            if !self.submitted.insert(c.id) {
                return Err("reused command id in continuation policy".into());
            }
            self.command_history.push(c.clone());
            self.waiting.push(c);
        }
        self.dispatch()
    }
    fn dispatch(&mut self) -> Result<()> {
        let waiting = std::mem::take(&mut self.waiting);
        for c in waiting {
            super::compute::checkpoint()?;
            if c.after_ack
                .iter()
                .any(|id| self.ack.get(id) == Some(&false))
            {
                self.ack.insert(c.id, false);
                continue;
            }
            if !c.after_ack.iter().all(|id| self.ack.get(id) == Some(&true)) {
                self.waiting.push(c);
                continue;
            }
            self.requests += 1;
            if self.requests > self.config.constraints.maximum_requests {
                return Err("request capacity exceeded on execution prefix".into());
            }
            let transport = self.delay(Clock::DurableIntent)? + self.delay(Clock::SocketQueue)?;
            let sent_at = self.h.market.time + transport;
            let effective = sent_at + self.delay(Clock::SendEffective)?;
            self.enqueue(
                effective,
                Scheduled::Effective {
                    command: c,
                    sent_at,
                },
            )?;
        }
        Ok(())
    }
    fn mark_wealth(&self) -> Result<f64> {
        Ok(self.cash
            + self.inventory as f64 * self.h.market.mark_price * self.config.money.tick_lot_value)
    }
    fn close_wealth(&self) -> Result<f64> {
        let gross = self.h.market.close_cash(self.inventory)? * self.config.money.tick_lot_value;
        Ok(self.cash + gross - gross.abs() * self.config.money.taker_fee)
    }
    fn risk(&mut self) -> Result<()> {
        if let Some(s) = &self.config.support {
            let (b, a) = self.h.market.best()?;
            if a - b < s.minimum_spread_ticks
                || a - b > s.maximum_spread_ticks
                || self.h.market.reference < s.minimum_reference
                || self.h.market.reference > s.maximum_reference
                || self.inventory.checked_abs().ok_or("inventory overflow")?
                    > s.maximum_inventory_lots
                || self
                    .h
                    .market
                    .bids
                    .values()
                    .chain(self.h.market.asks.values())
                    .flat_map(|l| &l.segments)
                    .any(|segment| {
                        matches!(segment.owner, Owner::Own(_))
                            && segment.quantity > s.maximum_order_lots
                    })
            {
                return Err("forecast left calibrated support".into());
            }
        }
        let c = &self.config.constraints;
        let unit = self.config.money.tick_lot_value;
        let plan = Plan {
            commands: self.command_history.clone(),
        };
        let mut initial = super::reachability::initial(&self.h.market, self.inventory, &plan)?;
        for (i, command) in plan.commands.iter().enumerate() {
            initial.commands[i] = if let Some(ok) = self.ack.get(&command.id) {
                if *ok {
                    super::reachability::Status::Success
                } else {
                    super::reachability::Status::Rejected
                }
            } else if let Some(success) = self.due.iter().find_map(|d| match d.event {
                Scheduled::Ack { id, success, .. } if id == command.id => Some(success),
                _ => None,
            }) {
                if success {
                    super::reachability::Status::SuccessAwaitAck
                } else {
                    super::reachability::Status::RejectAwaitAck
                }
            } else {
                super::reachability::Status::Pending
            };
        }
        let reachable = super::reachability::enumerate(initial, &plan, self.budget, |state| {
            if state.inventory < -c.max_absolute_inventory
                || state.inventory > c.max_absolute_inventory
                || state.live.len() > c.max_live_orders
            {
                return Err("reachable prefix exceeds exposure/order constraint".into());
            }
            Ok(())
        })?;
        let lo = reachable.lower_inventory;
        let hi = reachable.upper_inventory;
        let wealth = self.mark_wealth()?;
        let close = self.close_wealth()?;
        self.maximum_loss = self.maximum_loss.max((c.protected_wealth - close).max(0.0));
        let price = self.h.market.mark_price * unit;
        let notional = self.inventory.unsigned_abs() as f64 * price;
        let tier = c
            .margin_tiers
            .iter()
            .find(|b| notional >= b.floor && notional < b.cap)
            .ok_or("position beyond margin tier support")?;
        let maintenance = (notional * tier.rate - tier.cumulative).max(0.0);
        let exit_need = (wealth - close).max(0.0);
        let equity = c.isolated_equity + wealth - self.initial_wealth;
        let initial_required =
            (lo.unsigned_abs().max(hi.unsigned_abs()) as f64 * price) * c.initial_margin_rate;
        let headroom = (equity - maintenance - exit_need).min(equity - initial_required);
        self.minimum_margin = self.minimum_margin.min(headroom);
        if headroom < 0.0 {
            return Err("simulated prefix violates isolated margin/exit requirement".into());
        }
        Ok(())
    }
    fn find_order(&self, key: &OrderKey) -> Option<(i8, i64)> {
        for (side, book) in [(1, &self.h.market.bids), (-1, &self.h.market.asks)] {
            for (p, l) in book {
                if l.segments
                    .iter()
                    .any(|s| matches!(&s.owner,Owner::Own(k)if k==key))
                {
                    return Some((side, *p));
                }
            }
        }
        None
    }
    fn filled_id(&self, id: u64) -> Result<i64> {
        self.h
            .market
            .fills
            .iter()
            .filter(|f| f.key.id == id)
            .try_fold(0_i64, |n, f| {
                n.checked_add(f.quantity)
                    .ok_or("fill quantity overflow".into())
            })
    }
    fn apply_fills(&mut self) -> Result<()> {
        let fresh = self.h.market.fills[self.fill_cursor..].to_vec();
        self.fill_cursor = self.h.market.fills.len();
        for f in fresh {
            super::compute::checkpoint()?;
            let signed = i64::from(f.side)
                .checked_mul(f.quantity)
                .ok_or("fill overflow")?;
            let gross = f.price as f64 * f.quantity as f64 * self.config.money.tick_lot_value;
            let cash_delta = -f64::from(f.side) * gross - gross * self.config.money.maker_fee;
            self.inventory = self
                .inventory
                .checked_add(signed)
                .ok_or("inventory overflow")?;
            self.cash += cash_delta;
            let time = self.h.market.time + self.delay(Clock::MatchPrivate)?;
            self.enqueue(
                time,
                Scheduled::Private {
                    side: f.side,
                    quantity: f.quantity,
                    cash_delta,
                    id: f.key.id,
                },
            )?;
        }
        Ok(())
    }
    fn reduce(&mut self, side: i8, lots: i64, limit: Option<i64>) -> Result<()> {
        if self.inventory == 0 || self.inventory.signum() == i64::from(side) {
            return Ok(());
        }
        let mut left = lots.min(self.inventory.checked_abs().ok_or("inventory overflow")?);
        let book = if side == -1 {
            &mut self.h.market.bids
        } else {
            &mut self.h.market.asks
        };
        let prices: Vec<i64> = if side == -1 {
            book.keys().rev().copied().collect()
        } else {
            book.keys().copied().collect()
        };
        let mut quantity = 0_i64;
        let mut gross = 0.0;
        for price in prices {
            super::compute::checkpoint()?;
            if limit.is_some_and(|p| if side == -1 { price < p } else { price > p }) {
                break;
            }
            let l = book.get_mut(&price).ok_or("missing exit level")?;
            for s in &mut l.segments {
                super::compute::checkpoint()?;
                if matches!(s.owner, Owner::External { .. }) {
                    let n = left.min(s.quantity);
                    s.quantity -= n;
                    left -= n;
                    quantity += n;
                    gross += price as f64 * n as f64 * self.config.money.tick_lot_value;
                }
                if left == 0 {
                    break;
                }
            }
            l.segments.retain(|s| s.quantity > 0);
            if left == 0 {
                break;
            }
        }
        book.retain(|_, l| !l.segments.is_empty());
        if left > 0 && limit.is_none() {
            return Err("market exit reaches unknown depth".into());
        }
        self.inventory = self
            .inventory
            .checked_add(i64::from(side) * quantity)
            .ok_or("exit inventory overflow")?;
        let cash_delta = -f64::from(side) * gross - gross * self.config.money.taker_fee;
        self.cash += cash_delta;
        let time = self.h.market.time + self.delay(Clock::MatchPrivate)?;
        self.enqueue(
            time,
            Scheduled::Private {
                side,
                quantity,
                cash_delta,
                id: u64::MAX,
            },
        )?;
        Ok(())
    }
    fn execute(&mut self, c: Command, sent_at: f64) -> Result<()> {
        let cancel_generation = if let Action::Cancel { key } = &c.action {
            self.h
                .market
                .bids
                .values()
                .chain(self.h.market.asks.values())
                .flat_map(|l| &l.segments)
                .filter_map(|s| {
                    if let Owner::Own(k) = &s.owner {
                        if k.id == key.id {
                            Some(k.generation)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .max()
                .unwrap_or(key.generation)
        } else {
            0
        };
        let success = match &c.action {
            Action::Post {
                key,
                side,
                price,
                lots,
            } => {
                let (b, a) = self.h.market.best()?;
                if self.used_order_ids.contains(&key.id)
                    || (*side == 1 && *price >= a)
                    || (*side == -1 && *price <= b)
                {
                    false
                } else {
                    self.h.market.post(key.clone(), *side, *price, *lots)?;
                    self.used_order_ids.insert(key.id);
                    true
                }
            }
            Action::Cancel { key } => {
                self.h.market.cancel_identity(key.id)?;
                true
            }
            Action::Amend {
                key,
                new_generation,
                price,
                total_lots,
            } => {
                if let Some((side, _)) = self.find_order(key) {
                    let remaining = total_lots - self.filled_id(key.id)?;
                    let (b, a) = self.h.market.best()?;
                    if remaining <= 0 || (side == 1 && *price >= a) || (side == -1 && *price <= b) {
                        self.h.market.cancel(key);
                        true
                    } else {
                        self.h.market.cancel(key);
                        self.h.market.post(
                            OrderKey {
                                id: key.id,
                                generation: *new_generation,
                            },
                            side,
                            *price,
                            remaining,
                        )?;
                        true
                    }
                } else {
                    false
                }
            }
            Action::Reduce { side, lots, limit } => {
                self.reduce(*side, *lots, *limit)?;
                true
            }
        };
        // ACK cannot prove success before the effective outcome exists. Separate
        // send-to-ACK fitting is conditionally sampled given elapsed effective age.
        let i = self.h.parameter;
        let ack_age = self.config.latency[i].get(Clock::SendAck)?.sample(
            self.h.market.time - sent_at,
            &self.config.latency_features[i],
            &mut self.latency_rng,
        )?;
        let order = if success {
            match &c.action {
                Action::Post { key, lots, .. } => Some(OrderView {
                    id: key.id,
                    generation: key.generation,
                    source_time: self.h.market.time,
                    total: *lots,
                    terminal: false,
                }),
                Action::Amend {
                    key,
                    new_generation,
                    total_lots,
                    ..
                } => Some(OrderView {
                    id: key.id,
                    generation: *new_generation,
                    source_time: self.h.market.time,
                    total: *total_lots,
                    terminal: self.h.market.remaining(&OrderKey {
                        id: key.id,
                        generation: *new_generation,
                    }) == 0,
                }),
                Action::Cancel { key } => Some(OrderView {
                    id: key.id,
                    generation: cancel_generation,
                    source_time: self.h.market.time,
                    total: self.filled_id(key.id)?,
                    terminal: true,
                }),
                Action::Reduce { .. } => None,
            }
        } else {
            None
        };
        self.enqueue(
            sent_at + ack_age,
            Scheduled::Ack {
                id: c.id,
                success,
                order,
            },
        )?;
        let public_time = self.h.market.time + self.delay(Clock::MarketPublic)?;
        self.enqueue(public_time, Scheduled::Public(self.h.market.clone()))?;
        Ok(())
    }
    fn process_due(&mut self) -> Result<()> {
        self.due
            .sort_by(|a, b| a.time.total_cmp(&b.time).then(a.sequence.cmp(&b.sequence)));
        while self
            .due
            .first()
            .is_some_and(|d| d.time <= self.h.market.time)
        {
            super::compute::checkpoint()?;
            let event = self.due.remove(0).event;
            match event {
                Scheduled::Effective { command, sent_at } => self.execute(command, sent_at)?,
                Scheduled::Ack { id, success, order } => {
                    self.ack.insert(id, success);
                    self.delivered.time = self.h.market.time;
                    self.delivered.merge_ack(id, success, order)?;
                    self.dispatch()?;
                }
                Scheduled::Public(m) => {
                    if m.time < self.delivered.market_source_time {
                        continue;
                    }
                    self.delivered.market_source_time = m.time;
                    let view = observed(&m, self.delivered.inventory, self.delivered.cash)?;
                    self.delivered.bids = view.bids;
                    self.delivered.asks = view.asks;
                    self.delivered.reference = view.reference;
                }
                Scheduled::Private {
                    side,
                    quantity,
                    cash_delta,
                    id,
                } => {
                    self.delivered
                        .merge_private(side, quantity, cash_delta, id)?;
                }
            }
            self.due
                .sort_by(|a, b| a.time.total_cmp(&b.time).then(a.sequence.cmp(&b.sequence)));
            self.risk()?;
        }
        Ok(())
    }
    fn terminal_cancel(&mut self) -> Result<()> {
        let keys: Vec<_> = self
            .h
            .market
            .bids
            .values()
            .chain(self.h.market.asks.values())
            .flat_map(|l| &l.segments)
            .filter_map(|s| {
                if let Owner::Own(k) = &s.owner {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        for key in keys {
            super::compute::checkpoint()?;
            let already=self.due.iter().any(|d|matches!(&d.event,Scheduled::Effective { command: Command{action:Action::Cancel{key:k},..}, .. }if k==&key));
            if !already {
                let id = self
                    .submitted
                    .iter()
                    .next_back()
                    .copied()
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or("terminal command id overflow")?;
                self.submit(Plan {
                    commands: vec![Command {
                        id,
                        after_ack: vec![],
                        action: Action::Cancel { key },
                    }],
                })?;
            }
        }
        Ok(())
    }
}

/// Full continuation follows a supplied observation-adapted policy, then resolves
/// outstanding commands and cancels before final book-walk liquidation. A time
/// budget cannot silently turn unresolved orders or inventory into zero.
pub fn rollout(
    model: &HiddenModel,
    hypothesis: &Hypothesis,
    initial: Plan,
    config: &Simulation,
    policy: &mut impl Policy,
    seed: u64,
    budget: &Budget,
) -> Result<PathValue> {
    model.validate(budget)?;
    config.validate(model, hypothesis.market.time)?;
    let start = hypothesis.market.time;
    let initial_wealth = config.initial_cash
        + config.initial_inventory as f64
            * hypothesis.market.mark_price
            * config.money.tick_lot_value;
    let mut w = World {
        h: hypothesis.clone(),
        config,
        budget,
        inventory: config.initial_inventory,
        cash: config.initial_cash,
        initial_wealth,
        delivered: config.initial_delivered.clone(),
        due: vec![],
        waiting: vec![],
        submitted: BTreeSet::new(),
        command_history: Vec::new(),
        used_order_ids: hypothesis
            .market
            .bids
            .values()
            .chain(hypothesis.market.asks.values())
            .flat_map(|l| &l.segments)
            .filter_map(|s| {
                if let Owner::Own(k) = &s.owner {
                    Some(k.id)
                } else {
                    None
                }
            })
            .chain(hypothesis.market.fills.iter().map(|f| f.key.id))
            .chain(config.initial_delivered.remaining.keys().copied())
            .chain(config.initial_delivered.cumulative_fills.keys().copied())
            .collect(),
        ack: BTreeMap::new(),
        market_rng: Random::new(seed),
        queue_rng: Random::new(seed ^ 0x72aa491c),
        latency_rng: Random::new(seed ^ 0xa930fd4c),
        sequence: 0,
        requests: 0,
        maximum_loss: 0.0,
        minimum_margin: f64::INFINITY,
        fill_cursor: hypothesis.market.fills.len(),
        terminal: false,
    };
    w.submit(initial)?;
    w.risk()?;
    let mut next_review = Some(config.horizon);
    let mut horizon_wealth = None;
    let mut horizon_inventory = 0;
    let mut funding_index = 0;
    let mut funding_rng = Random::new(seed ^ 0x77ab210e);
    for _ in 0..budget.events {
        super::compute::checkpoint()?;
        if w.h.market.time >= config.horizon && horizon_wealth.is_none() {
            horizon_wealth = Some(w.mark_wealth()?);
            horizon_inventory = w.inventory;
        }
        if w.h.market.time >= config.continuation_end {
            w.terminal = true;
            w.terminal_cancel()?;
        }
        if w.terminal
            && w.waiting.is_empty()
            && !w.due.iter().any(|d| {
                matches!(
                    d.event,
                    Scheduled::Effective { .. } | Scheduled::Ack { .. } | Scheduled::Private { .. }
                )
            })
        {
            // With all venue commands resolved, execution of the close is still
            // delayed. Schedule a reduce request and continue the same event path.
            if w.inventory != 0 {
                let id = w
                    .submitted
                    .iter()
                    .next_back()
                    .copied()
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or("exit command id overflow")?;
                w.submit(Plan {
                    commands: vec![Command {
                        id,
                        after_ack: vec![],
                        action: Action::Reduce {
                            side: if w.inventory > 0 { -1 } else { 1 },
                            lots: w.inventory.checked_abs().ok_or("inventory overflow")?,
                            limit: None,
                        },
                    }],
                })?;
            } else {
                break;
            }
        }
        if !w.terminal && next_review.is_some_and(|t| t <= w.h.market.time) {
            w.delivered.time = w.h.market.time;
            let decision = policy.decide(&w.delivered)?;
            if decision
                .next_review
                .is_some_and(|t| !t.is_finite() || t <= w.h.market.time)
            {
                return Err("policy review must advance local time".into());
            }
            next_review = decision.next_review;
            w.submit(decision.plan)?;
            w.risk()?;
        }
        let mut boundary = config
            .resolution_end
            .min(if w.h.market.time < config.horizon {
                config.horizon
            } else {
                config.resolution_end
            });
        if !w.terminal {
            boundary = boundary.min(config.continuation_end);
            if let Some(t) = next_review {
                boundary = boundary.min(t);
            }
        }
        if let Some(t) = w.due.iter().map(|d| d.time).min_by(f64::total_cmp) {
            boundary = boundary.min(t);
        }
        if let Some(f) = config.funding.get(funding_index) {
            boundary = boundary.min(f.time);
        }
        let before = w.h.market.time;
        if let Some(e) =
            super::inference::advance_kernel(model, &mut w.h, boundary, &mut w.market_rng, budget)?
        {
            let p = &model.parameters[w.h.parameter];
            w.h.market.time = e.time;
            let branches = w.h.market.event_branches_with_step(
                p.channels[e.channel].kind,
                &e.mark,
                p.channels[e.channel].price_step,
                &model.cancellations[w.h.parameter],
                budget,
            )?;
            let i = w
                .queue_rng
                .categorical(&branches.iter().map(|x| x.1).collect::<Vec<_>>())?;
            w.h.market = branches[i].0.clone();
            w.apply_fills()?;
            let public_time = w.h.market.time + w.delay(Clock::MarketPublic)?;
            w.enqueue(public_time, Scheduled::Public(w.h.market.clone()))?;
        } else {
            w.h.market.time = boundary;
        }
        w.cash -= (w.h.market.time - before) * config.money.operating_cost_per_second;
        if let Some(f) = config.funding.get(funding_index)
            && f.time <= w.h.market.time
        {
            let i = funding_rng.categorical(&f.rates.iter().map(|x| x.1).collect::<Vec<_>>())?;
            let cash = -w.inventory as f64
                * w.h.market.mark_price
                * config.money.tick_lot_value
                * f.rates[i].0;
            w.cash += cash;
            let time = w.h.market.time + w.delay(Clock::MatchPrivate)?;
            w.enqueue(
                time,
                Scheduled::Private {
                    side: 1,
                    quantity: 0,
                    cash_delta: cash,
                    id: u64::MAX,
                },
            )?;
            funding_index += 1;
        }
        w.process_due()?;
        w.risk()?;
        if w.h.market.time >= config.resolution_end {
            return Err("unresolved exit/command beyond continuation support".into());
        }
    }
    if !w.terminal
        || w.inventory != 0
        || !w.waiting.is_empty()
        || w.due.iter().any(|d| {
            matches!(
                d.event,
                Scheduled::Effective { .. } | Scheduled::Ack { .. } | Scheduled::Private { .. }
            )
        })
    {
        return Err("continuation event budget exhausted with unresolved exposure".into());
    }
    let horizon_wealth = horizon_wealth.ok_or("horizon not reached")?;
    let final_wealth = w.cash;
    let wealth_delta = horizon_wealth - initial_wealth;
    let continuation_value = final_wealth - horizon_wealth;
    let objective = wealth_delta + continuation_value
        - config.average_reward_rate.unwrap_or(0.0) * (w.h.market.time - start);
    let mut fills = BTreeMap::new();
    let mut markout = BTreeMap::new();
    let mut volume = BTreeMap::new();
    for f in &w.h.market.fills[hypothesis.market.fills.len()..] {
        super::compute::checkpoint()?;
        *fills.entry(f.key.id).or_insert(0_i64) += f.quantity;
        *markout.entry(f.key.id).or_insert(0.0) += f64::from(f.side)
            * (w.h.market.reference - f.price as f64)
            * f.quantity as f64
            * config.money.tick_lot_value;
        *volume.entry(f.key.id).or_insert(0_i64) += f.quantity;
    }
    for (id, v) in &mut markout {
        super::compute::checkpoint()?;
        *v /= volume[id] as f64;
    }
    Ok(PathValue {
        wealth_delta,
        continuation_value,
        objective,
        maximum_loss: w.maximum_loss,
        minimum_margin_headroom: w.minimum_margin,
        requests: w.requests,
        fills,
        inventory_at_horizon: horizon_inventory,
        conditional_markout: markout,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evaluation {
    pub mean: f64,
    pub standard_error: f64,
    pub worst_parameter_es: f64,
    pub minimum_margin_headroom: f64,
    pub samples: usize,
    pub fill_distribution: BTreeMap<u64, BTreeMap<i64, f64>>,
    #[serde(default)]
    pub seed_values: Vec<f64>,
    #[serde(default)]
    pub seeds: Vec<u64>,
}
pub fn evaluate(
    model: &HiddenModel,
    belief: &Belief,
    plan: &Plan,
    config: &Simulation,
    seeds: &[u64],
    mut policy_factory: impl FnMut() -> Box<dyn Policy>,
    budget: &Budget,
) -> Result<Evaluation> {
    belief.validate(model, budget)?;
    if seeds.len() < 2 || seeds.iter().copied().collect::<BTreeSet<_>>().len() != seeds.len() {
        return Err("at least two unique independent paths required for Monte Carlo error".into());
    }
    let mut mean = 0.0;
    let mut second = 0.0;
    let mut weights = 0.0;
    let mut minimum_margin = f64::INFINITY;
    let mut tail: BTreeMap<usize, Vec<(f64, f64)>> = BTreeMap::new();
    let mut paths = Vec::new();
    for h in &belief.hypotheses {
        super::compute::checkpoint()?;
        for seed in seeds {
            super::compute::checkpoint()?;
            let mut policy = policy_factory();
            let result = rollout(
                model,
                h,
                plan.clone(),
                config,
                &mut |s: &Delivered| policy.decide(s),
                *seed,
                budget,
            )?;
            let weight = h.weight / seeds.len() as f64;
            weights += weight;
            mean += weight * result.objective;
            second += weight * result.objective * result.objective;
            minimum_margin = minimum_margin.min(result.minimum_margin_headroom);
            tail.entry(h.parameter)
                .or_default()
                .push((result.maximum_loss, weight));
            paths.push((result, weight));
        }
    }
    if (weights - 1.0).abs() > budget.tolerance {
        return Err("belief probability is not normalized".into());
    }
    let mut worst_es = 0.0_f64;
    for losses in tail.values() {
        super::compute::checkpoint()?;
        worst_es = worst_es.max(crate::risk::expected_shortfall(
            losses,
            config.constraints.tail_alpha,
        )?);
    }
    let ids: BTreeSet<u64> = paths
        .iter()
        .flat_map(|(r, _)| r.fills.keys().copied())
        .collect();
    let mut fill_distribution = BTreeMap::new();
    for id in ids {
        super::compute::checkpoint()?;
        let mut law = BTreeMap::new();
        for (r, w) in &paths {
            super::compute::checkpoint()?;
            *law.entry(r.fills.get(&id).copied().unwrap_or(0))
                .or_insert(0.0) += w;
        }
        fill_distribution.insert(id, law);
    }
    // Same seed is shared across hypotheses: estimate sampling error from the
    // per-seed posterior mixture, not by pretending particles are independent.
    let mut seed_values = vec![0.0; seeds.len()];
    for (i, (r, w)) in paths.iter().enumerate() {
        super::compute::checkpoint()?;
        seed_values[i % seeds.len()] += r.objective * w * seeds.len() as f64;
    }
    let variance =
        seed_values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (seeds.len() - 1) as f64;
    if !second.is_finite() || !mean.is_finite() {
        return Err("objective overflow".into());
    }
    Ok(Evaluation {
        mean,
        standard_error: (variance / seeds.len() as f64).sqrt(),
        worst_parameter_es: worst_es,
        minimum_margin_headroom: minimum_margin,
        seed_values,
        seeds: seeds.to_vec(),
        samples: paths.len(),
        fill_distribution,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegerAxis {
    pub lower: i64,
    pub upper: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub point: Vec<i64>,
    pub value: f64,
    pub evaluated: u64,
    pub complete: bool,
    pub search_gap: Option<f64>,
    pub next_unsearched: Option<Vec<i64>>,
}
/// Full Cartesian integer search with an independently certified incumbent.
/// Axes can encode prices, quantities, action kinds, order counts, split/merge
/// and paired adjustments. Zero quantity encodes absence when legal for the axis.
pub fn anytime_search(
    axes: &[IntegerAxis],
    warm: &[i64],
    maximum_evaluations: u64,
    deadline: Duration,
    mut evaluate: impl FnMut(&[i64]) -> Result<Option<f64>>,
) -> Result<SearchResult> {
    if axes.is_empty()
        || axes.len() != warm.len()
        || maximum_evaluations == 0
        || deadline.is_zero()
        || axes
            .iter()
            .zip(warm)
            .any(|(a, w)| a.lower > a.upper || *w < a.lower || *w > a.upper)
    {
        return Err("invalid integer search contract".into());
    }
    let started = Instant::now();
    let value = evaluate(warm)?
        .filter(|v| v.is_finite())
        .ok_or("warm incumbent has not passed constraints")?;
    let mut result = SearchResult {
        point: warm.to_vec(),
        value,
        evaluated: 1,
        complete: false,
        search_gap: None,
        next_unsearched: None,
    };
    let mut point: Vec<i64> = axes.iter().map(|a| a.lower).collect();
    loop {
        if point != warm {
            if result.evaluated >= maximum_evaluations || started.elapsed() >= deadline {
                result.next_unsearched = Some(point);
                break;
            }
            result.evaluated += 1;
            if let Some(v) = evaluate(&point)? {
                if !v.is_finite() {
                    return Err("nonfinite candidate objective".into());
                }
                if v > result.value {
                    result.value = v;
                    result.point = point.clone();
                }
            }
        }
        let mut changed = false;
        for i in (0..point.len()).rev() {
            super::compute::checkpoint()?;
            if point[i] < axes[i].upper {
                point[i] = point[i].checked_add(1).ok_or("integer domain overflow")?;
                for j in i + 1..point.len() {
                    super::compute::checkpoint()?;
                    point[j] = axes[j].lower;
                }
                changed = true;
                break;
            }
        }
        if !changed {
            result.complete = true;
            result.search_gap = Some(0.0);
            break;
        }
    }
    Ok(result)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transition {
    pub next: usize,
    pub probability: f64,
    pub wealth_delta: f64,
    pub duration: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FiniteAction {
    pub transitions: Vec<Transition>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bellman {
    pub values: Vec<Vec<f64>>,
    pub policy: Vec<Vec<usize>>,
}
/// Offline reference with terminal *incremental* exit value. A state is an
/// information/belief state, not a hidden truth state exposed to the controller.
pub fn finite_bellman(
    states: &[Vec<FiniteAction>],
    terminal: &[f64],
    steps: usize,
    average_reward: f64,
) -> Result<Bellman> {
    if states.is_empty()
        || states.len() != terminal.len()
        || terminal.iter().any(|v| !v.is_finite())
        || !average_reward.is_finite()
    {
        return Err("invalid finite continuation model".into());
    }
    for actions in states {
        super::compute::checkpoint()?;
        if actions.is_empty() {
            return Err("state has no executable fallback".into());
        }
        for a in actions {
            super::compute::checkpoint()?;
            let ps: Vec<f64> = a.transitions.iter().map(|t| t.probability).collect();
            if (positive_mass(&ps)? - 1.0).abs() > 1e-10
                || a.transitions.iter().any(|t| {
                    t.next >= states.len()
                        || !t.wealth_delta.is_finite()
                        || !t.duration.is_finite()
                        || t.duration < 0.0
                })
            {
                return Err("invalid Bellman joint transition".into());
            }
        }
    }
    let mut values = vec![terminal.to_vec()];
    let mut policy = Vec::new();
    for _ in 0..steps {
        super::compute::checkpoint()?;
        let previous = values.last().ok_or("missing boundary")?;
        let mut v = Vec::new();
        let mut choices = Vec::new();
        for actions in states {
            super::compute::checkpoint()?;
            let mut best = f64::NEG_INFINITY;
            let mut chosen = 0;
            for (i, a) in actions.iter().enumerate() {
                super::compute::checkpoint()?;
                let value: f64 = a
                    .transitions
                    .iter()
                    .map(|t| {
                        t.probability
                            * (t.wealth_delta - average_reward * t.duration + previous[t.next])
                    })
                    .sum();
                if value > best {
                    best = value;
                    chosen = i;
                }
            }
            if !best.is_finite() {
                return Err("Bellman value overflow".into());
            }
            v.push(best);
            choices.push(chosen);
        }
        values.push(v);
        policy.push(choices);
    }
    Ok(Bellman { values, policy })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValueGrid {
    pub axes: Vec<Vec<f64>>,
    pub values: Vec<f64>,
    pub empirical_error: f64,
}
impl ValueGrid {
    /// Multilinear interpolation only inside the declared support. Outside it the
    /// caller must expand rollout or obtain an explicit conservative exit value.
    pub fn interpolate(&self, point: &[f64]) -> Result<(f64, f64)> {
        if point.len() != self.axes.len()
            || self.axes.is_empty()
            || !self.empirical_error.is_finite()
            || self.empirical_error < 0.0
        {
            return Err("invalid continuation cache".into());
        }
        let mut total = 1_usize;
        let mut intervals = Vec::new();
        for (axis, x) in self.axes.iter().zip(point) {
            super::compute::checkpoint()?;
            if axis.len() < 2
                || axis.iter().any(|v| !v.is_finite())
                || axis.windows(2).any(|w| w[0] >= w[1])
                || !x.is_finite()
                || *x < axis[0]
                || *x > *axis.last().ok_or("empty axis")?
            {
                return Err("continuation state outside support".into());
            }
            total = total
                .checked_mul(axis.len())
                .ok_or("value grid capacity overflow")?;
            let lo = axis
                .partition_point(|v| v <= x)
                .saturating_sub(1)
                .min(axis.len() - 2);
            intervals.push((lo, (*x - axis[lo]) / (axis[lo + 1] - axis[lo])));
        }
        if total != self.values.len() || self.values.iter().any(|v| !v.is_finite()) {
            return Err("invalid continuation grid dimensions".into());
        }
        let corners = 1_usize
            .checked_shl(point.len() as u32)
            .ok_or("interpolation dimension capacity exceeded")?;
        let mut value = 0.0;
        for mask in 0..corners {
            super::compute::checkpoint()?;
            let mut index = 0;
            let mut weight = 1.0;
            for (d, (lo, t)) in intervals.iter().enumerate() {
                super::compute::checkpoint()?;
                let bit = (mask >> d) & 1;
                index = index * self.axes[d].len() + lo + bit;
                weight *= if bit == 1 { *t } else { 1.0 - t };
            }
            value += weight * self.values[index];
        }
        Ok((value, self.empirical_error))
    }
}
