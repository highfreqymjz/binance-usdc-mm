//! Fitting entries beyond the observed rate fields (audit A3): drift and
//! variance of a feature, exponential Hawkes parameters of marked event
//! channels, delay hazards, and the observed model fitted at the level of
//! its compiler program. Every entry splits its data by time, fits on the
//! earlier part only and reports the held-out (out-of-sample) log-likelihood
//! and a calibration statistic on the later part. With no data an entry
//! says so (`status = "no_data"`) and returns the prior it was given,
//! unchanged: nothing is filled in.
//!
//! These are statistical fits of recorded data, not evidence of profit.
use super::{
    compile::Program,
    hawkes::{Channel, EventKind, ExactEvent, Mark, MarkBin, MarkLaw, Memory, Parameters},
    latency::{Hazard, Sample},
    numeric::{Fit, FitOptions, minimize},
    observed_training::{RateField, Sequence, score},
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const NO_DATA: &str = "no_data";
pub const FITTED: &str = "fitted";

fn check_fraction(f: f64) -> Result<()> {
    if !(f > 0.0 && f < 1.0) {
        return Err("holdout fraction must be in (0, 1)".into());
    }
    Ok(())
}

// ---------------------------------------------------------------- diffusion

/// Observed values of one feature over time, one series per sequence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffusionRequest {
    pub series: Vec<Vec<(f64, f64)>>,
    pub holdout_fraction: f64,
}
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
pub fn fit_diffusion(request: &DiffusionRequest) -> Result<DiffusionFit> {
    check_fraction(request.holdout_fraction)?;
    let mut increments = Vec::new();
    for series in &request.series {
        for w in series.windows(2) {
            let ((t0, x0), (t1, x1)) = (w[0], w[1]);
            if !(t0.is_finite() && t1.is_finite() && x0.is_finite() && x1.is_finite()) {
                return Err("nonfinite diffusion observation".into());
            }
            if t1 > t0 {
                increments.push((t1, t1 - t0, x1 - x0));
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
    if increments.len() < 3 {
        return Ok(empty);
    }
    let mut times: Vec<f64> = increments.iter().map(|i| i.0).collect();
    times.sort_by(f64::total_cmp);
    let cutoff = times[((times.len() as f64) * (1.0 - request.holdout_fraction)) as usize - 1];
    let (train, holdout): (Vec<&(f64, f64, f64)>, Vec<_>) =
        increments.iter().partition(|i| i.0 <= cutoff);
    let total_dt: f64 = train.iter().map(|i| i.1).sum();
    let drift = train.iter().map(|i| i.2).sum::<f64>() / total_dt;
    let variance = train
        .iter()
        .map(|(_, dt, dx)| (dx - drift * dt).powi(2) / dt)
        .sum::<f64>()
        / train.len() as f64;
    if train.len() < 2 || variance <= 0.0 || !variance.is_finite() {
        return Ok(DiffusionFit {
            train_increments: train.len(),
            ..empty
        });
    }
    let ll = |set: &[&(f64, f64, f64)]| {
        set.iter()
            .map(|(_, dt, dx)| gaussian_ll(*dx, *dt, drift, variance))
            .sum::<f64>()
    };
    let z: Vec<f64> = holdout
        .iter()
        .map(|(_, dt, dx)| (dx - drift * dt) / (variance * dt).sqrt())
        .collect();
    let share = |f: &dyn Fn(f64) -> bool| {
        (!z.is_empty()).then(|| z.iter().filter(|x| f(**x)).count() as f64 / z.len() as f64)
    };
    Ok(DiffusionFit {
        status: FITTED.into(),
        drift,
        variance,
        train_increments: train.len(),
        holdout_increments: holdout.len(),
        train_log_likelihood: ll(&train),
        holdout_log_likelihood: (!holdout.is_empty()).then(|| ll(&holdout)),
        holdout_coverage_1sd: share(&|x| x.abs() <= 1.0),
        holdout_coverage_2sd: share(&|x| x.abs() <= 1.96),
        holdout_zero_share: (!holdout.is_empty())
            .then(|| holdout.iter().filter(|i| i.2 == 0.0).count() as f64 / holdout.len() as f64),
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
    pub holdout_fraction: f64,
    pub options: FitOptions,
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
    pub holdout_calibration: Option<super::training::Calibration>,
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
            features_after: vec![1.0],
            mark_context_after: None,
        })
        .collect()
}
/// Time-rescaling residuals of `window`, with the memory at `window.start`
/// conditioned on `prior`: the recorded events of the same stream from
/// `prior_start` up to `window.start` (empty for a window that starts the
/// record).
fn superposed_residuals(
    p: &Parameters,
    window: &EventWindow,
    prior_start: f64,
    prior: &[(f64, usize, i64)],
) -> Result<Vec<f64>> {
    let mut memory = Memory::empty(p, prior_start)?;
    for (t, c, q) in prior {
        memory.advance(p, *t)?;
        memory.excite(
            p,
            *c,
            &Mark {
                quantity: *q,
                offset: 0,
            },
        )?;
    }
    memory.advance(p, window.start)?;
    let mut residuals = Vec::new();
    for (t, c, q) in &window.events {
        residuals.push(memory.integrated_rate(p, &[1.0], *t)?);
        memory.advance(p, *t)?;
        memory.excite(
            p,
            *c,
            &Mark {
                quantity: *q,
                offset: 0,
            },
        )?;
    }
    Ok(residuals)
}
/// Exponential Hawkes with one decay rate shared by all channels, a
/// constant baseline per channel (`cap · sigmoid(w)`, feature vector `[1]`),
/// nonnegative excitation and a fitted mark scale per channel. Marks are
/// the actual event quantities. A held-out window that continues a recorded
/// window after the cutoff is conditioned on that window's events before
/// the cutoff: by the chain rule of the point-process likelihood,
///   ln L(split, end | F_split) = ln L(start, end) - ln L(start, split),
/// instead of restarting from rest at the cutoff (h(split) = 0, which
/// under-excites its first events by about n Lambda / beta). Windows that
/// start the record are still scored from rest at their start.
pub fn fit_hawkes(request: &HawkesRequest) -> Result<HawkesFit> {
    check_fraction(request.holdout_fraction)?;
    let n = request.kinds.len();
    if n == 0 || request.cap_multiple.is_nan() || request.cap_multiple <= 1.0 {
        return Err("Hawkes fit needs channels and a cap multiple above 1".into());
    }
    let mut all: Vec<f64> = Vec::new();
    for w in &request.windows {
        if w.end.is_nan()
            || w.start.is_nan()
            || w.end <= w.start
            || w.events
                .windows(2)
                .any(|e| e[1].0 < e[0].0 || e[0].1 >= n || e[0].2 <= 0)
            || w.events
                .iter()
                .any(|e| e.0 < w.start || e.0 > w.end || e.1 >= n || e.2 <= 0)
        {
            return Err("invalid Hawkes event window".into());
        }
        all.extend(w.events.iter().map(|e| e.0));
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
        note: note.into(),
    };
    if all.len() < 4 * n {
        return Ok(empty("fewer than four events per channel"));
    }
    all.sort_by(f64::total_cmp);
    let cutoff = all[((all.len() as f64) * (1.0 - request.holdout_fraction)) as usize - 1];
    let (mut train, mut holdout) = (Vec::new(), Vec::new());
    for w in &request.windows {
        let split = cutoff.clamp(w.start, w.end);
        let (a, b): (Vec<_>, Vec<_>) = w.events.iter().partition(|e| e.0 <= split);
        if split > w.start {
            train.push(EventWindow {
                start: w.start,
                end: split,
                events: a.clone(),
            });
        }
        if w.end > split {
            // (held-out part, start of the record, its events before split)
            holdout.push((
                EventWindow {
                    start: split,
                    end: w.end,
                    events: b,
                },
                w.start,
                a,
            ));
        }
    }
    let exposure: f64 = train.iter().map(|w| w.end - w.start).sum();
    let mut counts = vec![0usize; n];
    let mut quantities = vec![Vec::new(); n];
    for w in &train {
        for (_, c, q) in &w.events {
            counts[*c] += 1;
            quantities[*c].push(*q);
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
    let median = |q: &[i64]| {
        let mut v = q.to_vec();
        v.sort_unstable();
        v[v.len() / 2].max(1) as f64
    };
    // x = [w_c (n), ln β, sqrt a_ej (n²), ln scale_c (n)]
    let decode = |x: &[f64]| -> Result<Parameters> {
        let beta = x[n].exp();
        let p = Parameters {
            beta: vec![beta],
            excitation: (0..n)
                .map(|e| (0..n).map(|j| vec![x[n + 1 + e * n + j].powi(2)]).collect())
                .collect(),
            channels: (0..n)
                .map(|c| Channel {
                    kind: request.kinds[c],
                    cap,
                    weights: vec![x[c]],
                    mark_scale: x[n + 1 + n * n + c].exp(),
                    marks: laws[c].clone(),
                })
                .collect(),
        };
        p.validate(0.0, 10000)?;
        Ok(p)
    };
    let nll = |p: &Parameters, windows: &[EventWindow]| -> Result<f64> {
        windows.iter().try_fold(0.0, |acc, w| {
            Ok(
                acc + super::hawkes::exact_nll(
                    p,
                    &[1.0],
                    w.start,
                    w.end,
                    &exact_events(&w.events),
                )?,
            )
        })
    };
    let mut start: Vec<f64> = rates.iter().map(|r| logit(r / cap)).collect();
    start.push(0.0);
    start.extend(std::iter::repeat_n((0.1 / n as f64).sqrt(), n * n));
    start.extend(quantities.iter().map(|q| median(q).ln()));
    let fit = minimize(&start, &request.options, |x| nll(&decode(x)?, &train))?;
    let parameters = decode(&fit.parameters)?;
    let holdout_events: usize = holdout.iter().map(|(w, _, _)| w.events.len()).sum();
    // Conditional held-out log-likelihood: full record minus its training part.
    let conditional_ll = |p: &Parameters| -> Result<f64> {
        let mut ll = 0.0;
        for (w, start, before) in &holdout {
            let full = EventWindow {
                start: *start,
                end: w.end,
                events: before.iter().chain(&w.events).copied().collect(),
            };
            ll -= nll(p, std::slice::from_ref(&full))?;
            if w.start > *start {
                let prefix = EventWindow {
                    start: *start,
                    end: w.start,
                    events: before.clone(),
                };
                ll += nll(p, std::slice::from_ref(&prefix))?;
            }
        }
        Ok(ll)
    };
    let (holdout_ll, poisson_ll, calibration) = if holdout_events == 0 {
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
        }
        let mut residuals = Vec::new();
        for (w, start, before) in &holdout {
            residuals.extend(superposed_residuals(&parameters, w, *start, before)?);
        }
        (
            Some(conditional_ll(&parameters)?),
            Some(conditional_ll(&poisson)?),
            super::training::time_rescaling(&residuals).ok(),
        )
    };
    Ok(HawkesFit {
        status: FITTED.into(),
        parameters: Some(parameters),
        fit: Some(fit),
        train_events: counts.iter().sum(),
        holdout_events,
        holdout_log_likelihood: holdout_ll,
        holdout_poisson_log_likelihood: poisson_ll,
        holdout_calibration: calibration,
        note: "one shared decay; constant baselines; held-out windows conditioned on their record before the cutoff; records start from rest"
            .into(),
    })
}

// ----------------------------------------------------------------- latency

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyRequest {
    /// Conservative prior, returned unchanged without samples.
    pub prior: Hazard,
    /// In time order; the last `holdout_fraction` are held out.
    pub samples: Vec<Sample>,
    pub ridge: f64,
    pub holdout_fraction: f64,
    pub options: FitOptions,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyFit {
    pub status: String,
    pub hazard: Hazard,
    pub fit: Option<Fit>,
    pub train_samples: usize,
    pub holdout_samples: usize,
    pub holdout_log_likelihood: Option<f64>,
    pub holdout_prior_log_likelihood: Option<f64>,
    pub note: String,
}
/// Piecewise hazard of a delay (send→ack, match→private report, ...).
/// Public market data holds no own-order delay: without samples the prior
/// is returned with `status = "no_data"`, explicitly not an estimate.
pub fn fit_latency(request: &LatencyRequest) -> Result<LatencyFit> {
    check_fraction(request.holdout_fraction)?;
    request.prior.validate()?;
    let k = ((request.samples.len() as f64) * (1.0 - request.holdout_fraction)) as usize;
    if k < 2 {
        return Ok(LatencyFit {
            status: NO_DATA.into(),
            hazard: request.prior.clone(),
            fit: None,
            train_samples: k,
            holdout_samples: request.samples.len() - k,
            holdout_log_likelihood: None,
            holdout_prior_log_likelihood: None,
            note: "no own-order delay samples: conservative prior kept, not estimated".into(),
        });
    }
    let (train, holdout) = request.samples.split_at(k);
    let (hazard, fit) = request.prior.fit(train, request.ridge, &request.options)?;
    let ll = |h: &Hazard| -> Result<Option<f64>> {
        if holdout.is_empty() {
            return Ok(None);
        }
        holdout
            .iter()
            .try_fold(0.0, |a, s| Ok(a + s.weight * h.log_likelihood(s)?))
            .map(Some)
    };
    Ok(LatencyFit {
        status: FITTED.into(),
        holdout_log_likelihood: ll(&hazard)?,
        holdout_prior_log_likelihood: ll(&request.prior)?,
        hazard,
        fit: Some(fit),
        train_samples: train.len(),
        holdout_samples: holdout.len(),
        note: String::new(),
    })
}

// ----------------------------------------------------------- observed model

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramFitRequest {
    pub program: Program,
    pub data: Vec<Sequence>,
    /// Addressed in the program's flows, before its compiler attachments
    /// (memory, joint wealth), which are re-applied for every candidate.
    pub parameters: Vec<RateField>,
    pub propagation: super::belief_qvi::Propagation,
    pub maximum_intervals: usize,
    pub options: FitOptions,
    pub ridge: f64,
    /// The last fraction of every sequence's records is held out.
    pub holdout_fraction: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LabelCount {
    pub observed: u64,
    /// Sum over held-out event records of the model's probability that the
    /// event carries this label.
    pub expected: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgramFit {
    pub status: String,
    pub program: Program,
    pub fit: Option<Fit>,
    pub train_records: usize,
    pub holdout_records: usize,
    pub train_log_likelihood: f64,
    /// Prequential: the posterior runs through all earlier records, the
    /// parameters saw only the training part.
    pub holdout_log_likelihood: Option<f64>,
    pub holdout_template_log_likelihood: Option<f64>,
    pub holdout_labels: BTreeMap<String, LabelCount>,
    pub note: String,
}
fn set_parameters(program: &mut Program, fields: &[RateField], values: &[f64]) -> Result<()> {
    for (p, v) in fields.iter().zip(values) {
        let flows = &mut program
            .modes
            .get_mut(p.mode)
            .ok_or("unknown fitted mode")?
            .flows;
        *p.field_in(flows)? = *v;
    }
    Ok(())
}
fn holdout_ll(scored: &[f64], data: &[Sequence], cut: &[usize]) -> f64 {
    let mut i = 0;
    let mut total = 0.0;
    for (s, k) in data.iter().zip(cut) {
        total += scored[i + k..i + s.received.len()].iter().sum::<f64>();
        i += s.received.len();
    }
    total
}
/// Label calibration of held-out event records on event-driven flows: the
/// model's categorical probability of each label given that an event
/// arrived, summed, against the observed count.
fn label_calibration(
    model: &super::belief_qvi::Model,
    data: &[Sequence],
    cut: &[usize],
    propagation: &super::belief_qvi::Propagation,
) -> Result<BTreeMap<String, LabelCount>> {
    let mut out: BTreeMap<String, LabelCount> = BTreeMap::new();
    for (sequence, k) in data.iter().zip(cut) {
        let condition = |state: &super::qvi::State, f: &[Option<f64>]| {
            if f.is_empty() {
                Ok(state.clone())
            } else {
                super::qvi_runtime::condition_values(model, &sequence.observation, state, f)
            }
        };
        let mut state = condition(&sequence.initial, &sequence.initial_features)?;
        let mut time = sequence.start;
        for (i, r) in sequence.received.iter().enumerate() {
            let flow = model
                .modes
                .get(state.mode)
                .and_then(|m| m.flows.iter().find(|f| f.id == r.flow))
                .ok_or("unknown flow in calibration")?;
            if flow.scheduled.is_some() {
                // Not computed for batch laws; their state follows `score`.
                let (next, _) = if r.label.is_some() {
                    model.receive(
                        &state,
                        &r.flow,
                        time,
                        r.end,
                        r.label.as_deref(),
                        propagation,
                    )?
                } else {
                    (state.clone(), 0.0)
                };
                state = condition(&next, &r.features)?;
                time = r.end;
                continue;
            }
            let (survived, _) =
                model.survive_with_log_likelihood(&state, &r.flow, time, r.end, propagation)?;
            let mut next = survived.clone();
            if let Some(label) = &r.label {
                if i >= *k {
                    let densities: Vec<(String, f64)> = flow
                        .observations
                        .iter()
                        .map(|m| {
                            let d = model
                                .observe_with_log_likelihood(&survived, &r.flow, &m.label)
                                .map_or(0.0, |(_, l)| l.exp());
                            (m.label.clone(), d)
                        })
                        .collect();
                    let total: f64 = densities.iter().map(|d| d.1).sum();
                    if total > 0.0 {
                        for (l, d) in densities {
                            out.entry(l)
                                .or_insert(LabelCount {
                                    observed: 0,
                                    expected: 0.0,
                                })
                                .expected += d / total;
                        }
                    }
                    out.entry(label.clone())
                        .or_insert(LabelCount {
                            observed: 0,
                            expected: 0.0,
                        })
                        .observed += 1;
                }
                next = model.observe(&survived, &r.flow, label)?;
            }
            state = condition(&next, &r.features)?;
            time = r.end;
        }
    }
    Ok(out)
}
/// Fits rate fields of a compiler program on the training part of each
/// sequence, recompiling the model (with its memory and joint-wealth
/// attachments) for every candidate, then scores the held-out part.
pub fn fit_program(request: &ProgramFitRequest) -> Result<ProgramFit> {
    check_fraction(request.holdout_fraction)?;
    if request.parameters.is_empty() || !request.ridge.is_finite() || request.ridge < 0.0 {
        return Err("invalid program fitting parameters or regularizer".into());
    }
    let template = request.program.model()?;
    // Scheduled batch weights are identified only up to a row scale (see
    // `observed_training::scheduled_rows`): refuse an all-free row.
    super::observed_training::scheduled_rows(&template, &request.parameters)?;
    let cut: Vec<usize> = request
        .data
        .iter()
        .map(|s| ((s.received.len() as f64) * (1.0 - request.holdout_fraction)).floor() as usize)
        .collect();
    let train: Vec<Sequence> = request
        .data
        .iter()
        .zip(&cut)
        .filter(|(_, k)| **k > 0)
        .map(|(s, k)| Sequence {
            received: s.received[..*k].to_vec(),
            ..s.clone()
        })
        .collect();
    let train_records: usize = train.iter().map(|s| s.received.len()).sum();
    let holdout_records: usize =
        request.data.iter().map(|s| s.received.len()).sum::<usize>() - train_records;
    if train.is_empty() {
        return Ok(ProgramFit {
            status: NO_DATA.into(),
            program: request.program.clone(),
            fit: None,
            train_records,
            holdout_records,
            train_log_likelihood: 0.0,
            holdout_log_likelihood: None,
            holdout_template_log_likelihood: None,
            holdout_labels: BTreeMap::new(),
            note: "no training records: template parameters kept".into(),
        });
    }
    let mut probe = request.program.clone();
    let start = request
        .parameters
        .iter()
        .map(|p| {
            let flows = &mut probe
                .modes
                .get_mut(p.mode)
                .ok_or("unknown fitted mode")?
                .flows;
            let v = *p.field_in(flows)?;
            if !v.is_finite()
                || (p.constraint == super::observed_training::Constraint::Nonnegative && v < 0.0)
            {
                return Err("invalid initial program parameter".to_string());
            }
            Ok(
                if p.constraint == super::observed_training::Constraint::Nonnegative {
                    v.sqrt()
                } else {
                    v
                },
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let decode = |x: &[f64]| -> Result<(Program, super::belief_qvi::Model)> {
        let values: Vec<f64> = request
            .parameters
            .iter()
            .zip(x)
            .map(|(p, v)| {
                if p.constraint == super::observed_training::Constraint::Nonnegative {
                    v * v
                } else {
                    *v
                }
            })
            .collect();
        let mut program = request.program.clone();
        set_parameters(&mut program, &request.parameters, &values)?;
        let model = program.model()?;
        Ok((program, model))
    };
    let fit = minimize(&start, &request.options, |x| {
        let (_, model) = decode(x)?;
        let ll = score(
            &model,
            &train,
            &request.propagation,
            request.maximum_intervals,
        )?
        .log_likelihood;
        // Ridge on rate fields only: a scheduled weight changes the
        // likelihood only through P_e = W_e / sum W, so penalising it drives
        // the row scale (and with a fixed reference weight the fitted label
        // probabilities) toward zero instead of shrinking an identified rate.
        let shrink: f64 = request
            .parameters
            .iter()
            .zip(x)
            .filter(|(p, _)| {
                !matches!(
                    p.transition,
                    super::observed_training::Transition::Scheduled { .. }
                )
            })
            .map(|(_, v)| v * v)
            .sum();
        Ok(-ll + request.ridge * shrink)
    })?;
    let (program, model) = decode(&fit.parameters)?;
    let train_ll = score(
        &model,
        &train,
        &request.propagation,
        request.maximum_intervals,
    )?
    .log_likelihood;
    let (holdout, template_holdout, labels) = if holdout_records == 0 {
        (None, None, BTreeMap::new())
    } else {
        let full = score(
            &model,
            &request.data,
            &request.propagation,
            request.maximum_intervals,
        )?;
        let base = score(
            &template,
            &request.data,
            &request.propagation,
            request.maximum_intervals,
        )?;
        (
            Some(holdout_ll(&full.per_interval, &request.data, &cut)),
            Some(holdout_ll(&base.per_interval, &request.data, &cut)),
            label_calibration(&model, &request.data, &cut, &request.propagation)?,
        )
    };
    Ok(ProgramFit {
        status: FITTED.into(),
        program,
        fit: Some(fit),
        train_records,
        holdout_records,
        train_log_likelihood: train_ll,
        holdout_log_likelihood: holdout,
        holdout_template_log_likelihood: template_holdout,
        holdout_labels: labels,
        note: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> FitOptions {
        FitOptions {
            iterations: 400,
            initial_step: 0.5,
            parameter_tolerance: 1e-4,
            objective_tolerance: 0.0,
        }
    }

    #[test]
    fn diffusion_recovers_drift_and_variance_and_reports_no_data() {
        // Deterministic pseudo-normal increments: drift 0.5/s, variance 4/s.
        let mut rng = super::super::numeric::Random::new(7);
        let mut x = 0.0;
        let mut series = vec![(0.0, 0.0)];
        for i in 1..=4000 {
            let u: f64 = (0..12).map(|_| rng.uniform()).sum::<f64>() - 6.0;
            x += 0.5 * 0.1 + 2.0 * 0.1_f64.sqrt() * u;
            series.push((i as f64 * 0.1, x));
        }
        let fit = fit_diffusion(&DiffusionRequest {
            series: vec![series],
            holdout_fraction: 0.3,
        })
        .unwrap();
        assert_eq!(fit.status, FITTED);
        assert!((fit.variance - 4.0).abs() < 0.4, "{fit:?}");
        assert!((fit.drift - 0.5).abs() < 0.5, "{fit:?}");
        let c = fit.holdout_coverage_2sd.unwrap();
        assert!((c - 0.95).abs() < 0.03, "{c}");
        let none = fit_diffusion(&DiffusionRequest {
            series: vec![vec![(0.0, 1.0)]],
            holdout_fraction: 0.3,
        })
        .unwrap();
        assert_eq!(none.status, NO_DATA);
    }

    #[test]
    fn hawkes_prefers_excitation_on_clustered_events_and_beats_poisson_out_of_sample() {
        // Clustered: bursts of 5 events 10 ms apart every 2 s, channel 0.
        let mut events = Vec::new();
        for b in 0..200 {
            for k in 0..5 {
                events.push((b as f64 * 2.0 + k as f64 * 0.01, 0, 1 + (k % 3) as i64));
            }
        }
        let fit = fit_hawkes(&HawkesRequest {
            kinds: vec![EventKind::ConsumeAsk],
            windows: vec![EventWindow {
                start: 0.0,
                end: 400.0,
                events,
            }],
            mark_edges: vec![2, 3],
            cap_multiple: 5.0,
            holdout_fraction: 0.3,
            options: options(),
        })
        .unwrap();
        assert_eq!(fit.status, FITTED);
        let p = fit.parameters.unwrap();
        assert!(p.excitation[0][0][0] > 0.1, "{p:?}");
        assert!(
            fit.holdout_log_likelihood.unwrap() > fit.holdout_poisson_log_likelihood.unwrap(),
            "{:?} vs {:?}",
            fit.holdout_log_likelihood,
            fit.holdout_poisson_log_likelihood
        );
    }

    /// Review #3/#10 on the calibration path: a held-out window starts at
    /// the split of a recorded window whose earlier events are known. Scored
    /// from rest (h(split) = 0) it misses their inherited excitation. By the
    /// chain rule of the point-process likelihood,
    ///   ln L(holdout | F_split) = ln L(start, end) - ln L(start, split),
    /// which the warmed holdout likelihood must reproduce exactly.
    #[test]
    fn hawkes_holdout_is_conditioned_on_the_window_before_the_split() {
        let mut events = Vec::new();
        for b in 0..200 {
            for k in 0..5 {
                events.push((b as f64 * 2.0 + k as f64 * 0.01, 0, 1 + (k % 3) as i64));
            }
        }
        let request = HawkesRequest {
            kinds: vec![EventKind::ConsumeAsk],
            windows: vec![EventWindow {
                start: 0.0,
                end: 400.0,
                events: events.clone(),
            }],
            mark_edges: vec![2, 3],
            cap_multiple: 5.0,
            holdout_fraction: 0.3,
            options: FitOptions {
                iterations: 40,
                ..options()
            },
        };
        let fit = fit_hawkes(&request).unwrap();
        let p = fit.parameters.unwrap();
        let mut times: Vec<f64> = events.iter().map(|e| e.0).collect();
        times.sort_by(f64::total_cmp);
        let split = times[((times.len() as f64) * 0.7) as usize - 1];
        let before: Vec<_> = events.iter().copied().filter(|e| e.0 <= split).collect();
        let nll = |end: f64, ev: &[(f64, usize, i64)]| {
            crate::joint::hawkes::exact_nll(&p, &[1.0], 0.0, end, &exact_events(ev)).unwrap()
        };
        let chain = -(nll(400.0, &events) - nll(split, &before));
        let holdout = fit.holdout_log_likelihood.unwrap();
        assert!(
            (holdout - chain).abs() < 1e-6 * chain.abs().max(1.0),
            "{holdout} vs {chain}"
        );
    }

    #[test]
    fn latency_without_samples_keeps_the_prior_and_says_so() {
        let prior = Hazard {
            knots: vec![0.0, 0.1],
            log_rates: vec![0.0, 1.0],
            coefficients: vec![],
        };
        let fit = fit_latency(&LatencyRequest {
            prior: prior.clone(),
            samples: vec![],
            ridge: 0.0,
            holdout_fraction: 0.3,
            options: options(),
        })
        .unwrap();
        assert_eq!(fit.status, NO_DATA);
        assert_eq!(fit.hazard.log_rates, prior.log_rates);
        assert!(fit.fit.is_none());
    }
}
