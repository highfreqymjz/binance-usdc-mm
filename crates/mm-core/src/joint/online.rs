//! Statistics of a recorded event stream under a fixed Hawkes law, advanced
//! one observation at a time.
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
//! where events over compensator per channel is the time-rescaling check of
//! the installed law on the data since its installation, by channel and by
//! covered exposure rather than per record.
use super::hawkes::{Mark, Memory, Parameters};
use crate::Result;
use serde::{Deserialize, Serialize};

pub const ONLINE_STATS_VERSION: u32 = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectedNaturalGradient {
    pub updates: u64,
    pub learning_rate: f64,
    pub information_time_scale: f64,
    pub ridge: f64,
    pub information: Vec<f64>,
}
impl ProjectedNaturalGradient {
    pub fn new(parameters: &Parameters) -> Self {
        let baseline = parameters.channels.iter().map(|c| c.weights.len()).sum::<usize>();
        let excitation = parameters.excitation.iter().flatten().map(Vec::len).sum::<usize>();
        let information_time_scale = 1.0 / parameters.beta.iter().copied().fold(f64::INFINITY, f64::min);
        Self {
            updates: 0,
            learning_rate: 1.0,
            information_time_scale: information_time_scale.max(1e-6),
            ridge: f64::EPSILON.sqrt(),
            information: vec![f64::EPSILON.sqrt(); baseline + excitation],
        }
    }
    pub fn step(&mut self, parameters: &mut Parameters, memory: &Memory, features: &[f64], dt: f64, events: &[(usize, i64)]) -> Result<()> {
        if !dt.is_finite() || dt < 0.0 || !self.information_time_scale.is_finite() || self.information_time_scale <= 0.0 {
            return Err("online estimator: invalid interval or information scale".into());
        }
        let mut candidate = parameters.clone();
        let expected = candidate.channels.iter().map(|c| c.weights.len()).sum::<usize>()
            + candidate.excitation.iter().flatten().map(Vec::len).sum::<usize>();
        if self.information.len() != expected || features.len() != candidate.channels[0].weights.len()
            || !self.learning_rate.is_finite() || self.learning_rate <= 0.0
            || !self.ridge.is_finite() || self.ridge <= 0.0 {
            return Err("online estimator: parameter or feature dimension changed".into());
        }
        memory.validate(&candidate)?;
        let rates = memory.rates(&candidate, features)?;
        let mut observed = vec![0.0; candidate.channels.len()];
        for &(channel, _) in events { *observed.get_mut(channel).ok_or("online estimator: invalid channel")? += 1.0; }
        let forgetting = (-dt / self.information_time_scale).exp();
        let integrals: Vec<f64> = candidate.beta.iter()
            .map(|beta| -(-beta * dt).exp_m1() / beta)
            .collect();
        let mut index = 0;
        for (channel, rate) in rates.iter().copied().enumerate() {
            if !rate.is_finite() || rate <= 0.0 { return Err("online estimator: nonpositive intensity".into()); }
            let cap = candidate.channels[channel].cap;
            let weights = &mut candidate.channels[channel].weights;
            let predictor = weights.iter().zip(features).map(|(w, x)| w * x).sum::<f64>();
            let sigmoid = crate::joint::numeric::sigmoid(predictor);
            let likelihood_factor = observed[channel] / rate - dt;
            for (weight, feature) in weights.iter_mut().zip(features) {
                let derivative = cap * sigmoid * (1.0 - sigmoid) * *feature;
                let gradient = derivative * likelihood_factor;
                let fisher = derivative * derivative * dt / rate;
                self.information[index] = forgetting * self.information[index]
                    + fisher.max(0.0)
                    + self.ridge * dt.max(1e-9);
                *weight += self.learning_rate * gradient
                    / (self.information[index] + self.ridge).max(self.ridge);
                index += 1;
            }
        }
        for (target, row) in candidate.excitation.iter_mut().enumerate() {
            let rate = rates[target];
            for (source, column) in row.iter_mut().enumerate() {
                for (basis, coefficient) in column.iter_mut().enumerate() {
                    let h = memory.h[source][basis];
                    let gradient = h * (observed[target] / rate - integrals[basis]);
                    let fisher = h * h * integrals[basis] / rate;
                    self.information[index] = forgetting * self.information[index]
                        + fisher.max(0.0)
                        + self.ridge * dt.max(1e-9);
                    *coefficient = (*coefficient
                        + self.learning_rate * gradient
                            / (self.information[index] + self.ridge).max(self.ridge))
                        .max(0.0);
                    index += 1;
                }
            }
        }
        self.updates = self.updates.saturating_add(1);
        candidate.validate(0.0, 10000)?;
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

/// The serializable state: enough to continue the sums under the same law
/// after a restart. The memory is not continued across an interruption.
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
impl OnlineFilter {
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
                unsupported_events: 0,
                reordered: 0,
                memory: None,
                features: Vec::new(),
                left_rates: Vec::new(),
                at_initial_boundary: false,
                estimator: None,
            },
            memory: None,
            features: Vec::new(),
            left_rates: Vec::new(),
            at_initial_boundary: false,
        })
    }
    /// Continues sums and live Hawkes memory saved under the same law and clock.
    pub fn resume(parameters: &Parameters, clock: &str, saved: OnlineStats) -> Result<Option<Self>> {
        let fresh = Self::new(parameters, clock)?;
        if saved.version != ONLINE_STATS_VERSION
            || saved.parameters_sha256 != fresh.stats.parameters_sha256
            || saved.clock != clock
            || saved.channels.len() != parameters.channels.len()
        {
            return Ok(None);
        }
        if let Some(estimator) = &saved.estimator {
            let expected = parameters.channels.iter().map(|c| c.weights.len()).sum::<usize>()
                + parameters.excitation.iter().flatten().map(Vec::len).sum::<usize>();
            if estimator.information.len() != expected || !estimator.learning_rate.is_finite()
                || !estimator.information_time_scale.is_finite() || estimator.information_time_scale <= 0.0
                || !estimator.ridge.is_finite() || estimator.ridge <= 0.0 {
                return Ok(None);
            }
        }
        if let Some(memory) = &saved.memory {
            if saved.time != Some(memory.time)
                || saved.features.first() != Some(&1.0)
                || memory.validate(parameters).is_err()
                || parameters.baseline(&saved.features).is_err()
                || saved.left_rates.len() != parameters.channels.len()
                || saved.left_rates.iter().any(|rate| !rate.is_finite() || *rate < 0.0)
            {
                return Ok(None);
            }
        } else if !saved.features.is_empty() || !saved.left_rates.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            memory: saved.memory.clone(),
            features: saved.features.clone(),
            left_rates: saved.left_rates.clone(),
            at_initial_boundary: saved.at_initial_boundary,
            stats: saved,
            ..fresh
        }))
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
        if stats.version != ONLINE_STATS_VERSION || stats.clock != clock
            || stats.parameters_sha256 != super::controller::fingerprint(law)?
            || stats.watermark > cut || stats.channels.len() != law.channels.len()
            || !stats.exposure_seconds.is_finite() || stats.exposure_seconds < 0.0
            || stats.time.is_some_and(|t| !t.is_finite())
            || stats.channels.iter().any(|c| !c.log_intensity.is_finite() || !c.compensator.is_finite() || c.compensator < 0.0)
        {
            return Err("online statistics checkpoint incompatible with installed law, clock or WAL cut".into());
        }
        match &self.memory {
            Some(memory) if stats.time == Some(memory.time) => {
                memory.validate(law)?;
                if !self.left_rates.is_empty() && (self.left_rates.len() != law.channels.len()
                    || self.left_rates.iter().any(|rate| !rate.is_finite() || *rate < 0.0)) {
                    return Err("invalid saved left-limit rates".into());
                }
                if self.features.first() != Some(&1.0) { return Err("invalid online intercept".into()); }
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
    pub fn learn_step(&mut self, parameters: &mut Parameters, dt: f64, events: &[(usize, i64)]) -> Result<()> {
        let Some(estimator) = self.stats.estimator.as_mut() else { return Ok(()); };
        let memory = self.memory.as_ref().ok_or("online estimator: memory unavailable")?;
        estimator.step(parameters, memory, &self.features, dt, events)
    }
    pub fn current_memory(&self) -> Option<&Memory> {
        self.memory.as_ref()
    }
    pub fn current_features(&self) -> Option<&[f64]> {
        (!self.features.is_empty()).then_some(self.features.as_slice())
    }
    pub fn learn_step_with_memory(
        &mut self,
        parameters: &mut Parameters,
        memory: &Memory,
        features: &[f64],
        dt: f64,
        events: &[(usize, i64)],
    ) -> Result<()> {
        let Some(estimator) = self.stats.estimator.as_mut() else { return Ok(()); };
        estimator.step(parameters, memory, features, dt, events)
    }
    /// Ends the covered interval: what follows a stream interruption is not
    /// silence, and the excitation before it is not known to still hold.
    pub fn interrupt(&mut self) {
        self.memory = None;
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
        if events.iter().any(|&(channel, lots)| channel >= self.stats.channels.len() || lots <= 0) {
            return Err("online statistics: invalid event channel or quantity".into());
        }
        if let Some(values) = covariates && (values.len() + 1 != parameters.channels.first()
            .ok_or("online statistics: missing channels")?.weights.len() || values.iter().any(|v| !v.is_finite())) {
            return Err("online statistics: invalid baseline covariates".into());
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
                    memory.excite(parameters, channel, &Mark { quantity, offset: 0 })?;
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
            for (channel, increment) in self.stats.channels.iter_mut().zip(compensators) {
                channel.compensator += increment;
            }
            self.stats.exposure_seconds += time - memory.time;
            memory.advance(parameters, time)?;
            self.at_initial_boundary = false;
            self.left_rates.clear();
            self.stats.time = Some(time);
        } else if time < memory.time {
            self.stats.reordered += 1;
        }
        if !self.at_initial_boundary && self.left_rates.is_empty() && (!events.is_empty() || covariates.is_some()) {
            self.left_rates = memory.rates(parameters, &self.features)?;
        }
        if !events.is_empty() {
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
