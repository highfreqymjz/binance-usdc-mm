use crate::Result;
use serde::{Deserialize, Serialize};

pub fn positive_mass(xs: &[f64]) -> Result<f64> {
    positive_mass_of(xs.iter().copied())
}
/// `positive_mass` of the values in iteration order, without collecting them.
pub(crate) fn positive_mass_of(xs: impl Iterator<Item = f64>) -> Result<f64> {
    let (mut z, mut empty, mut valid) = (0.0, true, true);
    for x in xs {
        z += x;
        empty = false;
        valid &= x.is_finite() && x >= 0.0;
    }
    if empty || !valid || !z.is_finite() || z <= 0.0 {
        return Err("invalid probability mass".into());
    }
    Ok(z)
}
pub fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let y = x.exp();
        y / (1.0 + y)
    }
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
    /// The step no longer moves any coordinate representably.
    Converged,
    /// The caller's time budget ran out.
    Deadline,
    /// A resource other than CPU was refused (memory).
    ResourceRefused,
}
/// Derivative-free constrained pattern search; never claims global optimality.
/// Invalid candidates are rejected by the actual model/domain validator.
///
/// It runs to the arithmetic's own level or until `stop` (read before every
/// evaluation) ends it. Coordinates are log or logit scales, so the first
/// step is one unit of them (an e-fold of a rate or of an odds). A move is
/// taken only when it lowers the objective by more than its rounding —
/// `objective_resolution` (relative: unit roundoff times the number of
/// terms the objective sums) times its magnitude — so a flat direction
/// stays where the data started it instead of drifting on rounding noise;
/// a sweep that takes no move halves the step, and the search ends once
/// the step no longer moves any coordinate representably (below one unit
/// roundoff of the largest coordinate, at least of one).
pub fn minimize(
    start: &[f64],
    objective_resolution: f64,
    mut stop: impl FnMut() -> Option<Termination>,
    mut objective: impl FnMut(&[f64]) -> Result<f64>,
) -> Result<Fit> {
    if start.is_empty()
        || start.iter().any(|x| !x.is_finite())
        || !(objective_resolution.is_finite() && objective_resolution >= 0.0)
    {
        return Err("invalid fitting contract".into());
    }
    let mut x = start.to_vec();
    let mut best = objective(&x)?;
    if !best.is_finite() {
        return Err("non-finite initial objective".into());
    }
    let mut step = 1.0;
    let mut evaluations = 1;
    let mut origin = x.clone();
    let mut trial = x.clone();
    let termination = 'search: loop {
        origin.copy_from_slice(&x);
        let mut moved = false;
        for j in 0..x.len() {
            for sign in [-1.0, 1.0] {
                if let Some(reason) = stop() {
                    break 'search reason;
                }
                let previous = x[j];
                x[j] += sign * step;
                if x[j] == previous {
                    continue;
                }
                evaluations += 1;
                if let Ok(v) = objective(&x)
                    && v.is_finite()
                    && v < best - objective_resolution * best.abs()
                {
                    best = v;
                    moved = true;
                } else {
                    x[j] = previous;
                }
            }
        }
        if moved {
            // Pattern extension along the accepted sweep. Coupled cap and
            // intercept moves can otherwise crawl along a likelihood ridge
            // for many full sweeps at a fine mesh. Each extension doubles
            // displacement from the sweep origin, and must pass the same
            // full stable-law objective, improvement and resource checks.
            loop {
                if let Some(reason) = stop() {
                    break 'search reason;
                }
                for ((target, value), base) in trial.iter_mut().zip(&x).zip(&origin) {
                    *target = value + (value - base);
                }
                if trial == x || trial.iter().any(|value| !value.is_finite()) {
                    break;
                }
                evaluations += 1;
                let Ok(v) = objective(&trial) else { break };
                if !v.is_finite() || v >= best - objective_resolution * best.abs() {
                    break;
                }
                std::mem::swap(&mut x, &mut trial);
                best = v;
            }
        } else {
            step *= 0.5;
        }
        let scale = x.iter().fold(1.0_f64, |largest, value| largest.max(value.abs()));
        if step <= f64::EPSILON * scale {
            break Termination::Converged;
        }
    };
    Ok(Fit {
        parameters: x,
        objective: best,
        evaluations,
        termination,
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
/// Both searches draw their witnesses from the Neumann partial sums
/// S(a) = sum_{k<a} B^k 1 with at most `terms` terms:
///
/// - `certify` tests S(1), S(2), ... in order (S(a+1) = 1 + B S(a)), then the
///   partial sums of `certify_incremental`. It is the acceptance rule of every
///   published, installed or restored law.
/// - `certify_incremental` tests only the partial sums along the binary
///   expansion of `terms` (S(2a) = S(a) + B^a S(a), then S(a+1) when the next
///   bit is set), ending at the same S(terms): O(n^3 log terms) whether it
///   accepts or refuses. What it accepts `certify` accepts, because `certify`
///   runs this same search on the same matrix.
///
/// A certificate belongs to one matrix under one (margin, terms). The
/// incremental search keeps the last matrix it certified and answers again
/// without work only while a queried matrix equals that matrix entry by
/// entry; any other matrix is searched anew. `certify_as_reference` does the
/// same for `certify` and the reference matrix (the law in force). Nothing
/// else carries a certificate over, so every answer is a function of the
/// queried matrix and the reference alone, whatever was asked before.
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
    certified: Vec<f64>,
    /// (margin bits, terms, bound) of the certificate of `certified`.
    certified_for: Option<(u64, usize, f64)>,
    /// The matrix of the law in force, for `certify_as_reference`, and the
    /// last matrix `certify` accepted there with its (margin bits, terms).
    reference: Vec<f64>,
    certified_reference: Vec<f64>,
    certified_reference_for: Option<(u64, usize)>,
}

impl StabilityWorkspace {
    /// The row-major n×n matrix of the next certificate, zeroed, to fill.
    pub fn matrix_mut(&mut self, order: usize) -> &mut [f64] {
        self.order = order;
        self.matrix.clear();
        self.matrix.resize(order * order, 0.0);
        &mut self.matrix
    }

    /// The row-major n×n matrix of the law in force, zeroed, to fill.
    pub fn reference_mut(&mut self, order: usize) -> &mut [f64] {
        self.reference.clear();
        self.reference.resize(order * order, 0.0);
        &mut self.reference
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

    /// Certify the stored matrix in O(n^3 log terms), or recognise it as the
    /// matrix this workspace certified last under the same margin and terms.
    pub fn certify_incremental(&mut self, margin: f64, terms: usize) -> Result<f64> {
        let threshold = self.threshold(margin, terms)?;
        if let Some((certified_margin, certified_terms, bound)) = self.certified_for
            && certified_margin == margin.to_bits()
            && certified_terms == terms
            && self.certified == self.matrix
        {
            return Ok(bound);
        }
        let bound = self.binary(threshold, terms)?;
        self.certified.clone_from(&self.matrix);
        self.certified_for = Some((margin.to_bits(), terms, bound));
        Ok(bound)
    }
}

impl StabilityWorkspace {
    /// Whether the stored matrix equals the reference matrix entry by entry
    /// and `certify` accepts it. A law in force was accepted by `certify`
    /// (on publication, installation or restoration, or as an accepted
    /// step), so a candidate with its matrix is decided by that same rule;
    /// the sequential search runs once per such matrix.
    pub fn certify_as_reference(&mut self, margin: f64, terms: usize) -> Result<bool> {
        if self.reference != self.matrix {
            return Ok(false);
        }
        if self.certified_reference_for == Some((margin.to_bits(), terms))
            && self.certified_reference == self.matrix
        {
            return Ok(true);
        }
        self.certify(margin, terms)?;
        self.certified_reference.clone_from(&self.matrix);
        self.certified_reference_for = Some((margin.to_bits(), terms));
        Ok(true)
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
