//! A marked packet law on explicitly covered receive intervals.
use super::{EventKind, ExactEvent, Mark, MarkContext, Memory, Parameters, warmed_memory};
use crate::Result;
use std::collections::BTreeMap;

mod scoring;
pub(in crate::joint) use scoring::BatchScore;

type MarkCounts = BTreeMap<(usize, i64, i64), usize>;

fn mark_counts<'a>(marks: impl IntoIterator<Item = (usize, &'a Mark)>) -> MarkCounts {
    let mut counts = BTreeMap::new();
    for (channel, mark) in marks {
        *counts.entry((channel, mark.quantity, mark.offset)).or_insert(0) += 1;
    }
    counts
}

// Factor K! / product(c!) into binomials. Each factor uses the shorter
// product, so even a huge packet of one repeated mark costs no logarithms.
fn log_multinomial(counts: &MarkCounts) -> f64 {
    let mut seen = 0usize;
    let mut log = 0.;
    for &count in counts.values() {
        let large = seen.max(count) as f64;
        for i in 1..=seen.min(count) {
            log += (large / i as f64).ln_1p();
        }
        seen += count;
    }
    log
}

/// One arrival at the visible endpoint. Conditional on packet size K,
/// the unordered marks have multinomial probabilities λ_i / Σλ times
/// the channel mark mass. The size distribution is not inferred here.
struct Forecast<'a> {
    rates: &'a [f64],
    compensator: f64,
    support_masses: &'a [f64],
}

impl Forecast<'_> {
    fn log_probability(
        &self,
        law: &Parameters,
        context: &MarkContext,
        batch: &PreparedBatch,
    ) -> Result<(f64, f64)> {
        let counts = &batch.counts;
        let mut ll = batch.log_multiplicity - self.compensator;
        let total = self.rates.iter().sum::<f64>();
        if !total.is_finite() || total <= 0. { return Err("invalid packet rate".into()); }
        let size = counts.values().sum::<usize>();
        let same = counts.keys().next().map(|x| x.0)
            .filter(|i| size > 1 && counts.keys().all(|m| m.0 == *i));
        let mut independent = 1.;
        if let Some(i) = same {
            let rate = *self.rates.get(i).ok_or("unknown batch channel")?;
            let (log, weight) = super::packet::mono_likelihood(law.shared_direction, size as u64, rate, total);
            ll += log;
            independent = weight;
        } else if size > 1 {
            ll += (-law.shared_direction).ln_1p() - (size - 1) as f64 * total.ln();
        }
        for (&(channel, quantity, offset), &count) in counts {
            let rate = *self.rates.get(channel).ok_or("unknown batch channel")?;
            if quantity <= 0 || rate <= 0.0 {
                return Err("observed batch mark has zero probability".into());
            }
            let mark = Mark { quantity, offset };
            let log_rate = (if same.is_some() { 0. } else { rate.ln() })
                + context.supported_log_probability(law, channel, &mark, self.support_masses)?;
            if !log_rate.is_finite() {
                return Err("observed batch mark lies outside its left-limit support".into());
            }
            ll += count as f64 * log_rate;
        }
        if !ll.is_finite() {
            return Err("batch log probability overflows".into());
        }
        Ok((ll, independent))
    }
}

/// Storage one likelihood reuses for all its batches: the endpoint rates and
/// the per-basis decay and integrated decay of the interval.
#[derive(Default)]
struct Scratch {
    rates: Vec<f64>,
    decay: Vec<f64>,
    integral: Vec<f64>,
}

impl Memory {
    /// Advances the memory in place: on an error it is left partly
    /// advanced, and the caller (`nll`, the only one) discards it with the
    /// likelihood. `baseline` is the law's baseline at the batch's
    /// pre-batch features and `support_masses` is
    /// `context.support_masses(law)`; `nll` validated this memory against
    /// the law once, and every step here keeps it valid (decay factors in
    /// (0, 1], positive excitations checked finite). The arithmetic is that
    /// of `compensate_and_advance` on a copy of the baseline. Cloning the
    /// memory, recomputing the masses and the baseline, allocating the
    /// factors and revalidating the memory for each batch took a large part
    /// of the public fit's time (Tokyo perf, 2026-12-13).
    #[allow(clippy::too_many_arguments)]
    fn observe_batch_counts(
        &mut self,
        law: &Parameters,
        baseline: &[f64],
        context: &MarkContext,
        support_masses: &[f64],
        batch: &PreparedBatch,
        scratch: &mut Scratch,
        features: &[f64],
        score: Option<&mut BatchScore>,
    ) -> Result<f64> {
        let (start, end, counts) = (batch.start, batch.end, &batch.counts);
        if start != self.time {
            return Err("covered batch does not begin at the filtered endpoint".into());
        }
        if !end.is_finite() || end <= start {
            return Err("batch requires a positive covered interval".into());
        }
        // Score using the common pre-batch features and support.
        let Scratch { rates, decay, integral } = scratch;
        let dt = end - self.time;
        decay.clear();
        integral.clear();
        for beta in &law.beta {
            let (factor, area) = Self::decay_pair(*beta, dt);
            decay.push(factor);
            integral.push(area);
        }
        rates.clear();
        let arrival = !counts.is_empty();
        let mut compensator = 0.;
        for ((&b, row), &mass) in baseline.iter().zip(&law.excitation).zip(support_masses) {
            if mass == 0. { rates.push(0.); continue; }
            compensator += self.integrate_excitation(row, |j| integral[j], b * dt);
            if arrival {
                rates.push(self.integrate_excitation(row, |j| decay[j], b));
            }
        }
        if !compensator.is_finite() || compensator < 0. {
            return Err("invalid integrated packet intensity".into());
        }
        // Share the packet posterior with the derivative at this left limit.
        let (likelihood, independent) = if arrival {
            Forecast { rates, compensator, support_masses }.log_probability(law, context, batch)?
        } else {
            (-compensator, 1.)
        };
        // Differentiate before advancing or applying right-endpoint marks.
        if let Some(score) = score {
            score.observe(law, self, features, baseline, dt, counts, rates, independent, decay, integral);
        }
        self.apply_decay(end, decay.iter().copied());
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
    log_multiplicity: f64,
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
        let counts = mark_counts(marks.iter().map(|event| (event.channel, &event.mark)));
        batches.push(PreparedBatch {
            start,
            end,
            log_multiplicity: log_multinomial(&counts),
            counts,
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
    mut score: Option<&mut BatchScore>,
) -> Result<f64> {
    let mut memory = warmed_memory(law, model_start, warmup)?;
    for event in origin_events {
        memory.excite(law, event.channel, &event.mark)?;
    }
    if let Some(s) = score.as_deref_mut() {
        if law.beta.len() != s.bases { return Err("batch Fisher basis mismatch".into()); }
        s.begin_window(law, model_start, warmup, origin_events);
    }
    let context = MarkContext { bounds: vec![None; law.channels.len()] };
    let support_masses = context.support_masses(law)?;
    // What each batch checked of the law and the memory, checked once: the
    // law is fixed for the likelihood and the batches keep the memory valid.
    if !batches.is_empty() {
        if law.channels.iter().any(|channel| {
            matches!(channel.kind, EventKind::RemoveBid | EventKind::RemoveAsk)
        }) {
            return Err("batch cancellation requires a joint finite-book mark law".into());
        }
        memory.validate(law)?;
    }
    let mut scratch = Scratch::default();
    let mut features = initial_features;
    // The baseline changes only with the features: computed where a batch
    // first reads features it differs on.
    let mut baseline = Vec::with_capacity(law.channels.len());
    let mut changed = true;
    let mut nll = 0.0;
    for batch in batches {
        if changed {
            law.check_baseline_features(features)?;
            baseline.clear();
            for (i, channel) in law.channels.iter().enumerate() {
                let (p, q) = channel.baseline_fractions(features)?;
                let b = channel.cap * p;
                // Reject a saturated fitted background on observed support.
                // Even a positive analytic complement can round cap*p to cap.
                // The common line search handles this domain violation for
                // both the full scoring step and likelihood-only backtracks.
                if !(b > 0. && b < channel.cap) {
                    return Err(format!("unrepresentable fitted baseline channel={i} rate={b} cap={}",channel.cap));
                }
                baseline.push(b);
                if let Some(s) = score.as_deref_mut() {
                    s.slopes[i] = b * q;
                }
            }
            changed = false;
        }
        let ll = memory.observe_batch_counts(
            law, &baseline, &context, &support_masses, batch, &mut scratch,
            features, score.as_deref_mut(),
        )?;
        nll -= ll;
        if let Some(next) = batch.features_after.as_deref() {
            changed = next != features;
            features = next;
        }
    }
    if !nll.is_finite() {
        return Err("batch fit likelihood overflow".into());
    }
    Ok(nll)
}

#[test]
fn empty_batches_preserve_hazard_memory_and_predictable_features() {
    let law = Parameters {
        book_exposure_seconds: 1., imbalance_memory: Default::default(), mean_baseline: vec![1.],
        packet_sizes: vec![(1, 1)], shared_direction: 0.,
        beta: vec![2.], excitation: vec![vec![vec![0.25]]],
        channels: vec![super::Channel {
            kind: EventKind::ConsumeAsk, cap: 2., weights: vec![0., 1.],
            mark_scale: 1., marks: crate::joint::fitting::mark_law(&[1, 2], &[2]).unwrap(),
        }],
    };
    let mark = Mark { quantity: 1, offset: 0 };
    let event = |time| ExactEvent { time, channel: 0, mark: mark.clone() };
    let batches = prepare(0., &[event(1.)], &[0.25, 0.5, 1.],
        vec![(0.25, vec![1., 1.]), (0.5, vec![1., 1.]), (1., vec![1., -1.])]).unwrap();
    let got = nll(&law, 0., &[1., 0.], &[], &[event(0.)], &batches, None).unwrap();
    let base = 2. * crate::joint::numeric::sigmoid(1.);
    let decay = (-2_f64).exp();
    let hazard = 0.25 + 0.75 * base + 0.125 * (1. - decay);
    let expected = hazard - (base + 0.25 * decay).ln() - law.channels[0].marks.log_category_probability(&mark);
    assert!((got - expected).abs() < 1e-13, "{got} vs {expected}");
}

#[test]
fn packet_multiplicity_matches_exact_small_counts_and_skewed_packets() {
    let factorial = |n: usize| (1..=n).product::<usize>();
    for a in 1..=5 {
        for b in 1..=5 {
            for c in 1..=5 {
                let counts = MarkCounts::from([((0, 1, 0), a), ((0, 2, 0), b), ((1, 1, 0), c)]);
                let exact = factorial(a+b+c) / factorial(a) / factorial(b) / factorial(c);
                assert!((log_multinomial(&counts) - (exact as f64).ln()).abs() < 1e-14);
            }
        }
    }
    let mut counts = MarkCounts::from([((0, 1, 0), 1_000_000)]);
    assert_eq!(log_multinomial(&counts), 0.);
    counts.insert((0, 2, 0), 1);
    assert!((log_multinomial(&counts) - 1_000_001_f64.ln()).abs() < 1e-14);
}
