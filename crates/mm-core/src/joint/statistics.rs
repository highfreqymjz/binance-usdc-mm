//! Descriptive statistics for fitting and economic evidence.
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Estimate {
    pub mean: f64,
    pub standard_error: f64,
    pub samples: usize,
}
pub fn estimate(xs: &[f64]) -> Result<Estimate> {
    if xs.len() < 2 || xs.iter().any(|x| !x.is_finite()) {
        return Err("at least two finite independent replicate values required".into());
    }
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    let variance = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    if !mean.is_finite() || !variance.is_finite() {
        return Err("estimate overflow".into());
    }
    Ok(Estimate {
        mean,
        standard_error: (variance / n).sqrt(),
        samples: xs.len(),
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Calibration {
    pub count: usize,
    pub mean: f64,
    pub standard_error: f64,
    pub pit_ks: f64,
}

/// Compare the held-out mean of nonnegative compensator increments to the
/// unit mean of Exp(1) within two standard errors.
pub fn rescaled_mean_calibrated(mean: f64, standard_error: f64) -> bool {
    mean.is_finite()
        && mean >= 0.0
        && standard_error.is_finite()
        && standard_error > 0.0
        && (mean - 1.0).abs() <= 2.0 * standard_error
}

/// Time-rescaled interarrival integrals should be Exp(1); the PIT statistic is
/// descriptive unless dependence and parameter fitting are accounted for.
pub fn time_rescaling(integrals: &[f64]) -> Result<Calibration> {
    if integrals.len() < 2 || integrals.iter().any(|x| !x.is_finite() || *x < 0.0) {
        return Err("insufficient/invalid time residuals".into());
    }
    let n = integrals.len() as f64;
    let mean = integrals.iter().sum::<f64>() / n;
    let variance = integrals.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let mut pits: Vec<f64> = integrals.iter().map(|x| -(-x).exp_m1()).collect();
    pits.sort_by(f64::total_cmp);
    let mut ks = 0.0_f64;
    for (i, p) in pits.iter().enumerate() {
        ks = ks
            .max(((i + 1) as f64 / n - p).abs())
            .max((p - i as f64 / n).abs());
    }
    Ok(Calibration {
        count: integrals.len(),
        mean,
        standard_error: (variance / n).sqrt(),
        pit_ks: ks,
    })
}
