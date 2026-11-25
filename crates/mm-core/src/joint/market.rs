//! The same FIFO mechanics drive latent paths, fill distributions and control.
//! External cancellations are integrated over all feasible queue-segment splits.
use super::{
    Budget,
    hawkes::{EventKind, Mark},
    numeric::normalize_log,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Error of a take that consumes more than the modelled depth. Callers that
/// track explicit out-of-support mass account for it; everyone else fails
/// closed on it.
pub const UNKNOWN_DEPTH: &str = "service reaches unknown depth: expand support";
/// Quantity served by one common aggressor mark at a FIFO position, in lots.
/// The caller supplies nonnegative queue volume and remaining order quantity.
pub(super) fn fifo_fill_lots(sweep: i64, ahead: i64, remaining: i64) -> i64 {
    sweep.saturating_sub(ahead).clamp(0, remaining)
}

/// Assign absolute sweep thresholds in price-time order. Each input contains
/// external lots ahead, own remaining lots and the venue reduce-only flag.
/// A later order can only execute after all earlier executable lots.
pub(super) fn fifo_positions(
    side: i8,
    inventory: i64,
    orders: impl IntoIterator<Item = Result<(i64, i64, bool)>>,
) -> Result<Vec<(i64, i64)>> {
    let mut reducible = (-i128::from(side) * i128::from(inventory)).max(0);
    let mut own_ahead = 0i64;
    let mut external_ahead = 0;
    let mut positions = Vec::new();
    for order in orders {
        let (external, remaining, reduce_only) = order?;
        if external < 0 || remaining < 0 {
            return Err("negative FIFO queue volume".into());
        }
        external_ahead = external_ahead.max(external);
        let ahead = own_ahead
            .checked_add(external_ahead)
            .ok_or("queue volume overflow")?;
        let quantity = if reduce_only {
            i128::from(remaining).min(reducible) as i64
        } else {
            remaining
        };
        reducible = (reducible - i128::from(quantity)).max(0);
        own_ahead = own_ahead
            .checked_add(quantity)
            .ok_or("own sweep volume overflow")?;
        positions.push((ahead, quantity));
    }
    Ok(positions)
}

/// Visit maximal constant-allocation intervals inside one public mark cell.
/// FIFO positions are sorted and disjoint by construction in fifo_positions.
pub(super) fn visit_fifo_allocations(
    positions: &[(i64, i64)],
    mut lower: i64,
    upper: Option<i64>,
    limit: usize,
    mut visit: impl FnMut(i64, Option<i64>, Vec<i64>) -> Result<()>,
) -> Result<()> {
    let mut next_order = 0;
    for _ in 0..limit {
        let mut end = upper;
        while let Some(&(ahead, remaining)) = positions.get(next_order) {
            // An order changes its allocation at ahead+1 through ahead+remaining.
            if remaining == 0 || lower.saturating_sub(ahead) >= remaining {
                next_order += 1;
                continue;
            }
            let unchanged_through = ahead.max(lower);
            end = Some(upper.map_or(unchanged_through, |hi| hi.min(unchanged_through)));
            break;
        }
        let fills = positions
            .iter()
            .map(|&(ahead, remaining)| fifo_fill_lots(lower, ahead, remaining))
            .collect();
        visit(lower, end, fills)?;
        if end == upper {
            return Ok(());
        }
        lower = end
            .and_then(|hi| hi.checked_add(1))
            .ok_or("sweep threshold overflow")?;
    }
    Err("physical sweep regions exceed construction capacity".into())
}

/// Remaining lots and observable price distance of one effective order,
/// supplied in exchange price/time order.
pub(super) struct RestingSweepOrder {
    pub distance: usize,
    pub remaining: i64,
    pub reduce_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FifoParameters {
    pub flow: String,
    pub rates: Vec<super::belief_qvi::Affine>,
    pub cells: Vec<Vec<Vec<super::hawkes::SweepCell>>>,
    pub maximum_outcomes: usize,
    pub loss_axis: usize,
    pub reserve_per_lot: f64,
    pub maker_fee_rate: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_atoms: Option<i64>,
    pub wealth: super::wealth::LinearWealth,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activation_rates: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub amend_activation_rates: Vec<f64>,
    pub touch_axes: [usize; 2],
    pub depth_ahead: Vec<i64>,
    pub queues: Vec<Vec<i64>>,
}

fn queue_positions(
    side: i8,
    inventory: i64,
    orders: &[RestingSweepOrder],
    depth_ahead: &[i64],
    queue: &[i64],
) -> Result<Vec<(i64, i64)>> {
    fifo_positions(side, inventory, orders.iter().map(|order| {
        let better = match order.distance.checked_sub(1) {
            None => 0,
            Some(index) => *depth_ahead.get(index).ok_or("FIFO distance outside depth support")?,
        };
        let external = queue.get(order.distance).ok_or("FIFO queue hypothesis absent")?
            .checked_add(better).ok_or("external queue volume overflow")?;
        Ok((external, order.remaining, order.reduce_only))
    }))
}

impl FifoParameters {
    pub(super) fn order_ticks(&self, price_atoms: Option<i64>) -> Result<Option<f64>> {
        let (Some(atoms), Some(tick)) = (price_atoms, self.tick_atoms) else {
            return Ok(None);
        };
        if tick <= 0 || atoms <= 0 || atoms % tick != 0 || atoms / tick > 9_007_199_254_740_991 {
            return Err("FIFO order price is not an exact positive tick value".into());
        }
        Ok(Some((atoms / tick) as f64))
    }

    pub(super) fn positions(&self, side: i8, inventory: i64, orders: &[RestingSweepOrder], theta: usize) -> Result<Vec<(i64, i64)>> {
        let queue = self.queues.get(theta).ok_or("FIFO queue hypothesis absent")?;
        queue_positions(side, inventory, orders, &self.depth_ahead, queue)
    }
}

/// Conditional FIFO thresholds at a single market and execution state.
/// Hypotheses with identical thresholds share the same mark partition.
pub(super) struct ConditionalSweep {
    starts: BTreeMap<Vec<(i64, i64)>, Vec<usize>>,
    hypotheses: usize,
}

impl ConditionalSweep {
    pub fn new(
        side: i8,
        inventory: i64,
        orders: &[RestingSweepOrder],
        depth_ahead: &[i64],
        queues: &[Vec<i64>],
    ) -> Result<Self> {
        let mut starts = BTreeMap::<_, Vec<usize>>::new();
        for (theta, queue) in queues.iter().enumerate() {
            let positions = queue_positions(side, inventory, orders, depth_ahead, queue)?;
            starts.entry(positions).or_default().push(theta);
        }
        Ok(Self { starts, hypotheses: queues.len() })
    }

    pub fn visit(
        &self,
        cells: &[super::hawkes::SweepCell],
        marks: &super::hawkes::MarkLaw,
        limit: usize,
        mut emit: impl FnMut(Vec<i64>, i64, Option<i64>, i64, Vec<f64>) -> Result<()>,
    ) -> Result<()> {
        let mut outcomes = BTreeMap::<(Vec<i64>, i64, Option<i64>, i64), Vec<f64>>::new();
        for (positions, hypotheses) in &self.starts {
            for cell in cells {
                visit_fifo_allocations(positions, cell.lower, cell.upper, limit, |lower, upper, fills| {
                    let mass = if (lower, upper) == (cell.lower, cell.upper) {
                        cell.probability
                    } else {
                        marks.quantity_interval_mass_below_range(0, lower, upper)?
                    };
                    if mass > 0.0 {
                        let weights = outcomes.entry((fills, lower, upper, cell.lower))
                            .or_insert_with(|| vec![0.0; self.hypotheses]);
                        for &theta in hypotheses { weights[theta] = mass; }
                        if outcomes.len() > limit {
                            return Err("sweep outcomes exceed retained capacity".into());
                        }
                    }
                    Ok(())
                })?;
            }
        }
        for ((fills, lower, upper, public_mark), weights) in outcomes {
            emit(fills, lower, upper, public_mark, weights)?;
        }
        Ok(())
    }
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
/// Observable depth used by the price-taking market law after a sweep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicBook {
    bids: BTreeMap<i64, i64>,
    asks: BTreeMap<i64, i64>,
}
impl PublicBook {
    fn from_queues(bids: &BTreeMap<i64, Level>, asks: &BTreeMap<i64, Level>) -> Result<Self> {
        let external = |levels: &BTreeMap<i64, Level>| -> Result<BTreeMap<i64, i64>> {
            let mut result = BTreeMap::new();
            for (&price, level) in levels {
                let quantity = level.external()?;
                if quantity > 0 {
                    result.insert(price, quantity);
                }
            }
            Ok(result)
        };
        Ok(Self {
            bids: external(bids)?,
            asks: external(asks)?,
        })
    }

    fn side_mut(&mut self, side: i8) -> &mut BTreeMap<i64, i64> {
        if side > 0 {
            &mut self.bids
        } else {
            &mut self.asks
        }
    }

    fn best(&self) -> Result<(i64, i64)> {
        let bid = self.bids.last_key_value().ok_or(UNKNOWN_DEPTH)?.0;
        let ask = self.asks.first_key_value().ok_or(UNKNOWN_DEPTH)?.0;
        if bid >= ask {
            return Err("crossed external book".into());
        }
        Ok((*bid, *ask))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Market {
    pub time: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_book: Option<PublicBook>,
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
    /// Cumulative public service at each price.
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
        if let Some(public) = &self.public_book {
            for (&price, &lots) in &public.bids {
                if price < self.bid_floor || lots <= 0 {
                    return Err("public bid outside market support".into());
                }
            }
            for (&price, &lots) in &public.asks {
                if price <= 0 || price > self.ask_ceiling || lots <= 0 {
                    return Err("public ask outside market support".into());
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
    fn public_depth(&self) -> Result<std::borrow::Cow<'_, PublicBook>> {
        match &self.public_book {
            Some(book) => Ok(std::borrow::Cow::Borrowed(book)),
            None => Ok(std::borrow::Cow::Owned(PublicBook::from_queues(
                &self.bids, &self.asks,
            )?)),
        }
    }
    pub(super) fn normalize_public_depth(&mut self) -> Result<()> {
        if let Some(public) = &self.public_book {
            if *public == PublicBook::from_queues(&self.bids, &self.asks)? {
                self.public_book = None;
            }
        }
        Ok(())
    }
    fn public_depth_mut(&mut self) -> Result<&mut PublicBook> {
        if self.public_book.is_none() {
            self.public_book = Some(PublicBook::from_queues(&self.bids, &self.asks)?);
        }
        self.public_book
            .as_mut()
            .ok_or_else(|| "public depth missing".into())
    }
    pub fn best(&self) -> Result<(i64, i64)> {
        self.public_depth()?.best()
    }
    pub fn mid(&self) -> Result<f64> {
        let (b, a) = self.best()?;
        Ok(b as f64 * 0.5 + a as f64 * 0.5)
    }
    pub fn features(&self) -> Result<Vec<f64>> {
        let book = self.public_depth()?;
        let (b, a) = book.best()?;
        let bq = book.bids[&b] as f64;
        let aq = book.asks[&a] as f64;
        let bd: f64 = book.bids.values().map(|&q| q as f64).sum();
        let ad: f64 = book.asks.values().map(|&q| q as f64).sum();
        let mid = b as f64 * 0.5 + a as f64 * 0.5;
        Ok(vec![
            1.0,
            ((a - b) as f64).ln_1p(),
            bq.ln_1p(),
            aq.ln_1p(),
            (bq - aq) / (bq + aq),
            bd.ln_1p(),
            ad.ln_1p(),
            (self.reference - mid) / mid,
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
        let crosses_orders = if side == 1 {
            self.asks
                .first_key_value()
                .is_some_and(|(&ask, _)| price >= ask)
        } else {
            self.bids
                .last_key_value()
                .is_some_and(|(&bid, _)| price <= bid)
        };
        if crosses_orders || (side == 1 && price >= a) || (side == -1 && price <= b) {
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
        let public = self.public_depth_mut()?.side_mut(side);
        let mut left = quantity;
        let mut trades = Vec::new();
        while left > 0 {
            let mut level = (if side > 0 {
                public.last_entry()
            } else {
                public.first_entry()
            })
            .ok_or(UNKNOWN_DEPTH)?;
            let consumed = left.min(*level.get());
            if consumed <= 0 {
                return Err("invalid public depth".into());
            }
            trades.push((*level.key(), consumed));
            left -= consumed;
            *level.get_mut() -= consumed;
            if *level.get() == 0 {
                level.remove();
            }
        }
        for (price, consumed) in trades {
            let total = self.trades.entry(format!("{side}:{price}")).or_default();
            *total = total.checked_add(consumed).ok_or("trade total overflow")?;
        }
        let mut served = 0;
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
            for segment in &mut level.segments {
                let n = fifo_fill_lots(quantity, served, segment.quantity);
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
                served += n;
                segment.quantity -= n;
            }
            level.segments.retain(|s| s.quantity > 0);
            if served == quantity {
                break;
            }
        }
        book.retain(|_, l| !l.segments.is_empty());
        if served < quantity {
            return Err(UNKNOWN_DEPTH.into());
        }
        self.best()?;
        Ok(())
    }
    pub(super) fn cancel_external(&mut self, side: i8, price: i64, count: i64) -> Result<()> {
        let book = self.public_depth_mut()?.side_mut(side);
        let mut entry = match book.entry(price) {
            std::collections::btree_map::Entry::Occupied(entry) => entry,
            _ => return Err("cancellation outside public depth".into()),
        };
        if count <= 0 || count > *entry.get() {
            return Err("cancellation exceeds public depth".into());
        }
        *entry.get_mut() -= count;
        if *entry.get() == 0 {
            entry.remove();
        }
        Ok(())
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
            next.cancel_external(side, price, count)?;
            for (split, prob) in outcomes {
                let mut state = next.clone();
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
                let public = next
                    .public_depth_mut()?
                    .side_mut(side)
                    .entry(price)
                    .or_default();
                *public = public
                    .checked_add(mark.quantity)
                    .ok_or("public depth overflow")?;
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
    let total = level.external()? as f64;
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
        rank += max as f64;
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
