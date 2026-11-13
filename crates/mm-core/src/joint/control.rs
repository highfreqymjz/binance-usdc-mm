//! Common-path rollout reference and executable continuations.
//! Search gaps are unknown until the stated finite domain
//! has been exhausted; no concavity assumption or unproved pruning is used.
use super::{
    Budget,
    inference::{Belief, HiddenModel, Hypothesis},
    latency::{Clock, LatencyModel},
    market::{Market, OrderKey, Owner},
    numeric::{Random, positive_mass},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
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
    /// Hard stop and declared value range of every rollout path; see
    /// `PathBounds`. None: paths are unbounded (no comparison may then rely
    /// on a range).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_bounds: Option<PathBounds>,
}
/// Per-path value range enforced by the simulation on every path it draws:
/// a drawn paired difference of two policies lies in [-(F + U), F + U] or
/// the comparison refuses (empirical Bernstein bounds need a true range; a
/// loss threshold is not one). Paths that are not drawn are not checked: one
/// event after the last check can still take a path below -F, so the
/// population range is [-L_max, U] with L_max = `worst_path_loss` >= F, and
/// comparisons charge the excess L_max - F (`tail_excess`).
///
/// * Hard stop R: after every simulated event the path's executable value
///   v = close value - initial wealth - g * elapsed is checked (close value:
///   cash plus the external book walk of the position with the taker fee,
///   minimised over whether the resting own orders fill at their limits;
///   the worst supported price when the book does not cover the position).
///   At v <= -R the path is closed at that value and ends (`stopped`).
/// * Loss floor F >= R: the declared lower end of the range. A path can
///   only end below -R by the one event that crossed the stop; if it ends
///   below -F the declared range is violated and the path is flagged
///   (`outside_bounds`); comparisons then refuse (they never clip a loss).
/// * Gain cap U: the objective counts gains above U as zero
///   (min(objective, U)), a conservative valuation of every policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathBounds {
    pub stop_loss_usdc: f64,
    pub loss_floor_usdc: f64,
    pub gain_cap_usdc: f64,
}
impl PathBounds {
    pub fn validate(&self) -> Result<()> {
        if !(self.stop_loss_usdc.is_finite()
            && self.loss_floor_usdc.is_finite()
            && self.gain_cap_usdc.is_finite()
            && self.stop_loss_usdc > 0.0
            && self.loss_floor_usdc >= self.stop_loss_usdc
            && self.gain_cap_usdc > 0.0)
        {
            return Err(
                "invalid path bounds: need 0 < stop <= floor and a positive gain cap".into(),
            );
        }
        Ok(())
    }
    /// Range of a drawn paired path difference: |d| <= F + U.
    pub fn difference_range(&self) -> f64 {
        self.loss_floor_usdc + self.gain_cap_usdc
    }
    /// L_max: a lower bound -L_max on the objective of every path `rollout`
    /// can resolve from these hypotheses under `config`, drawn or not.
    ///
    /// The stop is checked at the top of every loop iteration of `run_path`,
    /// so a path is resolved from a checked state with value v > -R at most
    /// one iteration later (natural end, hard stop at the next check, or the
    /// adverse settlement of an event leaving the modelled depth). With Q the
    /// inventory limit (`risk` keeps -Q <= inventory - sells and
    /// inventory + buys <= Q, so |inventory|, every resting-fill subset
    /// position <= Q and resting bids, asks and their sum <= 2Q), u the tick
    /// lot value, every book and own price in [b, a] = [bid_floor,
    /// ask_ceiling] (fixed along a path), Delta = a - b, m = |maker fee|,
    /// t = taker fee, compare every settlement with the anchor
    /// A = cash + inventory * b * u. A subset fills its resting orders at
    /// their limits (maker fee) and closes the position q at prices in
    /// [b, a] with the taker fee, so every settlement value S (book walk,
    /// worst supported price, or the cash of a flat end) satisfies
    ///   A - D1 <= S <= A + D2,
    ///   D1 = 3 Q Delta u + (2m + t) Q a u,  D2 = 3 Q Delta u + 2m Q a u.
    /// In one iteration A changes only by own fills of one market event at
    /// their limits (at most 2Q lots), reduce sweeps (at most Q lots, prices
    /// in [b, a], taker fee), operating cost over at most
    /// T = resolution_end - start, and at most one funding payment
    /// (|inventory| mark u |rate| <= Q mark u rho); the objective also pays
    /// max(g, 0) T. Hence one iteration lowers v by at most
    ///   J = D1 + D2 + 3 Q Delta u + (2m + t) Q a u + (cost + max(g, 0)) T
    ///       + Q mark u rho,
    /// and at the start v_0 = S_0 - (cash + inventory mark u) >= -D1 - Q |mark - b| u.
    /// L_max = max(R + J, D1 + Q |mark - b| u), maximised over the
    /// hypotheses' markets. A conservative bound from the contract alone: it
    /// does not use which events the model can actually produce.
    pub fn worst_path_loss<'a>(
        &self,
        config: &Simulation,
        markets: impl IntoIterator<Item = &'a Market>,
    ) -> Result<f64> {
        let q = config.constraints.max_absolute_inventory as f64;
        let money = &config.money;
        let (u, m, t) = (money.tick_lot_value, money.maker_fee.abs(), money.taker_fee);
        let g = config.average_reward_rate.unwrap_or(0.0).max(0.0);
        let rho = config
            .funding
            .iter()
            .flat_map(|f| f.rates.iter().map(|(r, _)| r.abs()))
            .fold(0.0, f64::max);
        let mut worst = f64::NEG_INFINITY;
        for market in markets {
            let (b, a) = (market.bid_floor as f64, market.ask_ceiling as f64);
            let delta = a - b;
            let span = config.resolution_end - market.time;
            let d1 = 3.0 * q * delta * u + (2.0 * m + t) * q * a * u;
            let d2 = 3.0 * q * delta * u + 2.0 * m * q * a * u;
            let step = d1
                + d2
                + 3.0 * q * delta * u
                + (2.0 * m + t) * q * a * u
                + (money.operating_cost_per_second + g) * span
                + q * market.mark_price.abs() * u * rho;
            let start = d1 + q * (market.mark_price - b).abs() * u;
            worst = worst.max((self.stop_loss_usdc + step).max(start));
        }
        if !worst.is_finite() || worst < 0.0 {
            return Err("worst path loss is not bounded by the simulation contract".into());
        }
        Ok(worst)
    }
    /// (L_max - F)^+: how far below the declared floor an undrawn path can
    /// end (`worst_path_loss`), charged by `connected::paired_improvement`.
    pub fn tail_excess<'a>(
        &self,
        config: &Simulation,
        markets: impl IntoIterator<Item = &'a Market>,
    ) -> Result<f64> {
        Ok((self.worst_path_loss(config, markets)? - self.loss_floor_usdc).max(0.0))
    }
    /// Apply the floor flag and the gain cap to a resolved path.
    fn apply(&self, mut path: PathValue) -> PathValue {
        if path.objective < -self.loss_floor_usdc || path.objective.is_nan() {
            path.outside_bounds = true;
        }
        if path.objective > self.gain_cap_usdc {
            path.truncated_gain_usdc = path.objective - self.gain_cap_usdc;
            path.objective = self.gain_cap_usdc;
        }
        path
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
    /// The path's next market event left the modelled depth (a take beyond
    /// the known levels or one emptying a side) and the path was settled by
    /// the adverse rule of `run_path` instead of continuing.
    #[serde(default)]
    pub left_depth_support: bool,
    /// Ended by the hard stop of `Simulation::path_bounds`.
    #[serde(default)]
    pub stopped: bool,
    /// The objective lies below the declared loss floor (`PathBounds`).
    #[serde(default)]
    pub outside_bounds: bool,
    /// Gain above the cap that the objective counts as zero.
    #[serde(default)]
    pub truncated_gain_usdc: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ExecutionEvent {
    Effective {
        command: Command,
        sent_at: f64,
    },
    Ack {
        id: u64,
        success: bool,
        order: Option<(u64, u64, i64, bool)>,
    },
    Public(Market),
    Private {
        side: i8,
        quantity: i64,
        cash_delta: f64,
        id: u64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingEvent {
    pub time: f64,
    pub sequence: u64,
    pub event: ExecutionEvent,
}
/// One latent execution hypothesis at the current decision boundary. Event
/// times are residual-time draws conditioned on already observed survival.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionState {
    pub inventory: i64,
    pub cash: f64,
    pub commands: Vec<Command>,
    pub waiting: Vec<u64>,
    pub acknowledged: BTreeMap<u64, bool>,
    pub pending: Vec<PendingEvent>,
    pub requests: usize,
}
pub struct RolloutStart<'a> {
    pub hypothesis: &'a Hypothesis,
    pub execution: Option<&'a ExecutionState>,
}
struct World<'a> {
    h: Hypothesis,
    config: &'a Simulation,
    budget: &'a Budget,
    inventory: i64,
    cash: f64,
    initial_wealth: f64,
    delivered: Delivered,
    due: Vec<PendingEvent>,
    waiting: Vec<Command>,
    submitted: BTreeSet<u64>,
    commands: BTreeMap<u64, Command>,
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
            l.validate()?;
        }
        if let Some(b) = &self.path_bounds {
            b.validate()?;
        }
        let mut last = start;
        for f in &self.funding {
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
        for s in &l.segments {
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
        cumulative_fills: m
            .known_orders
            .iter()
            .map(|k| k.id)
            .chain(m.initial_cumulative.keys().copied())
            .chain(m.fills.iter().map(|f| f.key.id))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|id| Ok((id, m.cumulative(id)?)))
            .collect::<Result<_>>()?,
        order_generations: m.known_orders.iter().fold(BTreeMap::new(), |mut out, k| {
            let value = out.entry(k.id).or_insert(k.generation);
            *value = (*value).max(k.generation);
            out
        }),
        terminal_orders: m
            .known_orders
            .iter()
            .filter(|k| m.remaining(k) == 0)
            .cloned()
            .collect(),
        market_source_time: m.time,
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
    fn enqueue(&mut self, time: f64, event: ExecutionEvent) -> Result<()> {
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
        self.due.push(PendingEvent {
            time,
            sequence: self.sequence,
            event,
        });
        Ok(())
    }
    fn submit(&mut self, plan: Plan) -> Result<()> {
        plan.validate_after(&self.submitted)?;
        for c in plan.commands {
            if !self.submitted.insert(c.id) {
                return Err("reused command id in continuation policy".into());
            }
            if let Action::Post { key, .. } = &c.action
                && (self.h.market.remaining(key) > 0
                    || self
                        .commands
                        .values()
                        .any(|old| matches!(&old.action,Action::Post{key:k,..} if k==key)))
            {
                return Err("reused post identity/generation".into());
            }
            self.commands.insert(c.id, c.clone());
            self.waiting.push(c);
        }
        self.dispatch()
    }
    fn dispatch(&mut self) -> Result<()> {
        let waiting = std::mem::take(&mut self.waiting);
        for c in waiting {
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
                ExecutionEvent::Effective {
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
        let c = &self.config.constraints;
        let unit = self.config.money.tick_lot_value;
        let mut buy = 0_i64;
        let mut sell = 0_i64;
        let mut orders = 0;
        let mut possible_orders = BTreeMap::new();
        let mut pending_posts = Vec::new();
        for (side, book) in [(1, &self.h.market.bids), (-1, &self.h.market.asks)] {
            for l in book.values() {
                for s in &l.segments {
                    if let Owner::Own(key) = &s.owner {
                        possible_orders.insert(key.clone(), None);
                        orders += 1;
                        if side == 1 {
                            buy = buy.checked_add(s.quantity).ok_or("exposure overflow")?;
                        } else {
                            sell = sell.checked_add(s.quantity).ok_or("exposure overflow")?;
                        }
                    }
                }
            }
        }
        // Add every pending new order. For native amend the old/new generations
        // are exclusive: reserve only the positive increment over the old total.
        for command in self.waiting.iter().chain(self.due.iter().filter_map(|d| {
            if let ExecutionEvent::Effective { command: c, .. } = &d.event {
                Some(c)
            } else {
                None
            }
        })) {
            match &command.action {
                Action::Post {
                    key, side, lots, ..
                } => {
                    possible_orders.insert(key.clone(), Some(command.id));
                    pending_posts.push(command);
                    orders += 1;
                    if *side == 1 {
                        buy = buy.checked_add(*lots).ok_or("pending exposure overflow")?;
                    } else {
                        sell = sell.checked_add(*lots).ok_or("pending exposure overflow")?;
                    }
                }
                Action::Amend {
                    key, total_lots, ..
                } => {
                    if let Some((side, _)) = self.find_order(key) {
                        let filled = self.filled_id(key.id)?;
                        let extra = (total_lots - filled - self.h.market.remaining(key)).max(0);
                        if side == 1 {
                            buy = buy.checked_add(extra).ok_or("amend exposure overflow")?;
                        } else {
                            sell = sell.checked_add(extra).ok_or("amend exposure overflow")?;
                        }
                    }
                }
                _ => {}
            }
        }
        // Causal cancel->new chains may reuse an order slot, but BOTH fills
        // remain reachable inventory. Credit each canceled identity only once;
        // independent overlap replace receives no such credit.
        let mut credited = BTreeSet::new();
        for post in pending_posts {
            let mut dependencies = post.after_ack.clone();
            let mut visited = BTreeSet::new();
            while let Some(id) = dependencies.pop() {
                if !visited.insert(id) {
                    continue;
                }
                let Some(command) = self.commands.get(&id) else {
                    continue;
                };
                let can_remove = if let Action::Cancel { key } = &command.action {
                    match possible_orders.get(key) {
                        Some(None) => true,
                        Some(Some(producer)) => {
                            let mut ancestors = command.after_ack.clone();
                            let mut seen = BTreeSet::new();
                            let mut found = false;
                            while let Some(parent) = ancestors.pop() {
                                if !seen.insert(parent) {
                                    continue;
                                }
                                if parent == *producer {
                                    found = true;
                                    break;
                                }
                                if let Some(c) = self.commands.get(&parent) {
                                    ancestors.extend(&c.after_ack);
                                }
                            }
                            found
                        }
                        None => false,
                    }
                } else {
                    false
                };
                if let Action::Cancel { key } = &command.action
                    && can_remove
                    && credited.insert(key.clone())
                {
                    orders -= 1;
                    break;
                }
                dependencies.extend(&command.after_ack);
            }
        }
        let lo = self
            .inventory
            .checked_sub(sell)
            .ok_or("exposure overflow")?;
        let hi = self.inventory.checked_add(buy).ok_or("exposure overflow")?;
        if lo < -c.max_absolute_inventory
            || hi > c.max_absolute_inventory
            || orders > c.max_live_orders
        {
            return Err("reachable prefix exceeds exposure/order constraint".into());
        }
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
    /// Settlement value of a path whose next event leaves the modelled
    /// depth, where the continuation (the book beyond the known levels) is
    /// unknown. Adverse to the policy within the model's price support
    /// [bid_floor, ask_ceiling]: every subset among {all resting own bids,
    /// all resting own asks} may still fill at its limit price (maker fee),
    /// and the resulting position is closed at the worst supported price
    /// (a long at bid_floor, a short at ask_ceiling) paying the taker fee;
    /// the minimum over the four subsets is returned. Commands still in
    /// flight are not filled (they are not resting at the cut).
    fn adverse_settlement(&self) -> Result<f64> {
        self.settlement(true)
    }
    /// Hard-stop settlement (`PathBounds`): as `adverse_settlement`, but the
    /// position of each subset is closed by walking the current external
    /// book (`Market::close_cash`, taker fee) when it covers it, and at the
    /// worst supported price otherwise.
    fn stop_settlement(&self) -> Result<f64> {
        self.settlement(false)
    }
    fn settlement(&self, at_support_bound: bool) -> Result<f64> {
        let unit = self.config.money.tick_lot_value;
        let m = &self.h.market;
        let mut resting = [(0_i64, 0.0_f64), (0_i64, 0.0_f64)];
        for (index, book) in [&m.bids, &m.asks].into_iter().enumerate() {
            for (price, level) in book {
                for segment in &level.segments {
                    if let Owner::Own(_) = &segment.owner {
                        let r = &mut resting[index];
                        r.0 =
                            r.0.checked_add(segment.quantity)
                                .ok_or("exposure overflow")?;
                        r.1 += *price as f64 * segment.quantity as f64 * unit;
                    }
                }
            }
        }
        let maker = self.config.money.maker_fee;
        let taker = self.config.money.taker_fee;
        let mut worst = f64::INFINITY;
        for (bids, asks) in [(false, false), (true, false), (false, true), (true, true)] {
            let (mut inventory, mut cash) = (self.inventory, self.cash);
            if bids {
                inventory = inventory
                    .checked_add(resting[0].0)
                    .ok_or("inventory overflow")?;
                cash -= resting[0].1 + resting[0].1 * maker;
            }
            if asks {
                inventory = inventory
                    .checked_sub(resting[1].0)
                    .ok_or("inventory overflow")?;
                cash += resting[1].1 - resting[1].1 * maker;
            }
            let walked = if at_support_bound {
                None
            } else {
                m.close_cash(inventory).ok()
            };
            let gross = match walked {
                Some(c) => c * unit,
                None => {
                    let price = if inventory >= 0 {
                        m.bid_floor
                    } else {
                        m.ask_ceiling
                    };
                    price as f64 * inventory as f64 * unit
                }
            };
            worst = worst.min(cash + gross - gross.abs() * taker);
        }
        if !worst.is_finite() {
            return Err("adverse settlement overflow".into());
        }
        Ok(worst)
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
        self.h.market.cumulative(id)
    }

    fn apply_fills(&mut self) -> Result<()> {
        let fresh = self.h.market.fills[self.fill_cursor..].to_vec();
        self.fill_cursor = self.h.market.fills.len();
        for f in fresh {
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
                ExecutionEvent::Private {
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
        let result = sweep_reduce(
            &self.h.market,
            self.inventory,
            side,
            lots,
            limit,
            &self.config.money,
        )?;
        self.h.market = result.market;
        self.inventory = self
            .inventory
            .checked_add(i64::from(side) * result.quantity)
            .ok_or("exit inventory overflow")?;
        self.cash += result.cash_delta;
        let time = self.h.market.time + self.delay(Clock::MatchPrivate)?;
        self.enqueue(
            time,
            ExecutionEvent::Private {
                side,
                quantity: result.quantity,
                cash_delta: result.cash_delta,
                id: u64::MAX,
            },
        )?;
        Ok(())
    }
    fn execute(&mut self, c: Command, sent_at: f64) -> Result<()> {
        let success = match &c.action {
            Action::Reduce { side, lots, limit } => {
                self.reduce(*side, *lots, *limit)?;
                true
            }
            action => apply_order_action(&mut self.h.market, action)?,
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
                Action::Post { key, lots, .. } => Some((key.id, key.generation, *lots, false)),
                Action::Amend {
                    key,
                    new_generation,
                    total_lots,
                    ..
                } => Some((
                    key.id,
                    *new_generation,
                    *total_lots,
                    self.h.market.remaining(&OrderKey {
                        id: key.id,
                        generation: *new_generation,
                    }) == 0,
                )),
                Action::Cancel { key } => Some((key.id, key.generation, 0, true)),
                Action::Reduce { .. } => None,
            }
        } else {
            None
        };
        self.enqueue(
            sent_at + ack_age,
            ExecutionEvent::Ack {
                id: c.id,
                success,
                order,
            },
        )?;
        let public_time = self.h.market.time + self.delay(Clock::MarketPublic)?;
        self.enqueue(public_time, ExecutionEvent::Public(self.h.market.clone()))?;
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
            let event = self.due.remove(0).event;
            match event {
                ExecutionEvent::Effective { command, sent_at } => self.execute(command, sent_at)?,
                ExecutionEvent::Ack { id, success, order } => {
                    self.ack.insert(id, success);
                    if let Some((order_id, generation, total, terminal)) = order {
                        self.delivered
                            .acknowledge_order(order_id, generation, total, terminal)?;
                    }
                    self.delivered.acknowledged.insert(id);
                    self.dispatch()?;
                }
                ExecutionEvent::Public(m) => {
                    if m.time < self.delivered.market_source_time {
                        continue;
                    }
                    self.delivered.market_source_time = m.time;
                    let view = observed(&m, self.delivered.inventory, self.delivered.cash)?;
                    self.delivered.bids = view.bids;
                    self.delivered.asks = view.asks;
                    self.delivered.reference = view.reference;
                }
                ExecutionEvent::Private {
                    side,
                    quantity,
                    cash_delta,
                    id,
                } => {
                    self.delivered.inventory = self
                        .delivered
                        .inventory
                        .checked_add(i64::from(side) * quantity)
                        .ok_or("delivered position overflow")?;
                    self.delivered.cash += cash_delta;
                    if id != u64::MAX {
                        let filled = self.delivered.cumulative_fills.entry(id).or_default();
                        *filled = filled
                            .checked_add(quantity)
                            .ok_or("delivered fill overflow")?;
                        if let Some(remaining) = self.delivered.remaining.get_mut(&id) {
                            *remaining = (*remaining - quantity).max(0);
                        }
                    }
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
            let already=self.due.iter().any(|d|matches!(&d.event,ExecutionEvent::Effective { command: Command{action:Action::Cancel{key:k},..}, .. }if k==&key));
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
    rollout_from(
        model,
        RolloutStart {
            hypothesis,
            execution: None,
        },
        initial,
        config,
        policy,
        seed,
        budget,
    )
}
/// Resume the same execution kernel, including unreceived fills and commands.
pub fn rollout_from(
    model: &HiddenModel,
    start_state: RolloutStart<'_>,
    initial: Plan,
    config: &Simulation,
    policy: &mut impl Policy,
    seed: u64,
    budget: &Budget,
) -> Result<PathValue> {
    match run_path(
        model,
        start_state,
        initial,
        config,
        policy,
        seed,
        budget,
        None,
    )? {
        RunResult::Resolved(value) => Ok(match &config.path_bounds {
            Some(bounds) => bounds.apply(value),
            None => value,
        }),
        RunResult::Paused(_) => Err("unexpected paused rollout".into()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionCheckpoint {
    pub hypothesis: Hypothesis,
    pub execution: ExecutionState,
    pub delivered: Delivered,
}
enum RunResult {
    Resolved(PathValue),
    Paused(Box<ExecutionCheckpoint>),
}
/// Propagate joint market/execution state to a receive-time boundary. The
/// original engine retains pending delivery/effect events and hidden fills.
pub fn advance_execution(
    model: &HiddenModel,
    start: RolloutStart<'_>,
    plan: Plan,
    config: &Simulation,
    until: f64,
    seed: u64,
    budget: &Budget,
) -> Result<ExecutionCheckpoint> {
    if !until.is_finite()
        || until <= start.hypothesis.market.time
        || until >= config.continuation_end
    {
        return Err("joint propagation boundary outside session".into());
    }
    let mut keep = |_: &Delivered| {
        Ok(Decision {
            plan: Plan::default(),
            next_review: None,
        })
    };
    match run_path(
        model,
        start,
        plan,
        config,
        &mut keep,
        seed,
        budget,
        Some(until),
    )? {
        RunResult::Paused(state) => Ok(*state),
        RunResult::Resolved(_) => Err("joint propagation resolved before boundary".into()),
    }
}
#[allow(clippy::too_many_arguments)]
fn run_path(
    model: &HiddenModel,
    start_state: RolloutStart<'_>,
    initial: Plan,
    config: &Simulation,
    policy: &mut impl Policy,
    seed: u64,
    budget: &Budget,
    stop_at: Option<f64>,
) -> Result<RunResult> {
    let hypothesis = start_state.hypothesis;
    model.validate(budget)?;
    hypothesis.validate(model, budget)?;
    config.validate(model, hypothesis.market.time)?;
    let start = hypothesis.market.time;
    if let Some(execution) = start_state.execution {
        execution.validate(hypothesis, config, budget)?;
    }
    let inventory = start_state
        .execution
        .map_or(config.initial_inventory, |e| e.inventory);
    let cash = start_state
        .execution
        .map_or(config.initial_cash, |e| e.cash);
    let initial_wealth =
        cash + inventory as f64 * hypothesis.market.mark_price * config.money.tick_lot_value;
    let mut w = World {
        h: hypothesis.clone(),
        config,
        budget,
        inventory,
        cash,
        initial_wealth,
        delivered: config.initial_delivered.clone(),
        due: vec![],
        waiting: vec![],
        submitted: BTreeSet::new(),
        commands: BTreeMap::new(),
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
    if let Some(e) = start_state.execution {
        w.commands = e.commands.iter().map(|c| (c.id, c.clone())).collect();
        w.submitted = w.commands.keys().copied().collect();
        w.waiting = e.waiting.iter().map(|id| w.commands[id].clone()).collect();
        w.ack = e.acknowledged.clone();
        w.due = e.pending.clone();
        w.requests = e.requests;
        w.sequence = e.pending.iter().map(|d| d.sequence).max().unwrap_or(0);
    }
    w.submit(initial)?;
    w.risk()?;
    let mut next_review = Some(config.horizon);
    let mut horizon_wealth = None;
    let mut horizon_inventory = 0;
    let mut funding_index = 0;
    let mut funding_rng = Random::new(seed ^ 0x77ab210e);
    for _ in 0..budget.events {
        if stop_at.is_some_and(|time| w.h.market.time >= time) {
            w.delivered.time = w.h.market.time;
            // Engine checkpoints are not added to observation evidence.
            let execution = ExecutionState {
                inventory: w.inventory,
                cash: w.cash,
                commands: w.commands.values().cloned().collect(),
                waiting: w.waiting.iter().map(|c| c.id).collect(),
                acknowledged: w.ack.clone(),
                pending: w.due.clone(),
                requests: w.requests,
            };
            return Ok(RunResult::Paused(Box::new(ExecutionCheckpoint {
                hypothesis: w.h,
                execution,
                delivered: w.delivered,
            })));
        }
        if w.h.market.time >= config.horizon && horizon_wealth.is_none() {
            horizon_wealth = Some(w.mark_wealth()?);
            horizon_inventory = w.inventory;
        }
        // Hard stop, checked on the state reached so far (the start and
        // after every event) before the next event is simulated.
        if stop_at.is_none()
            && let Some(bounds) = &config.path_bounds
        {
            let close = w.stop_settlement()?;
            let value = close
                - initial_wealth
                - config.average_reward_rate.unwrap_or(0.0) * (w.h.market.time - start);
            if value <= -bounds.stop_loss_usdc {
                w.maximum_loss = w
                    .maximum_loss
                    .max((config.constraints.protected_wealth - close).max(0.0));
                let horizon = horizon_wealth.unwrap_or(close);
                let inventory = if horizon_wealth.is_some() {
                    horizon_inventory
                } else {
                    0
                };
                let mut path = resolve(
                    &w,
                    hypothesis,
                    start,
                    initial_wealth,
                    (horizon, inventory),
                    close,
                    false,
                );
                path.stopped = true;
                return Ok(RunResult::Resolved(path));
            }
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
                    ExecutionEvent::Effective { .. }
                        | ExecutionEvent::Ack { .. }
                        | ExecutionEvent::Private { .. }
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
        if let Some(time) = stop_at {
            boundary = boundary.min(time);
        }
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
            let branches = match w.h.market.event_branches(
                p.channels[e.channel].kind,
                &e.mark,
                &model.cancellations[w.h.parameter],
                budget,
            ) {
                Ok(b) => b,
                // Explicit out-of-support branch (as the CTMC overflow state
                // and the belief's dropped paths): the continuation beyond
                // the known depth is unknown, so the path ends here and is
                // settled adversely (`adverse_settlement`) and flagged,
                // instead of failing every path of the evaluation. A
                // propagation to a posterior boundary (`stop_at`) has no
                // settlement and still fails.
                Err(error) if stop_at.is_none() && super::market::leaves_depth_support(&error) => {
                    w.cash -= (w.h.market.time - before) * config.money.operating_cost_per_second;
                    let settled = w.adverse_settlement()?;
                    w.maximum_loss = w
                        .maximum_loss
                        .max((config.constraints.protected_wealth - settled).max(0.0));
                    let horizon = horizon_wealth.unwrap_or(settled);
                    let inventory = if horizon_wealth.is_some() {
                        horizon_inventory
                    } else {
                        0
                    };
                    return Ok(RunResult::Resolved(resolve(
                        &w,
                        hypothesis,
                        start,
                        initial_wealth,
                        (horizon, inventory),
                        settled,
                        true,
                    )));
                }
                Err(error) => return Err(error),
            };
            let i = w
                .queue_rng
                .categorical(&branches.iter().map(|x| x.1).collect::<Vec<_>>())?;
            w.h.market = branches[i].0.clone();
            w.apply_fills()?;
            let public_time = w.h.market.time + w.delay(Clock::MarketPublic)?;
            w.enqueue(public_time, ExecutionEvent::Public(w.h.market.clone()))?;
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
                ExecutionEvent::Private {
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
        if stop_at.is_some() {
            if w.h.checkpoints.len() >= budget.events.saturating_mul(2).saturating_add(1) {
                return Err("execution posterior checkpoint capacity exceeded".into());
            }
            w.h.checkpoints.push(super::inference::Checkpoint {
                market: w.h.market.clone(),
                parameter: w.h.parameter,
            });
        }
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
                ExecutionEvent::Effective { .. }
                    | ExecutionEvent::Ack { .. }
                    | ExecutionEvent::Private { .. }
            )
        })
    {
        return Err("continuation event budget exhausted with unresolved exposure".into());
    }
    let horizon_wealth = horizon_wealth.ok_or("horizon not reached")?;
    let final_wealth = w.cash;
    Ok(RunResult::Resolved(resolve(
        &w,
        hypothesis,
        start,
        initial_wealth,
        (horizon_wealth, horizon_inventory),
        final_wealth,
        false,
    )))
}
/// Path value of a resolved rollout ending with `final_wealth` in cash.
fn resolve(
    w: &World<'_>,
    hypothesis: &Hypothesis,
    start: f64,
    initial_wealth: f64,
    (horizon_wealth, horizon_inventory): (f64, i64),
    final_wealth: f64,
    left_depth_support: bool,
) -> PathValue {
    let config = w.config;
    let wealth_delta = horizon_wealth - initial_wealth;
    let continuation_value = final_wealth - horizon_wealth;
    let objective = wealth_delta + continuation_value
        - config.average_reward_rate.unwrap_or(0.0) * (w.h.market.time - start);
    let mut fills = BTreeMap::new();
    let mut markout = BTreeMap::new();
    let mut volume = BTreeMap::new();
    for f in &w.h.market.fills[hypothesis.market.fills.len()..] {
        *fills.entry(f.key.id).or_insert(0_i64) += f.quantity;
        *markout.entry(f.key.id).or_insert(0.0) += f64::from(f.side)
            * (w.h.market.reference - f.price as f64)
            * f.quantity as f64
            * config.money.tick_lot_value;
        *volume.entry(f.key.id).or_insert(0_i64) += f.quantity;
    }
    for (id, v) in &mut markout {
        *v /= volume[id] as f64;
    }
    PathValue {
        wealth_delta,
        continuation_value,
        objective,
        maximum_loss: w.maximum_loss,
        minimum_margin_headroom: w.minimum_margin,
        requests: w.requests,
        fills,
        inventory_at_horizon: horizon_inventory,
        conditional_markout: markout,
        left_depth_support,
        stopped: false,
        outside_bounds: false,
        truncated_gain_usdc: 0.0,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evaluation {
    pub mean: f64,
    pub standard_error: f64,
    pub worst_parameter_es: f64,
    pub minimum_margin_headroom: f64,
    pub samples: usize,
    pub fill_distribution: BTreeMap<u64, BTreeMap<i64, f64>>,
    /// Posterior-weighted share of paths settled on leaving the modelled
    /// depth (`PathValue::left_depth_support`).
    #[serde(default)]
    pub depth_support_exit_probability: f64,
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
    if seeds.len() < 2 || seeds.iter().collect::<BTreeSet<_>>().len() != seeds.len() {
        return Err("at least two independent paths required for Monte Carlo error".into());
    }
    let mut mean = 0.0;
    let mut second = 0.0;
    let mut weights = 0.0;
    let mut minimum_margin = f64::INFINITY;
    let mut tail: BTreeMap<usize, Vec<(f64, f64)>> = BTreeMap::new();
    let mut paths = Vec::new();
    let mut depth_support_exit_probability = 0.0;
    for h in &belief.hypotheses {
        for seed in seeds {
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
            if result.left_depth_support {
                depth_support_exit_probability += weight;
            }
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
        let mut law = BTreeMap::new();
        for (r, w) in &paths {
            *law.entry(r.fills.get(&id).copied().unwrap_or(0))
                .or_insert(0.0) += w;
        }
        fill_distribution.insert(id, law);
    }
    // Same seed is shared across hypotheses: estimate sampling error from the
    // per-seed posterior mixture, not by pretending particles are independent.
    let mut seed_values = vec![0.0; seeds.len()];
    for (i, (r, w)) in paths.iter().enumerate() {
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
        samples: paths.len(),
        fill_distribution,
        depth_support_exit_probability,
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
            if point[i] < axes[i].upper {
                point[i] = point[i].checked_add(1).ok_or("integer domain overflow")?;
                for j in i + 1..point.len() {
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
            let mut index = 0;
            let mut weight = 1.0;
            for (d, (lo, t)) in intervals.iter().enumerate() {
                let bit = (mask >> d) & 1;
                index = index * self.axes[d].len() + lo + bit;
                weight *= if bit == 1 { *t } else { 1.0 - t };
            }
            value += weight * self.values[index];
        }
        Ok((value, self.empirical_error))
    }
}

/// Paired differences under each posterior parameter. The seed defines a valid
/// coupling of two correct marginal simulators; action-dependent RNG consumption
/// does not imply identical future events. SE is measured from the actual pairs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedEvaluation {
    pub mean: f64,
    pub standard_error: f64,
    pub parameter_differences: BTreeMap<usize, super::decision::Estimate>,
    pub robust_lower_difference: f64,
}
#[allow(clippy::too_many_arguments)]
pub fn evaluate_difference(
    model: &HiddenModel,
    belief: &Belief,
    candidate: &Plan,
    baseline: &Plan,
    config: &Simulation,
    seeds: &[u64],
    mut policy_factory: impl FnMut() -> Box<dyn Policy>,
    standard_error_multiple: f64,
    budget: &Budget,
) -> Result<PairedEvaluation> {
    belief.validate(model, budget)?;
    if seeds.len() < 2
        || seeds.iter().collect::<BTreeSet<_>>().len() != seeds.len()
        || !standard_error_multiple.is_finite()
        || standard_error_multiple < 0.0
    {
        return Err("invalid paired evaluation contract".into());
    }
    let mut mixtures = vec![0.0; seeds.len()];
    let mut parameter_values: BTreeMap<usize, (f64, Vec<f64>)> = BTreeMap::new();
    for h in &belief.hypotheses {
        let entry = parameter_values
            .entry(h.parameter)
            .or_insert((0.0, vec![0.0; seeds.len()]));
        entry.0 += h.weight;
        for (i, seed) in seeds.iter().enumerate() {
            let mut a_policy = policy_factory();
            let mut b_policy = policy_factory();
            let a = rollout(
                model,
                h,
                candidate.clone(),
                config,
                &mut |s: &Delivered| a_policy.decide(s),
                *seed,
                budget,
            )?;
            let b = rollout(
                model,
                h,
                baseline.clone(),
                config,
                &mut |s: &Delivered| b_policy.decide(s),
                *seed,
                budget,
            )?;
            let d = a.objective - b.objective;
            mixtures[i] += h.weight * d;
            entry.1[i] += h.weight * d;
        }
    }
    let overall = super::decision::estimate(&mixtures)?;
    let mut parameter_differences = BTreeMap::new();
    let mut lower = f64::INFINITY;
    for (k, (mass, mut values)) in parameter_values {
        if mass <= 0.0 {
            continue;
        }
        for v in &mut values {
            *v /= mass;
        }
        let e = super::decision::estimate(&values)?;
        lower = lower.min(e.mean - standard_error_multiple * e.standard_error);
        parameter_differences.insert(k, e);
    }
    Ok(PairedEvaluation {
        mean: overall.mean,
        standard_error: overall.standard_error,
        parameter_differences,
        robust_lower_difference: lower,
    })
}

impl ExecutionState {
    pub fn validate(&self, h: &Hypothesis, cfg: &Simulation, budget: &Budget) -> Result<()> {
        if !self.cash.is_finite()
            || self.commands.len() > budget.events
            || self.pending.len() > budget.events
            || self.waiting.len() > self.commands.len()
            || self.requests > cfg.constraints.maximum_requests
        {
            return Err("invalid initial execution resources".into());
        }
        Plan {
            commands: self.commands.clone(),
        }
        .validate()?;
        let commands: BTreeMap<_, _> = self.commands.iter().map(|c| (c.id, c)).collect();
        let waiting: BTreeSet<_> = self.waiting.iter().copied().collect();
        if waiting.len() != self.waiting.len()
            || waiting.iter().any(|id| !commands.contains_key(id))
            || self
                .acknowledged
                .keys()
                .any(|id| !commands.contains_key(id) || waiting.contains(id))
            || self.requests != self.commands.len() - waiting.len()
        {
            return Err("initial command identities/accounting inconsistent".into());
        }
        if self.acknowledged.keys().copied().collect::<BTreeSet<_>>()
            != cfg.initial_delivered.acknowledged
        {
            return Err("initial ACK facts disagree with policy information".into());
        }
        let mut sequences = BTreeSet::new();
        let mut effective = BTreeSet::new();
        let mut ack = BTreeSet::new();
        let mut delta_q = 0i64;
        let mut delta_cash = 0.0;
        let mut private = BTreeMap::<u64, i64>::new();
        for d in &self.pending {
            if !d.time.is_finite()
                || d.time < h.market.time
                || d.sequence == 0
                || !sequences.insert(d.sequence)
            {
                return Err("invalid residual delivery time/sequence".into());
            }
            match &d.event {
                ExecutionEvent::Effective { command, sent_at } => {
                    let old = commands
                        .get(&command.id)
                        .ok_or("pending effect without command")?;
                    if !sent_at.is_finite()
                        || *sent_at > d.time
                        || waiting.contains(&command.id)
                        || !effective.insert(command.id)
                        || serde_json::to_value(old).map_err(|e| e.to_string())?
                            != serde_json::to_value(command).map_err(|e| e.to_string())?
                    {
                        return Err("inconsistent initial effective command".into());
                    }
                }
                ExecutionEvent::Ack { id, order, .. } => {
                    if !commands.contains_key(id)
                        || waiting.contains(id)
                        || self.acknowledged.contains_key(id)
                        || !ack.insert(*id)
                        || order.is_some_and(|(_, _, remaining, _)| remaining < 0)
                    {
                        return Err("inconsistent initial pending ACK".into());
                    }
                }
                ExecutionEvent::Public(m) => {
                    m.validate()?;
                    if m.time > h.market.time || m.time > d.time {
                        return Err("future initial public snapshot".into());
                    }
                }
                ExecutionEvent::Private {
                    side,
                    quantity,
                    cash_delta,
                    id,
                } => {
                    if ![-1, 1].contains(side) || *quantity < 0 || !cash_delta.is_finite() {
                        return Err("invalid initial private delivery".into());
                    }
                    delta_q = delta_q
                        .checked_add(
                            i64::from(*side)
                                .checked_mul(*quantity)
                                .ok_or("initial fill overflow")?,
                        )
                        .ok_or("initial inventory overflow")?;
                    delta_cash += cash_delta;
                    if *id != u64::MAX {
                        let total = private.entry(*id).or_default();
                        *total = total
                            .checked_add(*quantity)
                            .ok_or("initial cumulative overflow")?;
                    } else if *quantity != 0 {
                        return Err("funding delivery cannot contain a fill".into());
                    }
                }
            }
        }
        for id in waiting {
            if self.acknowledged.contains_key(&id) || effective.contains(&id) || ack.contains(&id) {
                return Err("waiting command is already sent".into());
            }
        }
        if effective
            .iter()
            .any(|id| ack.contains(id) || self.acknowledged.contains_key(id))
        {
            return Err("pending effect cannot also carry an authoritative ACK outcome".into());
        }
        for id in commands.keys() {
            if !self.waiting.contains(id)
                && !self.acknowledged.contains_key(id)
                && !ack.contains(id)
                && !effective.contains(id)
            {
                return Err("sent command has no ACK outcome or pending delivery".into());
            }
        }
        if cfg.initial_delivered.inventory.checked_add(delta_q) != Some(self.inventory)
            || !delta_cash.is_finite()
            || (cfg.initial_delivered.cash + delta_cash - self.cash).abs() > 1e-8
        {
            return Err("latent account state not explained by pending private evidence".into());
        }
        let ids: BTreeSet<_> = cfg
            .initial_delivered
            .cumulative_fills
            .keys()
            .copied()
            .chain(private.keys().copied())
            .chain(h.market.known_orders.iter().map(|k| k.id))
            .chain(h.market.fills.iter().map(|f| f.key.id))
            .chain(h.market.initial_cumulative.keys().copied())
            .collect();
        for id in ids {
            if cfg
                .initial_delivered
                .cumulative_fills
                .get(&id)
                .copied()
                .unwrap_or(0)
                .checked_add(private.get(&id).copied().unwrap_or(0))
                != Some(h.market.cumulative(id)?)
            {
                return Err("unreceived lifetime fills not conserved".into());
            }
        }
        Ok(())
    }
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
