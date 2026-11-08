//! Joint multi-order queue priors. One hypothesis specifies every order's
//! correlated rank/publication state; no product of independently sampled A_i.
use super::{
    Budget,
    inference::{Belief, Diagnostics, HiddenModel, Observation},
    market::{Level, Market, OrderKey, Owner, Segment},
    numeric::{Random, log_add, normalize_log},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Placement {
    pub key: OrderKey,
    pub side: i8,
    pub price: i64,
    pub remaining: i64,
    pub external_ahead: i64,
    pub priority: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Published {
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub included_own: Vec<OrderKey>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Prior {
    pub parameter: usize,
    pub log_weight: f64,
    pub external: Market,
    pub placements: Vec<Placement>,
    pub publication: Vec<Published>,
}
impl Prior {
    pub fn materialize(&self) -> Result<Market> {
        self.external.validate()?;
        if self.log_weight.is_nan()
            || self.log_weight == f64::INFINITY
            || self
                .external
                .bids
                .values()
                .chain(self.external.asks.values())
                .flat_map(|l| &l.segments)
                .any(|s| matches!(s.owner, Owner::Own(_)))
        {
            return Err("queue prior must specify external liquidity separately".into());
        }
        let mut seen = BTreeSet::new();
        let mut priorities = BTreeSet::new();
        let mut grouped: BTreeMap<(i8, i64), Vec<&Placement>> = BTreeMap::new();
        for p in &self.placements {
            super::compute::checkpoint()?;
            if !seen.insert(p.key.clone())
                || !priorities.insert((p.side, p.price, p.external_ahead, p.priority))
                || p.remaining <= 0
                || p.external_ahead < 0
                || ![-1, 1].contains(&p.side)
            {
                return Err("invalid correlated queue placement".into());
            }
            self.external.depth(p.side, p.price)?;
            grouped.entry((p.side, p.price)).or_default().push(p);
        }
        let mut market = self.external.clone();
        for ((side, price), mut placements) in grouped {
            super::compute::checkpoint()?;
            placements.sort_by_key(|p| (p.external_ahead, p.priority));
            let book = if side == 1 {
                &mut market.bids
            } else {
                &mut market.asks
            };
            let external = book
                .get(&price)
                .cloned()
                .unwrap_or(Level { segments: vec![] });
            let total = external.quantity()?;
            if placements.iter().any(|p| p.external_ahead > total) {
                return Err("queue rank exceeds external support".into());
            }
            // Preserve the hypothesized external age segments while inserting
            // all own orders at their common physical external-rank coordinates.
            let mut source = external.segments.into_iter();
            let mut current = source.next();
            let mut consumed = 0;
            let mut segments = Vec::new();
            for p in placements {
                while consumed < p.external_ahead {
                    super::compute::checkpoint()?;
                    let segment = current.as_mut().ok_or("queue prior depth mismatch")?;
                    let n = segment.quantity.min(p.external_ahead - consumed);
                    segments.push(Segment {
                        owner: segment.owner.clone(),
                        quantity: n,
                    });
                    segment.quantity -= n;
                    consumed += n;
                    if segment.quantity == 0 {
                        current = source.next();
                    }
                }
                segments.push(Segment {
                    owner: Owner::Own(p.key.clone()),
                    quantity: p.remaining,
                });
            }
            if let Some(s) = current {
                segments.push(s);
            }
            segments.extend(source);
            book.insert(price, Level { segments });
        }
        let mut evidence = BTreeSet::new();
        for observed in &self.publication {
            super::compute::checkpoint()?;
            if observed.quantity < 0 || !evidence.insert((observed.side, observed.price)) {
                return Err("invalid own-publication evidence".into());
            }
            let mut expected = self.external.depth(observed.side, observed.price)?;
            let mut included = BTreeSet::new();
            for key in &observed.included_own {
                if !included.insert(key) {
                    return Err("duplicate own publication identity".into());
                }
                let p = self
                    .placements
                    .iter()
                    .find(|p| p.key == *key && p.side == observed.side && p.price == observed.price)
                    .ok_or("publication references absent order")?;
                expected = expected
                    .checked_add(p.remaining)
                    .ok_or("publication quantity overflow")?;
            }
            if expected != observed.quantity {
                return Err("own publication hypothesis contradicts observed depth".into());
            }
        }
        market.validate()?;
        Ok(market)
    }
}
pub fn initialize(model: &HiddenModel, priors: &[Prior], budget: &Budget) -> Result<Belief> {
    model.validate(budget)?;
    if priors.is_empty() {
        return Err("empty joint queue prior".into());
    }
    let mut combined: BTreeMap<String, (usize, Market, f64)> = BTreeMap::new();
    for p in priors {
        super::compute::checkpoint()?;
        if p.parameter >= model.parameters.len() {
            return Err("queue prior parameter outside support".into());
        }
        if p.log_weight == f64::NEG_INFINITY {
            continue;
        }
        let m = p.materialize()?;
        let key = serde_json::to_string(&(p.parameter, &m)).map_err(|e| e.to_string())?;
        if let Some((_, _, log)) = combined.get_mut(&key) {
            *log = log_add(*log, p.log_weight);
        } else {
            if combined.len() >= budget.states {
                return Err("joint queue prior exceeds state budget".into());
            }
            combined.insert(key, (p.parameter, m, p.log_weight));
        }
    }
    let entries: Vec<_> = combined.into_values().collect();
    let (weights, _) = normalize_log(&entries.iter().map(|x| x.2).collect::<Vec<_>>())?;
    Belief::from_joint_prior(
        model,
        entries
            .into_iter()
            .zip(weights)
            .map(|((parameter, market, _), weight)| (parameter, market, weight))
            .collect(),
        budget,
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveFilter {
    pub initial_paths: usize,
    pub maximum_paths: usize,
    pub growth_factor: usize,
    pub minimum_effective_samples: f64,
    pub minimum_effective_fraction: f64,
    pub pilot_seed: u64,
    pub confirmation_seed: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub paths: usize,
    pub effective_samples: Option<f64>,
    pub zero_supported_likelihood: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Update {
    pub accepted: bool,
    pub attempts: Vec<Attempt>,
    pub confirmation: Option<Diagnostics>,
    pub reason: String,
}
impl AdaptiveFilter {
    pub fn update(
        &self,
        belief: &mut Belief,
        model: &HiddenModel,
        observation: &Observation,
        budget: &Budget,
    ) -> Result<Update> {
        if self.initial_paths == 0
            || self.maximum_paths < self.initial_paths
            || self.maximum_paths > budget.states
            || self.growth_factor <= 1
            || !self.minimum_effective_samples.is_finite()
            || self.minimum_effective_samples <= 0.0
            || !self.minimum_effective_fraction.is_finite()
            || !(0.0..=1.0).contains(&self.minimum_effective_fraction)
            || self.pilot_seed == self.confirmation_seed
        {
            return Err("invalid adaptive bridge precision contract".into());
        }
        let adequate = |d: &Diagnostics| {
            d.effective_samples >= self.minimum_effective_samples
                && d.effective_samples / d.particles as f64 >= self.minimum_effective_fraction
        };
        let mut paths = self.initial_paths;
        let mut attempts = Vec::new();
        loop {
            super::compute::checkpoint()?;
            let mut pilot = belief.clone();
            let d = match pilot.update(
                model,
                observation,
                paths,
                &mut Random::new(self.pilot_seed),
                budget,
            ) {
                Ok(d) => Some(d),
                Err(e) if e == "observation has zero supported likelihood" => None,
                Err(e) => return Err(e),
            };
            let stop = d.as_ref().is_some_and(&adequate) || paths == self.maximum_paths;
            attempts.push(Attempt {
                paths,
                effective_samples: d.as_ref().map(|d| d.effective_samples),
                zero_supported_likelihood: d.is_none(),
            });
            if stop {
                break;
            }
            paths = paths
                .checked_mul(self.growth_factor)
                .unwrap_or(self.maximum_paths)
                .min(self.maximum_paths);
        }
        // Pilot selection and reported posterior use independent streams. An
        // inadequate confirmation never replaces the previously usable belief.
        let mut confirmed = belief.clone();
        let d =
            match confirmed.update(
                model,
                observation,
                paths,
                &mut Random::new(self.confirmation_seed),
                budget,
            ) {
                Ok(d) => d,
                Err(e) if e == "observation has zero supported likelihood" => return Ok(Update {
                    accepted: false,
                    attempts,
                    confirmation: None,
                    reason:
                        "independent bridge has no supported evidence; expand latent-path support"
                            .into(),
                }),
                Err(e) => return Err(e),
            };
        let accepted = adequate(&d);
        if accepted {
            *belief = confirmed;
        }
        Ok(Update{accepted,attempts,confirmation:Some(d),reason:if accepted{"independent confirmation met declared particle precision"}else{"particle precision exhausted; previous posterior retained and new risk must remain blocked"}.into()})
    }
}
