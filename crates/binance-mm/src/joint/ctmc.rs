//! Sparse frozen conditional queue backend built from the SAME market mechanics.
//! An explicit overflow state retains all probability outside the finite support.
use super::{
    Budget,
    hawkes::{EventKind, Mark, Memory, Parameters},
    market::{Cancellation, Market, OrderKey},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrozenEvent {
    Market {
        kind: EventKind,
        mark: Mark,
        #[serde(default = "super::hawkes::unit_price_step")]
        price_step: f64,
    },
    Cancel(OrderKey),
    OutsideSupport,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RatedEvent {
    pub rate: f64,
    pub event: FrozenEvent,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseGenerator {
    pub states: Vec<Market>,
    /// Non-diagonal rates. Index states.len() is an absorbing unsupported state.
    pub rows: Vec<BTreeMap<usize, f64>>,
    pub outside: usize,
    /// State-preserving reward events need not disappear with the diagonal.
    pub reward_rates: Vec<f64>,
}
pub fn build(
    initial: &Market,
    events: &[RatedEvent],
    cancel: &Cancellation,
    budget: &Budget,
    reward: impl FnMut(&Market, &FrozenEvent, &Market) -> Result<f64>,
) -> Result<SparseGenerator> {
    build_conditional(initial, |_| Ok(events.to_vec()), cancel, budget, reward)
}
pub fn build_conditional(
    initial: &Market,
    mut events_for_state: impl FnMut(&Market) -> Result<Vec<RatedEvent>>,
    cancel: &Cancellation,
    budget: &Budget,
    mut reward: impl FnMut(&Market, &FrozenEvent, &Market) -> Result<f64>,
) -> Result<SparseGenerator> {
    budget.validate()?;
    initial.validate()?;
    let tracked: Vec<OrderKey> = initial
        .bids
        .values()
        .chain(initial.asks.values())
        .flat_map(|l| &l.segments)
        .filter_map(|s| {
            if let super::market::Owner::Own(k) = &s.owner {
                Some(k.clone())
            } else {
                None
            }
        })
        .collect();
    let mut states = vec![initial.clone()];
    let mut indices = BTreeMap::new();
    indices.insert(key(initial)?, 0);
    let mut queue = VecDeque::from([0]);
    let mut rows = vec![BTreeMap::new()];
    let mut rewards = vec![0.0];
    // Sentinel is rewritten after enumeration, never confused with a real state.
    while let Some(i) = queue.pop_front() {
        super::compute::checkpoint()?;
        let source = states[i].clone();
        if !tracked.is_empty() && tracked.iter().all(|k| source.remaining(k) == 0) {
            continue;
        }
        let events = events_for_state(&source)?;
        if events.iter().any(|e| !e.rate.is_finite() || e.rate < 0.0) {
            return Err("invalid frozen rate".into());
        }
        for e in &events {
            super::compute::checkpoint()?;
            if e.rate == 0.0 {
                continue;
            }
            let branches = match &e.event {
                FrozenEvent::OutsideSupport => {
                    *rows[i].entry(usize::MAX).or_default() += e.rate;
                    continue;
                }
                FrozenEvent::Cancel(k) => {
                    let mut m = source.clone();
                    m.cancel_identity(k.id)?;
                    vec![(m, 1.0)]
                }
                FrozenEvent::Market {
                    kind,
                    mark,
                    price_step,
                } => source.event_branches_with_step(*kind, mark, *price_step, cancel, budget)?,
            };
            for (next, prob) in branches {
                super::compute::checkpoint()?;
                let serialized = key(&next)?;
                let dest = if let Some(j) = indices.get(&serialized) {
                    *j
                } else if states.len() < budget.states {
                    let j = states.len();
                    indices.insert(serialized, j);
                    states.push(next.clone());
                    rows.push(BTreeMap::new());
                    rewards.push(0.0);
                    queue.push_back(j);
                    j
                } else {
                    usize::MAX
                };
                if dest == usize::MAX {
                    *rows[i].entry(dest).or_default() += e.rate * prob;
                    continue;
                }
                let r = reward(&source, &e.event, &next)?;
                if !r.is_finite() {
                    return Err("invalid CTMC reward".into());
                }
                rewards[i] += e.rate * prob * r;
                if dest != i {
                    *rows[i].entry(dest).or_default() += e.rate * prob;
                }
            }
        }
    }
    let outside = states.len();
    for row in &mut rows {
        super::compute::checkpoint()?;
        if let Some(rate) = row.remove(&usize::MAX) {
            row.insert(outside, rate);
        }
    }
    rows.push(BTreeMap::new());
    rewards.push(0.0);
    Ok(SparseGenerator {
        states,
        rows,
        outside,
        reward_rates: rewards,
    })
}
fn key(market: &Market) -> Result<String> {
    let mut m = market.clone();
    // Cumulative public trade records are observation bookkeeping, not queue
    // state. Retain cumulative own fills as the partial-fill reward state.
    m.trades.clear();
    serde_json::to_string(&m).map_err(|e| e.to_string())
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Propagation {
    pub probabilities: Vec<f64>,
    pub poisson_error_bound: f64,
    pub unsupported_mass: f64,
    pub expected_reward: f64,
    /// Absolute truncation bound in reward units; excludes model/support error.
    pub reward_error_bound: f64,
    pub matrix_products: usize,
}
impl SparseGenerator {
    /// Segmented uniformization avoids exp(-nu*t) underflow. Rewards use an
    /// augmented block transition (uniformized Markov reward process).
    pub fn propagate(&self, dt: f64, tolerance: f64, products: usize) -> Result<Propagation> {
        let n = self.rows.len();
        if n == 0
            || self.outside >= n
            || self.reward_rates.len() != n
            || self.reward_rates.iter().any(|v| !v.is_finite())
            || !dt.is_finite()
            || dt < 0.0
            || !tolerance.is_finite()
            || tolerance <= 0.0
            || tolerance >= 1.0
            || products == 0
        {
            return Err("invalid sparse uniformization input".into());
        }
        let mut exits = Vec::new();
        for (i, row) in self.rows.iter().enumerate() {
            super::compute::checkpoint()?;
            if row
                .iter()
                .any(|(j, v)| *j >= n || *j == i || !v.is_finite() || *v < 0.0)
            {
                return Err("invalid sparse generator".into());
            }
            let exit: f64 = row.values().sum();
            if !exit.is_finite() {
                return Err("generator rate overflow".into());
            }
            exits.push(exit);
        }
        let nu = exits.iter().copied().fold(0.0, f64::max);
        let mut probability = vec![0.0; n];
        probability[0] = 1.0;
        if nu == 0.0 || dt == 0.0 {
            return Ok(Propagation {
                probabilities: probability,
                poisson_error_bound: 0.0,
                unsupported_mass: 0.0,
                expected_reward: self.reward_rates[0] * dt,
                reward_error_bound: 0.0,
                matrix_products: 0,
            });
        }
        // Segment mean <= 1 controls Poisson arithmetic independently of scale.
        let segments = (nu * dt).ceil().max(1.0);
        if !segments.is_finite() || segments > products as f64 {
            return Err("uniformization subdivision exceeds product budget".into());
        }
        let segments = segments as usize;
        let mu = nu * dt / segments as f64;
        let local = tolerance / segments as f64;
        let mut error = 0.0;
        let mut used = 0;
        let mut reward = 0.0;
        let max_reward_rate = self
            .reward_rates
            .iter()
            .map(|v| v.abs())
            .fold(0.0, f64::max);
        let mut omitted_first_moment = 0.0;
        for _ in 0..segments {
            super::compute::checkpoint()?;
            let mut state = probability.clone();
            let mut path_reward = reward;
            let mut weight = (-mu).exp();
            let mut out: Vec<f64> = state.iter().map(|p| p * weight).collect();
            let mut out_reward = path_reward * weight;
            let mut k = 0;
            loop {
                // Geometric majorant of the Poisson tail, not 1-cumulative_mass
                // subtraction, which loses significance for tight tolerances.
                let next_weight = weight * mu / (k + 1) as f64;
                let ratio = mu / (k + 2) as f64;
                let bound = next_weight / (1.0 - ratio);
                if bound <= local {
                    error += bound;
                    // E[N 1{N>k}] = mu P(N>=k). The retained kth
                    // weight plus the tail majorant bounds P(N>=k).
                    omitted_first_moment += mu * (weight + bound) / nu;
                    break;
                }
                if used == products {
                    return Err("uniformization error budget not reached".into());
                }
                used += 1;
                k += 1;
                let mut next = vec![0.0; n];
                let mut next_reward = path_reward;
                for i in 0..n {
                    super::compute::checkpoint()?;
                    next[i] += state[i] * (1.0 - exits[i] / nu);
                    for (j, rate) in &self.rows[i] {
                        super::compute::checkpoint()?;
                        next[*j] += state[i] * rate / nu;
                    }
                    next_reward += state[i] * self.reward_rates[i] / nu;
                }
                state = next;
                path_reward = next_reward;
                weight = next_weight;
                for (i, p) in state.iter().enumerate() {
                    super::compute::checkpoint()?;
                    out[i] += weight * p;
                }
                out_reward += weight * path_reward;
            }
            probability = out;
            reward = out_reward;
        }
        let reward_error_bound = max_reward_rate * (dt * error + omitted_first_moment);
        if !reward.is_finite() || !reward_error_bound.is_finite() {
            return Err("CTMC reward overflow".into());
        }
        Ok(Propagation {
            reward_error_bound,
            unsupported_mass: probability[self.outside],
            probabilities: probability,
            poisson_error_bound: error,
            expected_reward: reward,
            matrix_products: used,
        })
    }
}

/// Frozen Hawkes memory, state-dependent geometry and physical mark law. The
/// quantity caps specify a finite numerical domain; omitted mass enters the
/// explicit unsupported state and never receives invented queue outcomes.
pub fn compile_model_events(
    market: &Market,
    p: &Parameters,
    memory: &Memory,
    quantity_caps: &[i64],
    budget: &Budget,
) -> Result<Vec<RatedEvent>> {
    budget.validate()?;
    if quantity_caps.len() != p.channels.len() || quantity_caps.iter().any(|n| *n < 0) {
        return Err("invalid CTMC quantity support".into());
    }
    let context = market.mark_context(p)?;
    let enabled = context.enabled(p)?;
    let rates = memory.rates(p, &market.features()?)?;
    let mut events = Vec::new();
    for (i, c) in p.channels.iter().enumerate() {
        super::compute::checkpoint()?;
        if !enabled[i] || rates[i] == 0.0 {
            continue;
        }
        let mut mass = 0.0;
        for (lower, upper, offset) in c
            .marks
            .bins
            .iter()
            .map(|b| (b.lower, b.upper, b.offset))
            .chain([(c.marks.tail_start, quantity_caps[i], c.marks.tail_offset)])
        {
            super::compute::checkpoint()?;
            let physical = context.bounds[i]
                .as_ref()
                .map_or(i64::MAX, |b| b.get(&offset).copied().unwrap_or(0));
            let hi = upper.min(quantity_caps[i]).min(physical);
            for quantity in lower..=hi {
                super::compute::checkpoint()?;
                if events.len() >= budget.states {
                    return Err("CTMC marked-event support exceeds budget".into());
                }
                let mark = Mark { quantity, offset };
                let probability = context.log_probability(p, i, &mark)?.exp();
                if probability == 0.0 {
                    continue;
                }
                mass += probability;
                events.push(RatedEvent {
                    rate: rates[i] * probability,
                    event: FrozenEvent::Market {
                        kind: c.kind,
                        mark,
                        price_step: c.price_step,
                    },
                });
            }
        }
        if !mass.is_finite() || mass > 1.0 + budget.tolerance {
            return Err("CTMC mark mass is not normalized".into());
        }
        if mass < 1.0 {
            if events.len() >= budget.states {
                return Err("CTMC marked-event support exceeds budget".into());
            }
            events.push(RatedEvent {
                rate: rates[i] * (1.0 - mass),
                event: FrozenEvent::OutsideSupport,
            });
        }
    }
    Ok(events)
}

pub fn build_from_model(
    initial: &Market,
    p: &Parameters,
    memory: &Memory,
    cancel: &Cancellation,
    quantity_caps: &[i64],
    budget: &Budget,
    reward: impl FnMut(&Market, &FrozenEvent, &Market) -> Result<f64>,
) -> Result<SparseGenerator> {
    p.validate(budget.tolerance, budget.iterations)?;
    build_conditional(
        initial,
        |state| compile_model_events(state, p, memory, quantity_caps, budget),
        cancel,
        budget,
        reward,
    )
}
