//! Conditionally Gaussian continuous coordinates of one joint branch (#96).
//!
//! The finite sigma-point lattice multiplies the branch count by 2·(drivers)
//! at every mesh step and can never equal a real received coordinate. For
//! an affine continuous subsystem driven by additive Brownian noise, carry
//! its joint mean and covariance. Include indirectly forced coordinates,
//! even when their instantaneous variance is zero. A Jacobi diffusion is
//! not Gaussian; two moments cannot supply its receipt likelihood.
//! These are numerical moment equations, not joint filtering error bounds.
use super::*;

/// Row-major covariance over `axes` (strictly increasing coordinate axes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchCovariance {
    pub axes: Vec<usize>,
    pub values: Vec<f64>,
}

/// A product too close to underflow can have a nonzero exact residual that
/// rounds to zero even in an FMA. Exclude that range (two 53-bit operands).
pub(super) fn exact_product(a: f64, b: f64) -> Option<f64> {
    let p = a * b;
    (p.is_finite()
        && (a == 0.0
            || b == 0.0
            || a.abs() == 1.0
            || b.abs() == 1.0
            || p.abs() >= f64::MIN_POSITIVE * (1_u64 << 54) as f64 && a.mul_add(b, -p) == 0.0))
        .then_some(p)
}

/// Push one cell, without changing its mass, by N(x+b*t, P+t*diag(v)).
/// On success the stored parameters describe the whole Gaussian, not just a
/// moment approximation. The caller separately checks commuting jump rows.
pub(super) fn exact_additive_endpoint(
    mut cell: JointBranch,
    f: &FlowSpec,
    prefix: usize,
    dt: f64,
) -> Option<JointBranch> {
    let constant = |f: &Affine| f.nonlinear.is_empty() && f.coefficients.iter().all(|&c| c == 0.0);
    if !f.drift.iter().all(constant)
        || !f.variance.iter().all(constant)
        || f.factors
            .iter()
            .any(|v| v.variance.intercept != 0.0 && v.loadings.iter().any(|&l| l != 0.0))
    {
        return None;
    }
    let mut axes = Vec::new();
    let mut variances = Vec::new();
    if let Some(p) = &cell.covariance {
        let k = p.axes.len();
        if p.values
            .chunks_exact(k)
            .enumerate()
            .any(|(i, row)| row.iter().enumerate().any(|(j, &v)| i != j && v != 0.0))
        {
            return None;
        }
    }
    for (axis, x) in cell.state.coordinates.iter_mut().enumerate().skip(prefix) {
        *x = first_arrival::exact_sum(*x, exact_product(f.drift[axis].intercept, dt)?)?;
        let old = cell.covariance.as_ref().map_or(0.0, |c| c.variance(axis));
        let v = first_arrival::exact_sum(old, exact_product(f.variance[axis].intercept, dt)?)?;
        if v > 0.0 {
            axes.push(axis);
            variances.push(v);
        }
    }
    let k = axes.len();
    cell.covariance = if k == 0 {
        None
    } else {
        let mut values = vec![0.0; k.checked_mul(k)?];
        for (i, v) in variances.into_iter().enumerate() {
            values[i * k + i] = v;
        }
        Some(BranchCovariance { axes, values })
    };
    Some(cell)
}

pub(super) fn depends(field: &Affine, axes: &[usize]) -> bool {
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
    pub(super) fn variance(&self, axis: usize) -> f64 {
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
            // A negative variance has no Gaussian law. Do not convert it to
            // a point observation using an absolute jitter tolerance.
            if values[i * k + i] < 0.0
                || (values[i * k + i] == 0.0
                    && (0..k).any(|j| values[i * k + j] != 0.0 || values[j * k + i] != 0.0))
            {
                return Err("joint branch covariance lost positivity".into());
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
        let mut axes = cov.axes.clone();
        // A reset can copy a random mark into a previously deterministic
        // coordinate. Include those output rows before applying J P Jᵀ.
        for (axis, row) in reset.couplings.iter().enumerate() {
            if cov.axes.binary_search(&axis).is_err() && cov.axes.iter().any(|&a| row[a] != 0.0) {
                axes.push(axis);
            }
        }
        axes.sort_unstable();
        let k = axes.len();
        let mut jacobian = vec![0.0; k * k];
        for (i, &a) in axes.iter().enumerate() {
            for (j, &b) in axes.iter().enumerate() {
                let diagonal = if i == j { reset.scale[a] } else { 0.0 };
                jacobian[i * k + j] = diagonal + reset.couplings.get(a).map_or(0.0, |r| r[b]);
            }
        }
        let prior = if axes == cov.axes {
            cov.values
        } else {
            cov.on(&axes)
        };
        let jp = multiply(&jacobian, &prior, k);
        let values = multiply(&jp, &transpose(&jacobian, k), k);
        self.covariance = BranchCovariance::finish(axes, values)?;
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
    ) -> Result<Option<(Vec<usize>, f64)>> {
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
            return Ok(Some((Vec::new(), 0.0)));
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
        if !log_density.is_finite() {
            return Err("nonfinite joint observation density".into());
        }
        // w = P_SS⁻¹ d; mean += P_·S w; P −= XᵀX with X = L⁻¹ P_S·.
        let w = backward(&lower, n, &z);
        let before_mark = mark.map(|(axis, _)| self.state.coordinates[axis]);
        for (i, axis) in cov.axes.iter().enumerate() {
            let shift: f64 = s
                .iter()
                .zip(&w)
                .map(|(b, w)| cov.values[i * k + b] * w)
                .sum();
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
            self.add_accrued_wealth(sensitivity * (self.state.coordinates[axis] - before))?;
            if !self.accrued_wealth.is_finite() {
                return Err("nonfinite conditioned joint wealth".into());
            }
        }
        self.covariance = BranchCovariance::finish(cov.axes, values)?;
        Ok(Some((
            gaussian.into_iter().map(|(axis, _)| axis).collect(),
            log_density,
        )))
    }

    /// Quadrature of the observed marginal. A node carries an integration
    /// weight only. It does not reveal the branch that generated it.
    pub(super) fn observation_nodes(&self, axes: &[usize]) -> Result<Vec<(Vec<f64>, f64)>> {
        let mean: Vec<_> = axes
            .iter()
            .map(|&axis| self.state.coordinates[axis])
            .collect();
        let Some(cov) = &self.covariance else {
            return Ok(vec![(mean, self.mass)]);
        };
        let positions: Vec<_> = axes
            .iter()
            .enumerate()
            .filter_map(|(slot, axis)| {
                cov.axes
                    .binary_search(axis)
                    .ok()
                    .filter(|&i| cov.values[i * cov.k() + i] > 0.0)
                    .map(|i| (slot, i))
            })
            .collect();
        let n = positions.len();
        if n == 0 {
            return Ok(vec![(mean, self.mass)]);
        }
        let mut marginal = Vec::with_capacity(n * n);
        for &(_, i) in &positions {
            for &(_, j) in &positions {
                marginal.push(cov.values[i * cov.k() + j]);
            }
        }
        let lower = cholesky(&marginal, n)?;
        let weight = positive_product(self.mass, 1.0 / (2 * n) as f64)?;
        let mut nodes = Vec::with_capacity(2 * n);
        for column in 0..n {
            for scale in [-(n as f64).sqrt(), (n as f64).sqrt()] {
                let mut point = mean.clone();
                for (row, &(slot, _)) in positions.iter().enumerate() {
                    point[slot] += scale * lower[row * n + column];
                }
                nodes.push((point, weight));
            }
        }
        Ok(nodes)
    }
}

/// Find the closed physical drift block containing the Brownian drivers and
/// any incoming uncertainty. A coordinate may transmit Brownian noise purely
/// through its drift (e.g. an integrated price). Conversely a moving affine
/// input must be integrated, not frozen at its start value. Theta's prefix is
/// fixed on the source branch during the continuous leg.
pub(super) fn affine_noise_block(
    f: &FlowSpec,
    prefix: usize,
    dimension: usize,
    incoming: Option<&BranchCovariance>,
) -> Option<Vec<usize>> {
    affine_axes(f, prefix, dimension, incoming, true)
}

/// For a path enclosure, propagate uncertainty only *downstream* of noise.
/// A deterministic Hawkes coordinate can drive the Gaussian price drift
/// without itself acquiring random support. The matrix propagator still
/// includes such forcing coordinates to integrate their mean dynamics.
pub(super) fn affine_uncertain_axes(
    f: &FlowSpec,
    prefix: usize,
    dimension: usize,
    incoming: Option<&BranchCovariance>,
) -> Option<Vec<usize>> {
    affine_axes(f, prefix, dimension, incoming, false)
}
fn affine_axes(
    f: &FlowSpec,
    prefix: usize,
    dimension: usize,
    incoming: Option<&BranchCovariance>,
    include_inputs: bool,
) -> Option<Vec<usize>> {
    let constant_variance = |v: &Affine| {
        v.nonlinear.is_empty()
            && v.coefficients.len() == dimension
            && v.coefficients.iter().all(|c| *c == 0.0)
            && v.intercept.is_finite()
            && v.intercept >= 0.0
    };
    if f.drift.len() != dimension
        || f.variance.len() != dimension
        || !f.variance.iter().all(constant_variance)
        || f.factors
            .iter()
            .any(|v| v.loadings.len() != dimension || !constant_variance(&v.variance))
    {
        return None;
    }
    let mut axes: Vec<_> = (0..dimension)
        .filter(|&axis| {
            f.variance[axis].intercept > 0.0
                || f.factors
                    .iter()
                    .any(|v| v.variance.intercept > 0.0 && v.loadings[axis] != 0.0)
                || incoming.is_some_and(|p| p.axes.contains(&axis))
        })
        .collect();
    if axes.iter().any(|&a| a < prefix) {
        return None;
    }
    loop {
        let old = axes.len();
        for (axis, field) in f.drift.iter().enumerate().skip(prefix) {
            if axes.contains(&axis) || depends(field, &axes) {
                if !field.nonlinear.is_empty() || field.coefficients.len() != dimension {
                    return None;
                }
                if !axes.contains(&axis) {
                    axes.push(axis);
                }
                for (input, &c) in field.coefficients.iter().enumerate().skip(prefix) {
                    if include_inputs && c != 0.0 && !axes.contains(&input) {
                        axes.push(input);
                    }
                }
            }
        }
        if old == axes.len() {
            break;
        }
    }
    axes.sort_unstable();
    Some(axes)
}

pub(super) fn step(
    f: &FlowSpec,
    source: &JointBranch,
    prefix: usize,
    dimension: usize,
    dt: f64,
) -> Result<Option<(Vec<(usize, f64)>, Option<BranchCovariance>)>> {
    let x = &source.state.coordinates;
    let Some(axes) = affine_noise_block(f, prefix, dimension, source.covariance.as_ref()) else {
        return if source.covariance.is_some() {
            Err(
                "Gaussian joint branch entered a flow outside the affine additive-noise class"
                    .into(),
            )
        } else {
            Ok(None)
        };
    };
    if axes.is_empty() {
        return Ok(None);
    }
    let k = axes.len();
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
        q[i * k + i] = f.variance[*axis].intercept;
    }
    for factor in &f.factors {
        let variance = factor.variance.intercept;
        if variance == 0.0 {
            continue;
        }
        for (i, a) in axes.iter().enumerate() {
            for (j, b) in axes.iter().enumerate() {
                q[i * k + j] += variance * factor.loadings[*a] * factor.loadings[*b];
            }
        }
    }
    // Scale the generator before evaluating the exponential. The covariance
    // generator has infinity norm at most 2||A||∞ on max-entry boxes. Direct
    // Taylor iteration at a stiff negative eigenvalue suffers cancellation.
    let norm = a
        .chunks_exact(k)
        .map(|row| row.iter().map(|c| c.abs()).sum::<f64>())
        .fold(0.0_f64, f64::max);
    if !norm.is_finite() || !dt.is_finite() || dt < 0.0 {
        return Err("invalid Gaussian moment generator scale".into());
    }
    let mut dt = dt;
    let mut doublings = 0;
    while norm * dt > 0.25 {
        dt *= 0.5;
        doublings += 1;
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
        if term.iter().chain(&power).chain(&d).all(|v| *v == 0.0)
            || n >= k.saturating_mul(2)
                && term
                    .iter()
                    .zip(&increment)
                    .chain(power.iter().zip(&phi))
                    .chain(d.iter().zip(&integral))
                    .all(|(delta, sum)| {
                        delta.is_finite()
                            && sum.is_finite()
                            && delta.abs() <= f64::EPSILON * sum.abs()
                    })
        {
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
    // Compose identical half-steps, including correlated process noise:
    // (F,u,C)² = (FF, u+Fu, C+FCFᵀ). u is relative to the original mean.
    for _ in 0..doublings {
        let offsets: Vec<_> = phi
            .chunks_exact(k)
            .map(|row| row.iter().zip(&increment).map(|(a, b)| a * b).sum::<f64>())
            .collect();
        let spread = multiply(&multiply(&phi, &integral, k), &transpose(&phi, k), k);
        for (x, dx) in increment.iter_mut().zip(offsets) {
            *x += dx;
        }
        for (c, dc) in integral.iter_mut().zip(spread) {
            *c += dc;
        }
        phi = multiply(&phi, &phi, k);
    }
    if phi
        .iter()
        .chain(&increment)
        .chain(&integral)
        .any(|x| !x.is_finite())
    {
        return Err("nonfinite composed Gaussian transition".into());
    }
    let pp = multiply(&phi, &prior, k);
    let mut values = multiply(&pp, &transpose(&phi, k), k);
    for i in 0..k * k {
        values[i] += integral[i];
    }
    let moved: Vec<_> = axes
        .iter()
        .zip(&increment)
        .map(|(axis, inc)| (*axis, x[*axis] + inc))
        .collect();
    if moved.iter().any(|(_, mean)| !mean.is_finite()) {
        return Err("nonfinite Gaussian endpoint mean".into());
    }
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
