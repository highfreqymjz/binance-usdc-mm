//! Chronological fitting and holdout scoring for official-mark increments and
//! the public marked Hawkes law.
use super::{
    hawkes::{Channel, ContinuousHoldout, EventKind, ExactEvent, Mark, MarkBin, MarkLaw, Parameters},
    numeric::{Fit, FitOptions, minimize},
};
use crate::Result;
use serde::{Deserialize, Serialize};

pub const NO_DATA: &str = "no_data";
pub const FITTED: &str = "fitted";

// ---------------------------------------------------------------- diffusion

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffusionFit {
    pub status: String,
    /// Per second, in the feature's units.
    pub drift: f64,
    /// Per second, in squared feature units.
    pub variance: f64,
    pub train_increments: usize,
    pub holdout_increments: usize,
    pub train_log_likelihood: f64,
    pub holdout_log_likelihood: Option<f64>,
    /// Fraction of held-out standardized increments within 1 and 1.96
    /// standard deviations (0.683 and 0.950 under the fitted law).
    pub holdout_coverage_1sd: Option<f64>,
    pub holdout_coverage_2sd: Option<f64>,
    /// Fraction of held-out increments exactly zero: a large share means a
    /// discrete (tick) process a diffusion describes poorly.
    pub holdout_zero_share: Option<f64>,
}
fn gaussian_ll(dx: f64, dt: f64, drift: f64, variance: f64) -> f64 {
    let v = variance * dt;
    -0.5 * ((2.0 * std::f64::consts::PI * v).ln() + (dx - drift * dt).powi(2) / v)
}
/// Brownian increments dx ~ N(μ dt, σ² dt) between consecutive observations,
/// fitted by maximum likelihood on the increments before the time cutoff.
pub fn fit_diffusion(series: &[Vec<(f64, f64)>], split_time: f64) -> Result<DiffusionFit> {
    if !split_time.is_finite() {
        return Err("invalid diffusion calibration time cutoff".into());
    }
    let pairs = || series.iter().flat_map(|sequence| sequence.windows(2));
    let increments = || pairs().filter_map(|pair| {
        let ((t0, x0), (t1, x1)) = (pair[0], pair[1]);
        (t1 > t0).then(|| (t1, t1 - t0, x1 - x0))
    });
    let (mut train_increments, mut holdout_increments) = (0, 0);
    let (mut total_dt, mut total_dx) = (-0.0, -0.0);
    for pair in pairs() {
        let ((t0, x0), (t1, x1)) = (pair[0], pair[1]);
        if !(t0.is_finite() && t1.is_finite() && x0.is_finite() && x1.is_finite()) {
            return Err("nonfinite diffusion observation".into());
        }
        if t1 > t0 {
            if t1 <= split_time {
                train_increments += 1;
                total_dt += t1 - t0;
                total_dx += x1 - x0;
            } else {
                holdout_increments += 1;
            }
        }
    }
    let empty = DiffusionFit {
        status: NO_DATA.into(),
        drift: 0.0,
        variance: 0.0,
        train_increments: 0,
        holdout_increments: 0,
        train_log_likelihood: 0.0,
        holdout_log_likelihood: None,
        holdout_coverage_1sd: None,
        holdout_coverage_2sd: None,
        holdout_zero_share: None,
    };
    let training = || increments().filter(|&(end, _, _)| end <= split_time);
    let holdout = || increments().filter(|&(end, _, _)| end > split_time);
    if train_increments + holdout_increments < 3 {
        return Ok(empty);
    }
    if train_increments < 2 {
        return Ok(DiffusionFit { train_increments, ..empty });
    }
    let drift = total_dx / total_dt;
    let variance = training()
        .map(|(_, dt, dx)| (dx - drift * dt).powi(2) / dt)
        .sum::<f64>()
        / train_increments as f64;
    if variance <= 0.0 || !variance.is_finite() {
        return Ok(DiffusionFit { train_increments, ..empty });
    }
    let train_log_likelihood = training()
        .map(|(_, dt, dx)| gaussian_ll(dx, dt, drift, variance))
        .sum::<f64>();
    let (mut likelihood, mut within_one, mut within_two, mut zero) = (-0.0, 0, 0, 0);
    for (_, dt, dx) in holdout() {
        likelihood += gaussian_ll(dx, dt, drift, variance);
        let z = (dx - drift * dt).abs() / (variance * dt).sqrt();
        within_one += usize::from(z <= 1.0);
        within_two += usize::from(z <= 1.96);
        zero += usize::from(dx == 0.0);
    }
    let share = |count: usize| {
        (holdout_increments > 0).then(|| count as f64 / holdout_increments as f64)
    };
    Ok(DiffusionFit {
        status: FITTED.into(),
        drift,
        variance,
        train_increments,
        holdout_increments,
        train_log_likelihood,
        holdout_log_likelihood: (holdout_increments > 0).then_some(likelihood),
        holdout_coverage_1sd: share(within_one),
        holdout_coverage_2sd: share(within_two),
        holdout_zero_share: share(zero),
    })
}

// ------------------------------------------------------------------ Hawkes

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventWindow {
    pub start: f64,
    pub end: f64,
    /// (time, channel, marked quantity in lots), time-ordered.
    pub events: Vec<(f64, usize, i64)>,
    /// Recorded events of the same stream strictly before `start`, time
    /// ordered. They only set the memory h(start) (`hawkes::warmed_memory`)
    /// and never enter the likelihood; empty means the record starts from
    /// rest (h(start) = 0, which under-excites its first events by about
    /// n Lambda / beta).
    #[serde(default)]
    pub warmup: Vec<(f64, usize, i64)>,
    /// Baseline covariates of a queue-reactive fit (`HawkesRequest::
    /// covariates` values each): time-ordered (time, values), each holding
    /// until the next; the first at or before `start`. Empty without
    /// covariates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub covariates: Vec<(f64, Vec<f64>)>,
}
impl EventWindow {
    /// Baseline features at `t`: 1, then the covariates holding at `t`.
    fn features_at(&self, t: f64) -> Vec<f64> {
        let end = self.covariates.partition_point(|(at, _)| *at <= t);
        let values = self
            .covariates
            .get(end.saturating_sub(1))
            .or_else(|| self.covariates.first());
        Self::baseline(values.map_or(&[], |row| row.1.as_slice()))
    }
    fn baseline(values: &[f64]) -> Vec<f64> {
        let mut features = Vec::with_capacity(1 + values.len());
        features.push(1.0);
        features.extend_from_slice(values);
        features
    }
    /// Covariate changes in (from, to], as baseline feature vectors.
    fn changes(&self, from: f64, to: f64) -> Vec<(f64, Vec<f64>)> {
        let first = self.covariates.partition_point(|(at, _)| *at <= from);
        let rows = &self.covariates[first..];
        let end = rows.partition_point(|(at, _)| *at <= to);
        rows[..end]
            .chunk_by(|a, b| a.0 == b.0)
            .map(|group| {
                // All updates at this timestamp share their left limit.
                let (at, values) = &group[group.len() - 1];
                (*at, Self::baseline(values))
            })
            .collect()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HawkesRequest {
    pub kinds: Vec<EventKind>,
    pub windows: Vec<EventWindow>,
    /// Ascending mark-quantity bin edges (lots) of the empirical mark law;
    /// quantities from the last edge on form its geometric tail.
    pub mark_edges: Vec<i64>,
    /// Baseline cap as a multiple of the highest empirical channel rate.
    pub cap_multiple: f64,
    pub options: FitOptions,
    /// Shared calibration cutoff. Events at the cutoff warm the holdout.
    pub split_time: f64,
    /// Recording time resolution delta in seconds (timestamp granularity).
    pub time_resolution: f64,
    /// Number of baseline covariates (queue-reactive baseline
    /// cap·sigmoid(w₀ + Σ w_k x_k), x from `EventWindow::covariates`); 0 is
    /// a constant baseline.
    #[serde(default)]
    pub covariates: usize,
    /// Execution latency in seconds. The decay is constrained to
    /// beta <= 1 / max(time_resolution, execution_latency): a kernel faster
    /// than the record granularity is not identified, and one faster than
    /// the latency cannot be acted on.
    pub execution_latency: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HawkesFit {
    pub status: String,
    pub parameters: Option<Parameters>,
    pub fit: Option<Fit>,
    pub train_events: usize,
    pub holdout_events: usize,
    pub holdout_log_likelihood: Option<f64>,
    /// Same held-out data under a Poisson law at the training rates.
    pub holdout_poisson_log_likelihood: Option<f64>,
    /// Time-rescaling of the held-out superposed process: compensator
    /// increments between events are Exp(1) under the fitted law.
    pub holdout_calibration: Option<super::statistics::Calibration>,
    /// Predictable count and empty-batch diagnostics on held-out covered intervals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_batch_calibration: Option<super::hawkes::batch::CountCalibration>,
    pub note: String,
}
fn logit(p: f64) -> f64 {
    (p / (1.0 - p)).ln()
}
fn mark_law(quantities: &[i64], edges: &[i64]) -> Result<MarkLaw> {
    if edges.is_empty() || edges[0] < 2 || edges.windows(2).any(|w| w[0] >= w[1]) {
        return Err("mark edges must be ascending and start at 2 or more".into());
    }
    // Jeffreys (add one half) smoothing: a bin unseen in training keeps a
    // finite likelihood on held-out data.
    let mut counts = vec![0.5; edges.len() + 1];
    let mut tail_excess = 0.0;
    let mut tail_n = 0.0;
    let tail_start = *edges.last().ok_or("no mark edges")?;
    for q in quantities {
        let i = edges.iter().take_while(|e| **e <= *q).count();
        counts[i] += 1.0;
        if *q >= tail_start {
            tail_excess += (q - tail_start) as f64;
            tail_n += 1.0;
        }
    }
    let total: f64 = counts.iter().sum();
    let mut bins = Vec::new();
    let mut lower = 1;
    for (i, e) in edges.iter().enumerate() {
        bins.push(MarkBin {
            lower,
            upper: e - 1,
            offset: 0,
            probability: counts[i] / total,
        });
        lower = *e;
    }
    // Geometric tail on q - tail_start: success = 1 / (1 + mean excess),
    // with the same half-count smoothing.
    let success = ((tail_n + 0.5) / (tail_n + 0.5 + tail_excess)).clamp(1e-6, 1.0 - 1e-9);
    let law = MarkLaw {
        bins,
        tail_start,
        tail_probability: counts[edges.len()] / total,
        tail_success: success,
        tail_offset: 0,
    };
    law.validate()?;
    Ok(law)
}
fn exact_events(events: &[(f64, usize, i64)]) -> Vec<ExactEvent> {
    events
        .iter()
        .map(|(t, c, q)| ExactEvent {
            time: *t,
            channel: *c,
            mark: Mark {
                quantity: *q,
                offset: 0,
            },
        })
        .collect()
}
/// Exponential Hawkes with one decay rate shared by all channels, a
/// constant baseline per channel (`cap · sigmoid(w)`, feature vector `[1]`),
/// nonnegative excitation and a fitted mark scale per channel. Marks are
/// the actual event quantities.
///
/// * Decay: beta <= 1 / max(time_resolution, execution_latency); faster
///   candidates are rejected.
/// * Ties in the scored interval require a batch observation likelihood.
///   Tied observations used solely to seed memory are allowed.
/// * Memory: every window starts from the memory warmed by its `warmup`
///   records, in training and held out;
///   a window without warm-up starts from rest.
/// * Held out: a window that continues a recorded window after the cutoff
///   conditions its initial memory on the observed prefix, including events
///   exactly at the cutoff.
///
/// Chain rule: ln L(split, end | F_split) = ln L(start, end) - ln L(start, split).
pub fn fit_hawkes(request: &HawkesRequest) -> Result<HawkesFit> {
    fit_hawkes_observations(request, None)
}

/// Fit on explicitly covered intervals. Endpoints are parallel to windows
/// and include every covered empty interval. The training cut, observations
/// and covariate changes inside a covered window must lie on batch endpoints.
pub fn fit_hawkes_batches(
    request: &HawkesRequest,
    endpoints: &[Vec<f64>],
) -> Result<HawkesFit> {
    if endpoints.len() != request.windows.len() {
        return Err("batch endpoints do not match observation windows".into());
    }
    for (window, ends) in request.windows.iter().zip(endpoints) {
        let split = request.split_time.max(window.start).min(window.end);
        if ends.first().is_none_or(|end| *end <= window.start)
            || ends.last().copied() != Some(window.end)
            || ends.iter().any(|end| !end.is_finite())
            || ends.windows(2).any(|pair| pair[0] >= pair[1])
            || split > window.start && !ends.contains(&split)
            || window.events.iter().any(|event| {
                event.0 != window.start && ends.binary_search_by(|end| end.total_cmp(&event.0)).is_err()
            })
            || window.covariates.iter().any(|(time, _)| {
                *time > window.start && *time <= window.end
                    && ends.binary_search_by(|end| end.total_cmp(time)).is_err()
            })
        {
            return Err("invalid covered batch endpoints, fit cutoff or covariate boundary".into());
        }
    }
    fit_hawkes_observations(request, Some(endpoints))
}

fn fit_hawkes_observations(
    request: &HawkesRequest,
    batch_endpoints: Option<&[Vec<f64>]>,
) -> Result<HawkesFit> {
    if !request.split_time.is_finite() {
        return Err("invalid Hawkes calibration time cutoff".into());
    }
    let n = request.kinds.len();
    if n == 0 || request.cap_multiple.is_nan() || request.cap_multiple <= 1.0 {
        return Err("Hawkes fit needs channels and a cap multiple above 1".into());
    }
    let (resolution, latency) = (request.time_resolution, request.execution_latency);
    if !(resolution.is_finite() && resolution > 0.0 && latency.is_finite() && latency >= 0.0) {
        return Err("Hawkes fit needs a positive time resolution and a latency".into());
    }
    let decay_cap = 1.0 / resolution.max(latency);
    let m = request.covariates;
    // Weights per channel: the constant, then one per covariate.
    let k = 1 + m;
    let mut event_count = 0usize;
    for w in &request.windows {
        if (m == 0) != w.covariates.is_empty()
            || w.covariates.windows(2).any(|c| c[1].0 < c[0].0)
            || w.covariates
                .iter()
                .any(|(t, v)| !t.is_finite() || v.len() != m || v.iter().any(|x| !x.is_finite()))
            || w.covariates.first().is_some_and(|(t, _)| *t > w.start)
        {
            return Err("invalid Hawkes covariate path".into());
        }
        if !w.end.is_finite()
            || !w.start.is_finite()
            || w.end <= w.start
            || w.events
                .windows(2)
                .any(|e| e[1].0 < e[0].0 || e[0].1 >= n || e[0].2 <= 0)
            || w.events
                .iter()
                .any(|e| !e.0.is_finite() || e.0 < w.start || e.0 > w.end || e.1 >= n || e.2 <= 0)
            || w.warmup.windows(2).any(|e| e[1].0 < e[0].0)
            || w.warmup
                .iter()
                .any(|e| !e.0.is_finite() || e.0 >= w.start || e.1 >= n || e.2 <= 0)
        {
            return Err("invalid Hawkes event window".into());
        }
        event_count += w.events.iter().filter(|event| event.0 > w.start).count();
    }
    let empty = |note: &str| HawkesFit {
        status: NO_DATA.into(),
        parameters: None,
        fit: None,
        train_events: 0,
        holdout_events: 0,
        holdout_log_likelihood: None,
        holdout_poisson_log_likelihood: None,
        holdout_calibration: None,
        holdout_batch_calibration: None,
        note: note.into(),
    };
    if batch_endpoints.is_none() && request.windows.iter().any(|window| {
        window.events.windows(2).any(|events| {
            events[0].0 > window.start && events[0].0 == events[1].0
        })
    }) {
        return Ok(empty("same-time observations require a batch likelihood"));
    }
    if event_count < 4 * n {
        return Ok(empty("fewer than four events per channel"));
    }
    struct Part<'a> {
        window: &'a EventWindow,
        split: f64,
        warmup: Vec<ExactEvent>,
        events: Vec<ExactEvent>,
        training_end: usize,
        initial_features: Vec<f64>,
        training_changes: Vec<(f64, Vec<f64>)>,
        batches: Option<Vec<super::hawkes::batch::PreparedBatch>>,
        origin_event_count: usize,
        training_batch_count: usize,
    }
    let parts: Vec<_> = request.windows.iter().enumerate().map(|(index, window)| {
        let split = request.split_time.clamp(window.start, window.end);
        let training_end = window.events.partition_point(|event| event.0 <= split);
        let events = exact_events(&window.events);
        let batches = batch_endpoints.map(|rows| {
            super::hawkes::batch::prepare(
                window.start,
                &events,
                &rows[index],
                window.changes(window.start, window.end),
            )
        }).transpose()?;
        let training_batch_count = batches.as_ref().map_or(0, |batches| {
            batches.partition_point(|batch| batch.end <= split)
        });
        let origin_event_count = events.partition_point(|event| event.time == window.start);
        Ok(Part {
            window,
            split,
            warmup: exact_events(&window.warmup),
            events,
            training_end,
            initial_features: window.features_at(window.start),
            training_changes: if batches.is_none() {
                window.changes(window.start, split)
            } else {
                Vec::new()
            },
            batches,
            origin_event_count,
            training_batch_count,
        })
    }).collect::<Result<_>>()?;
    let train = || parts.iter().filter(|part| part.split > part.window.start);
    let holdout = || parts.iter().filter(|part| part.window.end > part.split);
    let exposure: f64 = train().map(|part| part.split - part.window.start).sum();
    let mut counts = vec![0usize; n];
    let mut quantities = vec![Vec::new(); n];
    for part in train() {
        for event in &part.events[..part.training_end] {
            if event.time > part.window.start {
                counts[event.channel] += 1;
                quantities[event.channel].push(event.mark.quantity);
            }
        }
    }
    if counts.iter().any(|c| *c < 2) || exposure <= 0.0 {
        return Ok(empty("a channel has fewer than two training events"));
    }
    let rates: Vec<f64> = counts.iter().map(|c| *c as f64 / exposure).collect();
    let cap = rates.iter().cloned().fold(0.0, f64::max) * request.cap_multiple;
    let laws = quantities
        .iter()
        .map(|q| mark_law(q, &request.mark_edges))
        .collect::<Result<Vec<_>>>()?;
    let median = |quantities: &mut Vec<i64>| {
        let middle = quantities.len() / 2;
        let (_, median, _) = quantities.select_nth_unstable(middle);
        (*median).max(1) as f64
    };
    // x = [w_ck (n·k), ln β, sqrt a_ej (n²), ln scale_c (n)]
    let wn = n * k;
    let decode = |x: &[f64]| -> Result<Parameters> {
        let beta = x[wn].exp();
        if beta > decay_cap {
            return Err("decay faster than the time resolution or the latency".into());
        }
        let p = Parameters {
            beta: vec![beta],
            excitation: (0..n)
                .map(|e| {
                    (0..n)
                        .map(|j| vec![x[wn + 1 + e * n + j].powi(2)])
                        .collect()
                })
                .collect(),
            channels: (0..n)
                .map(|c| Channel {
                    kind: request.kinds[c],
                    cap,
                    weights: x[c * k..(c + 1) * k].to_vec(),
                    mark_scale: x[wn + 1 + n * n + c].exp(),
                    marks: laws[c].clone(),
                })
                .collect(),
        };
        p.validate(0.0, 10000)?;
        // The likelihood is maximized over the stable laws only: a candidate
        // whose integrated kernel has no Collatz–Wielandt certificate of
        // spectral radius < 1 - 1e-6 is infeasible (`minimize` rejects it).
        // This is the certificate the release requires of the fit; without
        // it an unconstrained optimum could leave the stable region and the
        // whole build was refused ('kernel stability not certified').
        super::numeric::stability_certificate(&p.integrated()?, 1e-6, 10_000)?;
        Ok(p)
    };
    let train_nll = |p: &Parameters| -> Result<f64> {
        train().try_fold(0.0, |acc, part| {
            let training_events = &part.events[..part.training_end];
            let nll = if let Some(batches) = &part.batches {
                super::hawkes::batch::nll(
                    [p], part.window.start, part.window.start, &part.initial_features,
                    &part.warmup, &part.events[..part.origin_event_count],
                    &batches[..part.training_batch_count],
                    None,
                )?[0]
            } else {
                super::hawkes::exact_nll_covariates(
                    p, &part.initial_features, part.window.start, part.split,
                    &part.warmup, training_events, &part.training_changes, None,
                )?
            };
            Ok(acc + nll)
        })
    };
    let mut start: Vec<f64> = rates
        .iter()
        .flat_map(|r| std::iter::once(logit(r / cap)).chain(std::iter::repeat_n(0.0, m)))
        .collect();
    // Start at beta = 1 or half the cap, whichever is smaller.
    start.push((0.5 * decay_cap).ln().min(0.0));
    start.extend(std::iter::repeat_n((0.1 / n as f64).sqrt(), n * n));
    start.extend(quantities.iter_mut().map(|q| median(q).ln()));
    let fit = minimize(&start, &request.options, |x| train_nll(&decode(x)?))?;
    let parameters = decode(&fit.parameters)?;
    let holdout_events: usize = holdout().map(|part| part.events.len() - part.training_end).sum();
    let mut batch_calibration = super::hawkes::batch::CountCalibration::default();
    let (holdout_ll, poisson_ll, calibration) = if holdout_events == 0
        && (batch_endpoints.is_none() || holdout().next().is_none())
    {
        (None, None, None)
    } else {
        let mut poisson = parameters.clone();
        for row in &mut poisson.excitation {
            for a in row {
                a[0] = 0.0;
            }
        }
        for (c, r) in poisson.channels.iter_mut().zip(&rates) {
            c.weights[0] = logit(r / cap);
            c.weights[1..].iter_mut().for_each(|w| *w = 0.0);
        }
        let poisson_rates = poisson.baseline(&vec![1.0; k])?;
        let mut residuals = Vec::new();
        let mut fitted_ll = 0.0;
        let mut reference_ll = 0.0;
        for h in holdout() {
            if let Some(batches) = &h.batches {
                let [fitted_nll, reference_nll] = super::hawkes::batch::nll(
                    [&parameters, &poisson], h.window.start, h.split, &h.initial_features,
                    &h.warmup, &h.events[..h.origin_event_count], batches,
                    Some(&mut batch_calibration),
                )?;
                fitted_ll -= fitted_nll;
                reference_ll -= reference_nll;
                continue;
            }
            // Events exactly at the cutoff update memory as unscored origin events.
            let at_cut = h.events[..h.training_end].partition_point(|event| event.time < h.split);
            let (before_cut, events) = h.events.split_at(at_cut);
            let features = h.window.features_at(h.split);
            let changes = h.window.changes(h.split, h.window.end);
            let mut comparison = ContinuousHoldout {
                poisson_rates: &poisson_rates,
                poisson_nll: 0.0,
                residuals: &mut residuals,
                // Only a scored event at the training cutoff is a complete left endpoint.
                has_left_event: h.split > h.window.start && at_cut < h.training_end,
            };
            fitted_ll -= super::hawkes::exact_nll_covariates(
                &parameters, &features, h.split, h.window.end,
                h.warmup.iter().chain(before_cut), events, &changes, Some(&mut comparison),
            )?;
            reference_ll -= comparison.poisson_nll;
        }
        (
            Some(fitted_ll),
            Some(reference_ll),
            if batch_endpoints.is_some() {
                None
            } else {
                super::statistics::time_rescaling(&residuals).ok()
            },
        )
    };
    Ok(HawkesFit {
        status: FITTED.into(),
        fit: Some(fit),
        train_events: counts.iter().sum(),
        holdout_events,
        holdout_log_likelihood: holdout_ll,
        holdout_poisson_log_likelihood: poisson_ll,
        holdout_calibration: calibration,
        holdout_batch_calibration: (batch_calibration.batches > 0).then_some(batch_calibration),
        note: if batch_endpoints.is_some() {
            "common-left marked Poisson batch likelihood on explicit covered boundaries"
        } else {
            "one shared decay capped by observation resolution and execution latency; held-out windows condition on their observed prefix"
        }.into(),
        parameters: Some(parameters),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_trades_do_not_qualify_for_continuous_time_fit() {
        let request = HawkesRequest {
            kinds: vec![EventKind::ConsumeAsk],
            windows: vec![EventWindow {
                start: 0.0,
                end: 4.0,
                events: vec![(1.0, 0, 1), (1.0, 0, 2), (2.0, 0, 1), (3.0, 0, 2)],
                warmup: vec![],
                covariates: vec![],
            }],
            mark_edges: vec![2],
            cap_multiple: 2.0,
            options: FitOptions {
                iterations: 10,
                initial_step: 0.25,
                parameter_tolerance: 1e-6,
                objective_tolerance: 1e-6,
            },
            split_time: 2.0,
            time_resolution: 0.001,
            covariates: 0,
            execution_latency: 0.01,
        };
        let fit = fit_hawkes(&request).unwrap();
        assert_eq!(fit.status, NO_DATA);
        assert!(fit.parameters.is_none());
        assert!(fit.note.contains("batch likelihood"));
    }
}
