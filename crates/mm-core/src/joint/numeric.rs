use crate::Result;
use serde::{Deserialize, Serialize};

pub fn positive_mass(xs: &[f64]) -> Result<f64> {
    let z: f64 = xs.iter().sum();
    if xs.is_empty() || xs.iter().any(|x| !x.is_finite() || *x < 0.0) || !z.is_finite() || z <= 0.0
    {
        return Err("invalid probability mass".into());
    }
    Ok(z)
}
pub fn normalize_log(logs: &[f64]) -> Result<(Vec<f64>, f64)> {
    if logs.iter().any(|x| x.is_nan() || *x == f64::INFINITY) {
        return Err("invalid log mass".into());
    }
    let m = logs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !m.is_finite() {
        return Err("observation has zero supported likelihood".into());
    }
    let mut weights: Vec<f64> = logs.iter().map(|x| (x - m).exp()).collect();
    let sum = positive_mass(&weights)?;
    weights.iter_mut().for_each(|w| *w /= sum);
    Ok((weights, m + sum.ln()))
}
pub fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let y = x.exp();
        y / (1.0 + y)
    }
}
pub fn log_add(a: f64, b: f64) -> f64 {
    if a == f64::NEG_INFINITY {
        return b;
    }
    if b == f64::NEG_INFINITY {
        return a;
    }
    let m = a.max(b);
    m + ((a - m).exp() + (b - m).exp()).ln()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FitOptions {
    pub iterations: usize,
    pub initial_step: f64,
    pub parameter_tolerance: f64,
    pub objective_tolerance: f64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fit {
    pub parameters: Vec<f64>,
    pub objective: f64,
    pub evaluations: usize,
    pub converged: bool,
}
/// Derivative-free constrained pattern search; never claims global optimality.
/// Invalid candidates are rejected by the actual model/domain validator.
pub fn minimize(
    start: &[f64],
    options: &FitOptions,
    mut objective: impl FnMut(&[f64]) -> Result<f64>,
) -> Result<Fit> {
    if start.is_empty()
        || start.iter().any(|x| !x.is_finite())
        || options.iterations == 0
        || !options.initial_step.is_finite()
        || options.initial_step <= 0.0
        || !options.parameter_tolerance.is_finite()
        || options.parameter_tolerance <= 0.0
        || !options.objective_tolerance.is_finite()
        || options.objective_tolerance < 0.0
    {
        return Err("invalid fitting contract".into());
    }
    let mut x = start.to_vec();
    let mut best = objective(&x)?;
    if !best.is_finite() {
        return Err("non-finite initial objective".into());
    }
    let mut step = options.initial_step;
    let mut evaluations = 1;
    let mut converged = false;
    for _ in 0..options.iterations {
        let before = best;
        for j in 0..x.len() {
            for sign in [-1.0, 1.0] {
                let mut candidate = x.clone();
                candidate[j] += sign * step;
                evaluations += 1;
                if let Ok(v) = objective(&candidate)
                    && v.is_finite()
                    && v < best
                {
                    x = candidate;
                    best = v;
                }
            }
        }
        if before - best <= options.objective_tolerance {
            step *= 0.5;
        }
        if step <= options.parameter_tolerance {
            converged = true;
            break;
        }
    }
    Ok(Fit {
        parameters: x,
        objective: best,
        evaluations,
        converged,
    })
}

/// Upper enclosure of a sum of nonnegative binary64 operands, including
/// underflow. Exact zero is preserved; a non-finite bound is never a certificate.
pub(crate) fn nonnegative_add_upper(a: f64, b: f64) -> Result<f64> {
    if !a.is_finite() || !b.is_finite() || a < 0.0 || b < 0.0 {
        return Err("invalid nonnegative bound operand".into());
    }
    let value = if a == 0.0 {
        b
    } else if b == 0.0 {
        a
    } else {
        (a + b).next_up()
    };
    if value.is_finite() {
        Ok(value)
    } else {
        Err("nonnegative bound overflow".into())
    }
}

pub(crate) fn nonnegative_product_upper(a: f64, b: f64) -> Result<f64> {
    let value = if a == 0.0 || b == 0.0 {
        0.0
    } else {
        (a * b).next_up()
    };
    if value.is_finite() {
        Ok(value)
    } else {
        Err("nonnegative product bound overflow".into())
    }
}

/// Collatz-Wielandt certificate with a strictly positive binary64 witness.
/// Every dot product and ratio is enclosed upward; 1-margin is enclosed
/// downward. Thus acceptance proves B w <= bound w < (1-margin) w in real
/// arithmetic for the supplied nonnegative matrix, even next to criticality.
/// The witness search itself need not be exact: any positive witness suffices.
pub fn stability_certificate(
    matrix: &[Vec<f64>],
    margin: f64,
    iterations: usize,
) -> Result<(f64, Vec<f64>)> {
    let n = matrix.len();
    if n == 0
        || iterations == 0
        || !margin.is_finite()
        || !(0.0..1.0).contains(&margin)
        || matrix
            .iter()
            .any(|r| r.len() != n || r.iter().any(|v| !v.is_finite() || *v < 0.0))
    {
        return Err("invalid common dominating kernel".into());
    }
    let threshold = if margin == 0.0 {
        1.0
    } else {
        (1.0 - margin).next_down()
    };
    let mut witness = vec![1.0; n];
    for _ in 0..iterations {
        let product: Vec<f64> = matrix
            .iter()
            .map(|r| {
                r.iter().zip(&witness).try_fold(0.0, |sum, (&a, &b)| {
                    nonnegative_add_upper(sum, nonnegative_product_upper(a, b)?)
                })
            })
            .collect::<Result<_>>()?;
        let bound = product
            .iter()
            .zip(&witness)
            .map(|(a, b)| if *a == 0.0 { 0.0 } else { (a / b).next_up() })
            .fold(0.0, f64::max);
        if bound.is_finite() && bound < threshold {
            return Ok((bound, witness));
        }
        witness = product.iter().map(|v| 1.0 + v).collect();
        if witness.iter().any(|v| !v.is_finite()) {
            break;
        }
    }
    Err("common kernel stability not certified within budget".into())
}

#[cfg(test)]
mod stability_tests {
    use super::*;

    #[test]
    fn critical_matrix_cannot_hide_small_positive_coefficients_in_roundoff() {
        // Each exact row sums to 1; sequential nearest rounding loses all
        // four tiny terms and used to certify a strictly subcritical kernel.
        let row = vec![
            1.0 - 2.0_f64.powi(-52),
            2.0_f64.powi(-54),
            2.0_f64.powi(-54),
            2.0_f64.powi(-54),
            2.0_f64.powi(-54),
        ];
        assert!(row.iter().sum::<f64>() < 1.0);
        assert!(stability_certificate(&vec![row; 5], 0.0, 100).is_err());
    }

    #[test]
    fn positive_witness_certifies_nonsymmetric_and_zero_kernels() {
        let (bound, witness) =
            stability_certificate(&[vec![0.0, 2.0], vec![0.2, 0.0]], 0.1, 100).unwrap();
        assert!(bound >= 0.4_f64.sqrt() && bound < 0.9);
        assert!(witness.iter().all(|x| *x > 0.0 && x.is_finite()));
        assert_eq!(stability_certificate(&[vec![0.0]], 0.0, 1).unwrap().0, 0.0);
        assert!(stability_certificate(&[vec![f64::MAX]], 0.0, 2).is_err());
    }

    #[test]
    fn positive_underflow_is_not_erased_from_a_bound() {
        assert_eq!(
            nonnegative_product_upper(f64::from_bits(1), 0.5).unwrap(),
            f64::from_bits(1)
        );
        assert!(nonnegative_add_upper(f64::MAX, f64::MAX).is_err());
    }
}
