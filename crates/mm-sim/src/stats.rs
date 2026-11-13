//! Small-sample statistics for path outcomes.
//!
//! Paths use independent seeds, so path outcomes are i.i.d. draws and the
//! effective sample size is the number of paths. One-sided lower bounds use
//! the Student t quantile with n - 1 degrees of freedom (exact for normal
//! data, conservative relative to 1.645 at small n). With fewer than two
//! samples, or zero sample variance (which means duplicated paths, not
//! certainty), no conclusion is drawn.

use serde::{Deserialize, Serialize};
use trading_types::Result;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub n: usize,
    pub mean: f64,
    /// Sample standard deviation (n - 1 denominator); None for n < 2.
    pub sd: Option<f64>,
    /// sd / sqrt(n); None for n < 2.
    pub standard_error: Option<f64>,
}

pub fn summarize(values: &[f64]) -> Result<Summary> {
    if values.is_empty() || values.iter().any(|v| !v.is_finite()) {
        return Err("summary needs finite samples".into());
    }
    let n = values.len();
    let mean = values.iter().sum::<f64>() / n as f64;
    let (sd, se) = if n >= 2 {
        let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
        (Some(var.sqrt()), Some((var / n as f64).sqrt()))
    } else {
        (None, None)
    };
    Ok(Summary {
        n,
        mean,
        sd,
        standard_error: se,
    })
}

/// ln Gamma by the Lanczos approximation (g = 7, 9 terms).
fn ln_gamma(x: f64) -> f64 {
    const C: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        return (std::f64::consts::PI / (std::f64::consts::PI * x).sin()).ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let mut a = C[0];
    let t = x + 7.5;
    for (i, c) in C.iter().enumerate().skip(1) {
        a += c / (x + i as f64);
    }
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + a.ln()
}

/// Continued fraction for the incomplete beta (Lentz).
fn beta_cf(a: f64, b: f64, x: f64) -> f64 {
    let tiny = 1e-300;
    let mut c = 1.0;
    let mut d = 1.0 - (a + b) * x / (a + 1.0);
    if d.abs() < tiny {
        d = tiny;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..300 {
        let m = m as f64;
        let m2 = 2.0 * m;
        let aa = m * (b - m) * x / ((a + m2 - 1.0) * (a + m2));
        d = 1.0 + aa * d;
        if d.abs() < tiny {
            d = tiny;
        }
        c = 1.0 + aa / c;
        if c.abs() < tiny {
            c = tiny;
        }
        d = 1.0 / d;
        h *= d * c;
        let aa = -(a + m) * (a + b + m) * x / ((a + m2) * (a + m2 + 1.0));
        d = 1.0 + aa * d;
        if d.abs() < tiny {
            d = tiny;
        }
        c = 1.0 + aa / c;
        if c.abs() < tiny {
            c = tiny;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < 1e-15 {
            break;
        }
    }
    h
}

/// Regularized incomplete beta I_x(a, b).
fn incomplete_beta(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let front =
        (ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * (1.0 - x).ln()).exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        front * beta_cf(a, b, x) / a
    } else {
        1.0 - front * beta_cf(b, a, 1.0 - x) / b
    }
}

/// Student t CDF with `df` degrees of freedom.
pub fn t_cdf(t: f64, df: f64) -> f64 {
    let x = df / (df + t * t);
    let tail = 0.5 * incomplete_beta(df / 2.0, 0.5, x);
    if t >= 0.0 { 1.0 - tail } else { tail }
}

/// Upper quantile: P(T <= q) = p, by bisection on the CDF.
pub fn t_quantile(p: f64, df: f64) -> Result<f64> {
    if !(0.5..1.0).contains(&p) || !df.is_finite() || df < 1.0 {
        return Err("t quantile needs 0.5 <= p < 1 and df >= 1".into());
    }
    let (mut lo, mut hi) = (0.0, 1.0);
    while t_cdf(hi, df) < p {
        hi *= 2.0;
        if hi > 1e12 {
            return Err("t quantile did not bracket".into());
        }
    }
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        if t_cdf(mid, df) < p {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(0.5 * (lo + hi))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Conclusion {
    /// No test possible; the reason is stated.
    Inconclusive { reason: String },
    /// One-sided lower confidence bound for the mean at level 1 - alpha.
    Bound {
        n: usize,
        mean: f64,
        standard_error: f64,
        quantile: f64,
        lower: f64,
        /// H0: mean <= 0 rejected (lower > 0).
        reject_nonpositive: bool,
    },
}

impl Conclusion {
    pub fn rejects_nonpositive(&self) -> bool {
        matches!(
            self,
            Conclusion::Bound {
                reject_nonpositive: true,
                ..
            }
        )
    }
}

/// One-sided t lower bound for the mean of i.i.d. samples.
pub fn lower_bound(values: &[f64], alpha: f64) -> Result<Conclusion> {
    if !(0.0..0.5).contains(&alpha) || alpha == 0.0 {
        return Err("alpha must be in (0, 0.5)".into());
    }
    let s = summarize(values)?;
    let Some(se) = s.standard_error else {
        return Ok(Conclusion::Inconclusive {
            reason: "fewer than two independent samples".into(),
        });
    };
    if se == 0.0 {
        return Ok(Conclusion::Inconclusive {
            reason: "zero sample variance: samples are duplicates, not evidence".into(),
        });
    }
    let quantile = t_quantile(1.0 - alpha, (s.n - 1) as f64)?;
    let lower = s.mean - quantile * se;
    Ok(Conclusion::Bound {
        n: s.n,
        mean: s.mean,
        standard_error: se,
        quantile,
        lower,
        reject_nonpositive: lower > 0.0,
    })
}

/// Paired differences `a[i] - b[i]` (same seeds), then [`lower_bound`].
pub fn paired_lower_bound(a: &[f64], b: &[f64], alpha: f64) -> Result<Conclusion> {
    if a.len() != b.len() {
        return Err("paired samples need equal length".into());
    }
    let d: Vec<f64> = a.iter().zip(b).map(|(x, y)| x - y).collect();
    lower_bound(&d, alpha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::joint::numeric::Random;

    #[test]
    fn t_quantiles_match_tables() {
        for (df, q) in [
            (1.0, 6.314),
            (2.0, 2.920),
            (4.0, 2.132),
            (9.0, 1.833),
            (29.0, 1.699),
            (1000.0, 1.646),
        ] {
            let x = t_quantile(0.95, df).unwrap();
            assert!((x - q).abs() < 1e-3, "df {df}: {x}");
        }
        assert!((t_quantile(0.975, 10.0).unwrap() - 2.228).abs() < 1e-3);
    }

    #[test]
    fn one_or_identical_samples_never_reject() {
        assert!(!lower_bound(&[0.01], 0.05).unwrap().rejects_nonpositive());
        assert!(matches!(
            lower_bound(&[0.01], 0.05).unwrap(),
            Conclusion::Inconclusive { .. }
        ));
        assert!(
            !lower_bound(&[3.0; 100], 0.05)
                .unwrap()
                .rejects_nonpositive()
        );
        assert!(
            lower_bound(&[1.0, 2.0, 3.0], 0.05)
                .unwrap()
                .rejects_nonpositive()
        );
    }

    #[test]
    fn standard_error_is_sample_sd_over_root_n() {
        let s = summarize(&[1.0, 2.0, 3.0, 4.0]).unwrap();
        assert!((s.sd.unwrap() - (5.0f64 / 3.0).sqrt()).abs() < 1e-12);
        assert!((s.standard_error.unwrap() - (5.0f64 / 12.0).sqrt()).abs() < 1e-12);
        assert_eq!(summarize(&[1.0]).unwrap().standard_error, None);
    }

    /// Under H0 (mean 0, normal data) the test rejects about 5% of the time
    /// even at n = 3, where the normal quantile would reject about 12%.
    #[test]
    fn size_is_nominal_at_small_n() {
        let mut rng = Random::new(1);
        let normal = |rng: &mut Random| {
            let (u, v) = (rng.uniform(), rng.uniform());
            (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
        };
        let trials = 40_000;
        let mut rejects = 0;
        for _ in 0..trials {
            let x: Vec<f64> = (0..3).map(|_| normal(&mut rng)).collect();
            if lower_bound(&x, 0.05).unwrap().rejects_nonpositive() {
                rejects += 1;
            }
        }
        let rate = rejects as f64 / trials as f64;
        assert!((rate - 0.05).abs() < 0.006, "{rate}");
    }

    #[test]
    fn paired_differences() {
        let a = [3.0, 4.0, 5.5, 6.0];
        let b = [1.0, 2.5, 3.0, 4.0];
        assert!(
            paired_lower_bound(&a, &b, 0.05)
                .unwrap()
                .rejects_nonpositive()
        );
        assert!(matches!(
            paired_lower_bound(&a, &a, 0.05).unwrap(),
            Conclusion::Inconclusive { .. }
        ));
        assert!(
            !paired_lower_bound(&a, &a, 0.05)
                .unwrap()
                .rejects_nonpositive()
        );
    }
}
