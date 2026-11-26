//! Online likelihood statistics and projected Hawkes parameter estimation.
//!
//! For a law with a declared exponential decay basis the memory h is a
//! finite state, so the point-process likelihood of the stream accumulates
//! exactly as it arrives: each event adds the log of its channel's
//! intensity, each covered interval adds each channel's compensator
//! ∫λ dt. The optional projected estimator updates baseline and excitation
//! parameters from the same predictable memory. Changes of decay, marks,
//! covariates or structure still require retained events and a new calibration,
//! and statistics accumulated under another law are not carried over
//! (`parameters_sha256`).
//!
//! Consumers: the service reports them per model (`model_lifecycle.json`),
//! where event counts and compensators describe the installed law on the
//! covered exposure. Inter-event compensator moments are tracked separately
//! for the superposed process.
use super::hawkes::{Mark, Memory, Parameters};
use crate::Result;
use serde::{Deserialize, Serialize};

pub const ONLINE_STATS_VERSION: u32 = 6;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectedNaturalGradient {
    pub updates: u64,
    /// Per target, upper triangular R with RᵀR = identity + Σ n score scoreᵀ.
    /// Information accumulates over the covered stream without packet-rate decay.
    pub information_factors: Vec<Vec<f64>>,
}
impl ProjectedNaturalGradient {
    fn dimensions(parameters: &Parameters) -> impl Iterator<Item = usize> + '_ {
        parameters
            .channels
            .iter()
            .zip(&parameters.excitation)
            .map(|(channel, row)| channel.weights.len() + row.iter().map(Vec::len).sum::<usize>())
    }
    pub fn new(parameters: &Parameters) -> Self {
        let information_factors = Self::dimensions(parameters)
            .map(|n| {
                let mut factor = vec![0.0; n * n];
                for i in 0..n {
                    factor[i * n + i] = 1.0;
                }
                factor
            })
            .collect();
        Self {
            updates: 0,
            information_factors,
        }
    }
    fn valid_for(&self, parameters: &Parameters) -> bool {
        self.information_factors.len() == parameters.channels.len()
            && self
                .information_factors
                .iter()
                .zip(Self::dimensions(parameters))
                .all(|(r, n)| {
                    n > 0
                        && n.checked_mul(n) == Some(r.len())
                        && r.iter().all(|v| v.is_finite())
                        && (0..n).all(|i| {
                            r[i * n + i] > 0.0 && r[i * n..i * n + i].iter().all(|v| *v == 0.0)
                        })
                })
    }
    /// Stack the new score below R and apply plane rotations, then solve
    /// Rᵀ R direction = gradient by triangular substitution.
    fn direction(r: &mut [f64], mut score: Vec<f64>, mut gradient: Vec<f64>) -> Result<Vec<f64>> {
        let n = score.len();
        for i in 0..n {
            if score[i] == 0.0 {
                continue;
            }
            let pivot = r[i * n + i].hypot(score[i]);
            let cosine = r[i * n + i] / pivot;
            let sine = score[i] / pivot;
            r[i * n + i] = pivot;
            for j in i + 1..n {
                let old = r[i * n + j];
                r[i * n + j] = cosine * old + sine * score[j];
                score[j] = cosine * score[j] - sine * old;
            }
        }
        for i in 0..n {
            let cross = (0..i).map(|j| r[j * n + i] * gradient[j]).sum::<f64>();
            gradient[i] = (gradient[i] - cross) / r[i * n + i];
        }
        for i in (0..n).rev() {
            let cross = (i + 1..n).map(|j| r[i * n + j] * gradient[j]).sum::<f64>();
            gradient[i] = (gradient[i] - cross) / r[i * n + i];
        }
        if gradient.iter().chain(r.iter()).any(|v| !v.is_finite()) {
            return Err("online estimator: nonfinite information solve".into());
        }
        Ok(gradient)
    }
    fn step(
        &mut self,
        parameters: &mut Parameters,
        memory: &Memory,
        features: &[f64],
        dt: f64,
        counts: &[u64],
    ) -> Result<()> {
        if !dt.is_finite() || dt < 0.0 || !self.valid_for(parameters) {
            return Err("online estimator: invalid interval or information factor".into());
        }
        let mut candidate = parameters.clone();
        memory.validate(&candidate)?;
        // Event likelihood uses the predictable intensity just before the
        // endpoint. Compensators integrate from the post-event start memory.
        let mut endpoint = memory.clone();
        endpoint.advance(&candidate, memory.time + dt)?;
        let rates = endpoint.rates(&candidate, features)?;
        if counts.len() != rates.len() {
            return Err("online estimator: invalid channel counts".into());
        }
        let integrals: Vec<f64> = candidate
            .beta
            .iter()
            .map(|beta| -(-beta * dt).exp_m1() / beta)
            .collect();
        let mut factors = self.information_factors.clone();
        for (target, rate) in rates.iter().copied().enumerate() {
            if !rate.is_finite() || rate <= 0.0 {
                return Err("online estimator: nonpositive intensity".into());
            }
            let count = counts[target] as f64;
            let channel = &mut candidate.channels[target];
            let predictor = channel
                .weights
                .iter()
                .zip(features)
                .map(|(w, x)| w * x)
                .sum();
            let sigmoid = crate::joint::numeric::sigmoid(predictor);
            let slope = channel.cap * sigmoid * (1.0 - sigmoid);
            let mut gradient = Vec::new();
            let mut arrival = Vec::new();
            let mut component = |derivative: f64, compensator: f64| {
                let score = derivative / rate;
                arrival.push(count.sqrt() * score);
                gradient.push(count * score - compensator);
            };
            for feature in features {
                component(slope * feature, slope * feature * dt);
            }
            for (start, end) in memory.h.iter().zip(&endpoint.h) {
                for (basis, h) in start.iter().enumerate() {
                    component(end[basis], h * integrals[basis]);
                }
            }
            let direction = Self::direction(&mut factors[target], arrival, gradient)?;
            let (baseline, excitation) = direction.split_at(channel.weights.len());
            for (weight, delta) in channel.weights.iter_mut().zip(baseline) {
                *weight += delta;
            }
            for (coefficient, delta) in candidate.excitation[target]
                .iter_mut()
                .flatten()
                .zip(excitation)
            {
                let next = *coefficient + delta;
                if !next.is_finite() {
                    return Err("online estimator: excitation overflow".into());
                }
                *coefficient = next.max(0.0);
            }
        }
        if candidate
            .channels
            .iter()
            .flat_map(|channel| &channel.weights)
            .any(|value| !value.is_finite())
            || candidate
                .excitation
                .iter()
                .flatten()
                .flatten()
                .any(|value| !value.is_finite())
        {
            return Err("online estimator: nonfinite parameter update".into());
        }
        // The natural-gradient direction can leave the subcritical domain.
        // Backtrack along that direction until the same stability certificate
        // used for published laws accepts the update.
        if candidate.validate(0.0, 10000).is_err() {
            let proposed = candidate;
            let mut fraction = 0.5;
            loop {
                candidate = parameters.clone();
                for (channel, target) in candidate.channels.iter_mut().zip(&proposed.channels) {
                    for (weight, proposed_weight) in channel.weights.iter_mut().zip(&target.weights)
                    {
                        *weight = (1.0 - fraction) * *weight + fraction * *proposed_weight;
                    }
                }
                for (row, target_row) in candidate.excitation.iter_mut().zip(&proposed.excitation) {
                    for (column, target_column) in row.iter_mut().zip(target_row) {
                        for (coefficient, proposed_coefficient) in
                            column.iter_mut().zip(target_column)
                        {
                            *coefficient =
                                (1.0 - fraction) * *coefficient + fraction * *proposed_coefficient;
                        }
                    }
                }
                if candidate.validate(0.0, 10000).is_ok() {
                    break;
                }
                fraction *= 0.5;
                if fraction == 0.0 {
                    return Err("online estimator: cannot certify a stable update".into());
                }
            }
        }
        self.information_factors = factors;
        self.updates = self.updates.saturating_add(1);
        *parameters = candidate;
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelStats {
    pub events: u64,
    /// Σ ln λ_c at this channel's events (left limits).
    pub log_intensity: f64,
    /// ∫ λ_c dt over the covered intervals.
    pub compensator: f64,
}

/// Online moments of the superposed process's inter-event compensators.
/// Tied or reordered events do not identify individual interarrival times.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RescalingStats {
    pub samples: u64,
    pub mean: f64,
    pub squared_deviations: f64,
    pub pending_compensator: f64,
    pub last_event_time: Option<f64>,
    pub unresolved_times: bool,
}

impl RescalingStats {
    pub fn mean_and_standard_error(&self) -> Option<(f64, f64)> {
        if self.unresolved_times || self.samples < 2 {
            return None;
        }
        let n = self.samples as f64;
        let standard_error = (self.squared_deviations / ((n - 1.0) * n)).sqrt();
        (self.mean.is_finite() && standard_error.is_finite()).then_some((self.mean, standard_error))
    }
}

/// Statistics and the live coordinates reported with them. A stream
/// interruption clears the live coordinates before a new interval begins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlineStats {
    pub version: u32,
    /// Fingerprint of the law the sums and the memory are under.
    pub parameters_sha256: String,
    /// Whose clock `time` is: the event stream's own, never mixed.
    pub clock: String,
    /// Model time of the last observation taken, and the journal record it
    /// came from (0: none yet).
    pub time: Option<f64>,
    pub watermark: u64,
    /// Covered time the compensators integrate over, and the number of
    /// covered intervals it is made of (each starts from rest).
    pub exposure_seconds: f64,
    pub covered_intervals: u64,
    pub channels: Vec<ChannelStats>,
    pub rescaling: RescalingStats,
    /// Events whose channel had no positive finite intensity (outside the
    /// law's support): counted, not scored.
    pub unsupported_events: u64,
    /// Observations whose time preceded the previous one's: taken at the
    /// previous time, with no exposure.
    pub reordered: u64,
    /// Live Hawkes state required to continue the covered interval after restart.
    #[serde(default)]
    pub memory: Option<Memory>,
    #[serde(default)]
    pub features: Vec<f64>,
    #[serde(default)]
    pub left_rates: Vec<f64>,
    #[serde(default)]
    pub at_initial_boundary: bool,
    #[serde(default)]
    pub estimator: Option<ProjectedNaturalGradient>,
}
impl OnlineStats {
    /// Log-likelihood of the covered stream under the law, up to the mark
    /// probabilities.
    pub fn log_likelihood(&self) -> f64 {
        self.channels
            .iter()
            .map(|c| c.log_intensity - c.compensator)
            .sum()
    }
}

/// `OnlineStats` with the live memory it is advanced through.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnlineFilter {
    pub stats: OnlineStats,
    pending_learning: Option<LearningInterval>,
    memory: Option<Memory>,
    /// Baseline features in force (constant and covariates); empty until
    /// the first covariate observation, before which nothing is covered.
    features: Vec<f64>,
    /// Predictable rates before the first change at memory.time, shared by tied packets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    left_rates: Vec<f64>,
    /// Events at the initial observation time seed history without a scored left limit.
    #[serde(default)]
    at_initial_boundary: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LearningInterval {
    end: f64,
    start_memory: Memory,
    features: Vec<f64>,
    counts: Vec<u64>,
}
impl OnlineFilter {
    /// Start a new prospective interval from sufficient state computed at
    /// the end of the observed warmup window.
    pub fn from_observed_state(
        parameters: &Parameters,
        clock: &str,
        memory: Memory,
        covariates: &[f64],
        watermark: u64,
    ) -> Result<Self> {
        memory.validate(parameters)?;
        let mut features = Vec::with_capacity(covariates.len() + 1);
        features.push(1.0);
        features.extend_from_slice(covariates);
        parameters.baseline(&features)?;
        let mut filter = Self::new(parameters, clock)?;
        filter.stats.time = Some(memory.time);
        filter.stats.watermark = watermark;
        filter.stats.covered_intervals = 1;
        filter.memory = Some(memory);
        filter.features = features;
        filter.at_initial_boundary = true;
        filter.snapshot();
        Ok(filter)
    }
    pub fn new(parameters: &Parameters, clock: &str) -> Result<Self> {
        parameters.validate(0.0, 10000)?;
        Ok(Self {
            stats: OnlineStats {
                version: ONLINE_STATS_VERSION,
                parameters_sha256: super::controller::fingerprint(parameters)?,
                clock: clock.into(),
                time: None,
                watermark: 0,
                exposure_seconds: 0.0,
                covered_intervals: 0,
                channels: vec![ChannelStats::default(); parameters.channels.len()],
                rescaling: RescalingStats::default(),
                unsupported_events: 0,
                reordered: 0,
                memory: None,
                features: Vec::new(),
                left_rates: Vec::new(),
                at_initial_boundary: false,
                estimator: None,
            },
            pending_learning: None,
            memory: None,
            features: Vec::new(),
            left_rates: Vec::new(),
            at_initial_boundary: false,
        })
    }
    /// Begin a prospective score from the observed state at the frozen cut.
    /// The first event-to-event rescaling interval starts after this boundary.
    pub fn prospective_from(&self, parameters: &Parameters, clock: &str) -> Result<Self> {
        let mut score = Self::new(parameters, clock)?;
        if let Some(memory) = &self.memory {
            memory.validate(parameters)?;
            parameters.baseline(&self.features)?;
            score.memory = Some(memory.clone());
            score.features = self.features.clone();
            score.stats.time = Some(memory.time);
            score.stats.covered_intervals = 1;
            // A packet tied with the cut has no predictable left limit under
            // the new law. It seeds the boundary without contributing a score.
            score.at_initial_boundary = true;
            score.snapshot();
        }
        Ok(score)
    }
    fn snapshot(&mut self) {
        self.stats.memory = self.memory.clone();
        self.stats.features.clone_from(&self.features);
        self.stats.left_rates.clone_from(&self.left_rates);
        self.stats.at_initial_boundary = self.at_initial_boundary;
    }
    /// Check the serialized live coordinates before attaching them to a WAL cut.
    pub fn validate_checkpoint(&self, law: &Parameters, clock: &str, cut: u64) -> Result<()> {
        let stats = &self.stats;
        if stats.version != ONLINE_STATS_VERSION
            || stats.clock != clock
            || stats.parameters_sha256 != super::controller::fingerprint(law)?
            || stats.watermark > cut
            || stats.channels.len() != law.channels.len()
            || !stats.exposure_seconds.is_finite()
            || stats.exposure_seconds < 0.0
            || stats.time.is_some_and(|t| !t.is_finite())
            || stats.channels.iter().any(|c| {
                !c.log_intensity.is_finite() || !c.compensator.is_finite() || c.compensator < 0.0
            })
            || !stats.rescaling.mean.is_finite()
            || stats.rescaling.mean < 0.0
            || !stats.rescaling.squared_deviations.is_finite()
            || stats.rescaling.squared_deviations < 0.0
            || !stats.rescaling.pending_compensator.is_finite()
            || stats.rescaling.pending_compensator < 0.0
            || stats.rescaling.last_event_time.is_some_and(|time| !time.is_finite())
            || stats.rescaling.last_event_time.is_some_and(|time| {
                stats.time.is_none_or(|current| time > current) || self.memory.is_none()
            })
            || (self.memory.is_none() && stats.rescaling.pending_compensator != 0.0)
            || (stats.rescaling.samples == 0
                && (stats.rescaling.mean != 0.0 || stats.rescaling.squared_deviations != 0.0))
            || stats.rescaling.samples > stats.channels.iter().fold(stats.unsupported_events, |total, channel| {
                total.saturating_add(channel.events)
            })
            || stats.memory != self.memory
            || stats.features != self.features
            || stats.left_rates != self.left_rates
            || stats.at_initial_boundary != self.at_initial_boundary
        {
            return Err(
                "online statistics checkpoint incompatible with installed law, clock or WAL cut"
                    .into(),
            );
        }
        if stats
            .estimator
            .as_ref()
            .is_some_and(|estimator| !estimator.valid_for(law))
        {
            return Err("invalid online estimator checkpoint".into());
        }
        if let Some(group) = &self.pending_learning {
            group.start_memory.validate(law)?;
            if stats.estimator.is_none()
                || !group.end.is_finite()
                || group.end <= group.start_memory.time
                || self.memory.as_ref().map(|memory| memory.time) != Some(group.end)
                || group.counts.len() != law.channels.len()
                || group.features.first() != Some(&1.0)
            {
                return Err("invalid pending learning interval".into());
            }
            law.baseline(&group.features)?;
        }
        match &self.memory {
            Some(memory) if stats.time == Some(memory.time) => {
                memory.validate(law)?;
                if !self.left_rates.is_empty()
                    && (self.left_rates.len() != law.channels.len()
                        || self
                            .left_rates
                            .iter()
                            .any(|rate| !rate.is_finite() || *rate < 0.0))
                {
                    return Err("invalid saved left-limit rates".into());
                }
                if self.features.first() != Some(&1.0) {
                    return Err("invalid online intercept".into());
                }
                law.baseline(&self.features)?;
            }
            None if self.features.is_empty() && self.left_rates.is_empty() => {}
            _ => return Err("inconsistent online checkpoint memory".into()),
        }
        Ok(())
    }
    pub fn enable_learning(&mut self, parameters: &Parameters) {
        self.stats.estimator = Some(ProjectedNaturalGradient::new(parameters));
    }
    pub fn finish_learning_interval(&mut self, parameters: &mut Parameters) -> Result<()> {
        if let Some(group) = &self.pending_learning {
            let estimator = self
                .stats
                .estimator
                .as_mut()
                .ok_or("missing online estimator")?;
            estimator.step(
                parameters,
                &group.start_memory,
                &group.features,
                group.end - group.start_memory.time,
                &group.counts,
            )?;
            self.pending_learning = None;
        }
        Ok(())
    }
    pub fn collect_learning_events(
        &mut self,
        parameters: &mut Parameters,
        time: f64,
        events: &[(usize, i64)],
    ) -> Result<()> {
        if !time.is_finite()
            || events
                .iter()
                .any(|&(i, lots)| i >= parameters.channels.len() || lots <= 0)
        {
            return Err("invalid online learning observation".into());
        }
        // The event's actual order is unknown after an exchange-clock
        // regression. Finish the preceding valid interval and start a new
        // coverage segment instead of assigning the event a fabricated time.
        if self.memory.as_ref().is_some_and(|memory| time < memory.time) {
            self.finish_learning_interval(parameters)?;
            self.interrupt();
            self.stats.reordered = self.stats.reordered.saturating_add(1);
            self.stats.rescaling.unresolved_times = true;
        }
        if self
            .pending_learning
            .as_ref()
            .is_some_and(|group| group.end < time)
        {
            self.finish_learning_interval(parameters)?;
        }
        if let Some(memory) = &self.memory
            && time > memory.time
        {
            self.pending_learning = Some(LearningInterval {
                end: time,
                start_memory: memory.clone(),
                features: self.features.clone(),
                counts: vec![0; parameters.channels.len()],
            });
        }
        if let Some(group) = &mut self.pending_learning {
            for &(channel, _) in events {
                let count = group
                    .counts
                    .get_mut(channel)
                    .ok_or("learning channel mismatch")?;
                *count = count.checked_add(1).ok_or("learning count overflow")?;
            }
        }
        Ok(())
    }
    /// Ends the covered interval: what follows a stream interruption is not
    /// silence, and the excitation before it is not known to still hold.
    pub fn interrupt(&mut self) {
        self.memory = None;
        self.stats.rescaling.pending_compensator = 0.0;
        self.stats.rescaling.last_event_time = None;
        self.at_initial_boundary = false;
        self.features.clear();
        self.left_rates.clear();
        self.snapshot();
    }
    /// One observation of the stream at model time `time`: the events at
    /// that instant as (channel, quantity in lots), and the baseline
    /// covariates if this observation carries them (they hold from after
    /// its events until the next ones). `watermark` is the journal record
    /// the observation came from.
    pub fn observe(
        &mut self,
        parameters: &Parameters,
        time: f64,
        events: &[(usize, i64)],
        covariates: Option<&[f64]>,
        watermark: u64,
    ) -> Result<()> {
        if !time.is_finite() {
            return Err("online statistics: observation time is not finite".into());
        }
        if events
            .iter()
            .any(|&(channel, lots)| channel >= self.stats.channels.len() || lots <= 0)
        {
            return Err("online statistics: invalid event channel or quantity".into());
        }
        if let Some(values) = covariates
            && (values.len() + 1
                != parameters
                    .channels
                    .first()
                    .ok_or("online statistics: missing channels")?
                    .weights
                    .len()
                || values.iter().any(|v| !v.is_finite()))
        {
            return Err("online statistics: invalid baseline covariates".into());
        }
        if self.memory.as_ref().is_some_and(|memory| time < memory.time) {
            self.interrupt();
            self.stats.reordered = self.stats.reordered.saturating_add(1);
            self.stats.rescaling.unresolved_times = true;
        }
        self.stats.watermark = self.stats.watermark.max(watermark);
        if self.features.is_empty() {
            // Not covered yet: the baseline needs its covariates.
            if let Some(values) = covariates {
                let mut features = Vec::with_capacity(1 + values.len());
                features.push(1.0);
                features.extend_from_slice(values);
                // The law decides whether these are its covariates.
                parameters.baseline(&features)?;
                let mut memory = Memory::empty(parameters, time)?;
                for &(channel, quantity) in events {
                    memory.excite(
                        parameters,
                        channel,
                        &Mark {
                            quantity,
                            offset: 0,
                        },
                    )?;
                }
                self.features = features;
                self.memory = Some(memory);
                self.at_initial_boundary = true;
                self.stats.covered_intervals += 1;
                self.stats.time = Some(time);
                self.snapshot();
            }
            return Ok(());
        }
        let memory = self
            .memory
            .as_mut()
            .ok_or("online statistics: covered interval without memory")?;
        if time > memory.time {
            let compensators = memory.channel_compensators(parameters, &self.features, time)?;
            self.stats.rescaling.pending_compensator += compensators.iter().sum::<f64>();
            if !self.stats.rescaling.pending_compensator.is_finite() {
                return Err("online rescaling compensator overflow".into());
            }
            for (channel, increment) in self.stats.channels.iter_mut().zip(compensators) {
                channel.compensator += increment;
            }
            self.stats.exposure_seconds += time - memory.time;
            memory.advance(parameters, time)?;
            self.at_initial_boundary = false;
            self.left_rates.clear();
            self.stats.time = Some(time);
        }
        if !self.at_initial_boundary
            && self.left_rates.is_empty()
            && (!events.is_empty() || covariates.is_some())
        {
            self.left_rates = memory.rates(parameters, &self.features)?;
        }
        if !events.is_empty() {
            if !self.at_initial_boundary {
                let rescaling = &mut self.stats.rescaling;
                if events.len() != 1 || rescaling.last_event_time == Some(memory.time) {
                    rescaling.unresolved_times = true;
                }
                // The interval from an arbitrary coverage boundary to its
                // first event is censored. Only complete event-to-event
                // intervals belong in the rescaling diagnostic.
                if rescaling.last_event_time.is_some() {
                    let observation = rescaling.pending_compensator;
                    rescaling.samples = rescaling.samples.checked_add(1)
                        .ok_or("online rescaling sample count overflow")?;
                    let delta = observation - rescaling.mean;
                    rescaling.mean += delta / rescaling.samples as f64;
                    rescaling.squared_deviations += delta * (observation - rescaling.mean);
                }
                rescaling.pending_compensator = 0.0;
                rescaling.last_event_time = Some(memory.time);
                if !rescaling.mean.is_finite() || !rescaling.squared_deviations.is_finite() {
                    return Err("online rescaling statistics overflow".into());
                }
            }
            for (channel, _) in events {
                if self.at_initial_boundary {
                    break;
                }
                match self.left_rates.get(*channel) {
                    Some(rate) if rate.is_finite() && *rate > 0.0 => {
                        self.stats.channels[*channel].events += 1;
                        self.stats.channels[*channel].log_intensity += rate.ln();
                    }
                    Some(_) => self.stats.unsupported_events += 1,
                    None => return Err("online statistics: unknown event channel".into()),
                }
            }
            for (channel, quantity) in events {
                memory.excite(
                    parameters,
                    *channel,
                    &Mark {
                        quantity: *quantity,
                        offset: 0,
                    },
                )?;
            }
        }
        if let Some(values) = covariates {
            self.features[1..].copy_from_slice(values);
        }
        self.snapshot();
        Ok(())
    }
}
