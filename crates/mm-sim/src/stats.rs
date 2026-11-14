//! Small-sample statistics for path outcomes.
//!
//! Paths use independent seeds, so path outcomes are i.i.d. draws and the
//! effective sample size is the number of paths. One-sided lower bounds use
//! the Student t quantile with n - 1 degrees of freedom and Hall's (1992)
//! skewness correction of the studentized mean, so that the bound is not
//! inflated by the left skew typical of market-making P&L (many small gains,
//! rare large losses). The level is exact only for normal data; for skewed
//! data it is approximate. Under H0 with skewness -2 (mean-zero 1 - Exp(1))
//! and alpha = 0.05 the false-rejection rate is 12.8% at n = 5, 9.4% at
//! n = 10, 7.2% at n = 20 and 6.0% at n = 40 (4e6 samples each, standard
//! error under 0.02 points; an earlier independent simulation gave the
//! plain t bound 16%, 13%, 11%, 9%). The correction is weaker deeper in the
//! tail: at the runner's per-bound Bonferroni level 0.05 / 187 (2.7e-4)
//! the rate is 3.43 times nominal at n = 40, 1.68 at n = 100 and 1.26 at
//! n = 200 (standard errors 0.015, 0.013 and 0.013 at the 6e7, 4e7 and
//! 3e7 samples of `size_table`; an independent simulation at 1.8e8
//! samples gave 3.437, 1.687, 1.262 and this code at three times the
//! samples 3.432, 1.678, 1.258, each +- 0.013 at most); at the earlier
//! level 0.05 / 153 it is 3.25, 1.64 and 1.25 (standard errors 0.013,
//! 0.011, 0.011; the two larger runs gave 3.255, 1.641, 1.250 and 3.249,
//! 1.637, 1.242). At its default samples and fixed seeds `size_table`
//! measures 3.405, 1.678, 1.281 and 3.223, 1.637, 1.258, each within 2.1
//! standard errors of the larger runs quoted here. The test
//! `size_table` (ignored by default) reproduces every number here. So the
//! runner defaults to 200 paths and states the inflation it implies.
//!
//! Not valid for rare large losses. Take a path that gains 1 with
//! probability 0.95 and loses 19 with 0.05 (mean zero), n = 40. In the pure
//! two-point law, 0.95^40 = 12.85% of samples (12.87% measured) hold no loss: all their
//! values are equal, the variance is zero and no conclusion is drawn (see
//! below); every other sample has a large loss and strong left skew, and
//! none rejects, so the rate is 0 (1e7 samples). Add N(0, 0.3^2) noise, as
//! real P&L has, and the no-loss samples have a small variance and skewness
//! near zero: the correction does nothing, and they reject. The rate is
//! then 12.87% at nominal 5% (2.57x) and 12.84% at nominal 5e-4 (257x;
//! 1e7 samples each). Short simulated sessions rarely draw such tail
//! events, so a positive lower bound says nothing about them: the worst
//! path, the calibrated path loss limit and the stress scenarios do. With
//! fewer than two samples, or zero sample variance (which means duplicated
//! paths, not certainty), no conclusion is drawn. Several bounds read together need a family-wise
//! level (see `experiment::per_test_alpha`).

use mm_core::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub n: usize,
    pub mean: f64,
    /// Sample standard deviation (n - 1 denominator); None for n < 2.
    pub sd: Option<f64>,
    /// sd / sqrt(n); None for n < 2.
    pub standard_error: Option<f64>,
    /// Sample skewness m3 / sd^3 with m3 the mean cubed deviation; None for
    /// n < 3 or zero variance.
    pub skewness: Option<f64>,
}

pub fn summarize(values: &[f64]) -> Result<Summary> {
    if values.is_empty() || values.iter().any(|v| !v.is_finite()) {
        return Err("summary needs finite samples".into());
    }
    let n = values.len();
    let (mean, sd, se) = if n >= 2 {
        // Share the core's i.i.d. sample estimate; this module adds only the
        // path-specific skew and one-sided bound calculations below.
        let estimate = mm_core::joint::statistics::estimate(values)?;
        (
            estimate.mean,
            Some(estimate.standard_error * (n as f64).sqrt()),
            Some(estimate.standard_error),
        )
    } else {
        (values[0], None, None)
    };
    let skewness = match sd {
        Some(sd) if n >= 3 && sd > 0.0 => {
            let m3 = values.iter().map(|v| (v - mean).powi(3)).sum::<f64>() / n as f64;
            Some(m3 / sd.powi(3))
        }
        _ => None,
    };
    Ok(Summary {
        n,
        mean,
        sd,
        standard_error: se,
        skewness,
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
    /// One-sided lower confidence bound for the mean at approximate level
    /// 1 - alpha (skewness-corrected t; exact for normal data).
    Bound {
        n: usize,
        mean: f64,
        standard_error: f64,
        /// Sample skewness used by the correction (0 for n < 3).
        skewness: f64,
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

/// Inverse of Hall's transformation `T(u) = u + g u^2 / 3 + g^2 u^3 / 27 +
/// g / (6 n)` of the studentized mean `u = (mean - mu) / sd`. `T` is
/// increasing (its derivative is `(1 + g u / 3)^2`), and
/// `T(u) = ((1 + g u / 3)^3 - 1) / g + g / (6 n)`, so the inverse is closed.
fn hall_inverse(y: f64, g: f64, n: f64) -> f64 {
    if g.abs() < 1e-9 {
        return y;
    }
    3.0 / g * ((1.0 + g * (y - g / (6.0 * n))).cbrt() - 1.0)
}

/// One-sided lower bound for the mean of i.i.d. samples: the mu solving
/// `sqrt(n) T((mean - mu) / sd) = t_{1-alpha, n-1}` (Hall 1992), which is
/// the plain t bound when the sample skewness is zero.
pub fn lower_bound(values: &[f64], alpha: f64) -> Result<Conclusion> {
    if !(0.0..0.5).contains(&alpha) || alpha == 0.0 {
        return Err("alpha must be in (0, 0.5)".into());
    }
    let s = summarize(values)?;
    if s.n < 2 {
        return Ok(Conclusion::Inconclusive {
            reason: "fewer than two independent samples".into(),
        });
    }
    let quantile = t_quantile(1.0 - alpha, (s.n - 1) as f64)?;
    bound_from(s, quantile)
}

/// The bound for a summary given the t quantile `t_{1-alpha, n-1}`.
fn bound_from(s: Summary, quantile: f64) -> Result<Conclusion> {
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
    let sd = s.sd.ok_or("missing sd")?;
    let n = s.n as f64;
    let skewness = s.skewness.unwrap_or(0.0);
    let lower = s.mean - sd * hall_inverse(quantile / n.sqrt(), skewness, n);
    if !lower.is_finite() {
        return Err("lower bound is not finite".into());
    }
    Ok(Conclusion::Bound {
        n: s.n,
        mean: s.mean,
        standard_error: se,
        skewness,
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

    /// Market-making P&L is typically left-skewed (many small gains, rare
    /// large losses). Under H0 with mean-zero data 1 - Exp(1) (skewness -2)
    /// the plain t bound rejects about 11% of the time at n = 20 (an
    /// independent Python simulation gave 10.9%); the skewness-corrected
    /// bound must stay well below that (the same simulation gave 7.2%).
    /// Right-skewed data must not be pushed above the nominal level either.
    #[test]
    fn size_under_left_skew_is_closer_to_nominal() {
        let mut rng = Random::new(7);
        let trials = 20_000;
        let rate = |rng: &mut Random, sign: f64| {
            let mut rejects = 0;
            for _ in 0..trials {
                let x: Vec<f64> = (0..20)
                    .map(|_| sign * (1.0 - rng.exponential(1.0).unwrap()))
                    .collect();
                if lower_bound(&x, 0.05).unwrap().rejects_nonpositive() {
                    rejects += 1;
                }
            }
            rejects as f64 / trials as f64
        };
        let left = rate(&mut rng, 1.0);
        assert!(left < 0.08, "left-skewed size {left}");
        let right = rate(&mut rng, -1.0);
        assert!(right < 0.05, "right-skewed size {right}");
        let c = lower_bound(&[1.0, 1.0, 1.0, 1.0, -4.0], 0.05).unwrap();
        let Conclusion::Bound { skewness, .. } = c else {
            panic!("{c:?}")
        };
        assert!(skewness < -1.0, "{skewness}");
    }

    /// Rejection rate of the bound under H0 at level `alpha` with `n`
    /// samples from `draw` (mean zero), over `trials` samples.
    fn size(
        n: usize,
        alpha: f64,
        trials: usize,
        seed: u64,
        draw: impl Fn(&mut Random) -> f64,
    ) -> f64 {
        let q = t_quantile(1.0 - alpha, (n - 1) as f64).unwrap();
        let mut rng = Random::new(seed);
        let mut rejects = 0;
        let mut x = vec![0.0; n];
        for _ in 0..trials {
            for v in x.iter_mut() {
                *v = draw(&mut rng);
            }
            if bound_from(summarize(&x).unwrap(), q)
                .unwrap()
                .rejects_nonpositive()
            {
                rejects += 1;
            }
        }
        rejects as f64 / trials as f64
    }

    fn left_skewed(rng: &mut Random) -> f64 {
        1.0 - rng.exponential(1.0).unwrap()
    }

    /// The runner reads every bound at the Bonferroni level 0.05 / 187.
    /// At that tail level the skewness correction is not enough for few
    /// paths: under H0 with skewness -2 the rate at n = 40 is 3.43 +- 0.015
    /// times nominal (`size_table`, 6e7 samples), so 187 bounds could give
    /// up to about 17% family-wise, not 5%. At n = 200 it is 1.26 +- 0.013
    /// (3e7 samples), about 6.3% family-wise. The runner's default path
    /// count is 200.
    #[test]
    fn size_at_the_family_level_needs_many_paths() {
        let alpha = 0.05 / 187.0;
        let few = size(40, alpha, 120_000, 11, left_skewed);
        assert!(few > 2.0 * alpha, "n = 40: {few} vs {alpha}");
        let many = size(
            crate::experiment::DEFAULT_PATHS,
            alpha,
            300_000,
            12,
            left_skewed,
        );
        assert!(many < 1.6 * alpha, "n = 200: {many} vs {alpha}");
        const { assert!(crate::experiment::DEFAULT_PATHS >= 200) };
    }

    /// Rare large losses: each path gains 1 with probability 0.95 and
    /// loses 19 with probability 0.05, plus N(0, 0.3^2) noise, mean zero.
    /// A sample of 40 holds no large loss with probability 0.95^40 =
    /// 12.85%; its skewness is then near zero and the correction does
    /// nothing, so the nominal 5% bound rejects 12.87% of the time
    /// (`size_table`, 1e7 samples; an independent simulation gave 12.9%),
    /// and the nominal 5e-4 bound 12.84%. The bound is not valid for such
    /// P&L; only the worst path, the loss limit and the stress scenarios
    /// speak to it.
    #[test]
    fn rare_large_losses_defeat_the_bound() {
        let rate = size(40, 0.05, 20_000, 13, two_point_noisy);
        assert!(rate > 0.1, "{rate}");
        let deep = size(40, 5e-4, 20_000, 14, two_point_noisy);
        assert!(deep > 0.1, "{deep}");
    }

    /// Without the noise the same law never rejects: a sample with no loss
    /// has forty equal values, zero variance and no conclusion (12.85% of
    /// samples, 0.95^40), and a sample with a loss is strongly left-skewed.
    /// So the documented failure needs the noise; the pure law shows the
    /// zero-variance rule instead.
    #[test]
    fn the_pure_two_point_law_is_inconclusive_not_rejected() {
        let (rejects, flat, total) = size_parallel(40, 0.05, 2, 20_000, 15, two_point);
        assert_eq!(rejects, 0);
        let share = flat as f64 / total as f64;
        let expected = 0.95f64.powi(40);
        let se = (expected * (1.0 - expected) / total as f64).sqrt();
        assert!((share - expected).abs() < 4.0 * se, "{share} vs {expected}");
        let none = [1.0; 40];
        assert!(matches!(
            lower_bound(&none, 0.05).unwrap(),
            Conclusion::Inconclusive { .. }
        ));
    }

    /// Rejections and zero-variance samples under H0 at level `alpha` with
    /// `n` samples from `draw`, over `threads x per_thread` samples run in
    /// parallel, each thread on its own seed: (rejections, zero-variance
    /// samples, total).
    fn size_parallel(
        n: usize,
        alpha: f64,
        threads: u64,
        per_thread: usize,
        seed: u64,
        draw: fn(&mut Random) -> f64,
    ) -> (u64, u64, u64) {
        let q = t_quantile(1.0 - alpha, (n - 1) as f64).unwrap();
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                std::thread::spawn(move || {
                    let mut rng = Random::new(
                        (seed ^ (t + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
                            .wrapping_mul(0xbf58_476d_1ce4_e5b9),
                    );
                    let (mut rejects, mut flat) = (0u64, 0u64);
                    let mut x = vec![0.0; n];
                    for _ in 0..per_thread {
                        for v in x.iter_mut() {
                            *v = draw(&mut rng);
                        }
                        match bound_from(summarize(&x).unwrap(), q).unwrap() {
                            Conclusion::Bound {
                                reject_nonpositive, ..
                            } => rejects += u64::from(reject_nonpositive),
                            Conclusion::Inconclusive { .. } => flat += 1,
                        }
                    }
                    (rejects, flat)
                })
            })
            .collect();
        let (mut r, mut f) = (0, 0);
        for h in handles {
            let (a, b) = h.join().unwrap();
            r += a;
            f += b;
        }
        (r, f, threads * per_thread as u64)
    }

    fn two_point(rng: &mut Random) -> f64 {
        if rng.uniform() < 0.05 { -19.0 } else { 1.0 }
    }

    fn two_point_noisy(rng: &mut Random) -> f64 {
        let (u, v) = (rng.uniform(), rng.uniform());
        let noise = 0.3 * (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos();
        two_point(rng) + noise
    }

    /// The measurements the documentation quotes, with their standard
    /// errors; slow, so ignored by default. Reproduce with
    /// `cargo test --release -p mm-sim --lib -- --ignored --nocapture size_table`
    /// (about a minute on five threads). Each line is checked against the
    /// quoted value within four standard errors; `MM_SIM_SIZE_SCALE`
    /// scales the sample counts and turns the checks off.
    #[test]
    #[ignore]
    fn size_table() {
        let scaled: Option<f64> = std::env::var("MM_SIM_SIZE_SCALE")
            .ok()
            .and_then(|s| s.parse().ok());
        let scale = scaled.unwrap_or(1.0);
        let threads = 5;
        let per = |total: f64| ((total * scale) as usize / threads as usize).max(1);
        let check = |label: &str, rate: f64, total: u64, alpha: f64, quoted: f64| {
            let se = (rate * (1.0 - rate) / total as f64).sqrt();
            let (ratio, ratio_se) = (rate / alpha, se / alpha);
            println!(
                "{label}: rate {rate:.6} +- {se:.6} ({ratio:.3} +- {ratio_se:.3} x nominal) over {total} samples; quoted {quoted}"
            );
            if scaled.is_none() {
                assert!(
                    (ratio - quoted).abs() < 4.0 * ratio_se + 1e-12,
                    "{label}: {ratio} vs quoted {quoted}"
                );
            }
        };
        let left = left_skewed as fn(&mut Random) -> f64;
        // Skewness -2 at the 5% level.
        for (n, quoted, seed) in [
            (5, 0.128, 21),
            (10, 0.094, 22),
            (20, 0.072, 23),
            (40, 0.060, 24),
        ] {
            let (r, _, t) = size_parallel(n, 0.05, threads, per(4e6), seed, left);
            check(
                &format!("skew -2, alpha 0.05, n {n}"),
                r as f64 / t as f64,
                t,
                1.0,
                quoted,
            );
        }
        // Skewness -2 at the runner's level 0.05 / 187 and at 0.05 / 153.
        for (level, quotes) in [(187.0, [3.43, 1.68, 1.26]), (153.0, [3.25, 1.64, 1.25])] {
            let alpha = 0.05 / level;
            for ((n, total), quoted) in [(40, 6e7), (100, 4e7), (200, 3e7)].into_iter().zip(quotes)
            {
                let (r, _, t) = size_parallel(n, alpha, threads, per(total), 31 + n as u64, left);
                check(
                    &format!("skew -2, alpha 0.05/{level}, n {n}"),
                    r as f64 / t as f64,
                    t,
                    alpha,
                    quoted,
                );
            }
        }
        // Rare large losses at n = 40: the pure two-point law and the same
        // with N(0, 0.3^2) noise.
        let (r, f, t) = size_parallel(40, 0.05, threads, per(1e7), 41, two_point);
        println!(
            "two-point, alpha 0.05, n 40: rejections {r} of {t}, zero variance {:.4} (0.95^40 = {:.4})",
            f as f64 / t as f64,
            0.95f64.powi(40)
        );
        assert_eq!(r, 0);
        for (alpha, quoted, seed) in [(0.05, 2.57, 42), (5e-4, 257.0, 43)] {
            let (r, f, t) = size_parallel(40, alpha, threads, per(1e7), seed, two_point_noisy);
            assert_eq!(f, 0);
            check(
                &format!("two-point + noise, alpha {alpha}, n 40"),
                r as f64 / t as f64,
                t,
                alpha,
                quoted,
            );
        }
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
