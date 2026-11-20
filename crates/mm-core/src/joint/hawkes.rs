use super::numeric::{
    nonnegative_add_upper, nonnegative_product_upper, positive_mass, sigmoid, stability_certificate,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
}
impl MarkLaw {
    pub fn validate(&self) -> Result<()> {
        let mut mass = vec![self.tail_probability];
        if self.tail_start <= 0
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
            mass.push(b.probability);
        }
        if (positive_mass(&mass)? - 1.0).abs() > 1e-10 {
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
        if lower < 1 || upper.is_some_and(|hi| hi < lower) {
            return Err("invalid physical quantity interval".into());
        }
        let mut mass = 0.0;
        for b in self
            .bins
            .iter()
            .filter(|b| b.offset == offset && b.probability > 0.0)
        {
            let lo = lower.max(b.lower);
            let hi = upper.map_or(b.upper, |hi| b.upper.min(hi));
            if hi >= lo {
                let part = b.probability * ((hi - lo + 1) as f64 / (b.upper - b.lower + 1) as f64);
                if part == 0.0 {
                    return Err("positive finite mark mass underflows".into());
                }
                mass += part;
            }
        }
        let lo = lower.max(self.tail_start);
        if self.tail_offset == offset
            && self.tail_probability > 0.0
            && upper.is_none_or(|hi| lo <= hi)
        {
            let log_q = (-self.tail_success).ln_1p();
            let interval = upper.map_or(1.0, |hi| -(((hi - lo + 1) as f64) * log_q).exp_m1());
            let part =
                self.tail_probability * (((lo - self.tail_start) as f64) * log_q).exp() * interval;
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
    pub fn bounded_log_probability(&self, mark: &Mark, bounds: &BTreeMap<i64, i64>) -> Result<f64> {
        let mass = self.bounded_mass(bounds)?;
        if mass == 0.0
            || mark.quantity <= 0
            || mark.quantity > bounds.get(&mark.offset).copied().unwrap_or(0)
        {
            return Ok(f64::NEG_INFINITY);
        }
        Ok(self.log_probability(mark) - mass.ln())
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Channel {
    pub kind: EventKind,
    pub cap: f64,
    pub weights: Vec<f64>,
    pub mark_scale: f64,
    pub marks: MarkLaw,
}
impl Channel {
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

    /// Bound |beta*g(q) - compiled_shift| for *every* q in the integer
    /// interval. None includes the limit at infinity, not a sample cutoff.
    pub fn excitation_error(
        &self,
        lo: i64,
        hi: Option<i64>,
        beta: f64,
        compiled_shift: f64,
    ) -> Result<f64> {
        use super::qvi::cell_enclosure::Interval;
        let residual = self
            .excitation_interval(lo, hi, beta)?
            .sub(Interval::point(compiled_shift))?;
        Ok(residual.lower.abs().max(residual.upper.abs()))
    }
    pub(crate) fn excitation_interval(
        &self,
        lo: i64,
        hi: Option<i64>,
        beta: f64,
    ) -> Result<super::qvi::cell_enclosure::Interval> {
        use super::qvi::cell_enclosure::Interval;
        if lo < 1
            || hi.is_some_and(|v| v < lo)
            || !beta.is_finite()
            || beta <= 0.0
            || !self.mark_scale.is_finite()
            || self.mark_scale <= 0.0
        {
            return Err("invalid excitation enclosure".into());
        }
        let strength = |n: i64| -> Result<Interval> {
            let q = crate::risk::integer_interval(i128::from(n));
            q.div_positive(q.add(Interval::point(self.mark_scale))?)
        };
        let range = Interval {
            lower: strength(lo)?.lower.max(0.0),
            upper: match hi {
                Some(n) => strength(n)?.upper.min(1.0),
                None => 1.0,
            },
        };
        range.mul(Interval::point(beta))
    }
}
/// Unit convention (normalised kernel, final design §5.1):
///   phi_ejk(t) = A_ejk * beta_k * g * exp(-beta_k t),
///   h_jk(t+dt) = exp(-beta_k dt) h_jk(t) + beta_k * g(mark),
/// so mu and h are in 1/s, A and g = q/(q + mark_scale) are dimensionless,
/// beta is in 1/s, and the integrated kernel (branching matrix) is
///   `B_ej = sum_k A_ejk * E[g_j]`,
/// independent of beta. `validate` bounds the baseline over its full feature
/// domain by each channel's cap and certifies a subcritical sum_k A_ejk, an
/// upper bound of B because 0 <= g < 1. With finite initial memory these
/// provide a dominating non-explosive Hawkes process; they do not bound
/// instantaneous intensity on every path or prove coupled-book stationarity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Parameters {
    pub beta: Vec<f64>,
    pub excitation: Vec<Vec<Vec<f64>>>,
    pub channels: Vec<Channel>,
}
impl Parameters {
    pub fn validate(&self, margin: f64, iterations: usize) -> Result<()> {
        let n = self.channels.len();
        if n == 0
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
        stability_certificate(&self.integrated()?, margin, iterations)?;
        Ok(())
    }
    /// Upper enclosure of the integrated dominating kernel, not a rounded
    /// point estimate. The full excitation tensor must be covered by M2.
    pub fn integrated(&self) -> Result<Vec<Vec<f64>>> {
        self.excitation
            .iter()
            .map(|r| {
                r.iter()
                    .map(|a| {
                        a.iter()
                            .try_fold(0.0, |sum, &v| nonnegative_add_upper(sum, v))
                    })
                    .collect()
            })
            .collect()
    }
    pub fn baseline(&self, features: &[f64]) -> Result<Vec<f64>> {
        if features.len() != self.channels[0].weights.len()
            || features.iter().any(|v| !v.is_finite())
        {
            return Err("feature schema mismatch".into());
        }
        self.channels
            .iter()
            .map(|c| {
                let x: f64 = c.weights.iter().zip(features).map(|(w, x)| w * x).sum();
                if !x.is_finite() {
                    return Err("baseline linear predictor overflow".into());
                }
                Ok(c.cap * sigmoid(x))
            })
            .collect()
    }
}
/// Certificate for every permitted switch, using one pointwise dominating
/// kernel. Distinct decays are separate basis functions: max_m integral(phi_m)
/// does not dominate integral(max_m phi_m). For each beta take the largest
/// nonnegative coefficient across the ensemble, then integrate their sum.
/// The envelope can be conservative; failure is not proof of explosion.
pub fn validate_ensemble(models: &[Parameters], margin: f64, iterations: usize) -> Result<f64> {
    let first = models.first().ok_or("empty parameter ensemble")?;
    let n = first.channels.len();
    let mut basis = BTreeMap::<u64, Vec<Vec<f64>>>::new();
    for m in models {
        m.validate(margin, iterations)?;
        if m.channels.len() != n
            || m.channels
                .iter()
                .zip(&first.channels)
                .any(|(a, b)| a.kind != b.kind || a.weights.len() != b.weights.len())
        {
            return Err("incompatible hidden-state channels".into());
        }
        let mut coefficients = BTreeMap::<u64, Vec<Vec<f64>>>::new();
        for (k, beta) in m.beta.iter().enumerate() {
            let at = coefficients
                .entry(beta.to_bits())
                .or_insert_with(|| vec![vec![0.0; n]; n]);
            for (i, row) in m.excitation.iter().enumerate() {
                for (j, a) in row.iter().enumerate() {
                    at[i][j] = nonnegative_add_upper(at[i][j], a[k])?;
                }
            }
        }
        for (beta, coefficients) in coefficients {
            let upper = basis.entry(beta).or_insert_with(|| vec![vec![0.0; n]; n]);
            for (i, row) in coefficients.iter().enumerate() {
                for (j, coefficient) in row.iter().enumerate() {
                    upper[i][j] = upper[i][j].max(*coefficient);
                }
            }
        }
    }
    let mut dominating = vec![vec![0.0_f64; n]; n];
    for upper in basis.values() {
        for (i, row) in upper.iter().enumerate() {
            for (j, coefficient) in row.iter().enumerate() {
                dominating[i][j] = nonnegative_add_upper(dominating[i][j], *coefficient)?;
            }
        }
    }
    Ok(stability_certificate(&dominating, margin, iterations)?.0)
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    pub time: f64,
    pub h: Vec<Vec<f64>>,
    /// Required on restoration; dimension equality alone is not compatibility.
    pub basis: MemoryBasis,
}
impl Memory {
    pub fn validate(&self, p: &Parameters) -> Result<()> {
        if !self.time.is_finite()
            || !self.basis.matches(p)
            || p.beta.is_empty()
            || p.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || self.h.len() != p.channels.len()
            || self
                .h
                .iter()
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
        for row in &mut self.h {
            for (h, b) in row.iter_mut().zip(&p.beta) {
                *h *= (-b * (time - self.time)).exp();
            }
        }
        self.time = time;
        Ok(())
    }
    /// Bound the effect of a declared initial memory error after the same
    /// subsequent observed events under the same basis. This is an intensity
    /// error only, not a value-error certificate or permission to trade.
    pub fn history_rate_error(
        &self,
        p: &Parameters,
        initial_error: &[Vec<f64>],
        end: f64,
    ) -> Result<Vec<f64>> {
        self.validate(p)?;
        if !end.is_finite()
            || end < self.time
            || initial_error.len() != self.h.len()
            || initial_error.iter().any(|row| {
                row.len() != p.beta.len() || row.iter().any(|x| !x.is_finite() || *x < 0.0)
            })
            || p.excitation.len() != p.channels.len()
            || p.excitation.iter().any(|row| {
                row.len() != p.channels.len()
                    || row.iter().any(|a| {
                        a.len() != p.beta.len() || a.iter().any(|x| !x.is_finite() || *x < 0.0)
                    })
            })
        {
            return Err("unknown or incompatible Hawkes history-error bound".into());
        }
        let dt = end - self.time;
        p.excitation
            .iter()
            .map(|row| {
                let mut bound = 0.0;
                for (a, error) in row.iter().zip(initial_error) {
                    for ((a, error), beta) in a.iter().zip(error).zip(&p.beta) {
                        // Decay before multiplying: a finite interval must not
                        // overflow merely because a * error alone would.
                        bound += a * (error * (-beta * dt).exp());
                    }
                }
                if bound.is_finite() {
                    Ok(bound)
                } else {
                    Err("Hawkes history-error bound overflow".into())
                }
            })
            .collect()
    }
    /// Certified upper bound on the expected number of events of every
    /// channel in the next `tau` seconds, whatever the covariates and the
    /// controller do (#107 item 2):
    ///
    ///   E[N(tau)] <= (I - B)^-1 (cap tau + c(h)),  c_e = sum_jk A_ejk h_jk / beta_k,
    ///
    /// with B the dominating integrated kernel sum_k A_ejk (marks g < 1).
    /// Cluster argument: each baseline immigrant (rate <= cap, as
    /// baseline = cap·sigmoid) and the decaying current memory create
    /// direct offspring with expected counts B and c(h); counting every
    /// descendant, including those after tau, only adds nonnegative terms.
    /// The Neumann series is bounded through the stability witness w with
    /// B w <= rho w, rho < 1: (I - B)^-1 u <= max_e(u_e / w_e) / (1 - rho) w.
    /// All arithmetic rounds upward.
    pub fn expected_events_upper(&self, p: &Parameters, tau: f64) -> Result<Vec<f64>> {
        self.validate(p)?;
        if !tau.is_finite() || tau < 0.0 {
            return Err("invalid expected-event horizon".into());
        }
        let n = p.channels.len();
        let mut u = Vec::with_capacity(n);
        for (e, channel) in p.channels.iter().enumerate() {
            let mut value = nonnegative_product_upper(channel.cap, tau)?;
            for (j, row) in p.excitation[e].iter().enumerate() {
                for (k, a) in row.iter().enumerate() {
                    let h = self.h[j][k];
                    if !h.is_finite() || h < 0.0 {
                        return Err("negative or nonfinite Hawkes memory".into());
                    }
                    let direct = nonnegative_product_upper(*a, h)?;
                    let direct = if direct == 0.0 {
                        0.0
                    } else {
                        (direct / p.beta[k]).next_up()
                    };
                    value = nonnegative_add_upper(value, direct)?;
                }
            }
            u.push(value);
        }
        let (rho, witness) = stability_certificate(&p.integrated()?, 0.0, 10_000)?;
        if !(rho < 1.0) {
            return Err("Hawkes kernel is not certified subcritical".into());
        }
        let scale = u
            .iter()
            .zip(&witness)
            .map(|(a, w)| if *a == 0.0 { 0.0 } else { (a / w).next_up() })
            .fold(0.0, f64::max);
        let factor = (scale / (1.0 - rho).next_down()).next_up();
        if !factor.is_finite() {
            return Err("expected-event bound overflow".into());
        }
        witness
            .iter()
            .map(|w| nonnegative_product_upper(factor, *w))
            .collect()
    }
    /// Root counts Λ_j = cap_j τ + c_j(h) of the dominating cluster process
    /// in the next `tau` seconds: baseline immigrants (rate <= cap) plus the
    /// direct children of the current memory (c_e = Σ_jk A_ejk h_jk / β_k).
    /// Both are Poisson counts of independent roots (rounded upward).
    pub fn root_counts_upper(&self, p: &Parameters, tau: f64) -> Result<Vec<f64>> {
        self.validate(p)?;
        if !tau.is_finite() || tau < 0.0 {
            return Err("invalid Hawkes root horizon".into());
        }
        let mut out = Vec::with_capacity(p.channels.len());
        for (e, channel) in p.channels.iter().enumerate() {
            let mut value = nonnegative_product_upper(channel.cap, tau)?;
            for (j, row) in p.excitation[e].iter().enumerate() {
                for (k, a) in row.iter().enumerate() {
                    let h = self.h[j][k];
                    if !h.is_finite() || h < 0.0 {
                        return Err("negative or nonfinite Hawkes memory".into());
                    }
                    let direct = nonnegative_product_upper(*a, h)?;
                    if direct > 0.0 {
                        value = nonnegative_add_upper(value, (direct / p.beta[k]).next_up())?;
                    }
                }
            }
            out.push(value);
        }
        Ok(out)
    }
    /// Certified upper bound on E[z^N] for the total event count N of the
    /// dominating process in the next `tau` seconds, z >= 1 (#107 item 2,
    /// lemma U4). Offspring of a type-j event of type e are Poisson with mean
    /// <= B_ej (marks g < 1 thin a Poisson count), so a type-j root's total
    /// progeny T_j has the generating function G = lim F^n(1),
    ///   F_j(x) = z exp(Σ_e B_ej (x_e − 1)).
    /// F is monotone; a supersolution y >= 1 with F(y) <= y (checked with
    /// upward rounding) gives G <= y. Roots are independent Poisson counts Λ_j,
    /// so E[z^N] <= exp(Σ_j Λ_j (y_j − 1)). None when no supersolution is
    /// found (the moment may be infinite): never a filled-in value.
    pub fn count_power_upper(&self, p: &Parameters, tau: f64, z: f64) -> Result<Option<f64>> {
        if !z.is_finite() || z < 1.0 {
            return Err("count generating argument must be at least 1".into());
        }
        let roots = self.root_counts_upper(p, tau)?;
        let b = p.integrated()?;
        let n = b.len();
        let step = |x: &[f64]| -> Option<Vec<f64>> {
            (0..n)
                .map(|j| {
                    let mut exponent = 0.0f64;
                    for e in 0..n {
                        let excess = (x[e] - 1.0).next_up().max(0.0);
                        exponent = (exponent + (b[e][j] * excess).next_up()).next_up();
                    }
                    let value = (z * exponent.exp().next_up()).next_up();
                    value.is_finite().then_some(value)
                })
                .collect()
        };
        let mut x = vec![1.0; n];
        let mut certified = None;
        for _ in 0..10_000 {
            let next = match step(&x) {
                Some(next) => next,
                None => return Ok(None),
            };
            // Try an inflated candidate as a supersolution.
            let candidate: Vec<f64> = next
                .iter()
                .map(|v| (1.0 + (v - 1.0) * (1.0 + 1e-6)).next_up().max(*v))
                .collect();
            if let Some(image) = step(&candidate)
                && image.iter().zip(&candidate).all(|(f, y)| f <= y)
            {
                certified = Some(candidate);
                break;
            }
            if next.iter().any(|v| *v > 1e12) {
                return Ok(None);
            }
            x = next;
        }
        let Some(y) = certified else {
            return Ok(None);
        };
        let mut exponent = 0.0f64;
        for (root, yj) in roots.iter().zip(&y) {
            exponent = (exponent + (root * (yj - 1.0).next_up()).next_up()).next_up();
        }
        let value = exponent.exp().next_up();
        Ok(value.is_finite().then_some(value))
    }
    pub fn rates(&self, p: &Parameters, features: &[f64]) -> Result<Vec<f64>> {
        self.validate(p)?;
        let mut out = p.baseline(features)?;
        for (e, r) in p.excitation.iter().enumerate() {
            for (j, a) in r.iter().enumerate() {
                for (k, v) in a.iter().enumerate() {
                    out[e] += v * self.h[j][k];
                }
            }
        }
        if out.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return Err("intensity overflow".into());
        }
        Ok(out)
    }
    pub fn integrated_rate(&self, p: &Parameters, features: &[f64], end: f64) -> Result<f64> {
        self.integrated_rate_enabled(p, features, end, &vec![true; p.channels.len()])
    }
    pub fn integrated_rate_enabled(
        &self,
        p: &Parameters,
        features: &[f64],
        end: f64,
        enabled: &[bool],
    ) -> Result<f64> {
        self.validate(p)?;
        if !end.is_finite() || end < self.time || enabled.len() != p.channels.len() {
            return Err("invalid exposure interval".into());
        }
        let dt = end - self.time;
        let mut v = p
            .baseline(features)?
            .iter()
            .zip(enabled)
            .filter(|(_, on)| **on)
            .map(|(v, _)| *v)
            .sum::<f64>()
            * dt;
        for (row, on) in p.excitation.iter().zip(enabled) {
            if !on {
                continue;
            }
            for (j, a) in row.iter().enumerate() {
                for (k, x) in a.iter().enumerate() {
                    v += x * self.h[j][k] * (-(-p.beta[k] * dt).exp_m1()) / p.beta[k];
                }
            }
        }
        if !v.is_finite() {
            return Err("integrated intensity overflow".into());
        }
        Ok(v)
    }
    pub fn excite(&mut self, p: &Parameters, event: usize, mark: &Mark) -> Result<()> {
        self.validate(p)?;
        let c = p.channels.get(event).ok_or("unknown event channel")?;
        let g = c.excitation_strength(mark.quantity)?;
        for (h, b) in self.h[event].iter_mut().zip(&p.beta) {
            *h += b * g;
            if !h.is_finite() {
                return Err("memory overflow".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExactEvent {
    pub time: f64,
    pub channel: usize,
    pub mark: Mark,
    pub features_after: Vec<f64>,
    #[serde(default)]
    pub mark_context_after: Option<MarkContext>,
}
/// Only for actually observed latent events or data-augmentation paths. Public
/// aggTrade/depth rows must instead go through the marginal observation bridge.
pub fn exact_nll(
    p: &Parameters,
    initial_features: &[f64],
    origin: f64,
    end: f64,
    events: &[ExactEvent],
) -> Result<f64> {
    exact_nll_with_context(p, initial_features, origin, end, events, None)
}

/// Initial support covers the no-event exposure; each event supplies the next
/// interval support. Missing cancellation context is an error, not an approximation.
///
/// The intensity is the predictable (left-continuous) one,
///   lambda_e(t) = mu_e(x(t-)) + sum_{j,k} A_ejk h_jk(t-),
///   h_jk(t-) = sum_{t_i < t, channel j} beta_k g_i exp(-beta_k (t - t_i)),
/// with a STRICT inequality: records sharing one timestamp (a batch at the
/// recording resolution) are all scored at the left limit and excite only
/// later times. Exciting them sequentially would charge -ln(mu + A beta g) to
/// the second record of a tie, which is unbounded below in beta while its
/// compensator cost stays below A g, so the likelihood had no maximiser.
pub fn exact_nll_with_context(
    p: &Parameters,
    initial_features: &[f64],
    origin: f64,
    end: f64,
    events: &[ExactEvent],
    initial_context: Option<&MarkContext>,
) -> Result<f64> {
    exact_nll_conditional(
        p,
        initial_features,
        origin,
        end,
        &[],
        events,
        initial_context,
    )
}

/// Within-cell imputation of tied record times.
///
/// A record stamped t at resolution delta happened somewhere in the cell
/// [t, t + delta). Scoring the k records of a tie all at the left limit
/// (no mutual excitation) drops every parent-child pair inside one cell, a
/// bias that grows with beta*delta and rate*delta (review: beta -66% at
/// beta*delta = 0.5). Given that k events fall in a cell of width w and the
/// intensity is roughly constant across it, their latent times are the
/// order statistics of k uniforms, with
///   E[s_(m)] = t + w m/(k+1),  m = 1..k.
/// The k records are therefore placed at those expected positions, in
/// record order, and scored sequentially. Every lag inside a cell is then at
/// least w/(k+1) > 0, so each excitation term a beta g exp(-beta L) is at
/// most a g/(e L) for all beta: the likelihood stays bounded without the
/// left-limit device. w = min(delta, next distinct record - t, end - t)
/// keeps the order of records; w = 0 (a tie at the window end) leaves the
/// batch at t, where the left-limit batch rule of `exact_nll_conditional`
/// still applies. Singletons are not moved. This is an imputation, not the
/// exact interval-censored likelihood: it replaces latent lags by their
/// expectations (independent check, delta = 10 ms, beta = 50: beta about
/// -5%; delta = 1 ms: within 0.1% of the exact-time fit).
pub fn spread_tied_times(times: &[f64], resolution: f64, end: f64) -> Result<Vec<f64>> {
    if !resolution.is_finite() || resolution <= 0.0 || !end.is_finite() {
        return Err("invalid tie imputation contract".into());
    }
    let mut out = times.to_vec();
    let mut i = 0;
    while i < times.len() {
        let t = times[i];
        if !t.is_finite() || t > end || (i > 0 && t < times[i - 1]) {
            return Err("tie imputation needs ordered records inside the window".into());
        }
        let mut j = i + 1;
        while j < times.len() && times[j] == t {
            j += 1;
        }
        let k = j - i;
        if k > 1 {
            let next = times.get(j).copied().unwrap_or(end);
            let width = resolution.min(next - t).min(end - t);
            if width > 0.0 {
                for (m, slot) in out[i..j].iter_mut().enumerate() {
                    *slot = t + width * (m + 1) as f64 / (k + 1) as f64;
                }
            }
        }
        i = j;
    }
    Ok(out)
}
/// `events` with tied times replaced by `spread_tied_times`.
pub fn spread_tied_events(
    events: &[ExactEvent],
    resolution: f64,
    end: f64,
) -> Result<Vec<ExactEvent>> {
    let times: Vec<f64> = events.iter().map(|e| e.time).collect();
    let spread = spread_tied_times(&times, resolution, end)?;
    Ok(events
        .iter()
        .zip(spread)
        .map(|(e, time)| ExactEvent { time, ..e.clone() })
        .collect())
}

/// Memory at `origin` conditional on the recorded pre-window history:
///   h_jk(origin) = sum_{t_i < origin, channel j} beta_k g_i exp(-beta_k (origin - t_i)).
/// `warmup` events only excite; they never enter the likelihood. History before
/// the first warm-up record is still omitted; its contribution to h decays as
/// exp(-beta_min * (origin - first warm-up time)), so the warm-up must span
/// many 1/beta_min (or the window must genuinely start from rest).
pub fn warmed_memory(p: &Parameters, origin: f64, warmup: &[ExactEvent]) -> Result<Memory> {
    let start = warmup.first().map_or(origin, |e| e.time);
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

/// `exact_nll_with_context` conditioned on the pre-window history F_origin
/// (see `warmed_memory`). With h(origin)=0 every window misses the
/// excitation inherited from earlier events, about n*Lambda/beta events per
/// window (n branching ratio, Lambda total rate), which the fit absorbs into
/// the baseline: a relative baseline bias of order n/(beta*W) for windows of
/// length W.
pub fn exact_nll_conditional(
    p: &Parameters,
    initial_features: &[f64],
    origin: f64,
    end: f64,
    warmup: &[ExactEvent],
    events: &[ExactEvent],
    initial_context: Option<&MarkContext>,
) -> Result<f64> {
    exact_nll_covariates(
        p,
        initial_features,
        origin,
        end,
        warmup,
        events,
        &[],
        initial_context,
    )
}
/// [`exact_nll_conditional`] with baseline covariates that also change
/// between events (`changes`: time-ordered (time, features) of a
/// queue-reactive baseline, e.g. the book's depth imbalance at each
/// record): at a change the intensity is integrated up to it with the old
/// features. A change at an event's timestamp applies after the event
/// (the event reads the left limit, like a tied batch).
#[allow(clippy::too_many_arguments)]
pub fn exact_nll_covariates(
    p: &Parameters,
    initial_features: &[f64],
    origin: f64,
    end: f64,
    warmup: &[ExactEvent],
    events: &[ExactEvent],
    changes: &[(f64, Vec<f64>)],
    initial_context: Option<&MarkContext>,
) -> Result<f64> {
    p.validate(0.0, 10000)?;
    if changes.windows(2).any(|w| w[1].0 < w[0].0)
        || changes.iter().any(|(t, f)| {
            !t.is_finite() || *t < origin || *t > end || f.len() != initial_features.len()
        })
    {
        return Err("invalid covariate changes".into());
    }
    let mut next_change = 0usize;
    let mut context = initial_context.cloned().unwrap_or_else(|| MarkContext {
        bounds: vec![None; p.channels.len()],
    });
    let mut memory = warmed_memory(p, origin, warmup)?;
    let mut features = initial_features.to_vec();
    // Left-limit baseline features of the current timestamp batch.
    let mut batch_features = features.clone();
    let mut pending: Vec<(usize, Mark)> = Vec::new();
    let mut nll = 0.0;
    for event in events {
        if event.time > end {
            return Err("training event after cutoff".into());
        }
        if event.time < memory.time {
            return Err("training events are not time ordered".into());
        }
        // Covariate changes strictly before this event.
        while let Some((at, new)) = changes.get(next_change)
            && *at < event.time
        {
            if *at > memory.time {
                for (channel, mark) in pending.drain(..) {
                    memory.excite(p, channel, &mark)?;
                }
                let enabled = context.enabled(p)?;
                nll += memory.integrated_rate_enabled(p, &features, *at, &enabled)?;
                memory.advance(p, *at)?;
            }
            features = new.clone();
            batch_features = features.clone();
            next_change += 1;
        }
        if event.time > memory.time {
            // Time moves strictly forward: the previous batch now excites.
            for (channel, mark) in pending.drain(..) {
                memory.excite(p, channel, &mark)?;
            }
            let enabled = context.enabled(p)?;
            nll += memory.integrated_rate_enabled(p, &features, event.time, &enabled)?;
            memory.advance(p, event.time)?;
            batch_features = features.clone();
        }
        let rate = *memory
            .rates(p, &batch_features)?
            .get(event.channel)
            .ok_or("unknown training channel")?;
        // Mark support is physical and sequential (a tied cancellation cannot
        // remove liquidity an earlier tied record already removed).
        let lp = context.log_probability(p, event.channel, &event.mark)?;
        if rate <= 0.0 || !lp.is_finite() {
            return Err("unsupported event in likelihood".into());
        }
        nll -= rate.ln() + lp;
        if event.mark.quantity <= 0 || event.channel >= p.channels.len() {
            return Err("invalid event mark".into());
        }
        pending.push((event.channel, event.mark.clone()));
        features = event.features_after.clone();
        context = event
            .mark_context_after
            .clone()
            .unwrap_or_else(|| MarkContext {
                bounds: vec![None; p.channels.len()],
            });
    }
    for (channel, mark) in pending.drain(..) {
        memory.excite(p, channel, &mark)?;
    }
    for (at, new) in &changes[next_change..] {
        if *at > memory.time {
            let enabled = context.enabled(p)?;
            nll += memory.integrated_rate_enabled(p, &features, *at, &enabled)?;
            memory.advance(p, *at)?;
        }
        features = new.clone();
    }
    nll += memory.integrated_rate_enabled(p, &features, end, &context.enabled(p)?)?;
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
    pub fn enabled(&self, p: &Parameters) -> Result<Vec<bool>> {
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
                ) => Ok(c.marks.bounded_mass(b)? > 0.0),
                (None, EventKind::RemoveBid | EventKind::RemoveAsk) => {
                    Err("cancellation requires physical mark context".into())
                }
                // An addition without book context asserts that every offset
                // of its law is legal (e.g. joining the best quote only).
                (None, _) => Ok(true),
                (Some(_), _) => Err("unexpected bounded mark channel".into()),
            })
            .collect()
    }
    pub fn log_probability(&self, p: &Parameters, channel: usize, mark: &Mark) -> Result<f64> {
        self.enabled(p)?;
        let c = p.channels.get(channel).ok_or("unknown mark channel")?;
        match &self.bounds[channel] {
            Some(b) => c.marks.bounded_log_probability(mark, b),
            None => Ok(c.marks.log_probability(mark)),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// One self-exciting channel, constant baseline mu = cap*sigmoid(0) = cap/2,
    /// a single kernel with integrated mass `a`, and unit marks with
    /// g = 1/(1+mark_scale).
    pub(crate) fn single(mu: f64, a: f64, beta: f64, mark_scale: f64) -> Parameters {
        Parameters {
            beta: vec![beta],
            excitation: vec![vec![vec![a]]],
            channels: vec![Channel {
                kind: EventKind::ConsumeBid,
                cap: 2.0 * mu,
                weights: vec![0.0],
                mark_scale,
                marks: MarkLaw {
                    bins: vec![MarkBin {
                        lower: 1,
                        upper: 1,
                        offset: 0,
                        probability: 0.5,
                    }],
                    tail_start: 2,
                    tail_probability: 0.5,
                    tail_success: 0.5,
                    tail_offset: 0,
                },
            }],
        }
    }
    fn unit(time: f64) -> ExactEvent {
        ExactEvent {
            time,
            channel: 0,
            mark: Mark {
                quantity: 1,
                offset: 0,
            },
            features_after: vec![1.0],
            mark_context_after: None,
        }
    }

    #[test]
    fn restored_memory_refuses_a_different_decay_or_mark_basis() {
        let p = single(1.0, 0.4, 2.0, 1.0);
        let mut memory = Memory::empty(&p, 3.0).unwrap();
        memory.excite(&p, 0, &unit(3.0).mark).unwrap();
        let encoded = serde_json::to_vec(&memory).unwrap();
        let restored: Memory = serde_json::from_slice(&encoded).unwrap();
        restored.validate(&p).unwrap();
        assert_eq!(restored.h, memory.h);

        for changed in [single(1.0, 0.4, 0.5, 1.0), single(1.0, 0.4, 2.0, 4.0)] {
            let mut copy = restored.clone();
            assert!(copy.advance(&changed, 4.0).is_err());
            assert_eq!(copy.h, restored.h);
            assert_eq!(copy.time, restored.time);
            assert!(copy.rates(&changed, &[1.0]).is_err());
        }
        let mut changed = p.clone();
        changed.channels[0].kind = EventKind::ConsumeAsk;
        assert!(restored.validate(&changed).is_err());

        // A missing basis cannot be silently attributed to the current beta.
        let mut old = serde_json::to_value(&memory).unwrap();
        old.as_object_mut().unwrap().remove("basis");
        assert!(serde_json::from_value::<Memory>(old).is_err());
    }

    #[test]
    fn missing_history_bound_matches_the_same_events_under_one_basis() {
        let p = single(1.0, 0.4, 2.0, 1.0);
        let mut known = Memory::from_state(&p, 0.0, vec![vec![1.5]]).unwrap();
        let mut reset = Memory::empty(&p, 0.0).unwrap();
        let origin = reset.clone();
        for time in [0.2, 0.6, 1.0] {
            known.advance(&p, time).unwrap();
            reset.advance(&p, time).unwrap();
            known.excite(&p, 0, &unit(time).mark).unwrap();
            reset.excite(&p, 0, &unit(time).mark).unwrap();
            let bound = origin.history_rate_error(&p, &[vec![1.5]], time).unwrap()[0];
            let exact = 0.4 * 1.5 * (-2.0 * time).exp();
            let actual =
                (known.rates(&p, &[1.0]).unwrap()[0] - reset.rates(&p, &[1.0]).unwrap()[0]).abs();
            assert!((bound - exact).abs() < 1e-14);
            assert!((actual - bound).abs() < 1e-14);
        }
        assert!(
            origin
                .history_rate_error(&p, &[vec![f64::INFINITY]], 1.0)
                .is_err()
        );
        assert!(origin.history_rate_error(&p, &[], 1.0).is_err());
        assert!(origin.history_rate_error(&p, &[vec![1.5]], -1.0).is_err());
    }

    #[test]
    fn ensemble_domination_cannot_reuse_integrated_bound_across_different_decays() {
        let slow = single(1.0, 0.6, 1.0, 1.0);
        let fast = single(1.0, 0.6, 10.0, 1.0);
        // Both individual branching bounds are .6, but their pointwise
        // exponential-kernel envelope is larger: .6 cannot certify switches.
        slow.validate(0.0, 1000).unwrap();
        fast.validate(0.0, 1000).unwrap();
        assert!(validate_ensemble(&[slow.clone(), fast], 0.0, 1000).is_err());
        let mut same_basis = slow.clone();
        same_basis.channels[0].cap = 4.0;
        assert!((validate_ensemble(&[slow, same_basis], 0.0, 1000).unwrap() - 0.6).abs() < 1e-12);
        let mut repeated = single(1.0, 0.2, 1.0, 1.0);
        repeated.beta.push(1.0);
        repeated.excitation[0][0].push(0.3);
        // Duplicate rates inside one law add before the ensemble maximum.
        assert!((validate_ensemble(&[repeated], 0.0, 1000).unwrap() - 0.5).abs() < 1e-12);
    }

    /// Two events recorded at the same instant. The intensity is predictable
    /// (left-continuous): lambda(t) = mu + sum_{t_i < t} a*beta*g*exp(-beta(t-t_i)),
    /// strict inequality, so a tied event cannot excite its partner. Then
    ///   NLL = mu*T - 2 ln mu + 2 a g (1 - exp(-beta (T - t))) - 2 ln F(mark)
    /// which is bounded in beta. The sequential update instead charged
    /// -ln(mu + a beta g) for the second event, unbounded below as beta grows.
    #[test]
    fn tied_timestamps_do_not_excite_each_other() {
        let (mu, a, scale, t, end) = (1.0, 0.5, 1.0, 1.0, 2.0);
        let g = 1.0 / (1.0 + scale);
        let lp = (0.5_f64).ln();
        for beta in [1.0, 1e2, 1e4, 1e6, 1e9] {
            let p = single(mu, a, beta, scale);
            let nll = exact_nll(&p, &[1.0], 0.0, end, &[unit(t), unit(t)]).unwrap();
            let exact =
                mu * end - 2.0 * mu.ln() + 2.0 * a * g * (-(-beta * (end - t)).exp_m1()) - 2.0 * lp;
            assert!(
                (nll - exact).abs() < 1e-9,
                "beta {beta}: {nll} vs predictable {exact}"
            );
        }
    }

    /// Imputed tie positions: k tied records at t move to t + w m/(k+1)
    /// with w = min(delta, next record - t, end - t); singletons stay. After
    /// imputation the sequential likelihood of a tie is bounded in beta
    /// (a beta g exp(-beta L) <= a g/(e L) with L = w/3).
    #[test]
    fn spread_ties_are_ordered_inside_the_cell_and_bounded_in_beta() {
        let times = [0.5, 1.0, 1.0, 1.0, 1.0005, 2.0, 2.0];
        let spread = spread_tied_times(&times, 1e-3, 2.0).unwrap();
        assert_eq!(spread[0], 0.5);
        // Cell width limited by the next record at 1.0005.
        for (m, s) in spread[1..4].iter().enumerate() {
            assert!((s - (1.0 + 5e-4 * (m + 1) as f64 / 4.0)).abs() < 1e-15);
        }
        assert_eq!(spread[4], 1.0005);
        // A tie at the window end has zero width and stays a batch.
        assert_eq!(&spread[5..], &[2.0, 2.0]);
        assert!(spread.windows(2).all(|w| w[0] <= w[1]));
        assert!(spread_tied_times(&[1.0, 0.5], 1e-3, 2.0).is_err());
        let events = spread_tied_events(&[unit(1.0), unit(1.0)], 1e-3, 2.0).unwrap();
        let nll = |beta: f64| {
            let p = single(1.0, 0.5, beta, 1.0);
            exact_nll(&p, &[1.0], 0.0, 2.0, &events).unwrap()
        };
        let floor = (1..=6)
            .map(|e| nll(10f64.powi(e)))
            .fold(f64::INFINITY, f64::min);
        assert!(floor.is_finite());
        assert!(nll(1e9) >= floor - 1e-9 && nll(1e12) >= floor - 1e-9);
    }
}
