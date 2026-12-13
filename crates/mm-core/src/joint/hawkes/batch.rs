//! A marked count law on explicitly covered receive intervals.
use super::{EventKind, ExactEvent, Mark, MarkContext, Memory, Parameters, warmed_memory};
use crate::Result;
use std::collections::BTreeMap;

type MarkCounts = BTreeMap<(usize, i64, i64), usize>;

fn mark_counts<'a>(marks: impl IntoIterator<Item = (usize, &'a Mark)>) -> MarkCounts {
    let mut counts = BTreeMap::new();
    for (channel, mark) in marks {
        *counts.entry((channel, mark.quantity, mark.offset)).or_insert(0) += 1;
    }
    counts
}

/// The law uses the integrated intensity of the common pre-batch memory.
/// Each channel's marked count measure is Poisson on the shared left-limit
/// support. The next memory receives all excitations at the covered endpoint.
#[derive(Debug, Clone)]
struct Forecast<'a> {
    means: Vec<f64>,
    support_masses: &'a [f64],
}

impl Forecast<'_> {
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
                + context.supported_log_probability(law, channel, &mark, self.support_masses)?;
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
    /// Advances the memory in place: on an error it is left partly
    /// advanced, and the caller (`nll`, the only one) discards it with the
    /// likelihood. `support_masses` is `context.support_masses(law)`, the
    /// same for every batch of one likelihood. Cloning the memory and
    /// recomputing the masses for each batch took about a third of the
    /// public fit's time in allocation (Tokyo perf, 2026-12-13).
    fn observe_batch_counts(
        &mut self,
        law: &Parameters,
        features: &[f64],
        context: &MarkContext,
        support_masses: &[f64],
        start: f64,
        end: f64,
        counts: &MarkCounts,
    ) -> Result<f64> {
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
        // Score using the common pre-batch features and support.
        let mut means = law.baseline(features)?;
        self.compensate_and_advance(law, end, &mut means)?;
        for (mean, mass) in means.iter_mut().zip(support_masses) {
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
            self.add_excitation(law, channel, gain)?;
        }
        Ok(likelihood)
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

/// Negative log-likelihood of the law on the covered batches. Apply
/// right-endpoint marks and covariates after scoring each interval.
pub(in crate::joint) fn nll(
    law: &Parameters,
    model_start: f64,
    initial_features: &[f64],
    warmup: &[ExactEvent],
    origin_events: &[ExactEvent],
    batches: &[PreparedBatch],
) -> Result<f64> {
    let mut memory = warmed_memory(law, model_start, warmup)?;
    for event in origin_events {
        memory.excite(law, event.channel, &event.mark)?;
    }
    let context = MarkContext { bounds: vec![None; law.channels.len()] };
    let support_masses = context.support_masses(law)?;
    let mut features = initial_features;
    let mut nll = 0.0;
    for batch in batches {
        let ll = memory.observe_batch_counts(
            law, features, &context, &support_masses, batch.start, batch.end, &batch.counts,
        )?;
        nll -= ll;
        if let Some(next) = batch.features_after.as_deref() {
            features = next;
        }
    }
    if !nll.is_finite() {
        return Err("batch fit likelihood overflow".into());
    }
    Ok(nll)
}
