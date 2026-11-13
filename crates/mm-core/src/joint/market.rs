//! The same FIFO mechanics drive latent paths, fill distributions and control.
//! External cancellations are integrated over all feasible queue-segment splits.
use super::{
    Budget,
    hawkes::{EventKind, Mark, MarkContext, Memory, Parameters},
    numeric::{Random, normalize_log},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::Result;

/// Error of a take that consumes more than the modelled depth. Callers that
/// carry an explicit out-of-support mass (CTMC overflow state, particle
/// beliefs) match it; everyone else fails closed on it.
pub const UNKNOWN_DEPTH: &str = "service reaches unknown depth: expand support";
/// Errors meaning a transition left the modelled depth support: a take
/// beyond the known levels (`UNKNOWN_DEPTH`) or one that empties a side, so
/// the next best price is unknown.
pub fn leaves_depth_support(error: &str) -> bool {
    matches!(
        error,
        UNKNOWN_DEPTH
            | "unknown best bid after coverage exhaustion"
            | "unknown best ask after coverage exhaustion"
    )
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OrderKey {
    pub id: u64,
    pub generation: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Owner {
    External { born: f64 },
    Own(OrderKey),
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Segment {
    pub owner: Owner,
    pub quantity: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Level {
    pub segments: Vec<Segment>,
}
impl Level {
    pub fn quantity(&self) -> Result<i64> {
        self.segments.iter().try_fold(0_i64, |a, s| {
            a.checked_add(s.quantity)
                .ok_or("queue quantity overflow".into())
        })
    }
    pub fn external(&self) -> Result<i64> {
        self.segments
            .iter()
            .filter(|s| matches!(s.owner, Owner::External { .. }))
            .try_fold(0_i64, |a, s| {
                a.checked_add(s.quantity)
                    .ok_or("external quantity overflow".into())
            })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fill {
    pub key: OrderKey,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub time: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Market {
    pub time: f64,
    pub bids: BTreeMap<i64, Level>,
    pub asks: BTreeMap<i64, Level>,
    pub bid_floor: i64,
    pub ask_ceiling: i64,
    pub reference: f64,
    /// Exchange mark-price process, distinct from executable mid/reference.
    pub mark_price: f64,
    pub fills: Vec<Fill>,
    /// Confirmed lifetime cumulative quantity at this model bootstrap boundary.
    #[serde(default)]
    pub initial_cumulative: BTreeMap<u64, i64>,
    #[serde(default)]
    pub known_orders: BTreeSet<OrderKey>,
    /// Cumulative ordinary service executed at each price (including own fills).
    pub trades: BTreeMap<String, i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cancellation {
    /// Log odds per removable external lot, conditional on age and queue rank.
    pub age_coefficient: f64,
    pub rank_coefficient: f64,
}
impl Market {
    pub fn mark_context(&self, p: &Parameters) -> Result<MarkContext> {
        let mut bounds = Vec::with_capacity(p.channels.len());
        for c in &p.channels {
            bounds.push(match c.kind {
                EventKind::RemoveBid | EventKind::RemoveAsk => {
                    Some(cancellation_bounds(self, c.kind, &c.marks)?)
                }
                EventKind::AddBid | EventKind::AddAsk => {
                    Some(addition_bounds(self, c.kind, &c.marks)?)
                }
                _ => None,
            });
        }
        Ok(MarkContext { bounds })
    }
    pub fn validate(&self) -> Result<()> {
        if !self.time.is_finite()
            || !self.reference.is_finite()
            || self.reference <= 0.0
            || !self.mark_price.is_finite()
            || self.mark_price <= 0.0
            || self.bid_floor <= 0
            || self.ask_ceiling <= self.bid_floor
        {
            return Err("invalid market support".into());
        }
        if self.initial_cumulative.values().any(|q| *q < 0)
            || self.trades.values().any(|q| *q < 0)
            || self.fills.iter().any(|f| {
                !f.time.is_finite()
                    || f.time > self.time
                    || ![-1, 1].contains(&f.side)
                    || f.price <= 0
                    || f.quantity <= 0
            })
        {
            return Err("invalid market fill/trade history".into());
        }
        let mut ids = BTreeSet::new();
        for (side, book) in [(1, &self.bids), (-1, &self.asks)] {
            for (p, l) in book {
                if *p <= 0
                    || (side == 1 && *p < self.bid_floor)
                    || (side == -1 && *p > self.ask_ceiling)
                    || l.segments.is_empty()
                {
                    return Err("level outside declared coverage".into());
                }
                l.quantity()?;
                for s in &l.segments {
                    if s.quantity <= 0 {
                        return Err("nonpositive queue segment".into());
                    }
                    match &s.owner {
                        Owner::External { born } => {
                            if !born.is_finite() || *born > self.time {
                                return Err("invalid queue age".into());
                            }
                        }
                        Owner::Own(key) => {
                            if !ids.insert(key.id) {
                                return Err("duplicate order generation".into());
                            }
                        }
                    }
                }
            }
        }
        self.best()?;
        Ok(())
    }
    pub fn cumulative(&self, id: u64) -> Result<i64> {
        self.fills.iter().filter(|f| f.key.id == id).try_fold(
            self.initial_cumulative.get(&id).copied().unwrap_or(0),
            |n, f| {
                n.checked_add(f.quantity)
                    .ok_or_else(|| "cumulative fill overflow".into())
            },
        )
    }
    pub fn knows(&self, key: &OrderKey) -> bool {
        self.known_orders.contains(key)
            || self.fills.iter().any(|f| f.key == *key)
            || self
                .bids
                .values()
                .chain(self.asks.values())
                .flat_map(|l| &l.segments)
                .any(|s| matches!(&s.owner,Owner::Own(k) if k==key))
    }
    pub fn best(&self) -> Result<(i64, i64)> {
        let bid = *self
            .bids
            .last_key_value()
            .ok_or("unknown best bid after coverage exhaustion")?
            .0;
        let ask = *self
            .asks
            .first_key_value()
            .ok_or("unknown best ask after coverage exhaustion")?
            .0;
        if bid >= ask {
            return Err("crossed simulated book".into());
        }
        Ok((bid, ask))
    }
    pub fn mid(&self) -> Result<f64> {
        let (b, a) = self.best()?;
        Ok(b as f64 * 0.5 + a as f64 * 0.5)
    }
    pub fn features(&self) -> Result<Vec<f64>> {
        let (b, a) = self.best()?;
        let bq = self.bids[&b].quantity()? as f64;
        let aq = self.asks[&a].quantity()? as f64;
        let bd = self
            .bids
            .values()
            .try_fold(0.0, |n, l| -> Result<f64> { Ok(n + l.quantity()? as f64) })?;
        let ad = self
            .asks
            .values()
            .try_fold(0.0, |n, l| -> Result<f64> { Ok(n + l.quantity()? as f64) })?;
        Ok(vec![
            1.0,
            ((a - b) as f64).ln_1p(),
            bq.ln_1p(),
            aq.ln_1p(),
            (bq - aq) / (bq + aq),
            bd.ln_1p(),
            ad.ln_1p(),
            (self.reference - self.mid()?) / self.mid()?,
        ])
    }
    pub fn depth(&self, side: i8, price: i64) -> Result<i64> {
        if price <= 0
            || ![-1, 1].contains(&side)
            || (side == 1 && price < self.bid_floor)
            || (side == -1 && price > self.ask_ceiling)
        {
            return Err("depth outside coverage".into());
        }
        if side == 1 {
            self.bids.get(&price)
        } else {
            self.asks.get(&price)
        }
        .map_or(Ok(0), Level::quantity)
    }
    pub fn post(&mut self, key: OrderKey, side: i8, price: i64, quantity: i64) -> Result<()> {
        if quantity <= 0 || ![-1, 1].contains(&side) {
            return Err("invalid simulated order".into());
        }
        let (b, a) = self.best()?;
        if (side == 1 && price >= a) || (side == -1 && price <= b) {
            return Err("GTX would take liquidity".into());
        }
        self.depth(side, price)?;
        if self
            .bids
            .values()
            .chain(self.asks.values())
            .flat_map(|l| &l.segments)
            .any(|s| matches!(&s.owner,Owner::Own(k)if k.id==key.id))
        {
            return Err("duplicate simulated order".into());
        }
        if self.known_orders.contains(&key) {
            return Err("reused order generation".into());
        }
        self.known_orders.insert(key.clone());
        let book = if side == 1 {
            &mut self.bids
        } else {
            &mut self.asks
        };
        book.entry(price)
            .or_insert(Level { segments: vec![] })
            .segments
            .push(Segment {
                owner: Owner::Own(key),
                quantity,
            });
        Ok(())
    }
    pub fn cancel(&mut self, key: &OrderKey) -> i64 {
        let mut removed = 0;
        for book in [&mut self.bids, &mut self.asks] {
            for l in book.values_mut() {
                l.segments.retain(|s| {
                    if matches!(&s.owner,Owner::Own(k)if k==key) {
                        removed += s.quantity;
                        false
                    } else {
                        true
                    }
                });
            }
            book.retain(|_, l| !l.segments.is_empty());
        }
        removed
    }
    pub fn remaining(&self, key: &OrderKey) -> i64 {
        self.bids
            .values()
            .chain(self.asks.values())
            .flat_map(|l| &l.segments)
            .filter(|s| matches!(&s.owner,Owner::Own(k)if k==key))
            .map(|s| s.quantity)
            .sum()
    }
    fn consume(&mut self, side: i8, quantity: i64) -> Result<()> {
        let mut left = quantity;
        let prices: Vec<i64> = if side == 1 {
            self.bids.keys().rev().copied().collect()
        } else {
            self.asks.keys().copied().collect()
        };
        let book = if side == 1 {
            &mut self.bids
        } else {
            &mut self.asks
        };
        for price in prices {
            let level = book.get_mut(&price).ok_or("missing queue")?;
            let mut executed = 0_i64;
            for segment in &mut level.segments {
                let n = left.min(segment.quantity);
                if n == 0 {
                    break;
                }
                if let Owner::Own(key) = &segment.owner {
                    self.fills.push(Fill {
                        key: key.clone(),
                        side,
                        price,
                        quantity: n,
                        time: self.time,
                    });
                }
                left -= n;
                segment.quantity -= n;
                executed = executed.checked_add(n).ok_or("service overflow")?;
            }
            let total = self.trades.entry(format!("{side}:{price}")).or_default();
            *total = total.checked_add(executed).ok_or("trade total overflow")?;
            level.segments.retain(|s| s.quantity > 0);
            if left == 0 {
                break;
            }
        }
        book.retain(|_, l| !l.segments.is_empty());
        if left > 0 {
            return Err(UNKNOWN_DEPTH.into());
        }
        self.best()?;
        Ok(())
    }
    /// Active liquidation excludes own liquidity and returns signed gross cash
    /// in tick*lot units. Missing depth is an error, never zero-cost liquidation.
    pub fn close_cash(&self, inventory: i64) -> Result<f64> {
        let mut left = inventory.checked_abs().ok_or("inventory overflow")?;
        let mut cash = 0.0;
        let levels: Vec<(&i64, &Level)> = if inventory >= 0 {
            self.bids.iter().rev().collect()
        } else {
            self.asks.iter().collect()
        };
        for (p, l) in levels {
            let n = left.min(l.external()?);
            cash += *p as f64 * n as f64;
            left -= n;
            if left == 0 {
                break;
            }
        }
        if left > 0 {
            return Err("exit exceeds external depth coverage".into());
        }
        Ok(if inventory >= 0 { cash } else { -cash })
    }
    pub fn event_branches(
        &self,
        kind: EventKind,
        mark: &Mark,
        cancel: &Cancellation,
        budget: &Budget,
    ) -> Result<Vec<(Self, f64)>> {
        if mark.quantity <= 0
            || !cancel.age_coefficient.is_finite()
            || !cancel.rank_coefficient.is_finite()
        {
            return Err("invalid marked transition".into());
        }
        let mut next = self.clone();
        let side = match kind {
            EventKind::ConsumeBid | EventKind::AddBid | EventKind::RemoveBid => 1,
            _ => -1,
        };
        if matches!(kind, EventKind::RemoveBid | EventKind::RemoveAsk) {
            let (b, a) = self.best()?;
            let anchor = if side == 1 { b } else { a };
            let price = anchor.checked_add(mark.offset).ok_or("price overflow")?;
            self.depth(side, price)?;
            let book = if side == 1 { &self.bids } else { &self.asks };
            let level = book
                .get(&price)
                .ok_or("cancellation targets absent liquidity")?;
            if mark.quantity > level.external()? {
                return Err("cancellation exceeds external liquidity".into());
            }
            let count = mark.quantity;
            let outcomes = cancellation_splits(level, count, self.time, cancel, budget)?;
            let mut result = Vec::with_capacity(outcomes.len());
            for (split, prob) in outcomes {
                let mut state = self.clone();
                let target = if side == 1 {
                    &mut state.bids
                } else {
                    &mut state.asks
                };
                let l = target.get_mut(&price).ok_or("missing cancellation level")?;
                for (s, n) in l.segments.iter_mut().zip(split) {
                    s.quantity -= n;
                }
                l.segments.retain(|s| s.quantity > 0);
                target.retain(|_, l| !l.segments.is_empty());
                state.best()?;
                result.push((state, prob));
            }
            return Ok(result);
        }
        match kind {
            EventKind::ConsumeBid | EventKind::ConsumeAsk => next.consume(side, mark.quantity)?,
            EventKind::AddBid | EventKind::AddAsk => {
                let (b, a) = next.best()?;
                let price = (if side == 1 { b } else { a })
                    .checked_add(mark.offset)
                    .ok_or("price overflow")?;
                next.depth(side, price)?;
                if (side == 1 && price >= a) || (side == -1 && price <= b) {
                    return Err("addition mark crosses spread: unsupported event law".into());
                }
                let book = if side == 1 {
                    &mut next.bids
                } else {
                    &mut next.asks
                };
                let l = book.entry(price).or_insert(Level { segments: vec![] });
                l.segments.push(Segment {
                    owner: Owner::External { born: self.time },
                    quantity: mark.quantity,
                });
            }
            EventKind::MarkUp => next.mark_price += mark.quantity as f64,
            EventKind::MarkDown => {
                next.mark_price -= mark.quantity as f64;
                if next.mark_price <= 0.0 {
                    return Err("mark price outside positive support".into());
                }
            }
            EventKind::ReferenceUp => next.reference += mark.quantity as f64,
            EventKind::ReferenceDown => {
                next.reference -= mark.quantity as f64;
                if next.reference <= 0.0 {
                    return Err("reference outside positive support".into());
                }
            }
            EventKind::RemoveBid | EventKind::RemoveAsk => unreachable!(),
        }
        Ok(vec![(next, 1.0)])
    }
}

/// Fisher noncentral hypergeometric law over removable segments. Every feasible
/// allocation is retained; front/back odds depend on age/rank, never a fixed split.
pub fn cancellation_splits(
    level: &Level,
    count: i64,
    time: f64,
    model: &Cancellation,
    budget: &Budget,
) -> Result<Vec<(Vec<i64>, f64)>> {
    budget.validate()?;
    if count < 0 || count > level.external()? {
        return Err("invalid cancellation count".into());
    }
    let n = level.segments.len();
    let mut suffix = vec![0_i64; n + 1];
    for i in (0..n).rev() {
        suffix[i] = suffix[i + 1]
            .checked_add(
                if matches!(level.segments[i].owner, Owner::External { .. }) {
                    level.segments[i].quantity
                } else {
                    0
                },
            )
            .ok_or("queue sum overflow")?;
    }
    let mut states = vec![(vec![], count, 0.0)];
    let total = level.quantity()? as f64;
    let mut rank = 0.0;
    for (i, s) in level.segments.iter().enumerate() {
        let (max, odds) = match s.owner {
            Owner::Own(_) => (0, 0.0),
            Owner::External { born } => (
                s.quantity,
                model.age_coefficient * (time - born) + model.rank_coefficient * rank / total,
            ),
        };
        if !odds.is_finite() {
            return Err("cancellation odds overflow".into());
        }
        let mut next = Vec::new();
        for (prefix, left, logp) in states {
            let lo = (left - suffix[i + 1]).max(0);
            let hi = left.min(max);
            for take in lo..=hi {
                if next.len() == budget.states {
                    return Err("exact cancellation support exceeds state budget".into());
                }
                let mut allocation = prefix.clone();
                allocation.push(take);
                next.push((
                    allocation,
                    left - take,
                    logp + log_choose(max, take, budget.events)? + take as f64 * odds,
                ));
            }
        }
        states = next;
        rank += s.quantity as f64;
    }
    let logs: Vec<f64> = states.iter().map(|x| x.2).collect();
    let (weights, _) = normalize_log(&logs)?;
    Ok(states
        .into_iter()
        .zip(weights)
        .map(|((split, _, _), p)| (split, p))
        .collect())
}
fn log_choose(n: i64, k: i64, budget: usize) -> Result<f64> {
    let k = k.min(n - k);
    if k < 0 || k as u128 > budget as u128 {
        return Err("combinatorial evaluation budget exceeded".into());
    }
    Ok((1..=k)
        .map(|i| ((n - k + i) as f64).ln() - (i as f64).ln())
        .sum())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatentEvent {
    pub time: f64,
    pub channel: usize,
    pub mark: Mark,
}
/// Shared bounded mark law used by simulation, augmented likelihood and CTMC.
fn cancellation_bounds(
    market: &Market,
    kind: EventKind,
    law: &super::hawkes::MarkLaw,
) -> Result<BTreeMap<i64, i64>> {
    let (bid, ask) = market.best()?;
    let side = if kind == EventKind::RemoveBid { 1 } else { -1 };
    let anchor = if side == 1 { bid } else { ask };
    let book = if side == 1 {
        &market.bids
    } else {
        &market.asks
    };
    let mut bounds = BTreeMap::new();
    for offset in law.bins.iter().map(|b| b.offset).chain([law.tail_offset]) {
        let price = anchor
            .checked_add(offset)
            .ok_or("mark support price overflow")?;
        market.depth(side, price)?;
        bounds.insert(offset, book.get(&price).map_or(Ok(0), Level::external)?);
    }
    Ok(bounds)
}
/// Legal support of an external addition in the current book: the offset is
/// relative to the same-side best quote, and the resulting price must stay
/// inside declared coverage and must not cross the opposite best quote
/// (bid + offset < ask, ask + offset > bid). Quantity is unbounded on a legal
/// offset (bound i64::MAX) and zero on an illegal one, so the shared
/// `MarkLaw::bounded_*` machinery gives F(m) 1{legal}/Z with Z = F(legal).
///
/// Convention (design 5.2): the channel intensity is the intensity of LEGAL
/// additions; sampling, likelihood and compensator all use the conditional
/// law F/Z, and the channel is closed when Z = 0.
fn addition_bounds(
    market: &Market,
    kind: EventKind,
    law: &super::hawkes::MarkLaw,
) -> Result<BTreeMap<i64, i64>> {
    let (bid, ask) = market.best()?;
    let side: i8 = if kind == EventKind::AddBid { 1 } else { -1 };
    let anchor = if side == 1 { bid } else { ask };
    let mut bounds = BTreeMap::new();
    for offset in law.bins.iter().map(|b| b.offset).chain([law.tail_offset]) {
        let legal = anchor.checked_add(offset).is_some_and(|price| {
            price > 0
                && if side == 1 {
                    price >= market.bid_floor && price < ask
                } else {
                    price <= market.ask_ceiling && price > bid
                }
        });
        bounds.insert(offset, if legal { i64::MAX } else { 0 });
    }
    Ok(bounds)
}
fn support_bounds(
    market: &Market,
    kind: EventKind,
    law: &super::hawkes::MarkLaw,
) -> Result<Option<BTreeMap<i64, i64>>> {
    Ok(match kind {
        EventKind::RemoveBid | EventKind::RemoveAsk => {
            Some(cancellation_bounds(market, kind, law)?)
        }
        EventKind::AddBid | EventKind::AddAsk => Some(addition_bounds(market, kind, law)?),
        _ => None,
    })
}
pub fn mark_normalizer(
    market: &Market,
    kind: EventKind,
    law: &super::hawkes::MarkLaw,
) -> Result<f64> {
    match support_bounds(market, kind, law)? {
        Some(bounds) => law.bounded_mass(&bounds),
        None => Ok(1.0),
    }
}
pub fn mark_log_probability(
    market: &Market,
    kind: EventKind,
    law: &super::hawkes::MarkLaw,
    mark: &Mark,
) -> Result<f64> {
    match support_bounds(market, kind, law)? {
        Some(bounds) => law.bounded_log_probability(mark, &bounds),
        None => Ok(law.log_probability(mark)),
    }
}
pub fn conditioned_rates(p: &Parameters, memory: &Memory, market: &Market) -> Result<Vec<f64>> {
    let enabled = market.mark_context(p)?.enabled(p)?;
    let mut rates = memory.rates(p, &market.features()?)?;
    for (r, on) in rates.iter_mut().zip(enabled) {
        if !on {
            *r = 0.0;
        }
    }
    Ok(rates)
}
/// Exact thinning for bounded QR baseline with decaying nonnegative excitation.
/// Geometry remains constant between events. Command boundaries call this again.
pub fn next_event(
    p: &Parameters,
    memory: &mut Memory,
    market: &Market,
    end: f64,
    rng: &mut Random,
    budget: &Budget,
) -> Result<Option<LatentEvent>> {
    if !end.is_finite() || end < memory.time {
        return Err("invalid simulation horizon".into());
    }
    let features = market.features()?;
    let context = market.mark_context(p)?;
    let enabled = context.enabled(p)?;
    for _ in 0..budget.events {
        let upper: f64 = memory
            .rates(p, &features)?
            .iter()
            .zip(&enabled)
            .filter(|(_, on)| **on)
            .map(|(v, _)| *v)
            .sum();
        if upper == 0.0 {
            memory.advance(p, end)?;
            return Ok(None);
        }
        let t = memory.time + rng.exponential(upper)?;
        if t >= end {
            memory.advance(p, end)?;
            return Ok(None);
        }
        memory.advance(p, t)?;
        let mut rates = memory.rates(p, &features)?;
        for (r, on) in rates.iter_mut().zip(&enabled) {
            if !on {
                *r = 0.0;
            }
        }
        let actual: f64 = rates.iter().sum();
        if rng.uniform() * upper < actual {
            let channel = rng.categorical(&rates)?;
            let mark = match &context.bounds[channel] {
                Some(b) => p.channels[channel].marks.sample_bounded(b, rng)?,
                None => p.channels[channel].marks.sample(rng)?,
            };
            memory.excite(p, channel, &mark)?;
            return Ok(Some(LatentEvent {
                time: t,
                channel,
                mark,
            }));
        }
    }
    Err("thinning event budget exhausted".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::joint::hawkes::{Channel, MarkBin, MarkLaw};

    pub(crate) fn level(quantity: i64) -> Level {
        Level {
            segments: vec![Segment {
                owner: Owner::External { born: 0.0 },
                quantity,
            }],
        }
    }
    /// Best bid 99, best ask 99 + spread.
    pub(crate) fn book(spread: i64) -> Market {
        Market {
            time: 0.0,
            bids: BTreeMap::from([(98, level(5)), (99, level(5))]),
            asks: BTreeMap::from([(99 + spread, level(5)), (100 + spread, level(5))]),
            bid_floor: 90,
            ask_ceiling: 120,
            reference: 100.0,
            mark_price: 100.0,
            fills: vec![],
            initial_cumulative: BTreeMap::new(),
            known_orders: BTreeSet::new(),
            trades: BTreeMap::new(),
        }
    }
    /// AddBid at the best bid (offset 0, F=0.35+0.5 tail) or one tick
    /// inside the spread (offset 1, F=0.15).
    pub(crate) fn adds() -> Parameters {
        Parameters {
            beta: vec![1.0],
            excitation: vec![vec![vec![0.0]]],
            channels: vec![Channel {
                kind: EventKind::AddBid,
                cap: 2.0,
                weights: vec![0.0; 8],
                mark_scale: 1.0,
                marks: MarkLaw {
                    bins: vec![
                        MarkBin {
                            lower: 1,
                            upper: 1,
                            offset: 0,
                            probability: 0.35,
                        },
                        MarkBin {
                            lower: 1,
                            upper: 1,
                            offset: 1,
                            probability: 0.15,
                        },
                    ],
                    tail_start: 2,
                    tail_probability: 0.5,
                    tail_success: 0.5,
                    tail_offset: 0,
                },
            }],
        }
    }
    fn budget() -> Budget {
        Budget {
            events: 10_000,
            states: 1000,
            iterations: 1000,
            tolerance: 1e-9,
        }
    }
    fn cancel() -> Cancellation {
        Cancellation {
            age_coefficient: 0.0,
            rank_coefficient: 0.0,
        }
    }

    /// Legal-intensity convention (design 5.2): the Add mark law is
    /// F(m) 1{m legal in state}/Z(state) with Z = F(legal set), and the
    /// channel closes when Z = 0. At a one-tick spread an improving bid
    /// (offset 1) is illegal, so Z = 0.85 and every draw must be applicable;
    /// at a two-tick spread it is legal with probability 0.15. Sampling and
    /// the likelihood must use the same conditional law.
    #[test]
    fn additions_are_drawn_and_scored_on_their_legal_support() {
        let p = adds();
        let mut rng = Random::new(3);
        for (spread, improving) in [(1, 0.0), (2, 0.15)] {
            let market = book(spread);
            let mut count = 0usize;
            let draws = 4000;
            for _ in 0..draws {
                let mut memory = Memory::empty(&p, 0.0).unwrap();
                let e = next_event(&p, &mut memory, &market, 1e9, &mut rng, &budget())
                    .unwrap()
                    .unwrap();
                market
                    .event_branches(EventKind::AddBid, &e.mark, &cancel(), &budget())
                    .unwrap();
                count += usize::from(e.mark.offset == 1);
            }
            let share = count as f64 / draws as f64;
            assert!((share - improving).abs() < 0.02, "spread {spread}: {share}");
            let lp = mark_log_probability(
                &market,
                EventKind::AddBid,
                &p.channels[0].marks,
                &Mark {
                    quantity: 1,
                    offset: 1,
                },
            )
            .unwrap();
            assert!(
                (lp.exp() - improving).abs() < 1e-12,
                "spread {spread}: {lp}"
            );
            let join = mark_log_probability(
                &market,
                EventKind::AddBid,
                &p.channels[0].marks,
                &Mark {
                    quantity: 1,
                    offset: 0,
                },
            )
            .unwrap();
            let z = 1.0 - 0.15 + improving;
            assert!((join.exp() - 0.35 / z).abs() < 1e-12);
        }
    }

    /// Independent acceptance check (reviewer): the state-conditional mark law
    /// F(m) 1{m in support(state)} / Z(state) sums to one over every mark, for
    /// additions at several spreads and for cancellations bounded by the
    /// resting quantity, and every addition with positive probability is
    /// applicable to the book.
    #[test]
    fn conditional_mark_law_sums_to_one_on_its_state_support() {
        let law = adds().channels[0].marks.clone();
        for spread in [1, 2, 3] {
            let market = book(spread);
            for kind in [EventKind::AddBid, EventKind::RemoveBid] {
                assert!(mark_normalizer(&market, kind, &law).unwrap() > 0.0);
                let mut total = 0.0;
                for offset in [-1, 0, 1, 2] {
                    for quantity in 1..=120 {
                        let mark = Mark { quantity, offset };
                        let p = mark_log_probability(&market, kind, &law, &mark)
                            .unwrap()
                            .exp();
                        if p > 0.0 && kind == EventKind::AddBid {
                            market
                                .event_branches(kind, &mark, &cancel(), &budget())
                                .unwrap();
                        }
                        total += p;
                    }
                }
                assert!(
                    (total - 1.0).abs() < 1e-9,
                    "spread {spread} {kind:?}: mass {total}"
                );
            }
        }
    }
}
