//! Sparse conditional queue backend built from the SAME market mechanics.
//! An explicit overflow state retains all probability outside the finite support.
//! The model builder carries the Hawkes memory on a grid inside the state, so
//! the generator follows the memory's decay and jumps instead of freezing it.
use super::{
    Budget,
    hawkes::{EventKind, Mark, Memory, Parameters},
    market::{Cancellation, Market, OrderKey},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use trading_types::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrozenEvent {
    Market {
        kind: EventKind,
        mark: Mark,
    },
    Cancel(OrderKey),
    OutsideSupport,
    /// One grid step down of memory component (channel, kernel): the Markov
    /// chain approximation of the deterministic decay dh = -beta h dt.
    MemoryDecay {
        channel: usize,
        kernel: usize,
    },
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
    /// Hawkes memory `h[channel][kernel]` of each state (empty when the caller
    /// supplied the event rates itself).
    #[serde(default)]
    pub memories: Vec<Vec<Vec<f64>>>,
    /// Local-consistency defect of the memory discretisation: the largest
    /// over states of the excess infinitesimal variance of h,
    ///   sum_jk [beta_k x_i (x_i - x_{i-1}) + sum_jumps rate (y - x_m)(x_{m+1} - y)].
    /// The chain's generator equals the true one on every function affine in
    /// h (so first moments of h and expected event counts are exact up to
    /// truncation); for a test function f the generator error is at most
    /// 0.5 * sup|d2f/dh2| * memory_variance_rate.
    #[serde(default)]
    pub memory_variance_rate: f64,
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
        let source = states[i].clone();
        if !tracked.is_empty() && tracked.iter().all(|k| source.remaining(k) == 0) {
            continue;
        }
        let events = events_for_state(&source)?;
        if events.iter().any(|e| !e.rate.is_finite() || e.rate < 0.0) {
            return Err("invalid frozen rate".into());
        }
        for e in &events {
            if e.rate == 0.0 {
                continue;
            }
            let branches = match &e.event {
                FrozenEvent::OutsideSupport => {
                    *rows[i].entry(usize::MAX).or_default() += e.rate;
                    continue;
                }
                FrozenEvent::MemoryDecay { .. } => {
                    return Err("memory decay requires the memory-state builder".into());
                }
                FrozenEvent::Cancel(k) => {
                    let mut m = source.clone();
                    m.cancel(k);
                    vec![(m, 1.0)]
                }
                FrozenEvent::Market { kind, mark } => {
                    match source.event_branches(*kind, mark, cancel, budget) {
                        Ok(branches) => branches,
                        Err(error)
                            if matches!(
                                error.as_str(),
                                "service reaches unknown depth: expand support"
                                    | "unknown best bid after coverage exhaustion"
                                    | "unknown best ask after coverage exhaustion"
                            ) =>
                        {
                            *rows[i].entry(usize::MAX).or_default() += e.rate;
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                }
            };
            for (next, prob) in branches {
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
                // The jump reward R(source, event, next) is known even when
                // `next` overflows the state budget; only the continuation
                // after leaving support is unknown.
                let r = reward(&source, &e.event, &next)?;
                if !r.is_finite() {
                    return Err("invalid CTMC reward".into());
                }
                rewards[i] += e.rate * prob * r;
                if dest == usize::MAX {
                    *rows[i].entry(dest).or_default() += e.rate * prob;
                    continue;
                }
                if dest != i {
                    *rows[i].entry(dest).or_default() += e.rate * prob;
                }
            }
        }
    }
    let outside = states.len();
    for row in &mut rows {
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
        memories: Vec::new(),
        memory_variance_rate: 0.0,
    })
}
/// P(N > k) for N ~ Poisson(mu), mu <= 1, summed directly from the
/// first omitted term so that small tails keep full relative precision.
fn poisson_tail(mu: f64, k: usize) -> f64 {
    if k == 0 {
        return -(-mu).exp_m1();
    }
    let mut term = (-mu).exp();
    for i in 1..=k + 1 {
        term *= mu / i as f64;
    }
    let mut total = 0.0;
    let mut i = k + 1;
    while term > total * 1e-17 && term > 0.0 {
        total += term;
        i += 1;
        term *= mu / i as f64;
    }
    total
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
    /// Unconditional distribution at dt. The uniformized kernel
    /// R = I + Q/nu is stochastic, so the retained mass at each checkpoint is
    /// at least e^{-mu}(1 - tolerance) with mu <= 1: no rescaling is needed
    /// (and the earlier underflow `log_scale` could never become nonzero).
    pub probabilities: Vec<f64>,
    pub poisson_error_bound: f64,
    pub unsupported_mass: f64,
    /// Reward stopped at the exit from support,
    ///   E[int_0^{dt ^ tau} r(X_s) ds],  tau = first entry to `outside`,
    /// including the known jump reward of transitions that leave support
    /// through the state budget. Rewards after tau, and the jump reward of
    /// `OutsideSupport`/coverage-exhaustion events (destination unknown), are
    /// excluded; with a declared bound |V| <= c on that remainder the total
    /// reward lies within expected_reward +- (reward_error_bound +
    /// c * unsupported_mass). Callers without such a bound must fail closed
    /// when unsupported_mass is not negligible.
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
            let reward = self.reward_rates[0] * dt;
            if !reward.is_finite() {
                return Err("CTMC reward overflow".into());
            }
            return Ok(Propagation {
                probabilities: probability,
                poisson_error_bound: 0.0,
                unsupported_mass: 0.0,
                expected_reward: reward,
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
            // Over one segment of length tau = mu/nu, with N ~ Poisson(mu),
            //   E[int_0^tau r(X_s) ds] = (1/nu) sum_j (p P^j r) P(N > j),
            // from int_0^tau e^{-nu s}(nu s)^j/j! ds = P(N > j)/nu. Truncating
            // at K omits at most (max|r|/nu) sum_{j>K} P(N > j)
            //   = (max|r|/nu) E[(N-K-1)^+] <= (max|r|/nu) mu P(N > K).
            // Unlike sum_n w_n (1/nu) sum_{j<n} p P^j r, the j = 0 term
            // r_0 P(N > 0)/nu ~ r_0 tau survives a K = 0 truncation.
            let mut state = probability.clone();
            let mut weight = (-mu).exp();
            let mut out: Vec<f64> = state.iter().map(|p| p * weight).collect();
            let mut segment_reward = 0.0;
            let mut k = 0;
            loop {
                let rate: f64 = state
                    .iter()
                    .zip(&self.reward_rates)
                    .map(|(p, r)| p * r)
                    .sum();
                segment_reward += rate * poisson_tail(mu, k) / nu;
                // Geometric majorant of the Poisson tail P(N > k), not
                // 1-cumulative_mass subtraction, which loses significance.
                let next_weight = weight * mu / (k + 1) as f64;
                let ratio = mu / (k + 2) as f64;
                let bound = next_weight / (1.0 - ratio);
                if bound <= local {
                    error += bound;
                    omitted_first_moment += mu * bound / nu;
                    break;
                }
                if used == products {
                    return Err("uniformization error budget not reached".into());
                }
                used += 1;
                k += 1;
                let mut next = vec![0.0; n];
                for i in 0..n {
                    next[i] += state[i] * (1.0 - exits[i] / nu);
                    for (j, rate) in &self.rows[i] {
                        next[*j] += state[i] * rate / nu;
                    }
                }
                state = next;
                weight = next_weight;
                for (i, p) in state.iter().enumerate() {
                    out[i] += weight * p;
                }
            }
            probability = out;
            reward += segment_reward;
        }
        let reward_error_bound = max_reward_rate * (dt * error + omitted_first_moment);
        if !reward.is_finite() || !reward_error_bound.is_finite() {
            return Err("CTMC reward overflow".into());
        }
        let total_mass: f64 = probability.iter().sum();
        if !total_mass.is_finite() || total_mass > 1.0 + 1e-9 {
            return Err("CTMC probability mass overflow".into());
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

/// Event rates of one state at the given memory, state-dependent geometry
/// and physical mark law. The quantity caps specify a finite numerical
/// domain; omitted mass enters the explicit unsupported state and never
/// receives invented queue outcomes. The memory is that of THIS state: a
/// generator built from one memory for every state freezes the excitation
/// (see `build_from_model`).
pub fn compile_model_events(
    market: &Market,
    p: &Parameters,
    memory: &Memory,
    quantity_caps: &[i64],
    budget: &Budget,
) -> Result<Vec<RatedEvent>> {
    Ok(channel_events(market, p, memory, quantity_caps, budget)?
        .into_iter()
        .map(|(_, e)| e)
        .collect())
}
fn channel_events(
    market: &Market,
    p: &Parameters,
    memory: &Memory,
    quantity_caps: &[i64],
    budget: &Budget,
) -> Result<Vec<(usize, RatedEvent)>> {
    budget.validate()?;
    if quantity_caps.len() != p.channels.len() || quantity_caps.iter().any(|n| *n < 0) {
        return Err("invalid CTMC quantity support".into());
    }
    let context = market.mark_context(p)?;
    let enabled = context.enabled(p)?;
    let rates = memory.rates(p, &market.features()?)?;
    let mut events = Vec::new();
    for (i, c) in p.channels.iter().enumerate() {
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
            let physical = context.bounds[i]
                .as_ref()
                .map_or(i64::MAX, |b| b.get(&offset).copied().unwrap_or(0));
            let hi = upper.min(quantity_caps[i]).min(physical);
            for quantity in lower..=hi {
                if events.len() >= budget.states {
                    return Err("CTMC marked-event support exceeds budget".into());
                }
                let mark = Mark { quantity, offset };
                let probability = context.log_probability(p, i, &mark)?.exp();
                if probability == 0.0 {
                    continue;
                }
                mass += probability;
                events.push((
                    i,
                    RatedEvent {
                        rate: rates[i] * probability,
                        event: FrozenEvent::Market { kind: c.kind, mark },
                    },
                ));
            }
        }
        if !mass.is_finite() || mass > 1.0 + budget.tolerance {
            return Err("CTMC mark mass is not normalized".into());
        }
        if mass < 1.0 {
            if events.len() >= budget.states {
                return Err("CTMC marked-event support exceeds budget".into());
            }
            events.push((
                i,
                RatedEvent {
                    rate: rates[i] * (1.0 - mass),
                    event: FrozenEvent::OutsideSupport,
                },
            ));
        }
    }
    Ok(events)
}

/// Grid of memory levels per component `h[channel][kernel]`: ascending, first
/// level 0. The initial memory value is inserted when absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryGrid {
    pub levels: Vec<Vec<Vec<f64>>>,
}
/// Mean-preserving split of y over the grid: (index, probability) pairs,
/// or None when y lies above the top level (outside support).
fn split(levels: &[f64], y: f64) -> Option<Vec<(usize, f64)>> {
    let top = *levels.last()?;
    if y > top {
        return None;
    }
    let m = levels.partition_point(|x| *x <= y).saturating_sub(1);
    if levels[m] == y || m + 1 == levels.len() {
        return Some(vec![(m, 1.0)]);
    }
    let w = (y - levels[m]) / (levels[m + 1] - levels[m]);
    Some(vec![(m, 1.0 - w), (m + 1, w)])
}

/// Local CTMC with the Hawkes memory as part of the state (design 19.3.1:
/// a generator that varies with memory must extend the state, not freeze
/// it). State = (book, grid index of every active memory component).
///
/// Memory dynamics dh_jk = -beta_k h_jk dt + beta_k g(mark) dN_j are
/// approximated by a locally consistent Markov chain (Kushner):
///   decay:  x_i -> x_{i-1} at rate beta_k x_i / (x_i - x_{i-1}), whose mean
///           drift is exactly -beta_k x_i;
///   jump:   on an event of channel j, y = x_i + beta_k g goes to the two
///           neighbouring levels with probabilities that preserve `E[h] = y`;
///           y above the top level leaves support.
/// Intensities lambda_e = mu_e + sum A_ejk h_jk are affine in h, so the
/// chain's generator is exact on affine functions and the expected event
/// counts equal those of the continuous model up to truncation; the excess
/// variance is reported as `memory_variance_rate`. Components with no
/// excitation weight never affect a rate and are kept fixed.
#[allow(clippy::too_many_arguments)]
pub fn build_from_model(
    initial: &Market,
    p: &Parameters,
    memory: &Memory,
    cancel: &Cancellation,
    quantity_caps: &[i64],
    grid: &MemoryGrid,
    budget: &Budget,
    mut reward: impl FnMut(&Market, &FrozenEvent, &Market) -> Result<f64>,
) -> Result<SparseGenerator> {
    p.validate(budget.tolerance, budget.iterations)?;
    memory.validate(p)?;
    budget.validate()?;
    initial.validate()?;
    let channels = p.channels.len();
    let kernels = p.beta.len();
    if grid.levels.len() != channels || grid.levels.iter().any(|r| r.len() != kernels) {
        return Err("memory grid dimensions".into());
    }
    let active: Vec<Vec<bool>> = (0..channels)
        .map(|j| {
            (0..kernels)
                .map(|k| p.excitation.iter().any(|row| row[j][k] > 0.0))
                .collect()
        })
        .collect();
    let mut levels = vec![vec![Vec::new(); kernels]; channels];
    let mut start = vec![vec![0usize; kernels]; channels];
    for j in 0..channels {
        for k in 0..kernels {
            let h0 = memory.h[j][k];
            if !active[j][k] {
                levels[j][k] = vec![h0];
                continue;
            }
            let mut l = grid.levels[j][k].clone();
            if l.first() != Some(&0.0)
                || l.iter().any(|x| !x.is_finite())
                || l.windows(2).any(|w| w[0] >= w[1])
            {
                return Err("memory grid must ascend from zero".into());
            }
            if !l.contains(&h0) {
                l.push(h0);
                l.sort_by(f64::total_cmp);
            }
            start[j][k] = l.iter().position(|x| *x == h0).ok_or("memory grid")?;
            levels[j][k] = l;
        }
    }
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
    let value = |idx: &Vec<Vec<usize>>| -> Vec<Vec<f64>> {
        (0..channels)
            .map(|j| (0..kernels).map(|k| levels[j][k][idx[j][k]]).collect())
            .collect()
    };
    let state_key = |m: &Market, idx: &Vec<Vec<usize>>| -> Result<String> {
        Ok(format!("{}|{:?}", key(m)?, idx))
    };
    let mut states = vec![initial.clone()];
    let mut indices: Vec<Vec<Vec<usize>>> = vec![start.clone()];
    let mut lookup = BTreeMap::new();
    lookup.insert(state_key(initial, &start)?, 0usize);
    let mut queue = VecDeque::from([0usize]);
    let mut rows = vec![BTreeMap::new()];
    let mut rewards = vec![0.0];
    let mut defect = 0.0_f64;
    let mut intern = |m: Market,
                      idx: Vec<Vec<usize>>,
                      states: &mut Vec<Market>,
                      indices: &mut Vec<Vec<Vec<usize>>>,
                      rows: &mut Vec<BTreeMap<usize, f64>>,
                      rewards: &mut Vec<f64>,
                      queue: &mut VecDeque<usize>|
     -> Result<usize> {
        let k = state_key(&m, &idx)?;
        if let Some(j) = lookup.get(&k) {
            return Ok(*j);
        }
        if states.len() >= budget.states {
            return Ok(usize::MAX);
        }
        let j = states.len();
        lookup.insert(k, j);
        states.push(m);
        indices.push(idx);
        rows.push(BTreeMap::new());
        rewards.push(0.0);
        queue.push_back(j);
        Ok(j)
    };
    while let Some(i) = queue.pop_front() {
        let source = states[i].clone();
        let idx = indices[i].clone();
        if !tracked.is_empty() && tracked.iter().all(|k| source.remaining(k) == 0) {
            continue;
        }
        let h = value(&idx);
        let current = Memory {
            time: memory.time,
            h: h.clone(),
        };
        let mut variance = 0.0;
        // Decay transitions.
        for j in 0..channels {
            for k in 0..kernels {
                if !active[j][k] || idx[j][k] == 0 {
                    continue;
                }
                let (x, below) = (h[j][k], levels[j][k][idx[j][k] - 1]);
                let rate = p.beta[k] * x / (x - below);
                variance += p.beta[k] * x * (x - below);
                let mut next = idx.clone();
                next[j][k] -= 1;
                let dest = intern(
                    source.clone(),
                    next,
                    &mut states,
                    &mut indices,
                    &mut rows,
                    &mut rewards,
                    &mut queue,
                )?;
                *rows[i].entry(dest).or_default() += rate;
            }
        }
        for (channel, e) in channel_events(&source, p, &current, quantity_caps, budget)? {
            if !e.rate.is_finite() || e.rate < 0.0 {
                return Err("invalid model rate".into());
            }
            if e.rate == 0.0 {
                continue;
            }
            let FrozenEvent::Market { kind, mark } = &e.event else {
                *rows[i].entry(usize::MAX).or_default() += e.rate;
                continue;
            };
            let branches = match source.event_branches(*kind, mark, cancel, budget) {
                Ok(branches) => branches,
                Err(error)
                    if matches!(
                        error.as_str(),
                        "service reaches unknown depth: expand support"
                            | "unknown best bid after coverage exhaustion"
                            | "unknown best ask after coverage exhaustion"
                    ) =>
                {
                    *rows[i].entry(usize::MAX).or_default() += e.rate;
                    continue;
                }
                Err(error) => return Err(error),
            };
            // Memory jump of the event's channel, split per kernel.
            let g = mark.quantity as f64 / (mark.quantity as f64 + p.channels[channel].mark_scale);
            let mut combos: Option<Vec<(Vec<Vec<usize>>, f64)>> = Some(vec![(idx.clone(), 1.0)]);
            for k in 0..kernels {
                if !active[channel][k] {
                    continue;
                }
                let y = h[channel][k] + p.beta[k] * g;
                let Some(parts) = split(&levels[channel][k], y) else {
                    combos = None;
                    break;
                };
                if parts.len() == 2 {
                    let (lo, hi) = (
                        levels[channel][k][parts[0].0],
                        levels[channel][k][parts[1].0],
                    );
                    variance += e.rate * (y - lo) * (hi - y);
                }
                combos = combos.map(|c| {
                    c.into_iter()
                        .flat_map(|(base, w)| {
                            parts.iter().map(move |(m, q)| {
                                let mut next = base.clone();
                                next[channel][k] = *m;
                                (next, w * q)
                            })
                        })
                        .collect()
                });
            }
            for (next_market, prob) in branches {
                let r = reward(&source, &e.event, &next_market)?;
                if !r.is_finite() {
                    return Err("invalid CTMC reward".into());
                }
                rewards[i] += e.rate * prob * r;
                let Some(combos) = &combos else {
                    *rows[i].entry(usize::MAX).or_default() += e.rate * prob;
                    continue;
                };
                for (next_idx, q) in combos {
                    let dest = intern(
                        next_market.clone(),
                        next_idx.clone(),
                        &mut states,
                        &mut indices,
                        &mut rows,
                        &mut rewards,
                        &mut queue,
                    )?;
                    if dest != i {
                        *rows[i].entry(dest).or_default() += e.rate * prob * q;
                    }
                }
            }
        }
        defect = defect.max(variance);
    }
    let outside = states.len();
    for row in &mut rows {
        if let Some(rate) = row.remove(&usize::MAX) {
            row.insert(outside, rate);
        }
    }
    rows.push(BTreeMap::new());
    rewards.push(0.0);
    let memories = indices.iter().map(value).collect();
    Ok(SparseGenerator {
        states,
        rows,
        outside,
        reward_rates: rewards,
        memories,
        memory_variance_rate: defect,
    })
}

/// Scalar-cap compatibility wrapper; all channels use the same canonical compiler.
#[allow(clippy::too_many_arguments)]
pub fn build_kernel(
    initial: &Market,
    p: &Parameters,
    memory: &Memory,
    cancel: &Cancellation,
    quantity_limit: i64,
    grid: &MemoryGrid,
    budget: &Budget,
    reward: impl FnMut(&Market, &FrozenEvent, &Market) -> Result<f64>,
) -> Result<SparseGenerator> {
    if quantity_limit <= 0 || quantity_limit as u128 > budget.events as u128 {
        return Err("invalid CTMC mark integration budget".into());
    }
    build_from_model(
        initial,
        p,
        memory,
        cancel,
        &vec![quantity_limit; p.channels.len()],
        grid,
        budget,
        reward,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0 -> 1 at rate 1, reward rate 5 in state 0, state 1 absorbing:
    ///   E[int_0^t r(X_s) ds] = 5 (1 - e^{-t}).
    fn two_state() -> SparseGenerator {
        SparseGenerator {
            states: vec![],
            rows: vec![BTreeMap::from([(1, 1.0)]), BTreeMap::new()],
            outside: 1,
            reward_rates: vec![5.0, 0.0],
            memories: vec![],
            memory_variance_rate: 0.0,
        }
    }

    /// With nu*dt below the tolerance the Poisson sum stops at K = 0 and the
    /// estimator sum_n w_n (1/nu) sum_{j<n} pi P^j r has an empty reward
    /// term, returning 0 for a true value of about r_0 dt. The estimator
    /// (1/nu) sum_{j<=K} pi P^j r P(N > j) keeps the first term.
    #[test]
    fn short_steps_keep_their_reward() {
        let g = two_state();
        for (dt, tolerance) in [(1e-4, 1e-3), (1e-7, 1e-3), (0.5, 1e-3), (3.0, 1e-9)] {
            let p = g.propagate(dt, tolerance, 10_000).unwrap();
            let exact = 5.0 * -(-dt).exp_m1();
            let error = (p.expected_reward - exact).abs();
            assert!(
                error <= p.reward_error_bound + 1e-15,
                "dt {dt}: {} vs {exact}",
                p.expected_reward
            );
            assert!(
                error <= 1e-3 * exact,
                "dt {dt}: {} vs {exact}",
                p.expected_reward
            );
            // Stochastic kernel: only the Poisson truncation loses mass.
            let mass: f64 = p.probabilities.iter().sum();
            assert!(mass <= 1.0 + 1e-12 && mass >= 1.0 - p.poisson_error_bound - 1e-12);
        }
    }

    /// A transition whose destination exceeds the state budget still has a
    /// known source, event and destination, so its jump reward is known:
    /// with one supported state, rate 2 and reward 5 per jump, the stopped
    /// reward is 5 (1 - e^{-2T}). Only rewards AFTER leaving support are
    /// unknown (bounded by unsupported_mass times a declared worst value).
    #[test]
    fn overflowing_transitions_keep_their_known_jump_reward() {
        let market = crate::joint::market::tests::book(2);
        let events = [RatedEvent {
            rate: 2.0,
            event: FrozenEvent::Market {
                kind: EventKind::MarkUp,
                mark: Mark {
                    quantity: 1,
                    offset: 0,
                },
            },
        }];
        let budget = Budget {
            events: 100,
            states: 1,
            iterations: 100,
            tolerance: 1e-9,
        };
        let cancel = Cancellation {
            age_coefficient: 0.0,
            rank_coefficient: 0.0,
        };
        let g = build(&market, &events, &cancel, &budget, |_, _, _| Ok(5.0)).unwrap();
        let t = 0.7;
        let p = g.propagate(t, 1e-12, 10_000).unwrap();
        let exact = 5.0 * -(-2.0 * t).exp_m1();
        assert!(
            (p.expected_reward - exact).abs() < 1e-9,
            "{} vs {exact}",
            p.expected_reward
        );
        assert!((p.unsupported_mass - (-(-2.0 * t).exp_m1())).abs() < 1e-9);
    }

    /// Self-exciting reference moves: mu = 1, A = 0.9, g = 1/(1+0.5) = 2/3
    /// (branching n = A g = 0.6, jump beta g = 10/3 off the 0.5 grid), beta = 5,
    /// h0 = 6, so lambda0 = 6.4. With a unit reward per event the expected
    /// reward is E[N(T)], which for the linear Hawkes intensity is
    ///   E[N(T)] = lambda_inf T + (lambda0 - lambda_inf)(1 - e^{-beta(1-n)T})/(beta(1-n)),
    ///   lambda_inf = mu/(1-n),
    /// = 2.483 at T = 0.5, against lambda0 T = 3.2 if h is frozen.
    #[test]
    fn hawkes_memory_decays_and_jumps_inside_the_chain() {
        use crate::joint::hawkes::{Channel, MarkBin, MarkLaw, Parameters};
        let p = Parameters {
            beta: vec![5.0],
            excitation: vec![vec![vec![0.9]]],
            channels: vec![Channel {
                kind: EventKind::ReferenceUp,
                cap: 2.0,
                weights: vec![0.0; 8],
                mark_scale: 0.5,
                marks: MarkLaw {
                    bins: vec![MarkBin {
                        lower: 1,
                        upper: 1,
                        offset: 0,
                        probability: 1.0 - 1e-12,
                    }],
                    tail_start: 2,
                    tail_probability: 1e-12,
                    tail_success: 0.5,
                    tail_offset: 0,
                },
            }],
        };
        let memory = Memory {
            time: 0.0,
            h: vec![vec![6.0]],
        };
        let grid = MemoryGrid {
            levels: vec![vec![(0..=80).map(|i| i as f64 * 0.5).collect()]],
        };
        let budget = Budget {
            events: 100,
            states: 20_000,
            iterations: 100,
            tolerance: 1e-9,
        };
        let cancel = Cancellation {
            age_coefficient: 0.0,
            rank_coefficient: 0.0,
        };
        let market = crate::joint::market::tests::book(2);
        let g = build_from_model(
            &market,
            &p,
            &memory,
            &cancel,
            &[1],
            &grid,
            &budget,
            |a, e, b| {
                Ok(match e {
                    FrozenEvent::Market { .. } if b.reference > a.reference => 1.0,
                    _ => 0.0,
                })
            },
        )
        .unwrap();
        let t = 0.5;
        let prop = g.propagate(t, 1e-10, 100_000).unwrap();
        let (mu, n, beta, l0) = (1.0, 0.6, 5.0, 6.4);
        let inf = mu / (1.0 - n);
        let exact = inf * t + (l0 - inf) * -(-beta * (1.0 - n) * t).exp_m1() / (beta * (1.0 - n));
        assert!(prop.unsupported_mass < 1e-3, "{}", prop.unsupported_mass);
        assert!(
            (prop.expected_reward - exact).abs() < 5e-3,
            "E[N] {} vs exact {exact} (frozen would be {})",
            prop.expected_reward,
            l0 * t
        );
        assert!(g.memory_variance_rate.is_finite() && g.memory_variance_rate > 0.0);
    }
}
