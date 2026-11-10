//! Read-only fact/model boundary. Existing infrastructure stays authoritative.
//! Conversion never infers an L3 cancellation or silently subtracts every live
//! order from the public book. Joint queue hypotheses carry publication choices.
use super::{
    Budget,
    inference::{Belief, HiddenModel},
    market::{Level, Market, OrderKey, Owner, Segment},
};
use crate::book::Book;
use binance_protocol::{Result, market::Exact};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Placement {
    pub key: OrderKey,
    pub side: i8,
    pub price_atoms: i64,
    pub remaining_atoms: i64,
    pub cumulative_filled_atoms: i64,
    pub ahead_external_atoms: i64,
    /// Only the portion whose publication is aligned to this public snapshot.
    pub published_atoms: i64,
    /// Joint ordering among own orders at the same external boundary.
    pub priority: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueScenario {
    pub weight: f64,
    /// Bootstrap age hypothesis; not inferred as a fact from a snapshot.
    pub external_age_seconds: f64,
    pub placements: Vec<Placement>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub book: Book,
    pub available_at: f64,
    pub local_sequence: u64,
    pub bid_floor_atoms: i64,
    pub ask_ceiling_atoms: i64,
    pub reference: Exact,
    pub mark: Exact,
    pub scenarios: Vec<QueueScenario>,
}
fn price_ticks(value: Exact, book: &Book) -> Result<f64> {
    if value.atoms <= 0 || value.scale > 18 {
        return Err("invalid model reference/mark price".into());
    }
    let numerator = value.atoms as f64 * 10_f64.powi(i32::from(book.units.price_decimals));
    let value = numerator / (10_f64.powi(i32::from(value.scale)) * book.units.tick as f64);
    if !value.is_finite() || value <= 0.0 {
        return Err("model price conversion overflow".into());
    }
    Ok(value)
}
pub fn belief(model: &HiddenModel, s: &Snapshot, budget: &Budget) -> Result<Belief> {
    model.validate(budget)?;
    s.book.units.validate()?;
    if !s.book.tradable()
        || !s.available_at.is_finite()
        || s.scenarios.is_empty()
        || s.scenarios
            .len()
            .checked_mul(model.parameters.len())
            .is_none_or(|n| n > budget.states)
        || s.book.quantity_at(1, s.bid_floor_atoms)?.is_none()
        || s.book.quantity_at(-1, s.ask_ceiling_atoms)?.is_none()
        || s.bid_floor_atoms >= s.ask_ceiling_atoms
    {
        return Err("model snapshot lacks continuous coverage/capacity".into());
    }
    let total =
        super::numeric::positive_mass(&s.scenarios.iter().map(|q| q.weight).collect::<Vec<_>>())?;
    if (total - 1.0).abs() > budget.tolerance {
        return Err("queue scenarios are not normalized".into());
    }
    let unit = &s.book.units;
    let mut hypotheses = Vec::new();
    for q in &s.scenarios {
        if !q.external_age_seconds.is_finite() || q.external_age_seconds < 0.0 {
            return Err("invalid bootstrap queue age hypothesis".into());
        }
        if q.weight == 0.0 {
            continue;
        }
        let mut bids = BTreeMap::new();
        let mut asks = BTreeMap::new();
        let mut ids = BTreeSet::new();
        let mut positions: BTreeMap<(i8, i64), Vec<&Placement>> = BTreeMap::new();
        for p in &q.placements {
            if ![-1, 1].contains(&p.side)
                || p.price_atoms <= 0
                || p.price_atoms % unit.tick != 0
                || p.cumulative_filled_atoms < 0
                || p.cumulative_filled_atoms % unit.lot != 0
                || p.remaining_atoms <= 0
                || p.remaining_atoms % unit.lot != 0
                || p.ahead_external_atoms < 0
                || p.ahead_external_atoms % unit.lot != 0
                || p.published_atoms < 0
                || p.published_atoms > p.remaining_atoms
                || p.published_atoms % unit.lot != 0
                || (p.side == 1 && p.price_atoms < s.bid_floor_atoms)
                || (p.side == -1 && p.price_atoms > s.ask_ceiling_atoms)
                || !ids.insert(p.key.id)
            {
                return Err("invalid joint queue placement/publication hypothesis".into());
            }
            positions
                .entry((p.side, p.price_atoms))
                .or_default()
                .push(p);
        }
        for (side, book, out) in [(1, &s.book.bids, &mut bids), (-1, &s.book.asks, &mut asks)] {
            let prices: BTreeSet<_> = book
                .keys()
                .copied()
                .chain(
                    positions
                        .keys()
                        .filter(|(d, _)| *d == side)
                        .map(|(_, p)| *p),
                )
                .collect();
            for price in prices {
                if (side == 1 && price < s.bid_floor_atoms)
                    || (side == -1 && price > s.ask_ceiling_atoms)
                {
                    continue;
                }
                let visible = s
                    .book
                    .quantity_at(i64::from(side), price)?
                    .ok_or("unknown depth inside model snapshot")?;
                let mut own = positions.get(&(side, price)).cloned().unwrap_or_default();
                own.sort_by_key(|p| (p.ahead_external_atoms, p.priority));
                let published = own.iter().try_fold(0_i64, |n, p| {
                    n.checked_add(p.published_atoms)
                        .ok_or("publication quantity overflow")
                })?;
                let external = visible
                    .checked_sub(published)
                    .filter(|v| *v >= 0)
                    .ok_or("own publication exceeds public depth")?;
                let mut cursor = 0;
                let mut segments = Vec::new();
                let mut priorities = BTreeSet::new();
                for p in own {
                    if p.ahead_external_atoms > external || !priorities.insert(p.priority) {
                        return Err("inconsistent shared queue priority".into());
                    }
                    if p.ahead_external_atoms > cursor {
                        segments.push(Segment {
                            owner: Owner::External {
                                born: s.available_at - q.external_age_seconds,
                            },
                            quantity: (p.ahead_external_atoms - cursor) / unit.lot,
                        });
                    }
                    cursor = p.ahead_external_atoms;
                    segments.push(Segment {
                        owner: Owner::Own(p.key.clone()),
                        quantity: p.remaining_atoms / unit.lot,
                    });
                }
                if external > cursor {
                    segments.push(Segment {
                        owner: Owner::External {
                            born: s.available_at - q.external_age_seconds,
                        },
                        quantity: (external - cursor) / unit.lot,
                    });
                }
                if !segments.is_empty() {
                    out.insert(price / unit.tick, Level { segments });
                }
            }
        }
        let market = Market {
            time: s.available_at,
            bids,
            asks,
            bid_floor: s.bid_floor_atoms / unit.tick,
            ask_ceiling: s.ask_ceiling_atoms / unit.tick,
            reference: price_ticks(s.reference, &s.book)?,
            mark_price: price_ticks(s.mark, &s.book)?,
            initial_cumulative: q
                .placements
                .iter()
                .map(|p| (p.key.id, p.cumulative_filled_atoms / unit.lot))
                .collect(),
            known_orders: q.placements.iter().map(|p| p.key.clone()).collect(),
            fills: vec![],
            trades: BTreeMap::new(),
        };
        let mut b = Belief::new(model, market, budget)?;
        for h in &mut b.hypotheses {
            h.weight *= q.weight;
        }
        hypotheses.extend(b.hypotheses);
    }
    let b = Belief {
        kernel_sha256: model.fingerprint()?,
        hypotheses,
        available_at: s.available_at,
        local_sequence: s.local_sequence,
        diagnostics: Default::default(),
    };
    b.validate(model, budget)?;
    Ok(b)
}
/// Reference conversion is based only on values already available at the local
/// decision time. Missing/stale streams need a separately validated fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferenceQuote {
    pub base_usdt: f64,
    pub usdt_per_usdc: f64,
    pub base_available: f64,
    pub fx_available: f64,
    pub maximum_age: f64,
    pub maximum_skew: f64,
}
impl ReferenceQuote {
    pub fn usdc(&self, now: f64) -> Result<f64> {
        if [
            self.base_usdt,
            self.usdt_per_usdc,
            self.base_available,
            self.fx_available,
            self.maximum_age,
            self.maximum_skew,
            now,
        ]
        .iter()
        .any(|x| !x.is_finite())
            || self.base_usdt <= 0.0
            || self.usdt_per_usdc <= 0.0
            || self.maximum_age < 0.0
            || self.maximum_skew < 0.0
            || self.base_available > now
            || self.fx_available > now
            || now - self.base_available > self.maximum_age
            || now - self.fx_available > self.maximum_age
            || (self.base_available - self.fx_available).abs() > self.maximum_skew
        {
            return Err("reference unavailable/stale/unaligned".into());
        }
        let p = self.base_usdt / self.usdt_per_usdc;
        if !p.is_finite() || p <= 0.0 {
            return Err("reference conversion overflow".into());
        }
        Ok(p)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Batch {
    pub local_sequence: u64,
    pub received_at: f64,
    pub source_lower: f64,
    pub source_upper: f64,
    pub source: String,
    pub depth: Vec<super::inference::DepthEvidence>,
    pub ordinary_trades: Vec<binance_protocol::market::AggTrade>,
    pub private: Vec<super::inference::PrivateEvidence>,
    pub latency_features: Vec<f64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Adapter {
    pub last_local_sequence: u64,
    pub last_received_at: Option<f64>,
    pub trade_ids: BTreeMap<String, u64>,
}
fn grid(value: Exact, decimals: u8, step: i64) -> Result<i64> {
    if step <= 0 || decimals > 18 || value.scale > 18 {
        return Err("invalid model conversion units".into());
    }
    let scale = decimals.max(value.scale);
    let numerator = value.scaled(scale)?;
    let denominator = i128::from(step)
        .checked_mul(10_i128.pow(u32::from(scale - decimals)))
        .ok_or("model grid overflow")?;
    if numerator % denominator != 0 {
        return Err("observation outside selected integer model grid".into());
    }
    i64::try_from(numerator / denominator).map_err(|_| "model grid integer overflow".into())
}
impl Adapter {
    /// Receipt order is authoritative. E/T never manufactures a cross-stream
    /// matching order. Duplicate/old source IDs must already be dealt with by
    /// the canonical layer; rejecting them here prevents accidental double use.
    pub fn convert(
        &mut self,
        batch: &Batch,
        units: &binance_protocol::Units,
    ) -> Result<super::inference::Observation> {
        units.validate()?;
        if batch.local_sequence <= self.last_local_sequence
            || !batch.received_at.is_finite()
            || self.last_received_at.is_some_and(|t| batch.received_at < t)
        {
            return Err("noncausal model adapter batch".into());
        }
        let mut last_id = self.trade_ids.get(&batch.source).copied();
        let mut aggregated: BTreeMap<(i8, i64), Exact> = BTreeMap::new();
        for trade in &batch.ordinary_trades {
            if last_id.is_some_and(|id| trade.id <= id)
                || trade.first_trade_id > trade.last_trade_id
            {
                return Err("duplicate/old aggregate trade in model adapter".into());
            }
            let ordinary = trade
                .normal_quantity
                .ok_or("ordinary trade scope unknown: nq missing")?;
            if ordinary.atoms < 0
                || trade.total_quantity.atoms < 0
                || ordinary.compare(trade.total_quantity)?.is_gt()
            {
                return Err("invalid ordinary trade quantity".into());
            }
            let side = if trade.buyer_is_maker { 1 } else { -1 };
            let price = grid(trade.price, units.price_decimals, units.tick)?;
            let total = aggregated
                .entry((side, price))
                .or_insert(Exact { atoms: 0, scale: 0 });
            *total = total.checked_add(ordinary)?;
            last_id = Some(trade.id);
        }
        let trades = aggregated
            .into_iter()
            .map(|((side, price), q)| {
                Ok(super::inference::TradeEvidence {
                    side,
                    price,
                    quantity: grid(q, units.quantity_decimals, units.lot)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let o = super::inference::Observation {
            local_sequence: batch.local_sequence,
            received_at: batch.received_at,
            source_lower: batch.source_lower,
            source_upper: batch.source_upper,
            depth: batch.depth.clone(),
            trades,
            private: batch.private.clone(),
            source: batch.source.clone(),
            latency_features: batch.latency_features.clone(),
        };
        o.validate(
            self.last_received_at.unwrap_or(f64::NEG_INFINITY),
            self.last_local_sequence,
        )?;
        if let Some(id) = last_id {
            self.trade_ids.insert(batch.source.clone(), id);
        }
        self.last_local_sequence = batch.local_sequence;
        self.last_received_at = Some(batch.received_at);
        Ok(o)
    }
}
