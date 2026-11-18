//! Conditionally Gaussian continuous coordinates of one joint branch (#96).
//!
//! The finite sigma-point lattice multiplies the branch count by 2·(drivers)
//! at every mesh step and can never equal a real received coordinate. For
//! the axes whose flow is a linear SDE (drift affine in those axes only,
//! diffusion independent of them, apart from a variance that depends on its
//! own axis), a branch instead carries the conditional mean in
//! `state.coordinates` and the conditional covariance here.
//!
//! Exact under those assumptions: the mean and covariance over a step
//! (series of the linear moment equations), affine event resets (J P Jᵀ), and
//! conditioning on an exactly received coordinate (Gaussian formula; the
//! predictive log-density is the observation's score). Not exact, and stated
//! as such by the caller: a variance depending on its own axis uses
//! E[q(x)] = q(m) + ½ q″ P at the step start; rates and other nonlinear
//! fields are evaluated at the mean; a bounded coordinate's law is projected
//! on its first two moments.
use super::*;

/// Row-major covariance over `axes` (strictly increasing coordinate axes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchCovariance {
    pub axes: Vec<usize>,
    pub values: Vec<f64>,
}

fn depends(field: &Affine, axes: &[usize]) -> bool {
    axes.iter()
        .any(|a| field.coefficients.get(*a).is_some_and(|v| *v != 0.0))
        || field.nonlinear.iter().any(|term| match term {
            Nonlinear::Product { left, right } => depends(left, axes) || depends(right, axes),
            Nonlinear::Quotient {
                numerator,
                denominator,
            } => depends(numerator, axes) || depends(denominator, axes),
            Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                depends(field, axes)
            }
            Nonlinear::Hazard {
                features, age_axis, ..
            } => axes.contains(age_axis) || features.iter().any(|f| depends(f, axes)),
            Nonlinear::HawkesMark {
                features,
                memory_axes,
                ..
            } => {
                features.iter().any(|f| depends(f, axes))
                    || memory_axes.iter().flatten().any(|m| axes.contains(m))
            }
            // A queue law reads coordinates this module cannot enumerate.
            Nonlinear::Queue { .. } => true,
        })
}

impl BranchCovariance {
    fn k(&self) -> usize {
        self.axes.len()
    }
    pub(super) fn validate(&self, prefix: usize, dimension: usize) -> Result<()> {
        let k = self.k();
        if k == 0
            || self.values.len() != k * k
            || self.axes.windows(2).any(|w| w[0] >= w[1])
            || self.axes.iter().any(|a| *a < prefix || *a >= dimension)
            || self.values.iter().any(|v| !v.is_finite())
            || (0..k).any(|i| self.values[i * k + i] < 0.0)
            || (0..k).any(|i| (0..i).any(|j| self.values[i * k + j] != self.values[j * k + i]))
            || self.values.iter().all(|v| *v == 0.0)
        {
            return Err("invalid joint branch covariance".into());
        }
        Ok(())
    }
    fn variance(&self, axis: usize) -> f64 {
        self.axes
            .iter()
            .position(|a| *a == axis)
            .map_or(0.0, |i| self.values[i * self.k() + i])
    }
    /// The same covariance on a superset of axes.
    pub(super) fn on(&self, axes: &[usize]) -> Vec<f64> {
        let k = axes.len();
        let mut out = vec![0.0; k * k];
        for (i, a) in self.axes.iter().enumerate() {
            for (j, b) in self.axes.iter().enumerate() {
                if let (Some(p), Some(q)) = (
                    axes.iter().position(|x| x == a),
                    axes.iter().position(|x| x == b),
                ) {
                    out[p * k + q] = self.values[i * self.k() + j];
                }
            }
        }
        out
    }
    pub(super) fn finish(axes: Vec<usize>, mut values: Vec<f64>) -> Result<Option<Self>> {
        let k = axes.len();
        for i in 0..k {
            for j in 0..i {
                let v = 0.5 * (values[i * k + j] + values[j * k + i]);
                values[i * k + j] = v;
                values[j * k + i] = v;
            }
            // Rounding of P − XᵀX may leave a tiny negative variance.
            if values[i * k + i] < 0.0 {
                if values[i * k + i] < -1e-9 * (1.0 + values[i * k + i].abs()) {
                    return Err("joint branch covariance lost positivity".into());
                }
                values[i * k + i] = 0.0;
            }
        }
        if values.iter().any(|v| !v.is_finite()) {
            return Err("nonfinite joint branch covariance".into());
        }
        // Drop axes with no variance so a point branch has one representation.
        let keep: Vec<usize> = (0..k).filter(|i| values[i * k + i] > 0.0).collect();
        if keep.is_empty() {
            return Ok(None);
        }
        let mut reduced = Vec::with_capacity(keep.len() * keep.len());
        for i in &keep {
            for j in &keep {
                reduced.push(values[i * k + j]);
            }
        }
        Ok(Some(Self {
            axes: keep.iter().map(|i| axes[*i]).collect(),
            values: reduced,
        }))
    }
}

impl JointBranch {
    /// After `self.state = reset.apply(..)`: the covariance of the affine
    /// image, J P Jᵀ with J the reset's linear part on the Gaussian axes.
    pub(super) fn transform_covariance(&mut self, reset: &Reset) -> Result<()> {
        let Some(cov) = self.covariance.take() else {
            return Ok(());
        };
        let k = cov.k();
        let mut jacobian = vec![0.0; k * k];
        for (i, a) in cov.axes.iter().enumerate() {
            for (j, b) in cov.axes.iter().enumerate() {
                jacobian[i * k + j] = if i == j {
                    *reset.scale.get(*a).ok_or("reset dimension mismatch")?
                } else {
                    0.0
                } + reset
                    .couplings
                    .get(*a)
                    .and_then(|row| row.get(*b))
                    .copied()
                    .unwrap_or(0.0);
            }
        }
        let jp = multiply(&jacobian, &cov.values, k);
        let values = multiply(&jp, &transpose(&jacobian, k), k);
        self.covariance = BranchCovariance::finish(cov.axes, values)?;
        Ok(())
    }

    /// Condition on exactly received coordinates. Axes without variance must
    /// already equal the received value. Returns the predictive log-density
    /// of the Gaussian part (0 for a pure point match), or None when the
    /// branch cannot have produced the receipt.
    pub(super) fn condition_received(
        &mut self,
        received: &[(usize, f64)],
        mark: Option<(usize, f64)>,
    ) -> Result<Option<f64>> {
        let mut gaussian = Vec::new();
        for (axis, value) in received {
            let variance = self.covariance.as_ref().map_or(0.0, |c| c.variance(*axis));
            if variance > 0.0 {
                gaussian.push((*axis, *value));
            } else if self.state.coordinates[*axis] != *value {
                return Ok(None);
            }
        }
        if gaussian.is_empty() {
            return Ok(Some(0.0));
        }
        let cov = self.covariance.take().ok_or("gaussian receipt lost")?;
        let k = cov.k();
        let s: Vec<usize> = gaussian
            .iter()
            .map(|(axis, _)| cov.axes.iter().position(|a| a == axis))
            .collect::<Option<_>>()
            .ok_or("received axis outside the branch covariance")?;
        let n = s.len();
        let mut pss = vec![0.0; n * n];
        for (i, a) in s.iter().enumerate() {
            for (j, b) in s.iter().enumerate() {
                pss[i * n + j] = cov.values[a * k + b];
            }
        }
        let lower = cholesky(&pss, n)?;
        let innovation: Vec<f64> = gaussian
            .iter()
            .map(|(axis, value)| value - self.state.coordinates[*axis])
            .collect();
        let z = forward(&lower, n, &innovation);
        let mut log_density = -0.5 * (n as f64) * (2.0 * std::f64::consts::PI).ln();
        for i in 0..n {
            log_density -= lower[i * n + i].ln() + 0.5 * z[i] * z[i];
        }
        if log_density.is_nan() {
            return Err("nonfinite joint observation density".into());
        }
        // w = P_SS⁻¹ d; mean += P_·S w; P −= XᵀX with X = L⁻¹ P_S·.
        let w = backward(&lower, n, &z);
        let before_mark = mark.map(|(axis, _)| self.state.coordinates[axis]);
        for (i, axis) in cov.axes.iter().enumerate() {
            let shift: f64 = s.iter().zip(&w).map(|(b, w)| cov.values[i * k + b] * w).sum();
            self.state.coordinates[*axis] += shift;
        }
        let mut x = vec![0.0; n * k];
        for column in 0..k {
            let rhs: Vec<f64> = s.iter().map(|a| cov.values[a * k + column]).collect();
            for (row, value) in forward(&lower, n, &rhs).into_iter().enumerate() {
                x[row * k + column] = value;
            }
        }
        let mut values = cov.values.clone();
        for i in 0..k {
            for j in 0..k {
                values[i * k + j] -= (0..n).map(|r| x[r * k + i] * x[r * k + j]).sum::<f64>();
            }
        }
        for a in &s {
            for j in 0..k {
                values[a * k + j] = 0.0;
                values[j * k + a] = 0.0;
            }
        }
        for (axis, value) in &gaussian {
            self.state.coordinates[*axis] = *value;
        }
        if self.state.coordinates.iter().any(|v| !v.is_finite()) {
            return Err("nonfinite conditioned joint coordinate".into());
        }
        // Marked wealth is q·ℓ·mark plus terms independent of the mark path,
        // so its conditional mean moves with the mark's conditional mean.
        if let (Some((axis, sensitivity)), Some(before)) = (mark, before_mark) {
            self.accrued_wealth += sensitivity * (self.state.coordinates[axis] - before);
            if !self.accrued_wealth.is_finite() {
                return Err("nonfinite conditioned joint wealth".into());
            }
        }
        self.covariance = BranchCovariance::finish(cov.axes, values)?;
        Ok(Some(log_density))
    }

    /// Finite predictive outcomes of the coordinates `axes` for the decision
    /// graph: the symmetric cubature of the Gaussian marginal (2·s points,
    /// exact first and second moments), each conditioned as a receipt.
    pub(super) fn observation_outcomes(
        &self,
        axes: &[usize],
        mark: Option<(usize, f64)>,
    ) -> Result<Vec<JointBranch>> {
        let Some(cov) = &self.covariance else {
            return Ok(vec![self.clone()]);
        };
        let k = cov.k();
        let s: Vec<usize> = (0..k)
            .filter(|i| axes.contains(&cov.axes[*i]) && cov.values[i * k + i] > 0.0)
            .collect();
        let n = s.len();
        if n == 0 {
            return Ok(vec![self.clone()]);
        }
        let mut pss = vec![0.0; n * n];
        for (i, a) in s.iter().enumerate() {
            for (j, b) in s.iter().enumerate() {
                pss[i * n + j] = cov.values[a * k + b];
            }
        }
        let lower = cholesky(&pss, n)?;
        let scale = (n as f64).sqrt();
        let mut out = Vec::with_capacity(2 * n);
        for column in 0..n {
            for sign in [-1.0, 1.0] {
                let received: Vec<(usize, f64)> = s
                    .iter()
                    .enumerate()
                    .map(|(row, a)| {
                        (
                            cov.axes[*a],
                            self.state.coordinates[cov.axes[*a]]
                                + sign * scale * lower[row * n + column],
                        )
                    })
                    .collect();
                let mut child = self.clone();
                child.mass = positive_product(child.mass, 1.0 / (2.0 * n as f64))?;
                child
                    .condition_received(&received, mark)?
                    .ok_or("cubature point outside its own Gaussian")?;
                out.push(child);
            }
        }
        Ok(out)
    }
}

/// Coordinates a moment-preserving merge may average: those the flow moves
/// by a self-reverting linear drift (Hawkes memory, book edges, imbalance)
/// or by diffusion. Constant coordinates and clocks (own order prices,
/// resource budgets, ages) are never averaged; branches that differ on them
/// stay separate.
pub(super) fn moment_axes(f: &FlowSpec, prefix: usize) -> Vec<usize> {
    (prefix..f.drift.len())
        .filter(|axis| {
            let drift = &f.drift[*axis];
            let variance = &f.variance[*axis];
            drift.nonlinear.is_empty()
                && (drift.coefficients[*axis] != 0.0
                    || variance.intercept != 0.0
                    || !variance.nonlinear.is_empty()
                    || variance.coefficients.iter().any(|c| *c != 0.0)
                    || f.factors.iter().any(|factor| {
                        factor.loadings.get(*axis).is_some_and(|l| *l != 0.0)
                    }))
        })
        .collect()
}

/// Whether `step` carries this flow's diffusion as an exact conditional
/// Gaussian (never as cubature atoms): every diffusing axis has a drift
/// affine in the diffusing axes only, factor variances do not depend on
/// them, and an axis variance depends on no other diffusing axis.
pub(super) fn flow_is_linear_gaussian(f: &FlowSpec, dimension: usize) -> bool {
    let axes: Vec<usize> = (0..dimension)
        .filter(|axis| {
            let variance = &f.variance[*axis];
            variance.intercept != 0.0
                || !variance.nonlinear.is_empty()
                || variance.coefficients.iter().any(|c| *c != 0.0)
                || f.factors
                    .iter()
                    .any(|factor| factor.loadings.get(*axis).is_some_and(|l| *l != 0.0))
        })
        .collect();
    let outside: Vec<usize> = (0..dimension).filter(|a| !axes.contains(a)).collect();
    axes.iter().all(|a| {
        let drift = &f.drift[*a];
        drift.nonlinear.is_empty() && !depends(drift, &outside)
    }) && f.factors.iter().all(|factor| !depends(&factor.variance, &axes))
        && f.variance.iter().enumerate().all(|(axis, field)| {
            let others: Vec<usize> = axes.iter().copied().filter(|a| *a != axis).collect();
            !depends(field, &others)
        })
}

/// One step of the linear moment equations for `source` under flow `f`, or
/// None when the flow has no diffusion here and the branch has no covariance.
/// Err when a Gaussian branch meets a flow outside the linear-Gaussian class.
pub(super) fn step(
    f: &FlowSpec,
    source: &JointBranch,
    prefix: usize,
    dimension: usize,
    dt: f64,
) -> Result<Option<(Vec<(usize, f64)>, Option<BranchCovariance>)>> {
    let x = &source.state.coordinates;
    let mut diffusing = std::collections::BTreeSet::new();
    for (axis, field) in f.variance.iter().enumerate() {
        if field.intercept == 0.0
            && field.nonlinear.is_empty()
            && field.coefficients.iter().all(|c| *c == 0.0)
        {
            continue;
        }
        if axis < prefix {
            return Err("physical diffusion cannot perturb a posterior simplex coordinate".into());
        }
        diffusing.insert(axis);
    }
    for factor in &f.factors {
        if factor.loadings.len() != dimension || factor.loadings.iter().any(|v| !v.is_finite()) {
            return Err("invalid joint diffusion loading".into());
        }
        if nonnegative_joint(factor.variance.at(x)?)? == 0.0 {
            continue;
        }
        for (axis, loading) in factor.loadings.iter().enumerate() {
            if *loading != 0.0 {
                if axis < prefix {
                    return Err(
                        "physical diffusion cannot perturb a posterior simplex coordinate".into(),
                    );
                }
                diffusing.insert(axis);
            }
        }
    }
    if let Some(cov) = &source.covariance {
        diffusing.extend(cov.axes.iter().copied());
    }
    if diffusing.is_empty() {
        return Ok(None);
    }
    let axes: Vec<usize> = diffusing.into_iter().collect();
    let k = axes.len();
    let outside: Vec<usize> = (0..dimension).filter(|a| !axes.contains(a)).collect();
    let linear = axes.iter().all(|a| {
        let drift = &f.drift[*a];
        drift.nonlinear.is_empty() && !depends(drift, &outside)
    }) && f.factors.iter().all(|factor| !depends(&factor.variance, &axes))
        && f.variance.iter().enumerate().all(|(axis, field)| {
            let others: Vec<usize> = axes.iter().copied().filter(|a| *a != axis).collect();
            !depends(field, &others)
        });
    if !linear {
        return if source.covariance.is_some() {
            Err("Gaussian joint branch entered a flow outside the linear-Gaussian class".into())
        } else {
            Ok(None)
        };
    }
    let mut a = vec![0.0; k * k];
    let mut rate = vec![0.0; k];
    for (i, axis) in axes.iter().enumerate() {
        rate[i] = f.drift[*axis].at(x)?;
        for (j, other) in axes.iter().enumerate() {
            a[i * k + j] = f.drift[*axis].coefficients[*other];
        }
    }
    let prior = source
        .covariance
        .as_ref()
        .map_or_else(|| vec![0.0; k * k], |c| c.on(&axes));
    let mut q = vec![0.0; k * k];
    for (i, axis) in axes.iter().enumerate() {
        let field = &f.variance[*axis];
        let mut variance = nonnegative_joint(field.at(x)?)?;
        if depends(field, &[*axis]) && prior[i * k + i] > 0.0 {
            // E[q(x)] = q(m) + ½ q″ P for a variance quadratic in its own
            // axis (exact for the Jacobi law σ²(1 − x²)); h is a power of 2.
            let h = 1.0 / 1024.0;
            let mut up = x.clone();
            up[*axis] += h;
            let mut down = x.clone();
            down[*axis] -= h;
            let second = (field.at(&up)? + field.at(&down)? - 2.0 * field.at(x)?) / (h * h);
            variance = (variance + 0.5 * second * prior[i * k + i]).max(0.0);
        }
        q[i * k + i] += variance;
    }
    for factor in &f.factors {
        let variance = nonnegative_joint(factor.variance.at(x)?)?;
        if variance == 0.0 {
            continue;
        }
        for (i, a) in axes.iter().enumerate() {
            for (j, b) in axes.iter().enumerate() {
                q[i * k + j] += variance * factor.loadings[*a] * factor.loadings[*b];
            }
        }
    }
    // Series of m' = Φm + ∫e^{As}ds·a, P' = ΦPΦᵀ + ∫e^{As}Qe^{Aᵀs}ds.
    let mut increment = vec![0.0; k];
    let mut term: Vec<f64> = rate.iter().map(|r| dt * r).collect();
    let mut phi = vec![0.0; k * k];
    let mut power = vec![0.0; k * k];
    for i in 0..k {
        power[i * k + i] = 1.0;
    }
    let mut integral = vec![0.0; k * k];
    let mut d: Vec<f64> = q.iter().map(|v| dt * v).collect();
    let at = transpose(&a, k);
    let mut converged = false;
    for n in 0..64usize {
        for i in 0..k {
            increment[i] += term[i];
        }
        for i in 0..k * k {
            phi[i] += power[i];
            integral[i] += d[i];
        }
        let size = term
            .iter()
            .chain(&power)
            .chain(&d)
            .fold(0.0f64, |m, v| m.max(v.abs()));
        let total = increment
            .iter()
            .chain(&phi)
            .chain(&integral)
            .fold(0.0f64, |m, v| m.max(v.abs()));
        if n > 0 && size <= f64::EPSILON * total {
            converged = true;
            break;
        }
        let next: Vec<f64> = (0..k)
            .map(|i| dt / (n as f64 + 2.0) * (0..k).map(|j| a[i * k + j] * term[j]).sum::<f64>())
            .collect();
        term = next;
        power = multiply(&a, &power, k)
            .into_iter()
            .map(|v| v * dt / (n as f64 + 1.0))
            .collect();
        let ad = multiply(&a, &d, k);
        let da = multiply(&d, &at, k);
        d = ad
            .iter()
            .zip(&da)
            .map(|(u, v)| (u + v) * dt / (n as f64 + 2.0))
            .collect();
    }
    if !converged || increment.iter().any(|v| !v.is_finite()) {
        return Err("linear moment series did not converge; refine the propagation step".into());
    }
    let pp = multiply(&phi, &prior, k);
    let mut values = multiply(&pp, &transpose(&phi, k), k);
    for i in 0..k * k {
        values[i] += integral[i];
    }
    let moved = axes
        .iter()
        .zip(&increment)
        .map(|(axis, inc)| (*axis, x[*axis] + inc))
        .collect();
    Ok(Some((moved, BranchCovariance::finish(axes, values)?)))
}

fn multiply(a: &[f64], b: &[f64], k: usize) -> Vec<f64> {
    let mut out = vec![0.0; k * k];
    for i in 0..k {
        for j in 0..k {
            out[i * k + j] = (0..k).map(|l| a[i * k + l] * b[l * k + j]).sum();
        }
    }
    out
}
fn transpose(a: &[f64], k: usize) -> Vec<f64> {
    let mut out = vec![0.0; k * k];
    for i in 0..k {
        for j in 0..k {
            out[j * k + i] = a[i * k + j];
        }
    }
    out
}
fn cholesky(p: &[f64], n: usize) -> Result<Vec<f64>> {
    let mut l = vec![0.0; n * n];
    for i in 0..n {
        for j in 0..=i {
            let sum: f64 = (0..j).map(|r| l[i * n + r] * l[j * n + r]).sum();
            if i == j {
                let diagonal = p[i * n + i] - sum;
                if !(diagonal > 0.0) || !diagonal.is_finite() {
                    return Err("singular predictive covariance of received coordinates".into());
                }
                l[i * n + i] = diagonal.sqrt();
            } else {
                l[i * n + j] = (p[i * n + j] - sum) / l[j * n + j];
            }
        }
    }
    Ok(l)
}
fn forward(l: &[f64], n: usize, b: &[f64]) -> Vec<f64> {
    let mut z = vec![0.0; n];
    for i in 0..n {
        let sum: f64 = (0..i).map(|r| l[i * n + r] * z[r]).sum();
        z[i] = (b[i] - sum) / l[i * n + i];
    }
    z
}
fn backward(l: &[f64], n: usize, z: &[f64]) -> Vec<f64> {
    let mut w = vec![0.0; n];
    for i in (0..n).rev() {
        let sum: f64 = (i + 1..n).map(|r| l[r * n + i] * w[r]).sum();
        w[i] = (z[i] - sum) / l[i * n + i];
    }
    w
}
