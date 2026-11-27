//! A marked count law on explicitly covered receive intervals.
use super::{EventKind, ExactEvent, Mark, MarkContext, Memory, Parameters, warmed_memory};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Complete contents of one covered interval (previous endpoint, end].
/// Even an empty record requires coverage from the caller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoveredBatch {
    pub end: f64,
    pub marks: Vec<(usize, Mark)>,
}

/// The law uses the integrated intensity of the common pre-batch memory.
/// Each channel's marked count measure is Poisson on the shared left-limit
/// support. The next memory receives all excitations at the covered endpoint.
#[derive(Debug, Clone)]
pub struct Forecast {
    means: Vec<f64>,
}

impl Forecast {
    pub fn channel_means(&self) -> &[f64] {
        &self.means
    }

    pub fn log_empty_probability(&self) -> f64 {
        -self.means.iter().sum::<f64>()
    }

    fn log_probability(
        &self,
        law: &Parameters,
        context: &MarkContext,
        counts: &BTreeMap<(usize, i64, i64), usize>,
    ) -> Result<f64> {
        let mut ll = self.log_empty_probability();
        for (&(channel, quantity, offset), &count) in counts {
            let mean = *self.means.get(channel).ok_or("unknown batch channel")?;
            if quantity <= 0 || mean <= 0.0 {
                return Err("observed batch mark has zero probability".into());
            }
            let mark = Mark { quantity, offset };
            let log_rate = mean.ln() + context.log_probability(law, channel, &mark)?;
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
    /// Forecast from already observed features. A covariate driven by the
    /// batch itself only becomes available after this forecast.
    pub fn batch_forecast(
        &self,
        law: &Parameters,
        features: &[f64],
        context: &MarkContext,
        end: f64,
    ) -> Result<Forecast> {
        if !end.is_finite() || end <= self.time {
            return Err("batch requires a positive covered interval".into());
        }
        if law.channels.iter().any(|channel| {
            matches!(channel.kind, EventKind::RemoveBid | EventKind::RemoveAsk)
        }) {
            return Err("batch cancellation requires a joint finite-book mark law".into());
        }
        let mut means = self.channel_compensators(law, features, end)?;
        for (mean, enabled) in means.iter_mut().zip(context.enabled(law)?) {
            if !enabled {
                *mean = 0.0;
            }
        }
        if means.iter().any(|mean| !mean.is_finite() || *mean < 0.0)
            || !means.iter().sum::<f64>().is_finite()
        {
            return Err("invalid batch count means".into());
        }
        Ok(Forecast { means })
    }

    pub fn observe_batch(
        &mut self,
        law: &Parameters,
        features: &[f64],
        context: &MarkContext,
        batch: &CoveredBatch,
    ) -> Result<f64> {
        let forecast = self.batch_forecast(law, features, context, batch.end)?;
        let mut counts = BTreeMap::new();
        for (channel, mark) in &batch.marks {
            *counts.entry((*channel, mark.quantity, mark.offset)).or_insert(0usize) += 1;
        }
        let likelihood = forecast.log_probability(law, context, &counts)?;
        let mut next = self.clone();
        next.advance(law, batch.end)?;
        for ((channel, quantity, offset), count) in counts {
            let mark = Mark { quantity, offset };
            let gain = law.channels[channel].excitation_strength(mark.quantity)? * count as f64;
            for (memory, beta) in next.h[channel].iter_mut().zip(&law.beta) {
                *memory += beta * gain;
                if !memory.is_finite() {
                    return Err("batch excitation overflows".into());
                }
            }
        }
        *self = next;
        Ok(likelihood)
    }
}

/// Score contiguous certified intervals. Mark and covariate updates at the
/// right endpoint are applied only after the interval probability.
pub(in crate::joint) fn nll(
    law: &Parameters,
    model_start: f64,
    score_after: f64,
    initial_features: &[f64],
    warmup: &[ExactEvent],
    events: &[ExactEvent],
    endpoints: &[f64],
    covariates: &[(f64, Vec<f64>)],
) -> Result<f64> {
    let mut memory = warmed_memory(law, model_start, warmup)?;
    let context = MarkContext { bounds: vec![None; law.channels.len()] };
    let mut event_index = events.partition_point(|event| event.time == model_start);
    for event in &events[..event_index] {
        memory.excite(law, event.channel, &event.mark)?;
    }
    let mut features = initial_features;
    let mut next_covariate = 0;
    let mut nll = 0.0;
    for &end in endpoints {
        let after = event_index + events[event_index..].partition_point(|event| event.time <= end);
        if events[event_index..after].iter().any(|event| event.time != end) {
            return Err("trade mark does not belong to an explicit batch endpoint".into());
        }
        let batch = CoveredBatch {
            end,
            marks: events[event_index..after].iter().map(|event| {
                (event.channel, event.mark.clone())
            }).collect(),
        };
        let ll = memory.observe_batch(law, features, &context, &batch)?;
        if end > score_after {
            nll -= ll;
        }
        event_index = after;
        while let Some((time, next)) = covariates.get(next_covariate) {
            if *time > end {
                break;
            }
            features = next;
            next_covariate += 1;
        }
    }
    if event_index != events.len() || !nll.is_finite() {
        return Err("batch fit did not cover its event sequence".into());
    }
    Ok(nll)
}
