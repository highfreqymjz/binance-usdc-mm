use crate::Result;
use serde::{Deserialize, Serialize};

/// Sum positive mass in iteration order, without collecting them.
pub(crate) fn positive_mass_of(xs: impl Iterator<Item = f64>) -> Result<f64> {
    let mut z = 0.0;
    for x in xs {
        if !x.is_finite() || x < 0.0 { return Err("invalid probability mass".into()); }
        z += x;
    }
    if !z.is_finite() || z <= 0.0 {
        return Err("invalid probability mass".into());
    }
    Ok(z)
}
pub fn sigmoid(x: f64) -> f64 {
    sigmoid_pair(x).0
}

/// Compute σ(x) and σ(−x) from one exponential. Subtraction from one
/// loses the small tail entirely once the positive sigmoid rounds to one.
#[inline]
pub(super) fn sigmoid_pair(x: f64) -> (f64, f64) {
    let e = (-x.abs()).exp();
    let d = 1.0 + e;
    if x >= 0.0 { (1.0 / d, e / d) } else { (e / d, 1.0 / d) }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fit {
    pub parameters: Vec<f64>,
    pub objective: f64,
    pub evaluations: usize,
    pub termination: Termination,
}
/// Why a search ended. A search stopped early returns its best point, a
/// valid law like any other, marked as not converged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Termination {
    /// Full projected Fisher gain is below the objective's summation resolution.
    Converged,
    /// The caller's time budget ran out.
    Deadline,
    /// A resource other than CPU was refused (memory).
    ResourceRefused,
    /// An improved law exists but no further resolvable step was found.
    Stalled,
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

/// Reusable storage for Collatz-Wielandt stability certificates of one
/// nonnegative matrix at a time, and the record of the last matrix it
/// certified incrementally.
///
/// A certificate is a strictly positive binary64 witness w with
/// B w <= bound w < (1-margin) w. Every dot product and ratio of that test is
/// enclosed upward and 1-margin downward, so acceptance proves the inequality
/// in real arithmetic for the supplied matrix, even next to criticality. The
/// witness search itself need not be exact: any positive witness suffices.
///
/// For two channels, try the explicit positive witness first. Otherwise
/// certify with sequential and binary Neumann sums under the term limit.
/// Online proposals reuse the initial witness and must prove contraction
/// against it on every new integrated matrix, including after recovery.
#[derive(Debug, Clone, Default)]
pub struct StabilityWorkspace {
    order: usize,
    /// Row major n×n.
    matrix: Vec<f64>,
    witness: Vec<f64>,
    /// Upper enclosure of `matrix · witness` from the last test.
    product: Vec<f64>,
    /// B^a for the partial sum in `witness`, and scratch for its products.
    power: Vec<f64>,
    scratch: Vec<f64>,
    shifted: Vec<f64>,
}

impl StabilityWorkspace {
    pub(super) fn into_witness(self) -> Vec<f64> { self.witness }

    /// The row-major n×n matrix of the next certificate, zeroed, to fill.
    pub fn matrix_mut(&mut self, order: usize) -> &mut [f64] {
        self.order = order;
        self.matrix.clear();
        self.matrix.resize(order * order, 0.0);
        &mut self.matrix
    }

    fn threshold(&self, margin: f64, terms: usize) -> Result<f64> {
        let n = self.order;
        if n == 0
            || terms == 0
            || !margin.is_finite()
            || !(0.0..1.0).contains(&margin)
            || self.matrix.len() != n * n
            || self.matrix.iter().any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err("invalid common dominating kernel".into());
        }
        Ok(if margin == 0.0 {
            1.0
        } else {
            (1.0 - margin).next_down()
        })
    }

    /// Upper enclosure of max_i (B w)_i / w_i for the stored witness.
    fn enclose(&mut self) -> Result<f64> {
        let n = self.order;
        self.product.clear();
        for row in self.matrix.chunks_exact(n) {
            self.product.push(row.iter().zip(&self.witness).try_fold(0.0, |sum, (&a, &b)| {
                nonnegative_add_upper(sum, nonnegative_product_upper(a, b)?)
            })?);
        }
        Ok(self
            .product
            .iter()
            .zip(&self.witness)
            .map(|(a, b)| if *a == 0.0 { 0.0 } else { (a / b).next_up() })
            .fold(0.0, f64::max))
    }

    fn sequential(&mut self, threshold: f64, terms: usize) -> Result<f64> {
        self.witness.clear();
        self.witness.resize(self.order, 1.0);
        for _ in 0..terms {
            let bound = self.enclose()?;
            if bound.is_finite() && bound < threshold {
                return Ok(bound);
            }
            for (witness, product) in self.witness.iter_mut().zip(&self.product) {
                *witness = 1.0 + product;
            }
            if self.witness.iter().any(|v| !v.is_finite()) {
                break;
            }
        }
        Err("common kernel stability not certified within budget".into())
    }

    /// `out = a · b` for row-major n×n matrices.
    fn multiply(n: usize, a: &[f64], b: &[f64], out: &mut Vec<f64>) {
        out.clear();
        out.resize(n * n, 0.0);
        for (a_row, out_row) in a.chunks_exact(n).zip(out.chunks_exact_mut(n)) {
            for (&coefficient, b_row) in a_row.iter().zip(b.chunks_exact(n)) {
                if coefficient != 0.0 {
                    for (value, &entry) in out_row.iter_mut().zip(b_row) {
                        *value += coefficient * entry;
                    }
                }
            }
        }
    }

    fn binary(&mut self, threshold: f64, terms: usize) -> Result<f64> {
        let n = self.order;
        let refused = || Err("common kernel stability not certified within budget".into());
        // a = 1: S(1) = 1 and B^1.
        self.witness.clear();
        self.witness.resize(n, 1.0);
        self.power.clone_from(&self.matrix);
        let bound = self.enclose()?;
        if bound.is_finite() && bound < threshold {
            return Ok(bound);
        }
        for bit in (0..terms.ilog2()).rev() {
            // S(2a) = S(a) + B^a S(a), B^{2a} = (B^a)^2.
            self.shifted.clear();
            for row in self.power.chunks_exact(n) {
                self.shifted.push(row.iter().zip(&self.witness).map(|(a, b)| a * b).sum::<f64>());
            }
            for (witness, shifted) in self.witness.iter_mut().zip(&self.shifted) {
                *witness += shifted;
            }
            Self::multiply(n, &self.power, &self.power, &mut self.scratch);
            std::mem::swap(&mut self.power, &mut self.scratch);
            if self.witness.iter().chain(&self.power).any(|v| !v.is_finite()) {
                return refused();
            }
            let bound = self.enclose()?;
            if bound.is_finite() && bound < threshold {
                return Ok(bound);
            }
            if terms >> bit & 1 == 1 {
                // S(a+1) = 1 + B S(a), B^{a+1} = B^a B.
                for (witness, product) in self.witness.iter_mut().zip(&self.product) {
                    *witness = 1.0 + product;
                }
                Self::multiply(n, &self.power, &self.matrix, &mut self.scratch);
                std::mem::swap(&mut self.power, &mut self.scratch);
                if self.witness.iter().chain(&self.power).any(|v| !v.is_finite()) {
                    return refused();
                }
                let bound = self.enclose()?;
                if bound.is_finite() && bound < threshold {
                    return Ok(bound);
                }
            }
        }
        refused()
    }

    /// Certify the stored matrix; `witness` holds the witness on acceptance.
    pub fn certify(&mut self, margin: f64, terms: usize) -> Result<f64> {
        let threshold = self.threshold(margin, terms)?;
        // For a two-channel fit, (tI-B)^(-1) 1 is proportional to
        // [t-d+b, t-a+c]. Check the actual witness with outward rounding.
        // Reject only a proven nonpositive principal minor. Ambiguous
        // rounding falls through to the original certificate search.
        if let [a, b, c, d] = self.matrix[..] {
            if a >= threshold || d >= threshold
                || (b * c).next_down() >= ((threshold - a).next_up() * (threshold - d).next_up()).next_up()
            {
                return Err("common kernel stability not certified within budget".into());
            }
            let witness = [threshold - d + b, threshold - a + c];
            if witness.iter().all(|&w| w.is_finite() && w > 0.0) {
                self.witness.clear();
                self.witness.extend(witness);
                if let Ok(bound) = self.enclose() && bound < threshold {
                    return Ok(bound);
                }
            }
        }
        match self.sequential(threshold, terms) {
            Ok(bound) => Ok(bound),
            Err(reason) => self.binary(threshold, terms).map_err(|_| reason),
        }
    }

    /// Every accepted update of a live basis contracts in the same norm.
    pub(super) fn check_witness(&mut self, weights: &[f64]) -> Result<()> {
        if weights.len() != self.order || weights.iter().any(|w| !w.is_finite() || *w <= 0.) {
            return Err("invalid common stability weights".into());
        }
        self.witness.clear();
        self.witness.extend_from_slice(weights);
        if self.enclose()? >= 1. { return Err("common stability witness refused update".into()); }
        Ok(())
    }
}

/// `StabilityWorkspace::certify` of a matrix given by rows: the bound and
/// the witness of its certificate.
pub fn stability_certificate(
    matrix: &[Vec<f64>],
    margin: f64,
    iterations: usize,
) -> Result<(f64, Vec<f64>)> {
    let n = matrix.len();
    if matrix.iter().any(|row| row.len() != n) {
        return Err("invalid common dominating kernel".into());
    }
    let mut workspace = StabilityWorkspace::default();
    for (target, row) in workspace.matrix_mut(n).chunks_exact_mut(n.max(1)).zip(matrix) {
        target.copy_from_slice(row);
    }
    let bound = workspace.certify(margin, iterations)?;
    Ok((bound, workspace.witness))
}

#[test]
fn sigmoid_preserves_both_tails_and_curvature_sign() {
    for x in [0.0_f64, 1., 40., 152.0625, 700.] {
        let (p, q) = sigmoid_pair(x);
        assert_eq!(sigmoid_pair(-x), (q, p));
        let e = (-x).exp();
        let reference = e / (1. + e).powi(2);
        assert!((p * q / reference - 1.).abs() <= 4. * f64::EPSILON);
        if x > 0. {
            assert!(p * q * (q - p) < 0.);
        }
    }
}
