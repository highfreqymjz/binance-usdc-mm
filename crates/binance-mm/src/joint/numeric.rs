use binance_protocol::Result;
use serde::{Deserialize, Serialize};

/// Reproducible SplitMix64 stream. Independent seeds, not adjacent portions of a
/// selected search stream, are used for held-out evaluation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Random {
    state: u64,
}
impl Random {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }
    pub fn uniform(&mut self) -> f64 {
        self.state = self.state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^= z >> 31;
        ((z >> 12) as f64 + 0.5) / 4503599627370496.0
    }
    pub fn categorical(&mut self, weights: &[f64]) -> Result<usize> {
        let sum = positive_mass(weights)?;
        let mut u = self.uniform() * sum;
        for (i, w) in weights.iter().enumerate() {
            super::compute::checkpoint()?;
            u -= w;
            if u < 0.0 {
                return Ok(i);
            }
        }
        weights
            .iter()
            .rposition(|w| *w > 0.0)
            .ok_or("empty categorical law".into())
    }
    pub fn exponential(&mut self, rate: f64) -> Result<f64> {
        if !rate.is_finite() || rate <= 0.0 {
            return Err("invalid exponential rate".into());
        }
        Ok(-self.uniform().ln() / rate)
    }
}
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
        super::compute::checkpoint()?;
        let before = best;
        for j in 0..x.len() {
            super::compute::checkpoint()?;
            for sign in [-1.0, 1.0] {
                super::compute::checkpoint()?;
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

/// Collatz-Wielandt certificate with a strictly positive witness. Unlike a row
/// sum test, this accepts stable nonsymmetric kernels whose row sums exceed one.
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
    let mut witness = vec![1.0; n];
    for _ in 0..iterations {
        super::compute::checkpoint()?;
        let product: Vec<f64> = matrix
            .iter()
            .map(|r| r.iter().zip(&witness).map(|(a, b)| a * b).sum())
            .collect();
        let bound = product
            .iter()
            .zip(&witness)
            .map(|(a, b)| a / b)
            .fold(0.0, f64::max);
        if bound.is_finite() && bound < 1.0 - margin {
            return Ok((bound, witness));
        }
        witness = product.iter().map(|v| 1.0 + v).collect();
        if witness.iter().any(|v| !v.is_finite()) {
            break;
        }
    }
    Err("common kernel stability not certified within budget".into())
}
