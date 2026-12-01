//! A marked count law on explicitly covered receive intervals.
use super::{EventKind, ExactEvent, Mark, MarkContext, Memory, Parameters, warmed_memory};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Empty probability of a Poisson count with this integrated mean.
pub(crate) fn empty_probability(mean: f64) -> f64 {
    (-mean).exp()
}

type MarkCounts = BTreeMap<(usize, i64, i64), usize>;

fn mark_counts<'a>(marks: impl IntoIterator<Item = (usize, &'a Mark)>) -> MarkCounts {
    let mut counts = BTreeMap::new();
    for (channel, mark) in marks {
        *counts.entry((channel, mark.quantity, mark.offset)).or_insert(0) += 1;
    }
    counts
}

/// Observed totals and sums of their predictable means and variances.
/// These diagnostics describe the held-out count law without rescaling times.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountCalibration {
    pub batches: usize,
    pub channels: Vec<ChannelCountCalibration>,
    pub empty_batches: usize,
    pub expected_empty_batches: f64,
    pub empty_batch_variance: f64,
    /// Σw and Σw² of the batch weights w = Π ρ over later intervals, with
    /// ρ = exp(−κ Δt) from the learned forgetting rate (1 without it).
    /// The effective number of batches is (Σw)² / Σw².
    #[serde(default)]
    pub weight_sum: f64,
    #[serde(default)]
    pub weight_square_sum: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelCountCalibration {
    pub observed_marks: usize,
    /// Also the sum of conditional count variances under the Poisson law.
    pub expected_marks: f64,
    /// R' = ρ R + (N − Λ) and its predictable variance V' = ρ² V + Λ.
    /// A diagnostic and update signal for the current law, not a gate.
    #[serde(default)]
    pub discounted_residual: f64,
    #[serde(default)]
    pub discounted_variance: f64,
}

impl CountCalibration {
    pub fn is_calibrated(&self) -> bool {
        self.is_valid()
            && self.batches >= 2
            && self.channels.iter().all(|channel| {
                channel.expected_marks.is_finite()
                    && channel.expected_marks > 0.0
                    && (channel.observed_marks as f64 - channel.expected_marks).abs()
                        <= 2.0 * channel.expected_marks.sqrt()
            })
            && (self.empty_batches as f64 - self.expected_empty_batches).abs()
                <= 2.0 * self.empty_batch_variance.sqrt()
    }

    pub fn is_valid(&self) -> bool {
        let batch_count = self.batches as f64;
        let roundoff = batch_count.max(1.0) * 1e-12;
        self.empty_batches <= self.batches
            && self.expected_empty_batches.is_finite()
            && self.expected_empty_batches >= 0.0
            && self.expected_empty_batches <= batch_count + roundoff
            && self.empty_batch_variance.is_finite()
            && self.empty_batch_variance >= 0.0
            && self.empty_batch_variance <= batch_count * 0.25 + roundoff
            && (self.batches == 0 || !self.channels.is_empty())
            && (self.batches != 0 || self.channels.is_empty()
                && self.empty_batches == 0
                && self.expected_empty_batches == 0.0
                && self.empty_batch_variance == 0.0)
            && self.weight_sum.is_finite()
            && self.weight_sum >= 0.0
            && self.weight_square_sum.is_finite()
            && self.weight_square_sum >= 0.0
            && self.channels.iter().all(|channel| {
                channel.expected_marks.is_finite()
                    && channel.expected_marks >= 0.0
                    && channel.discounted_residual.is_finite()
                    && channel.discounted_variance.is_finite()
                    && channel.discounted_variance >= 0.0
            })
    }

    /// (Σw)² / Σw²: the number of equally weighted independent batches with
    /// the same variance of a weighted mean.
    pub fn effective_batches(&self) -> f64 {
        if self.weight_square_sum > 0.0 {
            self.weight_sum * self.weight_sum / self.weight_square_sum
        } else {
            0.0
        }
    }

    fn observe(&mut self, counts: &MarkCounts, forecast: &Forecast) -> Result<()> {
        self.begin_interval(&forecast.means, 1.0)?;
        let mut first = true;
        for (&(channel, _, _), &count) in counts {
            self.observe_marks(channel, count, first)?;
            first = false;
        }
        Ok(())
    }

    pub(in crate::joint) fn begin_interval(&mut self, means: &[f64], rho: f64) -> Result<()> {
        if means.is_empty() || means.iter().any(|mean| !mean.is_finite() || *mean < 0.0)
            || !(0.0..=1.0).contains(&rho)
        {
            return Err("invalid batch count means".into());
        }
        let mut next = self.clone();
        if next.channels.is_empty() {
            next.channels.resize_with(means.len(), ChannelCountCalibration::default);
        }
        let log_empty = -means.iter().sum::<f64>();
        if !log_empty.is_finite() {
            return Err("total batch count mean overflows".into());
        }
        let empty = empty_probability(-log_empty);
        next.batches = next.batches.checked_add(1).ok_or("batch count overflows")?;
        if next.channels.len() != means.len() {
            return Err("batch calibration channel count changed".into());
        }
        next.weight_sum = rho * next.weight_sum + 1.0;
        next.weight_square_sum = rho * rho * next.weight_square_sum + 1.0;
        for (summary, mean) in next.channels.iter_mut().zip(means) {
            summary.expected_marks += mean;
            summary.discounted_residual = rho * summary.discounted_residual - mean;
            summary.discounted_variance = rho * rho * summary.discounted_variance + mean;
            if !summary.expected_marks.is_finite() {
                return Err("expected batch mark count overflows".into());
            }
        }
        next.empty_batches = next.empty_batches.checked_add(1).ok_or("empty batch count overflows")?;
        next.expected_empty_batches += empty;
        next.empty_batch_variance += empty * -log_empty.exp_m1();
        if !next.is_valid() {
            return Err("invalid batch calibration update".into());
        }
        *self = next;
        Ok(())
    }

    pub(in crate::joint) fn observe_marks(&mut self, channel: usize, count: usize, first: bool) -> Result<()> {
        let summary = self.channels.get_mut(channel).ok_or("batch calibration channel missing")?;
        summary.observed_marks = summary.observed_marks.checked_add(count).ok_or("mark count overflows")?;
        summary.discounted_residual += count as f64;
        if first {
            self.empty_batches = self.empty_batches.checked_sub(1).ok_or("empty batch count underflows")?;
        }
        Ok(())
    }
}

/// The law uses the integrated intensity of the common pre-batch memory.
/// Each channel's marked count measure is Poisson on the shared left-limit
/// support. The next memory receives all excitations at the covered endpoint.
#[derive(Debug, Clone)]
struct Forecast {
    means: Vec<f64>,
    support_masses: Vec<f64>,
}

impl Forecast {
    fn log_empty_probability(&self) -> f64 {
        -self.means.iter().sum::<f64>()
    }

    fn log_probability(
        &self,
        law: &Parameters,
        context: &MarkContext,
        counts: &MarkCounts,
    ) -> Result<f64> {
        let mut ll = self.log_empty_probability();
        for (&(channel, quantity, offset), &count) in counts {
            let mean = *self.means.get(channel).ok_or("unknown batch channel")?;
            if quantity <= 0 || mean <= 0.0 {
                return Err("observed batch mark has zero probability".into());
            }
            let mark = Mark { quantity, offset };
            let log_rate = mean.ln()
                + context.supported_log_probability(law, channel, &mark, &self.support_masses)?;
            if !log_rate.is_finite() {
                return Err("observed batch mark lies outside its left-limit support".into());
            }
            // A batch is an unordered multiset. Each concrete mark category
            // contributes its own multiplicity factorial.
            ll += count as f64 * log_rate;
            for n in 2..=count {
                ll -= (n as f64).ln();
            }
        }
        if !ll.is_finite() {
            return Err("batch log probability overflows".into());
        }
        Ok(ll)
    }
}

impl Memory {
    fn observe_batch_counts(
        &mut self,
        law: &Parameters,
        features: &[f64],
        context: &MarkContext,
        start: f64,
        end: f64,
        counts: &MarkCounts,
    ) -> Result<(f64, Forecast)> {
        if start != self.time {
            return Err("covered batch does not begin at the filtered endpoint".into());
        }
        if !end.is_finite() || end <= start {
            return Err("batch requires a positive covered interval".into());
        }
        if law.channels.iter().any(|channel| {
            matches!(channel.kind, EventKind::RemoveBid | EventKind::RemoveAsk)
        }) {
            return Err("batch cancellation requires a joint finite-book mark law".into());
        }
        // Score using the common pre-batch features and support. Keep the
        // projected endpoint private until all marks have been validated.
        let mut next = self.clone();
        let mut means = law.baseline(features)?;
        next.compensate_and_advance(law, end, &mut means)?;
        let support_masses = context.support_masses(law)?;
        for (mean, mass) in means.iter_mut().zip(&support_masses) {
            if *mass == 0.0 {
                *mean = 0.0;
            }
        }
        if means.iter().any(|mean| !mean.is_finite() || *mean < 0.0)
            || !means.iter().sum::<f64>().is_finite()
        {
            return Err("invalid batch count means".into());
        }
        let forecast = Forecast { means, support_masses };
        let likelihood = forecast.log_probability(law, context, counts)?;
        for (&(channel, quantity, _), &count) in counts {
            let gain = law.channels[channel].excitation_strength(quantity)? * count as f64;
            next.add_excitation(law, channel, gain)?;
        }
        *self = next;
        Ok((likelihood, forecast))
    }
}

pub(in crate::joint) struct PreparedBatch {
    start: f64,
    pub end: f64,
    counts: MarkCounts,
    features_after: Option<Vec<f64>>,
}

/// Prepare model-independent counts and covariate boundaries once per window.
pub(in crate::joint) fn prepare(
    model_start: f64,
    events: &[ExactEvent],
    endpoints: &[f64],
    covariates: Vec<(f64, Vec<f64>)>,
) -> Result<Vec<PreparedBatch>> {
    let mut remaining_events = &events[events.partition_point(|event| event.time == model_start)..];
    let mut remaining_covariates = covariates.into_iter().peekable();
    let mut batches = Vec::with_capacity(endpoints.len());
    let mut start = model_start;
    for &end in endpoints {
        let mark_end = remaining_events.partition_point(|event| event.time <= end);
        let (marks, rest) = remaining_events.split_at(mark_end);
        if marks.iter().any(|event| event.time != end) {
            return Err("trade mark does not belong to an explicit batch endpoint".into());
        }
        remaining_events = rest;
        let mut features_after = None;
        while remaining_covariates.peek().is_some_and(|(time, _)| *time <= end) {
            features_after = remaining_covariates.next().map(|(_, features)| features);
        }
        batches.push(PreparedBatch {
            start,
            end,
            counts: mark_counts(marks.iter().map(|event| (event.channel, &event.mark))),
            features_after,
        });
        start = end;
    }
    if !remaining_events.is_empty() {
        return Err("batch fit did not cover its event sequence".into());
    }
    Ok(batches)
}

/// Each law evolves its own memory over the shared observation path.
/// Apply right-endpoint marks and covariates after scoring the interval.
pub(in crate::joint) fn nll<const N: usize>(
    laws: [&Parameters; N],
    model_start: f64,
    score_after: f64,
    initial_features: &[f64],
    warmup: &[ExactEvent],
    origin_events: &[ExactEvent],
    batches: &[PreparedBatch],
    mut calibration: Option<&mut CountCalibration>,
) -> Result<[f64; N]> {
    let mut states = Vec::with_capacity(N);
    for law in laws {
        let mut memory = warmed_memory(law, model_start, warmup)?;
        for event in origin_events {
            memory.excite(law, event.channel, &event.mark)?;
        }
        let context = MarkContext { bounds: vec![None; law.channels.len()] };
        states.push((law, memory, context));
    }
    let mut features = initial_features;
    let mut nll = [0.0; N];
    for batch in batches {
        for (index, ((law, memory, context), total)) in states.iter_mut().zip(&mut nll).enumerate() {
            let (ll, forecast) = memory.observe_batch_counts(
                law, features, context, batch.start, batch.end, &batch.counts,
            )?;
            if batch.end > score_after {
                *total -= ll;
                if index == 0 && let Some(calibration) = calibration.as_deref_mut() {
                    calibration.observe(&batch.counts, &forecast)?;
                }
            }
        }
        if let Some(next) = batch.features_after.as_deref() {
            features = next;
        }
    }
    if nll.iter().any(|total| !total.is_finite()) {
        return Err("batch fit likelihood overflow".into());
    }
    Ok(nll)
}
