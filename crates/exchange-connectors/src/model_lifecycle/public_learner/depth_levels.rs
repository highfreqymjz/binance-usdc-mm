//! The number of book levels of the depth imbalance covariate (final design
//! §3, §7: no fixed count), chosen on prospective evidence.
//!
//! Compare dyadic scales and retain the installed depth across migrations. A full
//! Hawkes fit per L is beyond a 2 vCPU host, so the selection compares the
//! counts under one declared approximation: the excitation is the one of
//! the law in force (λ = baseline + excitation, the excitation from the
//! trainer's memory at its frozen parameters), and each count has its own
//! baseline weights (intercept, slope on its imbalance) per channel, learned
//! on the Learner's background thread from the records as they come. Each
//! positive interval is scored once, when its right endpoint closes.
//! Equal-time records share the trainer's pre-packet rates and unordered
//! channel multiplicities. Their final imbalance starts the next interval.
//! The excitation's integral is the same for every count and cancels from
//! their differences. A count's differences against the count in force
//! accumulate until an actual packet closes the exposure. A switch pays
//! the description length of the chosen depth in addition to accounting
//! for paired sampling noise. Depth-only updates are not independent trials. The approximation
//! only chooses the count: the next full fit (on a window collected with the
//! new covariate) estimates the excitation again with it.
//!
//! The candidates are only kept while the host's memory admits them: under
//! a shortage the largest counts leave first (`dropped`). Nothing here runs
//! on the Core's hot path.

use super::*;
use mm_core::control::model::ScoreGain;
use std::collections::BTreeMap;

type Samples = BTreeMap<usize, Option<f64>>;

/// One candidate count's baseline weights per channel and their
/// centered excess score information (weight, mean, weighted scatter).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    weights: Vec<[f64; 2]>,
    information: Vec<[f64; 3]>,
    /// Paired predictable log score since the last nonempty packet.
    open_gain: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::model_lifecycle) struct DepthLevels {
    /// The level count in force.
    pub in_force: usize,
    candidates: BTreeMap<usize, Candidate>,
    /// Per count other than the one in force, its accumulated gain over it.
    pub gains: BTreeMap<usize, ScoreGain>,
    /// Counts temporarily dropped under current memory pressure.
    pub dropped: Vec<usize>,
    pub uncovered: u64,
    /// The previous record's model time and imbalances, within one run.
    #[serde(deserialize_with = "Option::deserialize")]
    previous: Option<(f64, u64, Samples)>,
    /// Start and frozen book of the interval ending at previous.time.
    /// Multiplicities and endpoint rates already live in OnlineStats.
    #[serde(deserialize_with = "Option::deserialize")]
    pending: Option<(f64, Samples)>,
    /// Times the count in force changed, and the receipt of the last
    /// change: from it until a fit with the new count is adopted the law
    /// in force stays published, frozen, while a new window collects.
    pub changes: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub changed_ns: Option<u64>,
}

impl Default for DepthLevels {
    /// The first count is one level: the coarsest the book always covers.
    fn default() -> Self {
        Self {
            in_force: 1, candidates: BTreeMap::new(), gains: BTreeMap::new(), dropped: Vec::new(),
            uncovered: 0, previous: None, pending: None, changes: 0, changed_ns: None,
        }
    }
}

impl DepthLevels {
    /// The candidates the selection holds now.
    pub(crate) fn candidates(&self) -> usize {
        self.candidates.len()
    }

    /// A coverage break: the next record opens a new run.
    pub(crate) fn interrupt(&mut self) {
        self.previous = None;
        self.pending = None;
        for c in self.candidates.values_mut() { c.open_gain = 0.; }
    }

    fn prune(&mut self, samples: &Samples) {
        let before = self.candidates.len();
        self.candidates.retain(|level,_| samples.contains_key(level));
        self.gains.retain(|level,_| samples.contains_key(level));
        self.uncovered = self.uncovered.saturating_add((before-self.candidates.len()) as u64);
    }

    pub(super) fn switch(&mut self, levels: usize, receive_ns: u64) {
        self.in_force = levels;
        self.reset_fit();
        self.changes = self.changes.saturating_add(1);
        self.changed_ns = Some(receive_ns);
    }

    /// A receipt refused solely for insufficient depth cannot enter
    /// observe(). Use its coverage to choose the next training window.
    pub(super) fn shorten(&self, samples: &Samples) -> Option<usize> {
        let observable = |n: usize| n < self.in_force && samples.get(&n).is_some_and(Option::is_some);
        let levels = self.gains.iter().filter(|(n,_)| observable(**n))
            .max_by(|a,b| a.1.sum.total_cmp(&b.1.sum)).map(|(&n,_)| n)
            .or_else(|| samples.keys().rev().copied().find(|&n| observable(n)))?;
        Some(levels)
    }

    /// A newly adopted fit can have different caps and channel identities.
    /// Its challengers need a new common baseline and paired evidence.
    pub(super) fn reset_fit(&mut self) {
        self.interrupt();
        self.candidates.clear();
        self.gains.clear();
        self.dropped.clear();
    }

    /// The pending interval uses the restored trainer's pre-event rates.
    /// Never pair those rates with a different depth or observation clock.
    pub(super) fn check_restored(&self, origin: u64, channels: Option<usize>) -> Result<()> {
        let level_ok = |n: usize| n != 0 && (n == self.in_force || n.is_power_of_two());
        let samples_ok = |samples: &Samples| {
            samples.get(&self.in_force).is_some_and(Option::is_some)
                && samples.iter().all(|(&n, x)| level_ok(n) && x.is_none_or(|v| v.abs() <= 1.))
        };
        if self.in_force == 0 || self.pending.is_some() && self.previous.is_none()
            || channels.is_none() && (self.previous.is_some() || !self.candidates.is_empty())
        {
            return Err("unbound depth scoring checkpoint".into());
        }
        if let Some((end, ns, right)) = &self.previous
            && (mm_core::control::model::model_time(origin, *ns)? != *end || !samples_ok(right)
                || self.pending.as_ref().is_some_and(|(start, held)|
                    !(*start >= 0. && *start < *end) || !samples_ok(held)))
        {
            return Err("invalid depth scoring interval".into());
        }
        for (&level, c) in &self.candidates {
            if !level_ok(level) || !c.open_gain.is_finite() || channels != Some(c.weights.len()) || c.weights.len() != c.information.len()
                || c.weights.iter().flatten().any(|w| !w.is_finite())
                || c.information.iter().any(|&[w, x, v]|
                    !(w.is_finite() && w >= 0. && x.abs() <= 1. && v.is_finite() && v >= 0.))
            {
                return Err("invalid depth scoring information".into());
            }
        }
        if self.gains.iter().any(|(level, g)| !self.candidates.contains_key(level)
            || *level == self.in_force || g.samples == 0 || !g.sum.is_finite()
            || [g.weight, g.weight_squared, g.squares].iter().any(|v| !v.is_finite() || *v < 0.))
        {
            return Err("invalid depth scoring evidence".into());
        }
        Ok(())
    }

    pub(crate) fn observe(
        &mut self, time: f64, receive_ns: u64, imbalances: &Samples,
        parameters: &Parameters, stats: &mm_core::joint::online::OnlineStats,
    ) -> Result<Option<usize>> {
        let Some((end, end_ns, right)) = self.previous.replace((time, receive_ns, imbalances.clone())) else {
            return Ok(None);
        };
        if time == end { return Ok(None); }
        let closed = self.pending.replace((end, right));
        if time < end || stats.time != Some(end) || stats.memory.is_none() {
            self.pending = None;
            return Ok(None);
        }
        let Some((start, held)) = closed else { return Ok(None) };
        let seconds = end - start;
        if !(seconds.is_finite() && seconds > 0.) || stats.at_initial_boundary
            || stats.unsupported_events != 0
        {
            return Ok(None);
        }
        let Some(Some(active)) = held.get(&self.in_force).copied() else { return Ok(None) };
        let forgetting_per_second = stats.estimator.forgetting.rate;
        let discount = (-forgetting_per_second * seconds).exp();
        let channels = parameters.channels.len();
        self.prune(&held);
        let short = super::official_mark::memory_short();
        if !short { self.dropped.clear(); }
        self.candidates.retain(|_,c| c.weights.len() == channels && c.information.len() == channels);
        self.gains.retain(|l,_| self.candidates.contains_key(l));
        for &levels in held.keys() {
            if !levels.is_power_of_two() && levels != self.in_force { continue; }
            if (short && levels != self.in_force) || self.candidates.contains_key(&levels) {
                continue;
            }
            let weights = parameters.channels.iter().map(|channel| {
                <[f64; 2]>::try_from(channel.weights.as_slice())
                    .map_err(|_| "depth candidate requires intercept and imbalance weights".to_owned())
            }).collect::<Result<Vec<_>>>()?;
            self.candidates.insert(levels, Candidate { weights, information: vec![[0.0; 3]; channels], open_gain: 0. });
        }
        // Under a memory shortage the largest counts leave first.
        while self.candidates.len() > 1 && short {
            let Some(&largest) = self.candidates.keys().rev().find(|&&levels| levels != self.in_force) else { break };
            self.candidates.remove(&largest);
            self.gains.remove(&largest);
            self.dropped.push(largest);
        }
        // The trainer has not seen the new endpoint yet. Read its
        // complete previous packet instead of exciting memory again.
        let mut excitation = parameters.baseline(&[1., active])?;
        if stats.left_rates.len() != channels { return Ok(None); }
        for (base, rate) in excitation.iter_mut().zip(&stats.left_rates) {
            *base = (*rate - *base).max(0.);
        }
        let size = stats.current_packet_size;
        let mut counts = vec![0u64; channels];
        if size > 0 {
            if stats.batch_time != Some(end) || stats.batch_marks.len() != channels {
                return Ok(None);
            }
            for (count, marks) in counts.iter_mut().zip(&stats.batch_marks) {
                *count = marks.iter().try_fold(0u64, |n, &(_, k)| n.checked_add(k))
                    .ok_or("depth packet channel overflow")?;
            }
            if counts.iter().try_fold(0u64, |n, k| n.checked_add(*k)) != Some(size) {
                return Err("inconsistent depth packet multiplicity".into());
            }
        }
        let extra = size.saturating_sub(1) as f64;
        let mono = (size > 1).then(|| counts.iter().position(|&n| n == size)).flatten();
        let mut endpoints = Vec::with_capacity(channels);
        let mut scores = BTreeMap::new();
        'scale: for (&levels, candidate) in &mut self.candidates {
            let Some(Some(x)) = held.get(&levels).copied() else { continue };
            endpoints.clear();
            let mut score = 0.;
            let mut total = 0.;
            for (i, law) in parameters.channels.iter().enumerate() {
                let [a, b] = candidate.weights[i];
                let fraction = mm_core::joint::numeric::sigmoid(a + b * x);
                let base = law.cap * fraction;
                let rate = base + excitation[i];
                if !rate.is_finite() || rate < 0. || (counts[i] != 0 && rate == 0.) {
                    continue 'scale;
                }
                endpoints.push((rate, base * (1. - fraction)));
                total += rate;
                score -= seconds * base;
                if counts[i] > 0 { score += counts[i] as f64 * rate.ln(); }
            }
            if !total.is_finite() { continue; }
            let (correction, shared) = mm_core::joint::hawkes::packet::adjustment(
                stats.directions.rho, size, mono.map(|i| endpoints[i].0), total,
            );
            if size > 1 { score += correction - extra * total.ln(); }
            if !score.is_finite() { continue; }
            scores.insert(levels, score);
            // Posterior average of independent and shared-label scores.
            // Use weighted centering instead of subtracting nearly equal
            // products in the determinant of the 2x2 information matrix.
            for (i, &(rate, slope)) in endpoints.iter().enumerate() {
                let multiplicity = if mono == Some(i) {
                    1. + extra * (1. - shared)
                } else { counts[i] as f64 };
                let observed = if rate > 0. { multiplicity * (slope / rate) } else { 0. };
                let normalizer = if size > 1 { extra * (1. - shared) * (slope / total) } else { 0. };
                let event_score = observed - normalizer;
                let gradient = event_score - seconds * slope;
                // Same identity prior and learned forgetting as the
                // recursive trainer. Discount only the observed excess.
                let scale = gradient * gradient;
                let [weight, center, scatter] = candidate.information[i];
                let retained = weight * discount;
                let next = retained + scale;
                let dx = x - center;
                let share = if next > 0. { scale / next } else { 0. };
                let mean = (center + dx * share).clamp(-1., 1.);
                let variance = scatter * discount + retained * share * dx * dx;
                if !next.is_finite() || !variance.is_finite() { continue; }
                candidate.information[i] = [next, mean, variance];
                // Combine the centered excess with I_2 only for the
                // solve. This also handles a constant or unseen imbalance.
                let mass = 1. + next;
                let pivot = mean * (next / mass);
                let residual = 1. + variance + mean * pivot;
                let [a, b] = candidate.weights[i];
                let g0 = gradient - (1. - discount) * a;
                let g1 = gradient * x - (1. - discount) * b;
                let delta = (g1 - pivot * g0) / residual;
                let weights = [a + (g0 / mass - pivot * delta), b + delta];
                if weights[0].abs() + weights[1].abs() < f64::INFINITY {
                    candidate.weights[i] = weights;
                }
            }
        }
        let Some(&in_force) = scores.get(&self.in_force) else {
            for c in self.candidates.values_mut() { c.open_gain = 0.; }
            return Ok(None);
        };
        for (&levels, candidate) in &mut self.candidates {
            if levels == self.in_force { continue; }
            let Some(&score) = scores.get(&levels) else {
                candidate.open_gain = 0.;
                continue;
            };
            candidate.open_gain = discount * candidate.open_gain + (score - in_force);
            if !candidate.open_gain.is_finite() {
                return Err("nonfinite paired depth log score".into());
            }
            if size != 0 {
                let gain = std::mem::take(&mut candidate.open_gain);
                self.gains.entry(levels).or_default().add(end_ns, gain, forgetting_per_second);
            }
        }
        if size == 0 { return Ok(None); }
        let leading = self.gains.iter().filter(|(level, gain)| gain.supports_depth_change(self.candidates.len())
            && scores.contains_key(*level) && imbalances.get(*level).is_some_and(Option::is_some))
            .max_by(|a, b| a.1.sum.total_cmp(&b.1.sum)).map(|(levels, _)| *levels);
        Ok(leading)
    }
}
