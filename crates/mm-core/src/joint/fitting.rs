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
    /// One time cutoff shared with the other fits of one calibration
    /// (train: at or before it). Absent: the `holdout_fraction` quantile of
    /// this request's own times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_time: Option<f64>,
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
    let cutoff = request.split_time.unwrap_or_else(|| {
        times[((times.len() as f64) * (1.0 - request.holdout_fraction)) as usize - 1]
    });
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

// -------------------------------------------------------- mean reversion

/// Ornstein-Uhlenbeck fit of one feature: `dx = kappa (theta - x) dt +
/// sigma dW`, by weighted least squares of `dx` on `(1, x) dt` (weights
/// `1/dt`, the Euler likelihood) over the increments before the cutoff.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeanRevertingFit {
    pub status: String,
    /// Per second.
    pub kappa: f64,
    pub theta: f64,
    /// Per second, squared feature units.
    pub variance: f64,
    /// Standard errors of the least-squares estimates (theta by the delta
    /// method), from the training increments treated as independent.
    pub kappa_se: f64,
    pub theta_se: f64,
    pub train_increments: usize,
    pub holdout_increments: usize,
    /// Held-out standardized increments within 1 and 1.96 sd (0.683 and
    /// 0.950 under the fitted law), and the share of held-out increments
    /// exactly zero (a jump process a diffusion describes poorly).
    pub holdout_coverage_1sd: Option<f64>,
    pub holdout_coverage_2sd: Option<f64>,
    pub holdout_zero_share: Option<f64>,
    /// Train-part quantiles of the feature (5 %, 50 %, 95 %).
    pub train_quantiles: Option<(f64, f64, f64)>,
}
pub fn fit_mean_reverting(request: &DiffusionRequest) -> Result<MeanRevertingFit> {
    check_fraction(request.holdout_fraction)?;
    let mut increments = Vec::new();
    let mut levels = Vec::new();
    for series in &request.series {
        for w in series.windows(2) {
            let ((t0, x0), (t1, x1)) = (w[0], w[1]);
            if !(t0.is_finite() && t1.is_finite() && x0.is_finite() && x1.is_finite()) {
                return Err("nonfinite mean-reverting observation".into());
            }
            if t1 > t0 {
                increments.push((t1, t1 - t0, x0, x1 - x0));
            }
        }
        levels.extend(series.iter().copied());
    }
    let empty = MeanRevertingFit {
        status: NO_DATA.into(),
        kappa: 0.0,
        theta: 0.0,
        variance: 0.0,
        kappa_se: f64::INFINITY,
        theta_se: f64::INFINITY,
        train_increments: 0,
        holdout_increments: 0,
        holdout_coverage_1sd: None,
        holdout_coverage_2sd: None,
        holdout_zero_share: None,
        train_quantiles: None,
    };
    if increments.len() < 10 {
        return Ok(empty);
    }
    let mut times: Vec<f64> = increments.iter().map(|i| i.0).collect();
    times.sort_by(f64::total_cmp);
    let cutoff = request.split_time.unwrap_or_else(|| {
        times[((times.len() as f64) * (1.0 - request.holdout_fraction)) as usize - 1]
    });
    let (train, holdout): (Vec<&(f64, f64, f64, f64)>, Vec<_>) =
        increments.iter().partition(|i| i.0 <= cutoff);
    // Normal equations of min Σ (dx - (a + b x) dt)^2 / dt.
    let (mut s11, mut s1x, mut sxx, mut r1, mut rx) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (_, dt, x, dx) in &train {
        s11 += dt;
        s1x += dt * x;
        sxx += dt * x * x;
        r1 += dx;
        rx += dx * x;
    }
    let det = s11 * sxx - s1x * s1x;
    if train.len() < 10 || !(det > 0.0 && det.is_finite()) {
        return Ok(MeanRevertingFit {
            train_increments: train.len(),
            ..empty
        });
    }
    let a = (sxx * r1 - s1x * rx) / det;
    let b = (s11 * rx - s1x * r1) / det;
    let variance = train
        .iter()
        .map(|(_, dt, x, dx)| (dx - (a + b * x) * dt).powi(2) / dt)
        .sum::<f64>()
        / (train.len() - 2) as f64;
    if b.is_nan() || b >= 0.0 || !(variance > 0.0 && variance.is_finite()) {
        return Ok(MeanRevertingFit {
            train_increments: train.len(),
            ..empty
        });
    }
    // Covariance of (a, b): variance * (X' W X)^-1.
    let var_a = variance * sxx / det;
    let var_b = variance * s11 / det;
    let cov_ab = -variance * s1x / det;
    let theta = -a / b;
    // theta = -a/b: gradient (-1/b, a/b^2).
    let (ga, gb) = (-1.0 / b, a / (b * b));
    let theta_var = ga * ga * var_a + gb * gb * var_b + 2.0 * ga * gb * cov_ab;
    let z: Vec<f64> = holdout
        .iter()
        .map(|(_, dt, x, dx)| (dx - (a + b * x) * dt) / (variance * dt).sqrt())
        .collect();
    let share = |f: &dyn Fn(f64) -> bool| {
        (!z.is_empty()).then(|| z.iter().filter(|x| f(**x)).count() as f64 / z.len() as f64)
    };
    let mut train_levels: Vec<f64> = levels
        .iter()
        .filter(|(t, _)| *t <= cutoff)
        .map(|(_, x)| *x)
        .collect();
    train_levels.sort_by(f64::total_cmp);
    let q = |p: f64| train_levels[((train_levels.len() - 1) as f64 * p).round() as usize];
    Ok(MeanRevertingFit {
        status: FITTED.into(),
        kappa: -b,
        theta,
        variance,
        kappa_se: var_b.sqrt(),
        theta_se: theta_var.max(0.0).sqrt(),
        train_increments: train.len(),
        holdout_increments: holdout.len(),
        holdout_coverage_1sd: share(&|x| x.abs() <= 1.0),
        holdout_coverage_2sd: share(&|x| x.abs() <= 1.96),
        holdout_zero_share: (!holdout.is_empty())
            .then(|| holdout.iter().filter(|i| i.3 == 0.0).count() as f64 / holdout.len() as f64),
        train_quantiles: (!train_levels.is_empty()).then(|| (q(0.05), q(0.5), q(0.95))),
    })
}
/// Each series sampled every `step` seconds (the last value at or before
/// each grid time, from its first observation): what a fit at the time
/// scale of an order's life reads, instead of the sub-second jumps of a
/// mark updated once a second and a touch updated every 100 ms.
pub fn resample(series: &[Vec<(f64, f64)>], step: f64) -> Result<Vec<Vec<(f64, f64)>>> {
    if !(step.is_finite() && step > 0.0) {
        return Err("invalid resampling step".into());
    }
    Ok(series
        .iter()
        .map(|s| {
            let mut out = Vec::new();
            let Some(&(start, _)) = s.first() else {
                return out;
            };
            let end = s.last().map_or(start, |x| x.0);
            let mut i = 0;
            let mut t = start;
            while t <= end {
                while i + 1 < s.len() && s[i + 1].0 <= t {
                    i += 1;
                }
                out.push((t, s[i].1));
                t += step;
            }
            out
        })
        .collect())
}
/// Exact discrete Ornstein-Uhlenbeck fit of series sampled every `step`
/// seconds ([`resample`]): `x' = a + b x + e` by least squares, then
/// `kappa = -ln(b) / step`, `theta = a / (1 - b)`, `variance = var(e) * 2
/// kappa / (1 - b^2)`; standard errors by the delta method. Held-out
/// statistics as [`fit_mean_reverting`].
pub fn fit_mean_reverting_sampled(
    request: &DiffusionRequest,
    step: f64,
) -> Result<MeanRevertingFit> {
    check_fraction(request.holdout_fraction)?;
    let sampled = resample(&request.series, step)?;
    let mut pairs = Vec::new();
    let mut levels = Vec::new();
    for s in &sampled {
        for w in s.windows(2) {
            pairs.push((w[1].0, w[0].1, w[1].1));
        }
        levels.extend(s.iter().copied());
    }
    let mut empty = fit_mean_reverting(&DiffusionRequest {
        series: vec![],
        holdout_fraction: request.holdout_fraction,
        split_time: None,
    })?;
    if pairs.len() < 10 {
        return Ok(empty);
    }
    let mut times: Vec<f64> = pairs.iter().map(|p| p.0).collect();
    times.sort_by(f64::total_cmp);
    let cutoff = request.split_time.unwrap_or_else(|| {
        times[((times.len() as f64) * (1.0 - request.holdout_fraction)) as usize - 1]
    });
    let (train, holdout): (Vec<&(f64, f64, f64)>, Vec<_>) =
        pairs.iter().partition(|p| p.0 <= cutoff);
    let n = train.len() as f64;
    let (mx, my) = (
        train.iter().map(|p| p.1).sum::<f64>() / n,
        train.iter().map(|p| p.2).sum::<f64>() / n,
    );
    let sxx: f64 = train.iter().map(|p| (p.1 - mx).powi(2)).sum();
    let sxy: f64 = train.iter().map(|p| (p.1 - mx) * (p.2 - my)).sum();
    empty.train_increments = train.len();
    if train.len() < 10 || sxx.is_nan() || sxx <= 0.0 {
        return Ok(empty);
    }
    let b = sxy / sxx;
    let a = my - b * mx;
    let residual = train
        .iter()
        .map(|p| (p.2 - a - b * p.1).powi(2))
        .sum::<f64>()
        / (n - 2.0);
    if !(b > 0.0 && b < 1.0) || !(residual > 0.0 && residual.is_finite()) {
        return Ok(empty);
    }
    let var_b = residual / sxx;
    let var_a = residual * (1.0 / n + mx * mx / sxx);
    let cov_ab = -residual * mx / sxx;
    let kappa = -b.ln() / step;
    let theta = a / (1.0 - b);
    let variance = residual * 2.0 * kappa / (1.0 - b * b);
    // theta = a / (1 - b): gradient (1/(1-b), a/(1-b)^2).
    let (ga, gb) = (1.0 / (1.0 - b), a / (1.0 - b).powi(2));
    let theta_var = ga * ga * var_a + gb * gb * var_b + 2.0 * ga * gb * cov_ab;
    let z: Vec<f64> = holdout
        .iter()
        .map(|p| (p.2 - a - b * p.1) / residual.sqrt())
        .collect();
    let share = |f: &dyn Fn(f64) -> bool| {
        (!z.is_empty()).then(|| z.iter().filter(|x| f(**x)).count() as f64 / z.len() as f64)
    };
    let mut train_levels: Vec<f64> = levels
        .iter()
        .filter(|(t, _)| *t <= cutoff)
        .map(|(_, x)| *x)
        .collect();
    train_levels.sort_by(f64::total_cmp);
    let q = |p: f64| train_levels[((train_levels.len() - 1) as f64 * p).round() as usize];
    Ok(MeanRevertingFit {
        status: FITTED.into(),
        kappa,
        theta,
        variance,
        kappa_se: var_b.sqrt() / (b * step),
        theta_se: theta_var.max(0.0).sqrt(),
        train_increments: train.len(),
        holdout_increments: holdout.len(),
        holdout_coverage_1sd: share(&|x| x.abs() <= 1.0),
        holdout_coverage_2sd: share(&|x| x.abs() <= 1.96),
        holdout_zero_share: (!holdout.is_empty())
            .then(|| holdout.iter().filter(|p| p.2 == p.1).count() as f64 / holdout.len() as f64),
        train_quantiles: (!train_levels.is_empty()).then(|| (q(0.05), q(0.5), q(0.95))),
    })
}
#[cfg(test)]
mod mean_reverting_tests {
    use super::*;
    /// A simulated OU path is recovered within a few standard errors.
    #[test]
    fn an_ornstein_uhlenbeck_path_is_recovered() {
        let (kappa, theta, sigma, dt) = (2.0, 1.5, 0.7, 0.01);
        let mut x = 0.0;
        let mut series = vec![];
        let mut seed = 7u64;
        let mut normal = || {
            // Box-Muller on splitmix64.
            let mut u = || {
                seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = seed;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
            };
            let (a, b) = (u().max(1e-300), u());
            (-2.0 * a.ln()).sqrt() * (2.0 * std::f64::consts::PI * b).cos()
        };
        for i in 0..200_000 {
            series.push((i as f64 * dt, x));
            x += kappa * (theta - x) * dt + sigma * dt.sqrt() * normal();
        }
        let series_copy = series.clone();
        let fit = fit_mean_reverting(&DiffusionRequest {
            series: vec![series],
            holdout_fraction: 0.3,
            split_time: None,
        })
        .unwrap();
        assert_eq!(fit.status, FITTED);
        assert!((fit.theta - theta).abs() < 4.0 * fit.theta_se, "{fit:?}");
        assert!((fit.kappa - kappa).abs() < 4.0 * fit.kappa_se, "{fit:?}");
        assert!((fit.variance - sigma * sigma).abs() < 0.02, "{fit:?}");
        let c = fit.holdout_coverage_1sd.unwrap();
        assert!((c - 0.683).abs() < 0.01, "{c}");
        let sampled = fit_mean_reverting_sampled(
            &DiffusionRequest {
                series: vec![series_copy],
                holdout_fraction: 0.3,
                split_time: None,
            },
            0.5,
        )
        .unwrap();
        assert!(
            (sampled.theta - theta).abs() < 4.0 * sampled.theta_se,
            "{sampled:?}"
        );
        assert!(
            (sampled.kappa - kappa).abs() < 4.0 * sampled.kappa_se,
            "{sampled:?}"
        );
        assert!(
            (sampled.variance - sigma * sigma).abs() < 0.05,
            "{sampled:?}"
        );
    }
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
        let mut f = vec![1.0];
        if let Some((_, values)) = self.covariates.iter().rev().find(|(at, _)| *at <= t) {
            f.extend(values.iter().copied());
        } else if let Some((_, values)) = self.covariates.first() {
            f.extend(values.iter().copied());
        }
        f
    }
    /// Covariate changes in (from, to], as baseline feature vectors.
    fn changes(&self, from: f64, to: f64) -> Vec<(f64, Vec<f64>)> {
        self.covariates
            .iter()
            .filter(|(at, _)| *at > from && *at <= to)
            .map(|(at, _)| (*at, self.features_at(*at)))
            .collect()
    }
    fn with_features(&self, mut events: Vec<ExactEvent>) -> Vec<ExactEvent> {
        for e in &mut events {
            e.features_after = self.features_at(e.time);
        }
        events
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
    pub holdout_fraction: f64,
    pub options: FitOptions,
    /// As [`DiffusionRequest::split_time`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_time: Option<f64>,
    /// Recording time resolution delta in seconds (timestamp granularity).
    /// Records sharing a timestamp are imputed inside their cell as in
    /// `hawkes::spread_tied_times`.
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
    /// Within-cell imputation of tied records and its residual bias.
    #[serde(default)]
    pub tie_imputation: Option<TieImputation>,
    pub note: String,
}
/// What the fit did with records sharing a timestamp.
///
/// Tied records are placed at their expected within-cell positions
/// (`hawkes::spread_tied_times`); this replaces latent lags by their
/// expectations and is an approximation, not the interval-censored
/// likelihood. No universal decay-bias estimate follows from timestamp
/// resolution alone; its value and economic effect require actual evidence.
/// The decay cap keeps beta delta <= 1 but does not certify that approximation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TieImputation {
    pub time_resolution: f64,
    pub execution_latency: f64,
    /// 1 / max(time_resolution, execution_latency).
    pub decay_cap: f64,
    /// Fitted beta times time_resolution.
    pub beta_times_resolution: f64,
    /// Records (training and held-out) that share their timestamp with
    /// another record of the same window.
    pub tied_records: usize,
    pub tied_share: f64,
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
/// `events` with tied times imputed inside their cells (`resolution`,
/// window end `end`), as in the training fits.
fn imputed(events: &[(f64, usize, i64)], resolution: f64, end: f64) -> Result<Vec<ExactEvent>> {
    super::hawkes::spread_tied_events(&exact_events(events), resolution, end)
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
/// Time-rescaling residuals of the (imputed) held-out `events` from
/// `split`, with the memory conditioned on `prior`: every (imputed) event of
/// the same stream before `split`, warm-up included.
fn superposed_residuals(
    p: &Parameters,
    window: &EventWindow,
    split: f64,
    prior: &[ExactEvent],
    events: &[ExactEvent],
) -> Result<Vec<f64>> {
    let mut memory = Memory::empty(p, prior.first().map_or(split, |e| e.time))?;
    for e in prior {
        memory.advance(p, e.time)?;
        memory.excite(p, e.channel, &e.mark)?;
    }
    memory.advance(p, split)?;
    let mut residuals = Vec::new();
    for e in events {
        // The compensator along the covariate path between events.
        let mut integral = 0.0;
        let mut features = window.features_at(memory.time);
        for (at, next) in window.changes(memory.time, e.time) {
            if at >= e.time {
                break;
            }
            integral += memory.integrated_rate(p, &features, at)?;
            memory.advance(p, at)?;
            features = next;
        }
        integral += memory.integrated_rate(p, &features, e.time)?;
        residuals.push(integral);
        memory.advance(p, e.time)?;
        memory.excite(p, e.channel, &e.mark)?;
    }
    Ok(residuals)
}
/// Records of `events` sharing their time with another one.
fn tied(events: &[(f64, usize, i64)]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < events.len() {
        let mut j = i + 1;
        while j < events.len() && events[j].0 == events[i].0 {
            j += 1;
        }
        if j - i > 1 {
            n += j - i;
        }
        i = j;
    }
    n
}
/// Exponential Hawkes with one decay rate shared by all channels, a
/// constant baseline per channel (`cap · sigmoid(w)`, feature vector `[1]`),
/// nonnegative excitation and a fitted mark scale per channel. Marks are
/// the actual event quantities.
///
/// * Decay: beta <= 1 / max(time_resolution, execution_latency); faster
///   candidates are rejected.
/// * Ties: records sharing a timestamp are imputed at their expected
///   within-cell positions exactly as in the training fits
///   (`hawkes::spread_tied_times`, cells cut at the training split), for
///   the training objective, the held-out likelihood and the residuals.
///   This is an approximation; its residual decay bias (about -5% at
///   beta delta = 0.5, -12% at beta delta = 1) is reported in
///   `HawkesFit::tie_imputation`.
/// * Memory: every window starts from the memory warmed by its `warmup`
///   records (`hawkes::exact_nll_conditional`), in training and held out;
///   a window without warm-up starts from rest.
/// * Held out: a window that continues a recorded window after the cutoff
///   is conditioned on that window's events before the cutoff by the chain
///   rule of the point-process likelihood (below) instead of restarting
///   from rest at the cutoff.
///
/// Chain rule: ln L(split, end | F_split) = ln L(start, end) - ln L(start, split).
pub fn fit_hawkes(request: &HawkesRequest) -> Result<HawkesFit> {
    check_fraction(request.holdout_fraction)?;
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
    let mut all: Vec<f64> = Vec::new();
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
        if w.end.is_nan()
            || w.start.is_nan()
            || w.end <= w.start
            || w.events
                .windows(2)
                .any(|e| e[1].0 < e[0].0 || e[0].1 >= n || e[0].2 <= 0)
            || w.events
                .iter()
                .any(|e| e.0 < w.start || e.0 > w.end || e.1 >= n || e.2 <= 0)
            || w.warmup.windows(2).any(|e| e[1].0 < e[0].0)
            || w.warmup
                .iter()
                .any(|e| !e.0.is_finite() || e.0 >= w.start || e.1 >= n || e.2 <= 0)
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
        tie_imputation: None,
        note: note.into(),
    };
    if all.len() < 4 * n {
        return Ok(empty("fewer than four events per channel"));
    }
    all.sort_by(f64::total_cmp);
    let cutoff = request.split_time.unwrap_or_else(|| {
        all[((all.len() as f64) * (1.0 - request.holdout_fraction)) as usize - 1]
    });
    // Imputed events per record: warm-up (cells cut at the record start),
    // the part up to the split (cut at the split) and the rest (cut at the
    // record end), so the prefix of the full record is the training window.
    struct Part<'a> {
        window: &'a EventWindow,
        start: f64,
        split: f64,
        end: f64,
        warmup: Vec<ExactEvent>,
        before: Vec<ExactEvent>,
        after: Vec<ExactEvent>,
    }
    let (mut train, mut holdout) = (Vec::new(), Vec::new());
    let mut tied_records = 0;
    for w in &request.windows {
        let split = cutoff.clamp(w.start, w.end);
        let (a, b): (Vec<_>, Vec<_>) = w.events.iter().partition(|e| e.0 <= split);
        tied_records += tied(&w.events);
        let part = Part {
            window: w,
            start: w.start,
            split,
            end: w.end,
            warmup: w.with_features(imputed(&w.warmup, resolution, w.start)?),
            before: w.with_features(imputed(&a, resolution, split)?),
            after: w.with_features(imputed(&b, resolution, w.end)?),
        };
        if split > w.start {
            train.push((
                EventWindow {
                    start: w.start,
                    end: split,
                    events: a,
                    warmup: Vec::new(),
                    covariates: w.covariates.clone(),
                },
                part.warmup.clone(),
                part.before.clone(),
            ));
        }
        if w.end > split {
            holdout.push(part);
        }
    }
    let exposure: f64 = train.iter().map(|(w, _, _)| w.end - w.start).sum();
    let mut counts = vec![0usize; n];
    let mut quantities = vec![Vec::new(); n];
    for (w, _, _) in &train {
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
        Ok(p)
    };
    // Negative log-likelihood of (imputed) events on (origin, end] from the
    // memory warmed by `warmup`.
    let nll = |p: &Parameters,
               window: &EventWindow,
               origin: f64,
               end: f64,
               warmup: &[ExactEvent],
               events: &[ExactEvent]|
     -> Result<f64> {
        super::hawkes::exact_nll_covariates(
            p,
            &window.features_at(origin),
            origin,
            end,
            warmup,
            events,
            &window.changes(origin, end),
            None,
        )
    };
    let train_nll = |p: &Parameters| -> Result<f64> {
        train.iter().try_fold(0.0, |acc, (w, warmup, events)| {
            Ok(acc + nll(p, w, w.start, w.end, warmup, events)?)
        })
    };
    let mut start: Vec<f64> = rates
        .iter()
        .flat_map(|r| std::iter::once(logit(r / cap)).chain(std::iter::repeat_n(0.0, m)))
        .collect();
    // Start at beta = 1 or half the cap, whichever is smaller.
    start.push((0.5 * decay_cap).ln().min(0.0));
    start.extend(std::iter::repeat_n((0.1 / n as f64).sqrt(), n * n));
    start.extend(quantities.iter().map(|q| median(q).ln()));
    let fit = minimize(&start, &request.options, |x| train_nll(&decode(x)?))?;
    let parameters = decode(&fit.parameters)?;
    let holdout_events: usize = holdout.iter().map(|h| h.after.len()).sum();
    // Conditional held-out log-likelihood: full record minus its training part.
    let conditional_ll = |p: &Parameters| -> Result<f64> {
        let mut ll = 0.0;
        for h in &holdout {
            let full: Vec<ExactEvent> = h.before.iter().chain(&h.after).cloned().collect();
            ll -= nll(p, h.window, h.start, h.end, &h.warmup, &full)?;
            if h.split > h.start {
                ll += nll(p, h.window, h.start, h.split, &h.warmup, &h.before)?;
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
            c.weights[1..].iter_mut().for_each(|w| *w = 0.0);
        }
        let mut residuals = Vec::new();
        for h in &holdout {
            let prior: Vec<ExactEvent> = h.warmup.iter().chain(&h.before).cloned().collect();
            residuals.extend(superposed_residuals(
                &parameters,
                h.window,
                h.split,
                &prior,
                &h.after,
            )?);
        }
        (
            Some(conditional_ll(&parameters)?),
            Some(conditional_ll(&poisson)?),
            super::statistics::time_rescaling(&residuals).ok(),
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
        tie_imputation: Some(TieImputation {
            time_resolution: resolution,
            execution_latency: latency,
            decay_cap,
            beta_times_resolution: parameters.beta[0] * resolution,
            tied_records,
            tied_share: tied_records as f64 / all.len() as f64,
        }),
        note: "one shared decay capped at 1/max(resolution, latency); baselines cap*sigmoid(w0 + sum w_k x_k) on the request's covariates (constant without); tied records imputed inside their cells (approximate, see tie_imputation); windows start from their warm-up memory (from rest without warm-up); held-out windows conditioned on their record before the cutoff"
            .into(),
        parameters: Some(parameters),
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
    /// When present, instead: every record ending after this time is held
    /// out (one time split shared with the other fits of a calibration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_time: Option<f64>,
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
        sequence.validate_observations(model)?;
        let condition = |state: &super::qvi::State, f: &[Option<f64>]| {
            super::qvi_runtime::condition_values(model, &sequence.observation, state, f)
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
/// Fits a Dense diagnostic program on the training part of each sequence.
/// This scorer carries only `qvi::State`, including its posterior prefix;
/// it cannot retain the physical branches, complete theta measure, delivery
/// evidence or source-specific filtering of a Joint program. Its scores are
/// diagnostics and cannot qualify the live Joint observation law.
pub fn fit_program(request: &ProgramFitRequest) -> Result<ProgramFit> {
    if request.program.joint.is_some() || request.program.joint_seed.is_some() {
        return Err(
            "observed program fitting supports Dense diagnostics only; Joint requires its complete prior and source-specific joint observation scorer"
                .into(),
        );
    }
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
        .map(|s| match request.split_time {
            Some(t) => s.received.partition_point(|r| r.end <= t),
            None => ((s.received.len() as f64) * (1.0 - request.holdout_fraction)).floor() as usize,
        })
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
            note: "Dense diagnostic only; no training records: template parameters kept".into(),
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
        note: "Dense diagnostic only; not a Joint observation-law qualification".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_observed_fit_rejects_joint_law_and_joint_prior_before_scoring() {
        // Schema-only inputs: no observations, simulated fills or likelihood
        // samples. The representation boundary must fail before model fitting.
        let program = serde_json::json!({
            "time_origin_ns": 0, "joint": null, "joint_seed": null,
            "identity": {
                "venue": "schema", "account": "schema", "instrument": "schema",
                "settlement_currency": "schema", "rules_version": 1,
                "model_version": 1, "mandate_version": 1
            },
            "feature_version": "schema", "observation_version": "schema",
            "calibration_version": "schema", "dimension": 0, "hidden_states": 1,
            "action_evidence_summaries": [], "modes": [], "risk_budgets": [], "memory": [],
            "domain": {"axes": [], "modes": 0, "maximum_nodes": 1},
            "numerical": {"start": 0.0, "end": 1.0, "time_step": 0.1,
                "maximum_steps": 10, "maximum_actions": 1, "maximum_branches": 1, "cfl": 0.5},
            "refinement": null,
            "binding": {"features": [], "mode_signatures": [], "observation": []},
            "baseline_action": "schema", "expires_ns": 1, "maximum_review_seconds": 0.1
        });
        let joint = serde_json::json!({
            "source_axes": [], "price_atoms_per_tick": 1,
            "law": {
                "path_risk": null, "lot_atoms": 1, "catalog": [], "other_events": [],
                "maximum_sweep_jump_error": 0.01,
                "interventions": [], "schema": 4, "maximum_branches": 1,
                "maximum_pending": 1, "maximum_observations": 1,
                "delivery": {"evidence_sha256": "", "physical_calibration_sha256": "",
                    "private_echo_policy": "Reject", "private_sizes": [], "hypotheses": []},
                "events": [], "command_activations": [], "local_execution": [], "order_price_fields": [],
                "command_price_fields": []
            },
            "propagation": {"maximum_step": 0.1, "maximum_steps": 10, "tolerance": 0.001},
            "options": {"end": 1.0, "maximum_states": 1, "maximum_actions": 1,
                "maximum_outcomes": 1, "maximum_depth": 1},
            "mark_wealth": null, "exit": null
        });
        let prior = serde_json::json!({
            "known_mode": 0, "known_order_keys": [], "known_commands": [],
            "known_coordinates": [], "time": 0.0, "branches": [], "consumed": [],
            "confirmed_fills": [], "received_fills": [], "completed_commands": [],
            "confirmed_completions": [], "terminal_claims": []
        });
        let fit = |program| {
            fit_program(&ProgramFitRequest {
                program: serde_json::from_value(program).unwrap(),
                data: vec![],
                parameters: vec![],
                propagation: super::super::belief_qvi::Propagation {
                    maximum_step: 0.1,
                    maximum_steps: 10,
                    tolerance: 0.001,
                },
                maximum_intervals: 1,
                options: options(),
                ridge: 0.0,
                holdout_fraction: 0.2,
                split_time: None,
            })
            .unwrap_err()
        };
        assert_eq!(
            fit(program.clone()),
            "invalid program fitting parameters or regularizer"
        );
        for (field, value) in [("joint", joint), ("joint_seed", prior)] {
            let mut forbidden = program.clone();
            forbidden[field] = value;
            assert!(fit(forbidden).contains("supports Dense diagnostics only"));
        }
    }

    fn options() -> FitOptions {
        FitOptions {
            iterations: 400,
            initial_step: 0.5,
            parameter_tolerance: 1e-4,
            objective_tolerance: 0.0,
        }
    }

    #[test]
    fn diffusion_with_no_increment_reports_no_data() {
        let none = fit_diffusion(&DiffusionRequest {
            series: vec![vec![(0.0, 1.0)]],
            holdout_fraction: 0.3,
            split_time: None,
        })
        .unwrap();
        assert_eq!(none.status, NO_DATA);
    }

    // A shared split time overrides each fit's own quantile: increments
    // ending after it are held out whatever the holdout fraction says.
    #[test]
    fn a_shared_split_time_decides_what_is_held_out() {
        let series = vec![
            (0..101)
                .map(|i| (i as f64, (i % 7) as f64))
                .collect::<Vec<_>>(),
        ];
        let own = fit_diffusion(&DiffusionRequest {
            series: series.clone(),
            holdout_fraction: 0.3,
            split_time: None,
        })
        .unwrap();
        let shared = fit_diffusion(&DiffusionRequest {
            series,
            holdout_fraction: 0.3,
            split_time: Some(50.0),
        })
        .unwrap();
        assert_eq!(own.train_increments, 70);
        assert_eq!(
            (shared.train_increments, shared.holdout_increments),
            (50, 50)
        );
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
                warmup: vec![],
                covariates: Vec::new(),
            }],
            mark_edges: vec![2, 3],
            cap_multiple: 5.0,
            covariates: 0,
            holdout_fraction: 0.3,
            options: options(),
            split_time: None,
            time_resolution: 1e-3,
            execution_latency: 0.0,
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
                warmup: vec![],
                covariates: Vec::new(),
            }],
            mark_edges: vec![2, 3],
            cap_multiple: 5.0,
            covariates: 0,
            holdout_fraction: 0.3,
            options: FitOptions {
                iterations: 40,
                ..options()
            },
            split_time: None,
            time_resolution: 1e-3,
            execution_latency: 0.0,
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

    fn bursts() -> Vec<(f64, usize, i64)> {
        let mut events = Vec::new();
        for b in 0..200 {
            for k in 0..5 {
                events.push((b as f64 * 2.0 + k as f64 * 0.01, 0, 1 + (k % 3) as i64));
            }
        }
        events
    }
    fn request(
        windows: Vec<EventWindow>,
        resolution: f64,
        latency: f64,
        iterations: usize,
    ) -> HawkesRequest {
        HawkesRequest {
            kinds: vec![EventKind::ConsumeAsk],
            windows,
            mark_edges: vec![2, 3],
            cap_multiple: 5.0,
            covariates: 0,
            holdout_fraction: 0.3,
            split_time: None,
            options: FitOptions {
                iterations,
                ..options()
            },
            time_resolution: resolution,
            execution_latency: latency,
        }
    }

    /// The decay is capped at 1 / max(time_resolution, execution_latency):
    /// bursts 10 ms apart pull beta far above 20/s when unconstrained.
    #[test]
    fn hawkes_decay_respects_resolution_and_latency() {
        let window = || EventWindow {
            start: 0.0,
            end: 400.0,
            events: bursts(),
            warmup: vec![],
            covariates: Vec::new(),
        };
        let free = fit_hawkes(&request(vec![window()], 1e-4, 0.0, 400)).unwrap();
        assert!(free.parameters.unwrap().beta[0] > 30.0);
        for (resolution, latency, cap) in [(0.05, 0.0, 20.0), (1e-4, 0.1, 10.0)] {
            let fit = fit_hawkes(&request(vec![window()], resolution, latency, 400)).unwrap();
            let beta = fit.parameters.unwrap().beta[0];
            assert!(beta <= cap * (1.0 + 1e-12), "{beta} > {cap}");
            let ties = fit.tie_imputation.unwrap();
            assert_eq!(ties.decay_cap, cap);
            assert_eq!(ties.tied_records, 0);
        }
    }

    /// Records floored to 20 ms tie inside each burst. The fit imputes them
    /// exactly as the training fits do (`spread_tied_events` with the cell
    /// cut at the split): its objective is the conditional likelihood of
    /// the imputed training events, and the held-out likelihood is the chain
    /// rule on the imputed record. The residual bias is reported.
    #[test]
    fn hawkes_ties_are_imputed_as_in_training_and_reported() {
        let floored: Vec<(f64, usize, i64)> = bursts()
            .into_iter()
            .map(|(t, c, q)| ((t / 0.02).floor() * 0.02, c, q))
            .collect();
        let req = request(
            vec![EventWindow {
                start: 0.0,
                end: 400.0,
                events: floored.clone(),
                warmup: vec![],
                covariates: Vec::new(),
            }],
            0.02,
            0.0,
            40,
        );
        let fit = fit_hawkes(&req).unwrap();
        let p = fit.parameters.clone().unwrap();
        let mut times: Vec<f64> = floored.iter().map(|e| e.0).collect();
        times.sort_by(f64::total_cmp);
        let split = times[((times.len() as f64) * 0.7) as usize - 1];
        let (a, b): (Vec<_>, Vec<_>) = floored.iter().partition(|e| e.0 <= split);
        let before = imputed(&a, 0.02, split).unwrap();
        let after = imputed(&b, 0.02, 400.0).unwrap();
        let nll = |end: f64, events: &[ExactEvent]| {
            crate::joint::hawkes::exact_nll_conditional(&p, &[1.0], 0.0, end, &[], events, None)
                .unwrap()
        };
        let objective = fit.fit.as_ref().unwrap().objective;
        assert!((objective - nll(split, &before)).abs() < 1e-9 * objective.abs());
        let full: Vec<ExactEvent> = before.iter().chain(&after).cloned().collect();
        let chain = -(nll(400.0, &full) - nll(split, &before));
        let holdout = fit.holdout_log_likelihood.unwrap();
        assert!(
            (holdout - chain).abs() < 1e-6 * chain.abs(),
            "{holdout} vs {chain}"
        );
        // Scored without imputation the objective differs.
        let batched =
            crate::joint::hawkes::exact_nll(&p, &[1.0], 0.0, split, &exact_events(&a)).unwrap();
        assert!((batched - objective).abs() > 1.0);
        let ties = fit.tie_imputation.unwrap();
        assert!(ties.tied_records > 0 && ties.tied_share > 0.5);
        assert!(ties.beta_times_resolution <= 1.0 + 1e-12);
    }

    /// A window with recorded events before its start is scored from the
    /// memory those events leave (training objective), not from rest.
    #[test]
    fn hawkes_training_starts_from_the_warmed_memory() {
        let events = bursts();
        // The window starts inside a burst (100.00 .. 100.04): its first
        // events are excited by the two before the start.
        let origin = 100.015;
        let (warm, rest): (Vec<_>, Vec<_>) = events.iter().partition(|e| e.0 < origin);
        let fit = fit_hawkes(&request(
            vec![EventWindow {
                start: origin,
                end: 400.0,
                events: rest.clone(),
                warmup: warm.clone(),
                covariates: Vec::new(),
            }],
            1e-3,
            0.0,
            40,
        ))
        .unwrap();
        let p = fit.parameters.unwrap();
        let mut times: Vec<f64> = rest.iter().map(|e| e.0).collect();
        times.sort_by(f64::total_cmp);
        let split = times[((times.len() as f64) * 0.7) as usize - 1];
        let a: Vec<_> = rest.iter().copied().filter(|e| e.0 <= split).collect();
        let nll = |warmup: &[(f64, usize, i64)]| {
            crate::joint::hawkes::exact_nll_conditional(
                &p,
                &[1.0],
                origin,
                split,
                &exact_events(warmup),
                &exact_events(&a),
                None,
            )
            .unwrap()
        };
        let objective = fit.fit.unwrap().objective;
        assert!((objective - nll(&warm)).abs() < 1e-9 * objective.abs());
        assert!((objective - nll(&[])).abs() > 0.1);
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
