//! The same FIFO mechanics drive latent paths, fill distributions and control.
//! External cancellations are integrated over all feasible queue-segment splits.
use super::{
    Budget,
    hawkes::{EventKind, Mark, Memory, Parameters},
    numeric::{Random, normalize_log},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
                            if !ids.insert(key.clone()) {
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
            .any(|s| matches!(&s.owner,Owner::Own(k)if k==&key))
        {
            return Err("duplicate simulated order".into());
        }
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
            return Err("service reaches unknown depth: expand support".into());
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
            let level = book.get(&price).ok_or("cancellation on absent level")?;
            let count = mark.quantity;
            if count > level.external()? {
                return Err("cancellation mark exceeds removable external quantity".into());
            }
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
/// Cancellation marks are conditioned on removable external volume at each
/// offset. Channel intensity is unchanged when Z>0 and disabled when Z=0.
/// The SAME normalizer is used for sampling and augmented-path likelihood.
fn cancellation_ranges(market: &Market, kind: EventKind, law: &super::hawkes::MarkLaw)
    -> Result<Vec<(i64, i64, i64, f64, bool)>> {
    let (b, a) = market.best()?;
    let side = if kind == EventKind::RemoveBid { 1 } else { -1 };
    let anchor = if side == 1 { b } else { a };
    let book = if side == 1 { &market.bids } else { &market.asks };
    let available = |offset: i64| -> Result<i64> {
        let price = anchor.checked_add(offset).ok_or("mark offset overflow")?;
        // Unknown coverage is excluded from this explicitly conditioned law.
        if price <= 0 || (side == 1 && price < market.bid_floor)
            || (side == -1 && price > market.ask_ceiling) { return Ok(0); }
        book.get(&price).map_or(Ok(0), Level::external)
    };
    let mut ranges = Vec::new();
    for bin in &law.bins {
        let hi = bin.upper.min(available(bin.offset)?);
        if hi >= bin.lower && bin.probability > 0.0 {
            ranges.push((bin.lower, hi, bin.offset,
                bin.probability * (hi-bin.lower+1) as f64 / (bin.upper-bin.lower+1) as f64, false));
        }
    }
    let hi = available(law.tail_offset)?;
    if hi >= law.tail_start && law.tail_probability > 0.0 {
        let mass = -((hi-law.tail_start+1) as f64 * (-law.tail_success).ln_1p()).exp_m1();
        ranges.push((law.tail_start, hi, law.tail_offset, law.tail_probability * mass, true));
    }
    Ok(ranges)
}
pub fn mark_normalizer(market: &Market, kind: EventKind, law: &super::hawkes::MarkLaw) -> Result<f64> {
    if !matches!(kind, EventKind::RemoveBid | EventKind::RemoveAsk) { return Ok(1.0); }
    Ok(cancellation_ranges(market, kind, law)?.iter().map(|r| r.3).sum())
}
pub fn mark_log_probability(market: &Market, kind: EventKind, law: &super::hawkes::MarkLaw, mark: &Mark) -> Result<f64> {
    let z = mark_normalizer(market, kind, law)?;
    if z <= 0.0 { return Ok(f64::NEG_INFINITY); }
    if matches!(kind, EventKind::RemoveBid | EventKind::RemoveAsk)
        && !cancellation_ranges(market, kind, law)?.iter().any(|r| r.2 == mark.offset && r.0 <= mark.quantity && mark.quantity <= r.1) {
        return Ok(f64::NEG_INFINITY);
    }
    Ok(law.log_probability(mark) - z.ln())
}
fn sample_mark(market: &Market, kind: EventKind, law: &super::hawkes::MarkLaw, rng: &mut Random) -> Result<Mark> {
    if !matches!(kind, EventKind::RemoveBid | EventKind::RemoveAsk) { return law.sample(rng); }
    let ranges = cancellation_ranges(market, kind, law)?;
    let r = &ranges[rng.categorical(&ranges.iter().map(|r| r.3).collect::<Vec<_>>())?];
    let quantity = if r.4 {
        let cdf = -((r.1-r.0+1) as f64 * (-law.tail_success).ln_1p()).exp_m1();
        let excess = (-rng.uniform()*cdf).ln_1p() / (-law.tail_success).ln_1p();
        r.0.checked_add((excess.floor() as i64).min(r.1-r.0)).ok_or("conditional mark overflow")?
    } else { r.0 + (rng.uniform() * (r.1-r.0+1) as f64).floor() as i64 };
    Ok(Mark { quantity, offset: r.2 })
}
pub fn conditioned_rates(p: &Parameters, memory: &Memory, market: &Market) -> Result<Vec<f64>> {
    let mut rates = memory.rates(p, &market.features()?)?;
    for (r, c) in rates.iter_mut().zip(&p.channels) {
        if mark_normalizer(market, c.kind, &c.marks)? == 0.0 { *r = 0.0; }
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
    for _ in 0..budget.events {
        let upper: f64 = conditioned_rates(p, memory, market)?.iter().sum();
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
        let rates = conditioned_rates(p, memory, market)?;
        let actual: f64 = rates.iter().sum();
        if rng.uniform() * upper < actual {
            let channel = rng.categorical(&rates)?;
            let c = &p.channels[channel];
            let mark = sample_mark(market, c.kind, &c.marks, rng)?;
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
