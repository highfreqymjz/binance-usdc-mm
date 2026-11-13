//! Independent math review checks. Each fails under a mutation the rest of
//! the default suite let through:
//! - dropping the `g / (6 n)` term of Hall's transformation passed every
//!   test that is not ignored (only the slow `size_table` measures it);
//! - the runner's drawdown and implied-drift lines were not asserted, so
//!   an output that printed no upper bound or no flag passed.

use mm_sim::stats::{Conclusion, lower_bound, summarize, t_quantile};
use std::process::Command;

/// The lower bound is the `mu` solving `sqrt(n) T((mean - mu) / sd) =
/// t_{1-alpha, n-1}` with Hall's `T(u) = u + g u^2 / 3 + g^2 u^3 / 27 +
/// g / (6 n)`, `g` the sample skewness. `T` is written out here term by
/// term, not through the closed inverse the code uses. One sample by
/// hand: 1, 1, 1, 1, -4 has mean 0, sd sqrt(5), g = -12 / 5^1.5, and at
/// 5% (t = 2.13185) the bound is -8.7195; without the `g / (6 n)` term it
/// would be -8.034.
#[test]
fn the_bound_solves_halls_equation_term_by_term() {
    let samples: [&[f64]; 5] = [
        &[1.0, 1.0, 1.0, 1.0, -4.0],
        &[0.3, 0.9, 1.1, 1.4, 0.2, -6.5, 0.8, 1.0],
        &[-1.0, -1.0, -1.0, 5.0, -0.5, 0.2],
        &[2.0, 2.5, 1.5, 2.2, 1.9, 2.1, 2.4, 1.6, 2.0, -3.0, 2.3, 1.8],
        &[0.1, -0.2, 0.05, 0.3, -0.25, 0.0, 0.12],
    ];
    for x in samples {
        for alpha in [0.05, 0.05 / 187.0] {
            let s = summarize(x).unwrap();
            let (n, sd, g) = (s.n as f64, s.sd.unwrap(), s.skewness.unwrap());
            let q = t_quantile(1.0 - alpha, n - 1.0).unwrap();
            let Conclusion::Bound {
                lower,
                quantile,
                skewness,
                ..
            } = lower_bound(x, alpha).unwrap()
            else {
                panic!("no bound for {x:?}")
            };
            assert_eq!((quantile, skewness), (q, g));
            let u = (s.mean - lower) / sd;
            let t = u + g * u * u / 3.0 + g * g * u * u * u / 27.0 + g / (6.0 * n);
            assert!(
                (n.sqrt() * t - q).abs() < 1e-9 * q.max(1.0),
                "{x:?} at {alpha}: sqrt(n) T(u) = {} vs t = {q}",
                n.sqrt() * t
            );
        }
    }
    let Conclusion::Bound { lower, .. } = lower_bound(&[1.0, 1.0, 1.0, 1.0, -4.0], 0.05).unwrap()
    else {
        panic!()
    };
    assert!((lower + 8.7195).abs() < 2e-3, "{lower}");
}

/// Every strategy line of every scenario prints the three drawdown
/// readings, and the upper bound is a number on each (never unknown, never
/// missing): the bound exists for every path. Every scenario prints its
/// exit depth, its implied-drift test with either the flag or "not
/// detected", and the no-trade mid drift; the header quotes the measured
/// deep-tail rates.
#[test]
fn the_output_bounds_every_drawdown_and_states_the_drift_test() {
    let out = Command::new(env!("CARGO_BIN_EXE_mm-sim"))
        .args(["4000", "0", "2", "1"])
        .output()
        .expect("run mm-sim");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    let drawdowns: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains("max peak-to-trough drawdown"))
        .collect();
    assert_eq!(drawdowns.len(), 17 * 4, "{stdout}");
    for l in &drawdowns {
        assert!(l.contains("exact ") && l.contains("lower bound "), "{l}");
        let upper = l.split("upper bound ").nth(1).expect(l);
        let value = upper.split(' ').next().unwrap();
        assert!(value.parse::<f64>().is_ok(), "no upper bound: {l}");
        let lower: f64 = l
            .split("lower bound ")
            .nth(1)
            .and_then(|r| r.split(' ').next())
            .and_then(|v| v.parse().ok())
            .expect(l);
        assert!(value.parse::<f64>().unwrap() >= lower, "{l}");
        assert!(upper.contains("conservative"), "{l}");
    }
    let count = |needle: &str| stdout.lines().filter(|l| l.contains(needle)).count();
    assert_eq!(count("exit depth beyond the window"), 17, "{stdout}");
    assert_eq!(count("  implied drift: "), 17, "{stdout}");
    for l in stdout.lines().filter(|l| l.contains("  implied drift: ")) {
        assert!(
            l.contains("ASYMMETRIC FILLS") != l.contains(": not detected"),
            "{l}"
        );
    }
    assert_eq!(count("mid drift on 2 no-trade paths"), 17, "{stdout}");
    assert!(
        stdout.contains(
            "at 0.05/187 under skewness -2: 3.43x nominal at 40 paths, 1.68x at 100, 1.26x at 200"
        ),
        "{stdout}"
    );
}
