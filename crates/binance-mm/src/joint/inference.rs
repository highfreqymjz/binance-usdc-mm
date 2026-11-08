//! Rao-Blackwellized latent-path bridge: cancellation allocations are summed,
//! event times/marks are sampled. A batch contributes ONE joint likelihood.
use super::{
    Budget,
    hawkes::{Memory, Parameters, validate_ensemble},
    latency::{Censor, Hazard, Sample},
    market::{Cancellation, LatentEvent, Market, OrderKey, next_event},
    numeric::{Random, normalize_log, positive_mass},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepthEvidence {
    pub side: i8,
    pub price: i64,
    pub lower: i64,
    pub upper: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradeEvidence {
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivateEvidence {
    pub key: OrderKey,
    pub cumulative: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceEvidence {
    pub lower: f64,
    pub upper: f64,
}
impl PriceEvidence {
    fn valid(&self) -> bool {
        self.lower.is_finite()
            && self.upper.is_finite()
            && self.lower > 0.0
            && self.upper >= self.lower
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub local_sequence: u64,
    pub received_at: f64,
    /// Interval in the local monotonic clock, including clock-offset uncertainty.
    pub source_lower: f64,
    pub source_upper: f64,
    pub depth: Vec<DepthEvidence>,
    /// Aggregates since this source's previous cursor, NOT latent order counts.
    pub trades: Vec<TradeEvidence>,
    pub private: Vec<PrivateEvidence>,
    pub source: String,
    pub latency_features: Vec<f64>,
    #[serde(default)]
    pub reference: Option<PriceEvidence>,
    #[serde(default)]
    pub mark_price: Option<PriceEvidence>,
}
impl Observation {
    fn validate(&self, last: f64, sequence: u64) -> Result<()> {
        if self.reference.as_ref().is_some_and(|p| !p.valid())
            || self.mark_price.as_ref().is_some_and(|p| !p.valid())
            || self.local_sequence <= sequence
            || self.source.is_empty()
            || !self.received_at.is_finite()
            || self.received_at < last
            || !self.source_lower.is_finite()
            || !self.source_upper.is_finite()
            || self.source_upper < self.source_lower
            || self.source_upper > self.received_at
            || self.depth.iter().any(|d| {
                ![-1, 1].contains(&d.side) || d.price <= 0 || d.lower < 0 || d.upper < d.lower
            })
            || self
                .trades
                .iter()
                .any(|t| ![-1, 1].contains(&t.side) || t.price <= 0 || t.quantity < 0)
            || self.private.iter().any(|p| p.cumulative < 0)
        {
            return Err("invalid causal observation batch".into());
        }
        let mut depths = BTreeSet::new();
        let mut trades = BTreeSet::new();
        let mut private = BTreeSet::new();
        if self.depth.iter().any(|d| !depths.insert((d.side, d.price)))
            || self
                .trades
                .iter()
                .any(|t| !trades.insert((t.side, t.price)))
            || self.private.iter().any(|p| !private.insert(p.key.clone()))
            || self.latency_features.iter().any(|x| !x.is_finite())
        {
            return Err("duplicate aggregate evidence or invalid delivery features".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub market: Market,
    pub parameter: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hypothesis {
    pub weight: f64,
    pub parameter: usize,
    pub run_length: u64,
    pub memory: Memory,
    pub market: Market,
    pub origin: f64,
    pub history: Vec<LatentEvent>,
    /// Retained event snapshots allow late evidence to condition present belief
    /// without altering a previously issued decision.
    pub checkpoints: Vec<Checkpoint>,
    pub trade_cursors: BTreeMap<String, BTreeMap<String, i64>>,
    pub source_cursors: BTreeMap<String, f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HiddenModel {
    pub parameters: Vec<Parameters>,
    pub prior: Vec<f64>,
    pub transition: Vec<Vec<f64>>,
    /// Hazard per second, conditioned on the current hidden hypothesis.
    pub change_rates: Vec<f64>,
    pub state_rates: Vec<f64>,
    pub cancellations: Vec<Cancellation>,
    pub deliveries: Vec<Hazard>,
}
impl HiddenModel {
    pub fn validate(&self, budget: &Budget) -> Result<()> {
        budget.validate()?;
        validate_ensemble(&self.parameters, budget.tolerance, budget.iterations)?;
        let n = self.parameters.len();
        if self.prior.len() != n
            || self.transition.len() != n
            || self.change_rates.len() != n
            || self.state_rates.len() != n
            || self.state_rates.iter().any(|r| !r.is_finite() || *r < 0.0)
            || self.cancellations.len() != n
            || self.deliveries.len() != n
            || self.change_rates.iter().any(|r| !r.is_finite() || *r < 0.0)
            || (positive_mass(&self.prior)? - 1.0).abs() > budget.tolerance
        {
            return Err("invalid hidden-state prior".into());
        }
        for row in &self.transition {
            super::compute::checkpoint()?;
            if row.len() != n || (positive_mass(row)? - 1.0).abs() > budget.tolerance {
                return Err("invalid hidden transition law".into());
            }
        }
        if self
            .cancellations
            .iter()
            .any(|c| !c.age_coefficient.is_finite() || !c.rank_coefficient.is_finite())
        {
            return Err("invalid cancellation parameters".into());
        }
        for d in &self.deliveries {
            super::compute::checkpoint()?;
            d.validate()?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Diagnostics {
    pub log_evidence: f64,
    pub effective_samples: f64,
    pub resampled_mass: f64,
    pub particles: usize,
    pub maximum_normalized_weight: f64,
    /// This is Monte Carlo degeneracy, not a certificate of model accuracy.
    pub exhausted: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Belief {
    pub hypotheses: Vec<Hypothesis>,
    pub available_at: f64,
    pub local_sequence: u64,
    pub diagnostics: Diagnostics,
}
impl Belief {
    pub fn new(model: &HiddenModel, market: Market, budget: &Budget) -> Result<Self> {
        model.validate(budget)?;
        market.validate()?;
        let time = market.time;
        let mut hypotheses = Vec::new();
        for (i, p) in model.prior.iter().enumerate() {
            super::compute::checkpoint()?;
            if *p > 0.0 {
                hypotheses.push(Hypothesis {
                    weight: *p,
                    parameter: i,
                    run_length: 0,
                    memory: Memory::empty(&model.parameters[i], time)?,
                    market: market.clone(),
                    origin: time,
                    history: vec![],
                    checkpoints: vec![Checkpoint {
                        market: market.clone(),
                        parameter: i,
                    }],
                    trade_cursors: BTreeMap::new(),
                    source_cursors: BTreeMap::new(),
                });
            }
        }
        Ok(Self {
            hypotheses,
            available_at: time,
            local_sequence: 0,
            diagnostics: Diagnostics::default(),
        })
    }
    pub fn validate(&self, model: &HiddenModel, budget: &Budget) -> Result<()> {
        model.validate(budget)?;
        if !self.available_at.is_finite()
            || self.hypotheses.is_empty()
            || self.hypotheses.len() > budget.states
        {
            return Err("invalid belief support or time".into());
        }
        let weights: Vec<f64> = self.hypotheses.iter().map(|h| h.weight).collect();
        if (positive_mass(&weights)? - 1.0).abs() > budget.tolerance {
            return Err("belief probability not normalized".into());
        }
        for h in &self.hypotheses {
            super::compute::checkpoint()?;
            let p = model
                .parameters
                .get(h.parameter)
                .ok_or("belief parameter version invalid")?;
            h.market.validate()?;
            h.memory.validate(p)?;
            if !h.origin.is_finite()
                || h.origin > self.available_at
                || h.market.time != self.available_at
                || h.memory.time != self.available_at
                || h.history.len() > budget.events
                || h.checkpoints.is_empty()
                || h.checkpoints[0].market.time != h.origin
                || h.checkpoints.len() > budget.events.saturating_mul(2).saturating_add(1)
            {
                return Err("belief retained-history contract invalid".into());
            }
            let mut memory = Memory::empty(p, h.origin)?;
            for e in &h.history {
                super::compute::checkpoint()?;
                if e.time > self.available_at {
                    return Err("future latent event in belief".into());
                }
                memory.advance(p, e.time)?;
                memory.excite(p, e.channel, &e.mark)?;
            }
            memory.advance(p, self.available_at)?;
            if memory
                .h
                .iter()
                .flatten()
                .zip(h.memory.h.iter().flatten())
                .any(|(a, b)| (a - b).abs() > budget.tolerance * (1.0 + a.abs()))
            {
                return Err("Hawkes memory does not match retained history/version".into());
            }
            let mut last = h.origin;
            for c in &h.checkpoints {
                super::compute::checkpoint()?;
                c.market.validate()?;
                if c.parameter >= model.parameters.len()
                    || c.market.time < last
                    || c.market.time > self.available_at
                {
                    return Err("invalid causal checkpoint history".into());
                }
                last = c.market.time;
            }
            if h.source_cursors.iter().any(|(source, t)| {
                source.is_empty() || !t.is_finite() || *t < h.origin || *t > self.available_at
            }) || h.trade_cursors.iter().any(|(source, c)| {
                source.is_empty()
                    || c.iter().any(|(key, q)| {
                        *q < 0 || *q > h.market.trades.get(key).copied().unwrap_or(0)
                    })
            }) {
                return Err("invalid observation cursor".into());
            }
        }
        Ok(())
    }
    pub fn from_joint_prior(
        model: &HiddenModel,
        states: Vec<(usize, Market, f64)>,
        budget: &Budget,
    ) -> Result<Self> {
        model.validate(budget)?;
        if states.is_empty() || states.len() > budget.states {
            return Err("joint prior state capacity".into());
        }
        let time = states[0].1.time;
        let mut hypotheses = Vec::new();
        for (parameter, market, weight) in states {
            super::compute::checkpoint()?;
            market.validate()?;
            let p = model
                .parameters
                .get(parameter)
                .ok_or("joint prior parameter version")?;
            if market.time != time || !weight.is_finite() || weight < 0.0 {
                return Err("invalid joint prior time or mass".into());
            }
            if weight == 0.0 {
                continue;
            }
            hypotheses.push(Hypothesis {
                weight,
                parameter,
                run_length: 0,
                memory: Memory::empty(p, time)?,
                market: market.clone(),
                origin: time,
                history: vec![],
                checkpoints: vec![Checkpoint { market, parameter }],
                trade_cursors: BTreeMap::new(),
                source_cursors: BTreeMap::new(),
            });
        }
        let mass = positive_mass(&hypotheses.iter().map(|h| h.weight).collect::<Vec<_>>())?;
        if (mass - 1.0).abs() > budget.tolerance {
            return Err("joint prior probability not normalized".into());
        }
        Ok(Self {
            hypotheses,
            available_at: time,
            local_sequence: 0,
            diagnostics: Diagnostics::default(),
        })
    }
    /// Atomic update: failure retains the old posterior. `paths` is a numerical
    /// budget, not a permanently fixed queue/run-length support.
    pub fn update(
        &mut self,
        model: &HiddenModel,
        observation: &Observation,
        paths: usize,
        rng: &mut Random,
        budget: &Budget,
    ) -> Result<Diagnostics> {
        self.validate(model, budget)?;
        observation.validate(self.available_at, self.local_sequence)?;
        if self
            .hypotheses
            .iter()
            .any(|h| observation.source_lower < h.origin)
        {
            return Err("observation timestamp interval predates retained support".into());
        }
        if paths == 0 || paths > budget.states {
            return Err("invalid bridge path budget".into());
        }
        let mut branches = self.hypotheses.clone();
        for h in &mut branches {
            super::compute::checkpoint()?;
            h.run_length = h.run_length.checked_add(1).ok_or("run length overflow")?;
        }
        let mut resampled_mass = 0.0;
        // Particle allocation samples joint (r,z,theta), preserving correlations.
        branches = resample(&branches, paths, rng)?;
        let mut particles = propagate(
            branches,
            model,
            observation.received_at,
            rng,
            budget,
            &mut resampled_mass,
        )?;
        let mut logs = Vec::with_capacity(particles.len());
        for h in &mut particles {
            super::compute::checkpoint()?;
            let lower = observation.source_lower.max(h.origin);
            if observation.source_upper < lower {
                logs.push(f64::NEG_INFINITY);
                continue;
            }
            let width = observation.source_upper - lower;
            let source = if width == 0.0 {
                lower
            } else {
                lower + rng.uniform() * width
            };
            if h.source_cursors
                .get(&observation.source)
                .is_some_and(|t| source < *t)
            {
                logs.push(f64::NEG_INFINITY);
                continue;
            }
            let at = h
                .checkpoints
                .iter()
                .rev()
                .find(|p| p.market.time <= source)
                .ok_or("observation predates retained bridge history")?;
            let ll = joint_observation(
                &at.market,
                h.trade_cursors.get(&observation.source),
                observation,
            )?;
            let delay = observation.received_at - source;
            let delivery = model.deliveries[at.parameter].log_likelihood(&Sample {
                features: observation.latency_features.clone(),
                censor: Censor::Exact(delay),
                entry: 0.0,
                weight: 1.0,
            })?;
            // Uniform proposal over the timestamp interval: account for its density.
            logs.push(h.weight.ln() + ll + delivery + if width > 0.0 { width.ln() } else { 0.0 });
            h.trade_cursors
                .insert(observation.source.clone(), at.market.trades.clone());
            h.source_cursors.insert(observation.source.clone(), source);
        }
        let (weights, log_evidence) = normalize_log(&logs)?;
        let effective_samples = 1.0 / weights.iter().map(|p| p * p).sum::<f64>();
        let maximum_normalized_weight = weights.iter().copied().fold(0.0, f64::max);
        for (h, w) in particles.iter_mut().zip(weights) {
            super::compute::checkpoint()?;
            h.weight = w;
        }
        particles.retain(|h| h.weight > 0.0);
        let diagnostics = Diagnostics {
            log_evidence,
            effective_samples,
            resampled_mass,
            particles: particles.len(),
            maximum_normalized_weight,
            exhausted: effective_samples < 2.0,
        };
        self.hypotheses = particles;
        self.available_at = observation.received_at;
        self.local_sequence = observation.local_sequence;
        self.diagnostics = diagnostics.clone();
        Ok(diagnostics)
    }
    pub fn run_length_mass(&self) -> BTreeMap<u64, f64> {
        let mut out = BTreeMap::new();
        for h in &self.hypotheses {
            *out.entry(h.run_length).or_default() += h.weight;
        }
        out
    }
}
fn joint_observation(
    market: &Market,
    cursor: Option<&BTreeMap<String, i64>>,
    o: &Observation,
) -> Result<f64> {
    for (evidence, price) in [
        (&o.reference, market.reference),
        (&o.mark_price, market.mark_price),
    ] {
        if evidence
            .as_ref()
            .is_some_and(|e| price < e.lower || price > e.upper)
        {
            return Ok(f64::NEG_INFINITY);
        }
    }
    for d in &o.depth {
        super::compute::checkpoint()?;
        let q = market.depth(d.side, d.price)?;
        if q < d.lower || q > d.upper {
            return Ok(f64::NEG_INFINITY);
        }
    }
    for t in &o.trades {
        super::compute::checkpoint()?;
        let key = format!("{}:{}", t.side, t.price);
        let current = market.trades.get(&key).copied().unwrap_or(0);
        let previous = cursor.and_then(|c| c.get(&key)).copied().unwrap_or(0);
        if current
            .checked_sub(previous)
            .ok_or("trade cursor regression")?
            != t.quantity
        {
            return Ok(f64::NEG_INFINITY);
        }
    }
    for p in &o.private {
        super::compute::checkpoint()?;
        let cumulative = market
            .fills
            .iter()
            .filter(|f| f.key == p.key)
            .try_fold(0_i64, |a, f| {
                a.checked_add(f.quantity).ok_or("cumulative fill overflow")
            })?;
        if cumulative != p.cumulative {
            return Ok(f64::NEG_INFINITY);
        }
    }
    Ok(0.0)
}
pub fn resample(
    particles: &[Hypothesis],
    count: usize,
    rng: &mut Random,
) -> Result<Vec<Hypothesis>> {
    if count == 0 {
        return Err("zero resampling budget".into());
    }
    let weights: Vec<f64> = particles.iter().map(|p| p.weight).collect();
    let total = positive_mass(&weights)?;
    let offset = rng.uniform() / count as f64;
    let mut index = 0;
    let mut cumulative = weights[0] / total;
    let mut result = Vec::with_capacity(count);
    for i in 0..count {
        super::compute::checkpoint()?;
        let u = offset + i as f64 / count as f64;
        while cumulative < u && index + 1 < weights.len() {
            super::compute::checkpoint()?;
            index += 1;
            cumulative += weights[index] / total;
        }
        let mut h = particles[index].clone();
        h.weight = total / count as f64;
        result.push(h);
    }
    Ok(result)
}
pub fn propagate(
    mut paths: Vec<Hypothesis>,
    model: &HiddenModel,
    end: f64,
    rng: &mut Random,
    budget: &Budget,
    resampled_mass: &mut f64,
) -> Result<Vec<Hypothesis>> {
    for _ in 0..budget.events {
        super::compute::checkpoint()?;
        let mut next = Vec::new();
        let mut complete = true;
        for mut h in paths {
            super::compute::checkpoint()?;
            if h.market.time >= end {
                next.push(h);
                continue;
            }
            if let Some(e) = advance_kernel(model, &mut h, end, rng, budget)? {
                let p = &model.parameters[h.parameter];
                complete = false;
                h.market.time = e.time;
                for (market, weight) in h.market.event_branches_with_step(
                    p.channels[e.channel].kind,
                    &e.mark,
                    p.channels[e.channel].price_step,
                    &model.cancellations[h.parameter],
                    budget,
                )? {
                    super::compute::checkpoint()?;
                    let mut branch = h.clone();
                    branch.market = market;
                    branch.weight *= weight;
                    branch.checkpoints.push(Checkpoint {
                        market: branch.market.clone(),
                        parameter: branch.parameter,
                    });
                    next.push(branch);
                }
            } else {
                h.market.time = end;
                next.push(h);
            }
        }
        if next.len() > budget.states {
            *resampled_mass += next.iter().map(|h| h.weight).sum::<f64>();
            next = resample(&next, budget.states, rng)?;
        }
        if complete {
            return Ok(next);
        }
        paths = next;
    }
    Err("joint bridge event budget exhausted".into())
}

/// Shared PDMP kernel for both observation bridges and counterfactual rollouts.
/// Hidden-state jumps and structural resets compete in continuous time with
/// marked market arrivals; each new kernel is warmed from the same latent history.
pub fn advance_kernel(
    model: &HiddenModel,
    h: &mut Hypothesis,
    end: f64,
    rng: &mut Random,
    budget: &Budget,
) -> Result<Option<LatentEvent>> {
    for _ in 0..budget.events {
        super::compute::checkpoint()?;
        let source = h.parameter;
        let switch_rate = model.state_rates[source] + model.change_rates[source];
        let switch = if switch_rate > 0.0 {
            h.market.time + rng.exponential(switch_rate)?
        } else {
            f64::INFINITY
        };
        let boundary = end.min(switch);
        if let Some(event) = next_event(
            &model.parameters[source],
            &mut h.memory,
            &h.market,
            boundary,
            rng,
            budget,
        )? {
            h.market.time = event.time;
            if h.history.len() >= budget.events {
                return Err("warm-up history capacity exhausted".into());
            }
            h.history.push(event.clone());
            return Ok(Some(event));
        }
        h.market.time = boundary;
        if boundary == end {
            return Ok(None);
        }
        let reset = rng.uniform() * switch_rate < model.change_rates[source];
        let target = rng.categorical(if reset {
            &model.prior
        } else {
            &model.transition[source]
        })?;
        if reset {
            h.run_length = 0;
        }
        if target != source {
            let p = &model.parameters[target];
            let mut memory = Memory::empty(p, h.origin)?;
            for e in &h.history {
                super::compute::checkpoint()?;
                memory.advance(p, e.time)?;
                memory.excite(p, e.channel, &e.mark)?;
            }
            memory.advance(p, boundary)?;
            h.memory = memory;
            h.parameter = target;
            h.checkpoints.push(Checkpoint {
                market: h.market.clone(),
                parameter: target,
            });
        }
    }
    Err("hidden transition budget exhausted".into())
}
