//! Compile the existing shared queue mechanics into continuous belief kernels.
//! A state catalogue is an explicit support domain, not an empirical maximum
//! quantity. Missing destinations remain errors rather than renormalized mass.
use super::{
    Budget,
    belief_qvi::{Affine, MarkedObservation, Nonlinear, Reset},
    hawkes::{EventKind, Mark},
    market::{Cancellation, Market, Owner},
    wealth::{FillLeg, LinearWealth},
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub fn topology_key(market: &Market) -> Result<String> {
    let mut market = market.clone();
    market.time = 0.0;
    market.trades.clear();
    // Preserve lifetime own fills while removing their delivery timestamps.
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
                .and_then(|l| l.segments.get_mut(mapping.segment))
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueLift {
    pub label: String,
    pub kind: EventKind,
    pub mark: Mark,
    pub sources: Vec<Market>,
    pub destinations: Vec<Market>,
    /// Conditional marked Hawkes rate by source hidden hypothesis.
    pub source_rates: Vec<Affine>,
    /// Hidden regime/command histories that a market event cannot change.
    /// Equal queue topology in different groups is intentionally kept distinct.
    pub source_groups: Vec<String>,
    pub destination_groups: Vec<String>,
    pub cancellation: Vec<Cancellation>,
    pub age_axes: Vec<Vec<AgeAxis>>,
    pub reset: Reset,
    pub source_mode: usize,
    pub destination_mode: usize,
    pub maker_fee: f64,
    pub wealth: LinearWealth,
    pub dimension: usize,
    pub budget: Budget,
}
impl QueueLift {
    pub fn compile(&self) -> Result<MarkedObservation> {
        let n = self.sources.len();
        if n == 0
            || self.destinations.len() != n
            || self.source_rates.len() != n
            || self.cancellation.len() != n
            || self.age_axes.len() != n
            || self.source_groups.len() != n
            || self.destination_groups.len() != n
            || !self.maker_fee.is_finite()
            || self.reset.mode != self.destination_mode
        {
            return Err("joint queue lift dimension/fee mismatch".into());
        }
        self.budget.validate()?;
        let constant = |value| Affine {
            intercept: value,
            coefficients: vec![0.0; self.dimension],
            nonlinear: Vec::new(),
        };
        let mut kernel = vec![vec![constant(0.0); n]; n];
        let mut wealth = vec![vec![constant(0.0); n]; n];
        let mut lookup: BTreeMap<(String, String), usize> = BTreeMap::new();
        for (j, destination) in self.destinations.iter().enumerate() {
            let key = topology_key(destination)?;
            if lookup
                .insert((self.destination_groups[j].clone(), key), j)
                .is_some()
            {
                return Err(
                    "queue destination aliases latent hypotheses; retain regime/execution identity"
                        .into(),
                );
            }
        }
        for (i, source) in self.sources.iter().enumerate() {
            // Enumerate ALL allocation branches using the existing queue engine.
            // Parameters alter probabilities, not the physically feasible split.
            let mut emitted = std::collections::BTreeSet::new();
            for (next, probability) in
                source.event_branches(self.kind, &self.mark, &self.cancellation[i], &self.budget)?
            {
                if probability == 0.0 {
                    continue;
                }
                let key = topology_key(&next)?;
                let j = *lookup
                    .get(&(self.source_groups[i].clone(), key.clone()))
                    .ok_or("queue transition exits declared latent support; expand catalogue")?;
                if !emitted.insert(j) {
                    continue;
                }
                let branch = QueueProbability {
                    source: source.clone(),
                    destination_key: key,
                    kind: self.kind,
                    mark: self.mark.clone(),
                    cancellation: self.cancellation[i].clone(),
                    age_axes: self.age_axes[i].clone(),
                    budget: self.budget.clone(),
                };
                kernel[i][j].nonlinear.push(Nonlinear::Product {
                    left: Box::new(self.source_rates[i].clone()),
                    right: Box::new(Affine {
                        intercept: 0.0,
                        coefficients: vec![0.0; self.dimension],
                        nonlinear: vec![Nonlinear::Queue {
                            probability: Box::new(branch),
                        }],
                    }),
                });
                let fills = next
                    .fills
                    .get(source.fills.len()..)
                    .ok_or("queue engine lost fill prefix")?
                    .iter()
                    .map(|f| FillLeg {
                        liquidity: Some(super::wealth::Liquidity::Maker),
                        price_axis: None,
                        fee_rate: None,
                        side: f.side,
                        lots: f.quantity,
                        price_ticks: f.price as f64,
                        fee: f.price as f64
                            * f.quantity as f64
                            * self.wealth.tick_lot_value
                            * self.maker_fee,
                    })
                    .collect::<Vec<_>>();
                // The reward is q' m' u - q m u + cash with m' = m + shift
                // (wealth.rs), while the continuation reads m' from the reset
                // m' = scale*m + shift_reset + sum_k coupling_k x_k. Both
                // describe one mark only if the mark axis is reset to
                // m + shift: scale 1, shift_reset = shift, no couplings.
                let shift = next.mark_price - source.mark_price;
                let axis = self.wealth.mark_axis;
                if self.reset.scale.get(axis) != Some(&1.0)
                    || self
                        .reset
                        .shift
                        .get(axis)
                        .is_none_or(|v| (v - shift).abs() > 1e-12 * (1.0 + shift.abs()))
                    || self
                        .reset
                        .couplings
                        .get(axis)
                        .is_some_and(|row| row.iter().any(|v| *v != 0.0))
                {
                    return Err("mark reward disagrees with the coordinate reset".into());
                }
                wealth[i][j] = self.wealth.transition(
                    self.dimension,
                    (self.source_mode, i),
                    (self.destination_mode, j),
                    next.mark_price - source.mark_price,
                    &fills,
                    0.0,
                )?;
            }
        }
        Ok(MarkedObservation {
            label: self.label.clone(),
            kernel,
            wealth,
            reset: self.reset.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lift(shift: f64) -> QueueLift {
        let source = crate::joint::market::tests::book(2);
        let mut destination = source.clone();
        destination.mark_price += 1.0;
        QueueLift {
            label: "mark".into(),
            kind: EventKind::MarkUp,
            mark: Mark {
                quantity: 1,
                offset: 0,
            },
            sources: vec![source],
            destinations: vec![destination],
            source_rates: vec![Affine {
                intercept: 1.0,
                coefficients: vec![0.0],
                nonlinear: vec![],
            }],
            source_groups: vec!["g".into()],
            destination_groups: vec!["g".into()],
            cancellation: vec![Cancellation {
                age_coefficient: 0.0,
                rank_coefficient: 0.0,
            }],
            age_axes: vec![vec![]],
            reset: Reset {
                couplings: vec![],
                mode: 0,
                scale: vec![1.0],
                shift: vec![shift],
            },
            source_mode: 0,
            destination_mode: 0,
            maker_fee: 0.0,
            wealth: LinearWealth {
                tick_lot_value: 1.0,
                mark_axis: 0,
                inventory: vec![vec![2]],
            },
            dimension: 1,
            budget: Budget {
                events: 10,
                states: 10,
                iterations: 10,
                tolerance: 1e-9,
            },
        }
    }

    /// The reward books q*(m' - m)*u from the engine's mark shift, and the
    /// terminal/continuation term reads m from the reset coordinate. They
    /// describe one mark only if reset maps m to m + (m' - m): with q = 2 a
    /// reset that leaves the mark axis unchanged would credit q*u = 2u in the
    /// reward without the offsetting change in the later -q*m term.
    #[test]
    fn mark_reward_must_match_the_coordinate_reset() {
        lift(1.0).compile().unwrap();
        assert!(lift(0.0).compile().is_err());
    }
}
