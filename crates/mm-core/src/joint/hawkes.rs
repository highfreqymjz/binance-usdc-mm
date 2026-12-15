pub mod batch;

pub mod history;
pub mod packet;
use super::numeric::{StabilityWorkspace, nonnegative_add_upper, nonnegative_product_upper, positive_mass_of, sigmoid};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// ψ(x) for x > 0: the recurrence ψ(x) = ψ(x + 1) − 1/x up to x ≥ 6,
/// then the asymptotic series ln x − 1/(2x) − Σ B_{2k}/(2k x^{2k}) to
/// x^{−12}, whose truncation is below 1e-16 there.
fn digamma(mut x: f64) -> Result<f64> {
    if !(x.is_finite() && x > 0.0) {
        return Err("digamma outside (0, ∞)".into());
    }
    let mut shift = 0.0;
    while x < 6.0 {
        shift -= 1.0 / x;
        x += 1.0;
    }
    let inverse = 1.0 / (x * x);
    let series = inverse * (1.0 / 12.0 - inverse * (1.0 / 120.0 - inverse * (1.0 / 252.0 - inverse * (1.0 / 240.0 - inverse * (1.0 / 132.0)))));
    Ok(shift + x.ln() - 0.5 / x - series)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mark {
    pub quantity: i64,
    /// Tick offset from the best quote of the affected side; signed for adds.
    pub offset: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MarkBin {
    pub lower: i64,
    pub upper: i64,
    pub offset: i64,
    pub probability: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MarkLaw {
    pub bins: Vec<MarkBin>,
    /// An unbounded geometric tail, not a maximum observed quantity cutoff.
    pub tail_start: i64,
    pub tail_probability: f64,
    pub tail_success: f64,
    pub tail_offset: i64,
    /// The effective events the law rests on: the categories' counts sum
    /// to it (each category's probability times it is its count), and the
    /// tail's successes — the fit's smoothed counts at its formation, the
    /// online estimator's discounted masses once it learned the law. A new
    /// estimator's prior holds exactly this evidence
    /// (`online::ProjectedNaturalGradient::new`).
    pub fit_events: f64,
    pub fit_tail_events: f64,
}
impl MarkLaw {
    /// Compare the declared mark categories independently of fitted probabilities.
    pub fn same_support(&self, other: &Self) -> bool {
        self.tail_start == other.tail_start
            && self.tail_offset == other.tail_offset
            && self.bins.len() == other.bins.len()
            && self.bins.iter().zip(&other.bins).all(|(a, b)| {
                (a.lower, a.upper, a.offset) == (b.lower, b.upper, b.offset)
            })
    }
    pub fn validate(&self) -> Result<()> {
        if self.tail_start <= 0
            || !(self.fit_events.is_finite() && self.fit_events > 0.0)
            || !(self.fit_tail_events.is_finite() && self.fit_tail_events > 0.0)
            || !self.tail_success.is_finite()
            || self.tail_success <= 0.0
            || self.tail_success >= 1.0
        {
            return Err("invalid unbounded mark tail".into());
        }
        for (i, b) in self.bins.iter().enumerate() {
            if b.lower <= 0
                || b.upper < b.lower
                || b.upper >= self.tail_start
                || self.bins[..i]
                    .iter()
                    .any(|a| a.offset == b.offset && a.lower <= b.upper && b.lower <= a.upper)
            {
                return Err("overlapping/invalid mark bins".into());
            }
        }
        let mass = std::iter::once(self.tail_probability).chain(self.bins.iter().map(|b| b.probability));
        if (positive_mass_of(mass)? - 1.0).abs() > 1e-10 {
            return Err("mark law is not normalized".into());
        }
        Ok(())
    }
    pub fn log_probability(&self, mark: &Mark) -> f64 {
        if mark.quantity >= self.tail_start && mark.offset == self.tail_offset {
            return self.tail_probability.ln()
                + self.tail_success.ln()
                + (mark.quantity - self.tail_start) as f64 * (-self.tail_success).ln_1p();
        }
        self.bins
            .iter()
            .find(|b| {
                b.offset == mark.offset && b.lower <= mark.quantity && mark.quantity <= b.upper
            })
            .map_or(f64::NEG_INFINITY, |b| {
                b.probability.ln() - ((b.upper - b.lower + 1) as f64).ln()
            })
    }
    /// P(offset, lower <= Q <= upper) for a validated physical mark law. None is
    /// an open-ended upper limit. Integrate each component before summing: the
    /// difference of two rounded tail CDFs can erase a positive sweep row.
    pub fn quantity_interval_mass(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<f64> {
        let mut mass = 0.0;
        self.visit_finite_quantities(offset, lower, upper, |_, _, part| {
            mass += part;
            Ok(())
        })?;
        if let Some((_, part)) = self.geometric_quantity_mass(offset, lower, upper) {
            if part == 0.0 {
                return Err("positive geometric mark mass underflows".into());
            }
            mass += part;
        }
        if !mass.is_finite() {
            return Err("nonfinite physical mark interval mass".into());
        }
        Ok(mass)
    }
    fn visit_finite_quantities(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
        mut visit: impl FnMut(i64, i64, f64) -> Result<()>,
    ) -> Result<()> {
        if lower < 1 || upper.is_some_and(|hi| hi < lower) {
            return Err("invalid physical quantity interval".into());
        }
        for bin in self.bins.iter().filter(|bin| bin.offset == offset && bin.probability > 0.0) {
            let lo = lower.max(bin.lower);
            let hi = upper.map_or(bin.upper, |hi| bin.upper.min(hi));
            if hi >= lo {
                let part = bin.probability
                    * ((hi - lo + 1) as f64 / (bin.upper - bin.lower + 1) as f64);
                if part == 0.0 {
                    return Err("positive finite mark mass underflows".into());
                }
                visit(lo, hi, part)?;
            }
        }
        Ok(())
    }

    fn geometric_quantity_mass(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
    ) -> Option<(i64, f64)> {
        let lo = lower.max(self.tail_start);
        if self.tail_offset == offset
            && self.tail_probability > 0.0
            && upper.is_none_or(|hi| lo <= hi)
        {
            let log_survival = (-self.tail_success).ln_1p();
            let survival = ((lo - self.tail_start) as f64 * log_survival).exp();
            let fraction = upper.map_or(1.0, |hi| {
                -((hi - lo + 1) as f64 * log_survival).exp_m1()
            });
            return Some((lo, self.tail_probability * survival * fraction));
        }
        None
    }

    /// E[g(Q)] for g(q) = q/(q + s) (`Channel::excitation_strength`) under
    /// this law, every offset together (g reads the quantity only). A bin
    /// is uniform over its quantities: Σ_{q=a}^{b} s/(q + s) =
    /// s(ψ(b + s + 1) − ψ(a + s)). The tail Q = start + n, n ~ Geometric(p),
    /// is summed term by term until the remainder, at most (1 − p)^N times
    /// the next term's s/(start + N + s), is below ε times the sum.
    pub fn mean_strength(&self, scale: f64) -> Result<f64> {
        self.validate()?;
        if !(scale.is_finite() && scale > 0.0) {
            return Err("invalid excitation scale".into());
        }
        let mut mean = 0.0;
        for bin in self.bins.iter().filter(|bin| bin.probability > 0.0) {
            let count = bin.upper - bin.lower + 1;
            let width = count as f64;
            // A narrow bin is summed term by term (compensated, error of a
            // few ulps); the digamma difference, whose own error is ~1e-13,
            // only for a bin too wide to sum.
            let complement = if count <= DIRECT_STRENGTH_TERMS {
                let (mut sum, mut carry) = (0.0_f64, 0.0_f64);
                for q in bin.lower..=bin.upper {
                    let term = scale / (q as f64 + scale);
                    let next = sum + term;
                    carry += if sum.abs() >= term.abs() { (sum - next) + term } else { (term - next) + sum };
                    sum = next;
                }
                sum + carry
            } else {
                scale * (digamma(bin.upper as f64 + scale + 1.0)? - digamma(bin.lower as f64 + scale)?)
            };
            mean += bin.probability * (1.0 - complement / width);
        }
        if self.tail_probability > 0.0 {
            let p = self.tail_success;
            let survive = 1.0 - p;
            let mut weight = p;
            let mut n = 0u64;
            let mut complement = 0.0;
            loop {
                let term = scale / (self.tail_start as f64 + n as f64 + scale);
                complement += weight * term;
                weight *= survive;
                n += 1;
                let remainder = weight / p * scale / (self.tail_start as f64 + n as f64 + scale);
                if remainder <= f64::EPSILON * complement || weight == 0.0 {
                    break;
                }
            }
            mean += self.tail_probability * (1.0 - complement);
        }
        if !(mean.is_finite() && (0.0..=1.0 + 1e-12).contains(&mean)) {
            return Err("mean excitation strength is not a probability-weighted strength".into());
        }
        Ok(mean.min(1.0))
    }

    /// Finite physical support, conditional on the current removable quantities.
    /// The geometric tail is integrated analytically, not clipped at a sample cap.
    pub fn bounded_mass(&self, bounds: &BTreeMap<i64, i64>) -> Result<f64> {
        self.validate()?;
        if bounds.values().any(|n| *n < 0) {
            return Err("negative mark support".into());
        }
        bounds
            .iter()
            .filter(|(_, hi)| **hi > 0)
            .try_fold(0.0, |mass, (&offset, &hi)| {
                Ok(mass + self.quantity_interval_mass(offset, 1, Some(hi))?)
            })
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum EventKind {
    ConsumeBid,
    ConsumeAsk,
    AddBid,
    AddAsk,
    RemoveBid,
    RemoveAsk,
    ReferenceUp,
    ReferenceDown,
    MarkUp,
    MarkDown,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    pub kind: EventKind,
    pub cap: f64,
    pub weights: Vec<f64>,
    pub mark_scale: f64,
    pub marks: MarkLaw,
}
impl Channel {
    pub(super) fn baseline(&self, features: &[f64]) -> Result<f64> {
        Ok(self.cap * self.baseline_fraction(features)?)
    }

    pub(super) fn baseline_fraction(&self, features: &[f64]) -> Result<f64> {
        let predictor: f64 = self.weights.iter().zip(features).map(|(w, x)| w * x).sum();
        if !predictor.is_finite() {
            return Err("baseline linear predictor overflow".into());
        }
        Ok(sigmoid(predictor))
    }

    pub fn excitation_strength(&self, lots: i64) -> Result<f64> {
        if lots < 1 || !self.mark_scale.is_finite() || self.mark_scale <= 0.0 {
            return Err("invalid excitation quantity or scale".into());
        }
        let q = lots as f64;
        let value = q / (q + self.mark_scale);
        if !value.is_finite() || value <= 0.0 {
            return Err("invalid excitation strength".into());
        }
        Ok(value)
    }


}


/// Unit convention (normalised kernel, final design §5.1):
///   phi_ejk(t) = A_ejk * beta_k * g * exp(-beta_k t),
///   h_jk(t+dt) = exp(-beta_k dt) h_jk(t) + beta_k * g(mark),
/// so mu and h are in 1/s, A and g = q/(q + mark_scale) are dimensionless,
/// beta is in 1/s, and the integrated kernel (branching matrix) is
///   `B_ej = E[K] sum_k A_ejk * E[g_j]`,
/// independent of beta. `validate` bounds the baseline over its full feature
/// domain by each channel's cap and certifies a subcritical E[K] sum_k A_ejk, an
/// upper bound of B because 0 <= g < 1. With finite initial memory these
/// provide a dominating non-explosive Hawkes process; they do not bound
/// instantaneous intensity on every path or prove coupled-book stationarity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parameters {
    /// (K, number of nonempty covered packets), strictly increasing K.
    /// One exogenous multiplicity draw per arrival, followed by K exchangeable
    /// marked labels drawn from the common pre-jump intensities.
    pub packet_sizes: Vec<(u64, u64)>,
    pub shared_direction: f64,
    pub beta: Vec<f64>,
    pub excitation: Vec<Vec<Vec<f64>>>,
    pub channels: Vec<Channel>,
}
impl Parameters {
    pub fn packet_histogram(sizes: impl IntoIterator<Item = usize>) -> Result<Vec<(u64, u64)>> {
        let mut bins = BTreeMap::new();
        for k in sizes {
            if k == 0 { return Err("empty arrival packet".into()); }
            let n = bins.entry(k as u64).or_insert(0u64);
            *n = n.checked_add(1).ok_or("packet count overflow")?;
        }
        if bins.is_empty() { return Err("no covered packet sizes".into()); }
        Ok(bins.into_iter().collect())
    }

    pub fn packet_totals(&self) -> Result<(u64, u64)> {
        Self::histogram_totals(&self.packet_sizes)
    }

    pub(super) fn histogram_totals(bins: &[(u64, u64)]) -> Result<(u64, u64)> {
        let (mut last, mut packets, mut marks) = (0, 0u64, 0u64);
        for &(k, count) in bins {
            if k <= last || count == 0 { return Err("invalid packet histogram".into()); }
            last = k;
            packets = packets.checked_add(count).ok_or("packet count overflow")?;
            marks = k.checked_mul(count).and_then(|n| marks.checked_add(n)).ok_or("packet mass overflow")?;
        }
        if packets == 0 || marks > 1 << f64::MANTISSA_DIGITS {
            return Err("missing or inexact packet mass".into());
        }
        Ok((packets, marks))
    }

    pub fn packet_mean(&self) -> Result<f64> {
        let (packets, marks) = self.packet_totals()?;
        Ok(marks as f64 / packets as f64)
    }

    fn packet_upper(&self) -> Result<f64> {
        let (packets, marks) = self.packet_totals()?;
        let mean = marks as f64 / packets as f64;
        Ok(if marks % packets == 0 { mean } else { mean.next_up() })
    }


    /// Dimensions, domains and mark laws, and the certificate of the
    /// integrated dominating kernel under the acceptance rule of published
    /// laws (`StabilityWorkspace::certify`).
    pub fn validate(&self, margin: f64, iterations: usize) -> Result<()> {
        let mut workspace = StabilityWorkspace::default();
        self.integrate_into(&mut workspace)?;
        workspace.certify(margin, iterations)?;
        Ok(())
    }
    pub(super) fn validate_online(&self, weights: &[f64], workspace: &mut StabilityWorkspace) -> Result<()> {
        self.integrate_into(workspace)?;
        workspace.check_witness(weights)
    }

    fn integrate_into(&self, workspace: &mut StabilityWorkspace) -> Result<()> {
        let n = self.channels.len();
        if n == 0 || !(0.0..1.0).contains(&self.shared_direction)
            || self.beta.is_empty()
            || self.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || self.excitation.len() != n
            || self.channels[0].weights.is_empty()
        {
            return Err("invalid Hawkes dimensions".into());
        }
        for c in &self.channels {
            if !c.cap.is_finite()
                || c.cap <= 0.0
                || !c.mark_scale.is_finite()
                || c.mark_scale <= 0.0
                || c.weights.len() != self.channels[0].weights.len()
                || c.weights.iter().any(|w| !w.is_finite())
            {
                return Err("invalid bounded queue-reactive baseline".into());
            }
            c.marks.validate()?;
        }
        for row in &self.excitation {
            if row.len() != n
                || row.iter().any(|a| {
                    a.len() != self.beta.len() || a.iter().any(|v| !v.is_finite() || *v < 0.0)
                })
            {
                return Err("invalid excitation tensor".into());
            }
        }
        self.fill_integrated(workspace.matrix_mut(n), n)
    }
    /// The integrated kernel of an n-channel square tensor, row major.
    fn fill_integrated(&self, matrix: &mut [f64], n: usize) -> Result<()> {
        let k = self.packet_upper()?;
        for (target, row) in matrix.chunks_exact_mut(n).zip(&self.excitation) {
            for (entry, a) in target.iter_mut().zip(row) {
                *entry = nonnegative_product_upper(k, Self::integrated_entry(a)?)?;
            }
        }
        Ok(())
    }
    fn integrated_entry(a: &[f64]) -> Result<f64> {
        a.iter().try_fold(0.0, |sum, &v| nonnegative_add_upper(sum, v))
    }
    /// Upper enclosure of the integrated dominating kernel, not a rounded
    /// point estimate. The full excitation tensor must be covered by M2.
    pub fn integrated(&self) -> Result<Vec<Vec<f64>>> {
        let k = self.packet_upper()?;
        self.excitation
            .iter()
            .map(|r| r.iter().map(|a| nonnegative_product_upper(k, Self::integrated_entry(a)?)).collect())
            .collect()
    }
    /// The stationary mean memory E[h_jk] of the subcritical law with its
    /// covariates held at `features`: the mean rates solve
    /// Λ = μ(x) + B Λ with B_ej = E[K] Σ_k a_ejk E[g_j] (each event of channel j
    /// adds β_k g to h_jk, which decays at β_k, so E[h_jk] = Λ_j E[K] E[g_j]).
    /// This is an expectation, the initial condition of omitted
    /// prehistory, not a bound on any realization. Solved by Gaussian
    /// elimination with partial pivoting; a law whose mean rates are not
    /// finite and nonnegative (not subcritical under B) is refused.
    pub fn stationary_mean_memory(&self, features: &[f64]) -> Result<Vec<Vec<f64>>> {
        let n = self.channels.len();
        let mu = self.baseline(features)?;
        let k = self.packet_mean()?;
        let strength = self.channels.iter().map(|channel| channel.marks.mean_strength(channel.mark_scale).map(|g| g * k)).collect::<Result<Vec<f64>>>()?;
        // (I − B) Λ = μ.
        let mut matrix: Vec<Vec<f64>> = (0..n).map(|e| (0..n).map(|j| {
            let a: f64 = self.excitation[e][j].iter().sum();
            f64::from(u8::from(e == j)) - a * strength[j]
        }).collect()).collect();
        let mut rhs = mu;
        for column in 0..n {
            let pivot = (column..n).max_by(|&a, &b| matrix[a][column].abs().total_cmp(&matrix[b][column].abs()))
                .ok_or("empty Hawkes law")?;
            if !(matrix[pivot][column].abs() > 0.0) {
                return Err("the Hawkes law's mean rates are not determined (I − B singular)".into());
            }
            matrix.swap(column, pivot);
            rhs.swap(column, pivot);
            for row in column + 1..n {
                let factor = matrix[row][column] / matrix[column][column];
                for k in column..n {
                    matrix[row][k] -= factor * matrix[column][k];
                }
                rhs[row] -= factor * rhs[column];
            }
        }
        let mut rates = vec![0.0; n];
        for row in (0..n).rev() {
            let tail: f64 = (row + 1..n).map(|k| matrix[row][k] * rates[k]).sum();
            rates[row] = (rhs[row] - tail) / matrix[row][row];
        }
        if rates.iter().any(|rate| !(rate.is_finite() && *rate >= 0.0)) {
            return Err("the Hawkes law is not subcritical at its mean strength".into());
        }
        Ok(rates.iter().zip(&strength).map(|(rate, g)| vec![rate * g; self.beta.len()]).collect())
    }

    pub fn baseline(&self, features: &[f64]) -> Result<Vec<f64>> {
        self.check_baseline_features(features)?;
        self.channels
            .iter()
            .map(|channel| channel.baseline(features))
            .collect()
    }

    pub(super) fn check_baseline_features(&self, features: &[f64]) -> Result<()> {
        if features.len() != self.channels[0].weights.len()
            || features.iter().any(|v| !v.is_finite())
        {
            return Err("feature schema mismatch".into());
        }
        Ok(())
    }
}
/// The parts of a Hawkes law that define the meaning of its accumulated
/// memory. Changing an intensity coefficient does not change h, but changing
/// beta, event-channel order or g(q)'s scale requires causal reconstruction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryBasis {
    pub beta: Vec<f64>,
    pub channels: Vec<(EventKind, f64)>,
}
impl MemoryBasis {
    fn of(p: &Parameters) -> Self {
        Self {
            beta: p.beta.clone(),
            channels: p.channels.iter().map(|c| (c.kind, c.mark_scale)).collect(),
        }
    }
    fn matches(&self, p: &Parameters) -> bool {
        self.beta == p.beta
            && self.channels.len() == p.channels.len()
            && self
                .channels
                .iter()
                .zip(&p.channels)
                .all(|((kind, scale), c)| *kind == c.kind && *scale == c.mark_scale)
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub time: f64,
    pub h: Vec<Vec<f64>>,
    /// Required on restoration; dimension equality alone is not compatibility.
    pub basis: MemoryBasis,
}
impl Memory {
    pub fn validate(&self, p: &Parameters) -> Result<()> {
        if !self.basis.matches(p) {
            return Err("invalid memory/time or kernel version".into());
        }
        Self::validate_coordinates(p, self.time, &self.h)
    }

    fn validate_coordinates(p: &Parameters, time: f64, h: &[Vec<f64>]) -> Result<()> {
        if !time.is_finite()
            || p.beta.is_empty()
            || p.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || h.len() != p.channels.len()
            || h.iter()
                .any(|h| h.len() != p.beta.len() || h.iter().any(|v| !v.is_finite() || *v < 0.0))
        {
            return Err("invalid memory/time or kernel version".into());
        }
        Ok(())
    }
    pub fn empty(p: &Parameters, time: f64) -> Result<Self> {
        Self::from_state(p, time, vec![vec![0.0; p.beta.len()]; p.channels.len()])
    }
    /// Bind coordinates to the already validated model that produced them.
    /// A checkpoint must deserialize its existing basis and validate it;
    /// calling this constructor with a new beta is not a migration proof.
    pub fn from_state(p: &Parameters, time: f64, h: Vec<Vec<f64>>) -> Result<Self> {
        let memory = Self {
            time,
            h,
            basis: MemoryBasis::of(p),
        };
        memory.validate(p)?;
        Ok(memory)
    }
    pub fn advance(&mut self, p: &Parameters, time: f64) -> Result<()> {
        self.validate(p)?;
        if !time.is_finite() || time < self.time {
            return Err("invalid memory/time or kernel version".into());
        }
        let dt = time - self.time;
        self.apply_decay(time, p.beta.iter().map(|beta| (-beta * dt).exp()));
        Ok(())
    }

    fn apply_decay(&mut self, end: f64, decay: impl Iterator<Item = f64>) {
        for (basis, factor) in decay.enumerate() {
            for channel in &mut self.h {
                channel[basis] *= factor;
            }
        }
        self.time = end;
    }
    pub fn rates(&self, p: &Parameters, features: &[f64]) -> Result<Vec<f64>> {
        self.rates_from_baseline(p, p.baseline(features)?)
    }
    /// Use the same baseline as the compensator when evaluating its endpoint.
    pub(super) fn rates_from_baseline(
        &self,
        p: &Parameters,
        baseline: Vec<f64>,
    ) -> Result<Vec<f64>> {
        self.validate(p)?;
        Self::excited_rates(p, &self.h, baseline)
    }
    /// The checks `from_state(p, 0.0, h)` makes on coordinates bound to the
    /// basis of `p`, without building that basis.
    pub fn validate_coordinates(p: &Parameters, h: &[Vec<f64>]) -> Result<()> {
        if p.beta.is_empty()
            || p.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || h.len() != p.channels.len()
            || h
                .iter()
                .any(|h| h.len() != p.beta.len() || h.iter().any(|v| !v.is_finite() || *v < 0.0))
        {
            return Err("invalid memory/time or kernel version".into());
        }
        Ok(())
    }
    fn excited_rates(p: &Parameters, h: &[Vec<f64>], mut out: Vec<f64>) -> Result<Vec<f64>> {
        if out.len() != p.channels.len() {
            return Err("baseline channel dimension differs from the intensity law".into());
        }
        for (e, r) in p.excitation.iter().enumerate() {
            for (j, a) in r.iter().enumerate() {
                for (k, v) in a.iter().enumerate() {
                    out[e] += v * h[j][k];
                }
            }
        }
        if out.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return Err("intensity overflow".into());
        }
        Ok(out)
    }
    pub(super) fn integrated_decay(beta: f64, elapsed: f64) -> f64 {
        -(-beta * elapsed).exp_m1() / beta
    }

    pub(super) fn integrate_excitation(
        &self,
        row: &[Vec<f64>],
        integral: impl Fn(usize) -> f64,
        value: f64,
    ) -> f64 {
        Self::integrate_row(&self.h, row, integral, value)
    }

    fn integrate_row(
        h: &[Vec<f64>], row: &[Vec<f64>], integral: impl Fn(usize) -> f64, mut value: f64,
    ) -> f64 {
        for (j, a) in row.iter().enumerate() {
            for (k, x) in a.iter().enumerate() {
                value += x * (h[j][k] * integral(k));
            }
        }
        value
    }

    /// Each channel's compensator ∫ λ⁰ ds from the memory's time to `end`
    /// without events: μΔ + Σ_jk a_ejk h_jk (1 − e^{−β_k Δ})/β_k (the base
    /// exposure B of the leaf calibration, `calibration::exposure_integral`).
    pub fn compensators(&self, p: &Parameters, features: &[f64], end: f64) -> Result<Vec<f64>> {
        self.validate(p)?;
        Self::interval_values(p, &self.h, features, end - self.time)
    }

    /// Coordinates from a stay recorded under this law, already at its left endpoint.
    pub(super) fn stay_compensators(
        p: &Parameters, h: &[Vec<f64>], features: &[f64], seconds: f64,
    ) -> Result<Vec<f64>> {
        Self::validate_coordinates(p, 0.0, h)?;
        Self::interval_values(p, h, features, seconds)
    }

    fn interval_values(p: &Parameters, h: &[Vec<f64>], features: &[f64], dt: f64) -> Result<Vec<f64>> {
        if !dt.is_finite() || dt < 0.0 {
            return Err("invalid exposure interval".into());
        }
        let mut values = p.baseline(features)?;
        let integral: Vec<_> = p.beta.iter().map(|&beta| Self::integrated_decay(beta, dt)).collect();
        Self::integrate_channels(p, h, dt, &mut values, |basis| integral[basis])?;
        Ok(values)
    }

    fn integrate_channels(
        p: &Parameters, h: &[Vec<f64>], dt: f64, baseline: &mut [f64], integral: impl Fn(usize) -> f64,
    ) -> Result<()> {
        for (value, row) in baseline.iter_mut().zip(&p.excitation) {
            *value = Self::integrate_row(h, row, &integral, *value * dt);
            if !value.is_finite() {
                return Err("integrated intensity overflow".into());
            }
        }
        Ok(())
    }

    /// Use the same interval for the left-state compensator and the
    /// endpoint memory. Compute exp and expm1 once per decay basis.
    pub(super) fn compensate_and_advance(
        &mut self,
        p: &Parameters,
        end: f64,
        baseline: &mut [f64],
    ) -> Result<()> {
        self.validate(p)?;
        if !end.is_finite() || end < self.time || baseline.len() != p.channels.len() {
            return Err("invalid exposure interval".into());
        }
        let dt = end - self.time;
        let factors: Vec<_> = p.beta.iter().map(|beta| {
            let exponent = -beta * dt;
            (exponent.exp(), Self::integrated_decay(*beta, dt))
        }).collect();
        Self::integrate_channels(p, &self.h, dt, baseline, |basis| factors[basis].1)?;
        self.apply_decay(end, factors.into_iter().map(|(decay, _)| decay));
        Ok(())
    }

    pub fn excite(&mut self, p: &Parameters, event: usize, mark: &Mark) -> Result<()> {
        self.validate(p)?;
        let c = p.channels.get(event).ok_or("unknown event channel")?;
        self.add_excitation(p, event, c.excitation_strength(mark.quantity)?)
    }

    fn add_excitation(&mut self, p: &Parameters, channel: usize, gain: f64) -> Result<()> {
        for (h, beta) in self.h[channel].iter_mut().zip(&p.beta) {
            *h += beta * gain;
            if !h.is_finite() {
                return Err("memory overflow".into());
            }
        }
        Ok(())
    }
}

pub(super) struct ExactEvent {
    pub time: f64,
    pub channel: usize,
    pub mark: Mark,
}
/// Memory at `origin` conditional on the recorded pre-window history:
///   h_jk(origin) = sum_{t_i < origin, channel j} beta_k g_i exp(-beta_k (origin - t_i)).
/// `warmup` events only excite; they never enter the likelihood. History before
/// the first warm-up record is still omitted; its contribution to h decays as
/// exp(-beta_min * (origin - first warm-up time)), so the warm-up must span
/// many 1/beta_min (or the window must genuinely start from rest).
fn warmed_memory<'a>(
    p: &Parameters,
    origin: f64,
    warmup: impl IntoIterator<Item = &'a ExactEvent>,
) -> Result<Memory> {
    let mut warmup = warmup.into_iter().peekable();
    let start = warmup.peek().map_or(origin, |event| event.time);
    let mut memory = Memory::empty(p, start)?;
    for e in warmup {
        if !e.time.is_finite() || e.time < memory.time || e.time >= origin {
            return Err("warm-up events must be ordered and strictly before the window".into());
        }
        memory.advance(p, e.time)?;
        memory.excite(p, e.channel, &e.mark)?;
    }
    memory.advance(p, origin)?;
    Ok(memory)
}

#[cfg(test)]
/// Score the recorded events with predictable intensities and exact compensation
/// along the covariate path. The supplied prefix warms memory before the window.
pub(super) fn exact_nll_covariates<'a>(
    p: &Parameters,
    initial_features: &[f64],
    origin: f64,
    end: f64,
    warmup: impl IntoIterator<Item = &'a ExactEvent>,
    events: &[ExactEvent],
    changes: &[(f64, Vec<f64>)],
) -> Result<f64> {
    p.validate(0.0, 10000)?;
    if p.channels.iter().any(|channel| {
        matches!(channel.kind, EventKind::RemoveBid | EventKind::RemoveAsk)
    }) {
        return Err("cancellation requires physical mark context".into());
    }
    if changes.windows(2).any(|w| w[1].0 < w[0].0)
        || changes.iter().any(|(t, f)| {
            !t.is_finite() || *t < origin || *t > end || f.len() != initial_features.len()
        })
    {
        return Err("invalid covariate changes".into());
    }
    let mut next_change = 0usize;
    let mut memory = warmed_memory(p, origin, warmup)?;
    let mut baseline = p.baseline(initial_features)?;
    let mut nll = 0.0;
    let mut compensators = Vec::new();
    let mut compensate = |memory: &mut Memory, baseline: &[f64], end: f64| -> Result<f64> {
        compensators.clear();
        compensators.extend_from_slice(baseline);
        memory.compensate_and_advance(p, end, &mut compensators)?;
        let total = compensators.iter().sum::<f64>();
        if !total.is_finite() {
            return Err("integrated intensity overflow".into());
        }
        Ok(total)
    };
    for event in events {
        if event.time > end {
            return Err("training event after cutoff".into());
        }
        if event.time < memory.time {
            return Err("training events are not time ordered".into());
        }
        if event.time == memory.time && event.time > origin {
            return Err("same-time observations require a batch likelihood".into());
        }
        // Covariate changes strictly before this event.
        while let Some((at, new)) = changes.get(next_change)
            && *at < event.time
        {
            if *at > memory.time {
                nll += compensate(&mut memory, &baseline, *at)?;
            }
            baseline = p.baseline(new)?;
            next_change += 1;
        }
        if event.time > memory.time {
            nll += compensate(&mut memory, &baseline, event.time)?;
        }
        if event.mark.quantity <= 0 || event.channel >= p.channels.len() {
            return Err("invalid event mark".into());
        }
        // Origin events condition memory. The first covariate is already
        // observed at the origin, so it cannot score an event at that instant.
        if event.time > origin {
            let rate = memory.rates_from_baseline(p, baseline.clone())?[event.channel];
            let mark_log_probability = p.channels[event.channel].marks.log_probability(&event.mark);
            if rate <= 0.0 || !mark_log_probability.is_finite() {
                return Err("unsupported event in likelihood".into());
            }
            nll -= rate.ln() + mark_log_probability;
        }
        memory.excite(p, event.channel, &event.mark)?;
    }
    for (at, new) in &changes[next_change..] {
        if *at > memory.time {
            nll += compensate(&mut memory, &baseline, *at)?;
        }
        baseline = p.baseline(new)?;
    }
    nll += compensate(&mut memory, &baseline, end)?;
    Ok(nll)
}

/// Per-channel support is the physical external quantity by signed tick offset
/// (cancellations) or the legal-offset indicator (additions, quantity bound
/// i64::MAX on a legal offset, 0 otherwise). None denotes the original
/// unbounded law and is forbidden for cancellation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkContext {
    pub bounds: Vec<Option<BTreeMap<i64, i64>>>,
}
impl MarkContext {
    pub(super) fn support_masses(&self, p: &Parameters) -> Result<Vec<f64>> {
        if self.bounds.len() != p.channels.len() {
            return Err("mark context dimensions".into());
        }
        self.bounds
            .iter()
            .zip(&p.channels)
            .map(|(bound, c)| match (bound, c.kind) {
                (
                    Some(b),
                    EventKind::RemoveBid
                    | EventKind::RemoveAsk
                    | EventKind::AddBid
                    | EventKind::AddAsk,
                ) => c.marks.bounded_mass(b),
                (None, EventKind::RemoveBid | EventKind::RemoveAsk) => {
                    Err("cancellation requires physical mark context".into())
                }
                // An addition without book context asserts that every offset
                // of its law is legal (e.g. joining the best quote only).
                (None, _) => Ok(1.0),
                (Some(_), _) => Err("unexpected bounded mark channel".into()),
            })
            .collect()
    }
    pub(super) fn supported_log_probability(
        &self,
        p: &Parameters,
        channel: usize,
        mark: &Mark,
        support_masses: &[f64],
    ) -> Result<f64> {
        let law = &p.channels.get(channel).ok_or("unknown mark channel")?.marks;
        let mass = support_masses[channel];
        if mass == 0.0
            || self.bounds[channel].as_ref().is_some_and(|bounds| {
                mark.quantity <= 0 || mark.quantity > bounds.get(&mark.offset).copied().unwrap_or(0)
            })
        {
            return Ok(f64::NEG_INFINITY);
        }
        Ok(law.log_probability(mark) - mass.ln())
    }

}

/// The widest mark bin `MarkLaw::mean_strength` sums term by term.
const DIRECT_STRENGTH_TERMS: i64 = 1 << 16;

#[cfg(test)]
mod conditional_mark_tests {
    use super::*;

    /// E[g] against direct summation (bins uniform, geometric tail).
    #[test]
    fn mean_strength_matches_direct_summation() {
        let marks = MarkLaw {
            bins: vec![MarkBin { lower: 1, upper: 3, offset: 0, probability: 0.5 }, MarkBin { lower: 4, upper: 9, offset: 1, probability: 0.2 }],
            tail_start: 10, tail_probability: 0.3, tail_success: 0.2, tail_offset: 0, fit_events: 1.0, fit_tail_events: 1.0,
        };
        let s = 2.5;
        let g = |q: f64| q / (q + s);
        // Neumaier-compensated sums: the reference's own rounding stays far
        // below the tolerance (a plain 4000-term sum carries ~1e-13).
        let compensated = |terms: &mut dyn Iterator<Item = f64>| {
            let (mut sum, mut carry) = (0.0_f64, 0.0_f64);
            for term in terms {
                let next = sum + term;
                carry += if sum.abs() >= term.abs() { (sum - next) + term } else { (term - next) + sum };
                sum = next;
            }
            sum + carry
        };
        let direct = 0.5 * compensated(&mut (1..=3).map(|q| g(q as f64))) / 3.0
            + 0.2 * compensated(&mut (4..=9).map(|q| g(q as f64))) / 6.0
            + 0.3 * compensated(&mut (0..4000).map(|n| 0.2 * 0.8f64.powi(n) * g(10.0 + n as f64)));
        let mean = marks.mean_strength(s).unwrap();
        assert!((mean - direct).abs() < 1e-13, "{mean} vs {direct}");
    }

    #[test]
    fn joint_decay_preserves_compensator_and_endpoint() {
        let channel = Channel {
            kind: EventKind::ConsumeAsk,
            cap: 2.0,
            weights: vec![0.1],
            mark_scale: 10.0,
            marks: MarkLaw {
                bins: vec![],
                tail_start: 1,
                tail_probability: 1.0,
                tail_success: 0.5,
                tail_offset: 0,
                fit_events: 2.0,
                fit_tail_events: 1.0,
            },
        };
        let law = Parameters {
            shared_direction: 0.,
            packet_sizes: vec![(1, 1)],
            beta: vec![0.5, 500.0],
            excitation: vec![
                vec![vec![0.1, 0.2], vec![0.1, 0.0]],
                vec![vec![0.0, 0.3], vec![0.2, 0.1]],
            ],
            channels: vec![channel.clone(), Channel { kind: EventKind::ConsumeBid, ..channel }],
        };
        let memory = Memory::from_state(&law, 0.0, vec![vec![3.0, 4.0], vec![1.0, 2.0]]).unwrap();
        for end in [0.0, 1e-9, 0.4, 60.0] {
            let mut reference = memory.clone();
            let expected = reference.compensators(&law, &[1.0], end).unwrap();
            reference.advance(&law, end).unwrap();

            let mut combined = memory.clone();
            let mut baseline = law.baseline(&[1.0]).unwrap();
            combined.compensate_and_advance(&law, end, &mut baseline).unwrap();
            assert_eq!(baseline, expected);
            assert_eq!(combined.h, reference.h);
            assert_eq!(combined.time, reference.time);
        }
    }

}
