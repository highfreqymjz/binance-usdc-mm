//! Queue-event probability lifted into a nonlinear joint transition.
use super::{
    Budget,
    hawkes::{EventKind, Mark},
    market::{Cancellation, Market, Owner},
};
use crate::Result;
use serde::{Deserialize, Serialize};

pub fn topology_key(market: &Market) -> Result<String> {
    let mut market = market.clone();
    market.normalize_public_depth()?;
    market.time = 0.0;
    market.trades.clear();
    let ids: std::collections::BTreeSet<_> = market
        .fills
        .iter()
        .map(|f| f.key.id)
        .chain(market.initial_cumulative.keys().copied())
        .collect();
    let cumulative = ids
        .into_iter()
        .map(|id| Ok((id, market.cumulative(id)?)))
        .collect::<Result<_>>()?;
    market.initial_cumulative = cumulative;
    market.fills.clear();
    for level in market.bids.values_mut().chain(market.asks.values_mut()) {
        for segment in &mut level.segments {
            if let Owner::External { born } = &mut segment.owner {
                *born = 0.0;
            }
        }
    }
    super::controller::fingerprint(&market)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgeAxis {
    pub side: i8,
    pub price: i64,
    pub segment: usize,
    pub axis: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueProbability {
    pub source: Market,
    pub destination_key: String,
    pub kind: EventKind,
    pub mark: Mark,
    pub cancellation: Cancellation,
    pub age_axes: Vec<AgeAxis>,
    pub budget: Budget,
}

impl QueueProbability {
    pub fn at(&self, x: &[f64]) -> Result<f64> {
        let mut source = self.source.clone();
        for mapping in &self.age_axes {
            let age = *x
                .get(mapping.axis)
                .ok_or("missing external queue-age coordinate")?;
            if !age.is_finite() || age < 0.0 {
                return Err("invalid queue segment age".into());
            }
            let book = match mapping.side {
                1 => &mut source.bids,
                -1 => &mut source.asks,
                _ => return Err("invalid queue-age side".into()),
            };
            let segment = book
                .get_mut(&mapping.price)
                .and_then(|level| level.segments.get_mut(mapping.segment))
                .ok_or("queue age topology changed")?;
            match &mut segment.owner {
                Owner::External { born } => *born = source.time - age,
                _ => return Err("age axis cannot overwrite own priority".into()),
            }
        }
        let branches =
            source.event_branches(self.kind, &self.mark, &self.cancellation, &self.budget)?;
        let mut probability = 0.0;
        for (next, mass) in branches {
            if topology_key(&next)? == self.destination_key {
                probability += mass;
            }
        }
        if !probability.is_finite() || !(0.0..=1.0).contains(&probability) {
            return Err("invalid shared queue branch mass".into());
        }
        Ok(probability)
    }
}
