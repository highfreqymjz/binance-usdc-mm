//! Censored likelihood for the model's conditional service allocation
//! (final design §6.3: F = Q is right-censored potential service, F < Q a
//! complete exposure with mass P(K = F)).
//!
//! Each matured front-of-queue step adds the interval [F, F] (or [Q, V]
//! when F = Q) of S ~ Binomial(V, p_c). Its weight is discounted by
//! ρ = exp(−η Δt) with η of the queue block (`Forgetting`, shared with the
//! removal odds ω: service and queue removal are one block of statistical
//! meaning), and ∂w/∂η = ρ(∂w − Δt w) is carried with it. The fitted
//! logit φ maximizes Σ w_i ln P(S ∈ I_i); before a new interval is taken,
//! its score s = E[S | I] − Vp and information Var(S) − Var(S | I) at φ̂,
//! with ∂φ̂/∂η = Σ ∂w_i s_i(φ̂) / Σ w_i (Var S − Var(S | I_i)) by the
//! implicit function of the score equation, move the block's η.
use super::private_calibration::Forgetting;
use mm_core::control::model::{ConditionalServiceLaw, ServiceCondition, ServiceRow};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntervalCount {
    lower: u64,
    upper: u64,
    /// Observations of this interval (evidence, undiscounted).
    count: u64,
    /// Their discounted likelihood weight and its η-derivative.
    weight: f64,
    d_weight: f64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cohort {
    fitted: ServiceRow,
    intervals: Vec<IntervalCount>,
    /// Core clock of the weights.
    last_ns: u64,
}

impl Cohort {
    fn discount(&mut self, now_ns: u64, forgetting: &mut Forgetting) {
        forgetting.project(member_key(self.fitted.condition), now_ns);
        if now_ns > self.last_ns {
            let seconds = (now_ns - self.last_ns) as f64 / 1e9;
            let rho = (-forgetting.per_second() * seconds).exp();
            if rho.is_finite() {
                for row in &mut self.intervals {
                    row.d_weight = rho * (row.d_weight - seconds * row.weight);
                    row.weight *= rho;
                }
            }
            self.last_ns = now_ns;
        }
    }
}

/// ln Γ(x), x > 0 (Lanczos, g = 7, n = 9; relative error below 1e-13).
fn ln_gamma(x: f64) -> f64 {
    const COEFFICIENTS: [f64; 9] = [
        0.999_999_999_999_809_9, 676.520_368_121_885_1, -1_259.139_216_722_402_8,
        771.323_428_777_653_1, -176.615_029_162_140_6, 12.507_343_278_686_905,
        -0.138_571_095_265_720_12, 9.984_369_578_019_572e-6, 1.505_632_735_149_311_6e-7,
    ];
    let z = x - 1.0;
    let mut sum = COEFFICIENTS[0];
    for (i, coefficient) in COEFFICIENTS.iter().enumerate().skip(1) {
        sum += coefficient / (z + i as f64);
    }
    let t = z + 7.5;
    0.5 * (2.0 * std::f64::consts::PI).ln() + (z + 0.5) * t.ln() - t + sum.ln()
}

/// ln P(lower ≤ S ≤ upper), E[S | ·] and Var(S | ·) for S ~ Binomial(n, p),
/// by the recurrences from the interval's modal term (every relative
/// weight at most one).
fn truncated(n: u64, p: f64, lower: u64, upper: u64) -> (f64, f64, f64) {
    if p <= 0.0 {
        return (if lower == 0 { 0.0 } else { f64::NEG_INFINITY }, 0.0, 0.0);
    }
    if p >= 1.0 {
        return (if upper == n { 0.0 } else { f64::NEG_INFINITY }, n as f64, 0.0);
    }
    let mode = (((n as f64 + 1.0) * p).floor() as u64).clamp(lower, upper);
    let ln_mode = ln_gamma(n as f64 + 1.0) - ln_gamma(mode as f64 + 1.0) - ln_gamma((n - mode) as f64 + 1.0)
        + mode as f64 * p.ln() + (n - mode) as f64 * (1.0 - p).ln();
    let (mut mass, mut first, mut second) = (1.0, mode as f64, (mode as f64).powi(2));
    let mut weight = 1.0;
    for k in mode..upper {
        weight *= (n - k) as f64 * p / ((k + 1) as f64 * (1.0 - p));
        mass += weight;
        first += weight * (k + 1) as f64;
        second += weight * ((k + 1) as f64).powi(2);
    }
    weight = 1.0;
    for k in (lower + 1..=mode).rev() {
        weight *= k as f64 * (1.0 - p) / ((n - k + 1) as f64 * p);
        mass += weight;
        first += weight * (k - 1) as f64;
        second += weight * ((k - 1) as f64).powi(2);
    }
    let mean = first / mass;
    (ln_mode + mass.ln(), mean, (second / mass - mean * mean).max(0.0))
}

/// Halvings of [0, 1] until no binary64 midpoint is left (the subnormal
/// range included): the bisection of the score runs to the resolution of
/// the representation, not to a chosen count.
const BISECTIONS: usize = f64::MANTISSA_DIGITS as usize + 1023;

/// The member key of a service cohort in the queue block: FNV-1a over the
/// condition's fields, never the removal odds' key 0.
pub(super) fn member_key(condition: ServiceCondition) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for field in [condition.side as u64, condition.distance_ticks as u64, condition.order_lots, condition.ordinary_lots] {
        for byte in field.to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash.max(1)
}

const SERVICE_SAMPLE_VERSION: u32 = 2;

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "StoredServiceCalibration")]
pub(super) struct ServiceCalibration {
    sample_version: u32,
    cohorts: Vec<Cohort>,
    pub revision: u64,
    resource_omissions: u64,
    inconsistent: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredServiceCalibration {
    sample_version: u32,
    cohorts: Vec<Cohort>,
    revision: u64,
    resource_omissions: u64,
    inconsistent: u64,
}

impl Default for ServiceCalibration {
    fn default() -> Self {
        Self { sample_version: SERVICE_SAMPLE_VERSION, cohorts: Vec::new(), revision: 0,
            resource_omissions: 0, inconsistent: 0 }
    }
}

impl TryFrom<StoredServiceCalibration> for ServiceCalibration {
    type Error = &'static str;

    fn try_from(stored: StoredServiceCalibration) -> Result<Self, Self::Error> {
        if stored.sample_version != SERVICE_SAMPLE_VERSION {
            return Err("service calibration sample version mismatch");
        }
        let mut previous_condition = None;
        for cohort in &stored.cohorts {
            let condition = cohort.fitted.condition;
            if condition.ordinary_lots == 0
                || condition.ordinary_lots > (1u64 << 53)
                || condition.order_lots == 0
                || condition.side > 1
                || !cohort.fitted.allocation_probability.is_finite()
                || !(0.0..=1.0).contains(&cohort.fitted.allocation_probability)
                || previous_condition.is_some_and(|previous| previous >= condition)
            {
                return Err("invalid conditional service cohort");
            }
            previous_condition = Some(condition);

            let mut observations = 0u64;
            let mut censored = 0u64;
            let mut seen_intervals = std::collections::BTreeSet::new();
            for interval in &cohort.intervals {
                if interval.lower > interval.upper
                    || interval.upper > condition.ordinary_lots
                    || interval.count == 0
                    || !(interval.weight.is_finite() && interval.weight >= 0.0 && interval.weight <= interval.count as f64)
                    || !interval.d_weight.is_finite()
                    || !seen_intervals.insert((interval.lower, interval.upper))
                {
                    return Err("invalid conditional service interval");
                }
                observations = observations.checked_add(interval.count)
                    .ok_or("conditional service observation count overflow")?;
                if interval.upper > interval.lower {
                    censored = censored.checked_add(interval.count)
                        .ok_or("conditional service censor count overflow")?;
                }
            }
            if observations != cohort.fitted.observations
                || censored != cohort.fitted.censored
                || observations == 0
            {
                return Err("conditional service cohort counts do not match its intervals");
            }
        }
        Ok(Self {
            sample_version: stored.sample_version,
            cohorts: stored.cohorts,
            revision: stored.revision,
            resource_omissions: stored.resource_omissions,
            inconsistent: stored.inconsistent,
        })
    }
}

impl ServiceCalibration {
    pub fn law(&self) -> ConditionalServiceLaw {
        ConditionalServiceLaw { rows: self.cohorts.iter().map(|cohort| cohort.fitted.clone()).collect(), public: None }
    }

    /// Σ w of a cohort's retained intervals.
    #[cfg(test)]
    pub(super) fn retained_weight(&self, condition: ServiceCondition) -> f64 {
        self.cohorts.binary_search_by_key(&condition, |cohort| cohort.fitted.condition)
            .ok().map_or(0.0, |index| self.cohorts[index].intervals.iter().map(|row| row.weight).sum())
    }

    pub fn observations_for(&self, condition: ServiceCondition) -> u64 {
        self.cohorts.binary_search_by_key(&condition, |cohort| cohort.fitted.condition)
            .ok().map_or(0, |index| self.cohorts[index].fitted.observations)
    }

    pub fn observe(
        &mut self, condition: ServiceCondition, filled: u64, now_ns: u64, forgetting: &mut Forgetting,
        work_limit: usize, byte_limit: usize,
    ) {
        let n = condition.ordinary_lots;
        if n == 0 || n > (1u64 << 53) || condition.order_lots == 0 || filled > n || filled > condition.order_lots {
            self.inconsistent = self.inconsistent.saturating_add(1);
            return;
        }
        let upper = if filled == condition.order_lots { n } else { filled };
        let key = self.cohorts.binary_search_by_key(&condition, |cohort| cohort.fitted.condition);
        let intervals = key.ok().map(|index| &self.cohorts[index].intervals);
        let duplicate = intervals.and_then(|rows| rows.iter().position(|row| (row.lower, row.upper) == (filled, upper)));
        let cost = intervals.into_iter().flatten().try_fold(0usize, |total, row| {
            total.checked_add(usize::try_from(row.upper - row.lower + 1).ok()?)
        }).and_then(|cost| cost.checked_add(if duplicate.is_some() { 0 } else { usize::try_from(upper - filled + 1).ok()? }))
            .and_then(|cost| cost.checked_mul(BISECTIONS + 2));
        let bytes = self.cohorts.iter().try_fold(0usize, |total, cohort| {
            total.checked_add(std::mem::size_of::<Cohort>())?.checked_add(cohort.intervals.len().checked_mul(std::mem::size_of::<IntervalCount>())?)
        }).and_then(|size| size.checked_add(std::mem::size_of::<Cohort>() + std::mem::size_of::<IntervalCount>()))
            .and_then(|size| size.checked_mul(2));
        if cost.is_none_or(|cost| cost > work_limit) || bytes.is_none_or(|bytes| bytes > byte_limit) {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        // Admit allocations before modifying the fitted cohort. A failed
        // allocation must leave both its likelihood and revision untouched.
        if key.is_err() && self.cohorts.try_reserve(1).is_err() {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        if let Ok(index) = key {
            if duplicate.is_none() && self.cohorts[index].intervals.try_reserve(1).is_err() {
                self.resource_omissions = self.resource_omissions.saturating_add(1);
                return;
            }
        }
        let mut new_intervals = Vec::new();
        if key.is_err() && new_intervals.try_reserve_exact(1).is_err() {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        let index = match key {
            Ok(index) => index,
            Err(index) => {
                self.cohorts.insert(index, Cohort {
                    fitted: ServiceRow { condition, allocation_probability: 0.0, observations: 0, censored: 0 },
                    intervals: new_intervals,
                    last_ns: now_ns,
                });
                index
            }
        };
        let cohort = &mut self.cohorts[index];
        cohort.discount(now_ns, forgetting);
        // The new interval's forward score at the fit formed before it.
        let p = cohort.fitted.allocation_probability;
        if !cohort.intervals.is_empty() && p > 0.0 && p < 1.0 {
            let variance = n as f64 * p * (1.0 - p);
            let (mut d_score, mut information) = (0.0, 0.0);
            for row in &cohort.intervals {
                let (_, mean, conditional) = truncated(n, p, row.lower, row.upper);
                d_score += row.d_weight * (mean - n as f64 * p);
                information += row.weight * (variance - conditional);
            }
            let (_, mean, conditional) = truncated(n, p, filled, upper);
            if information > 0.0 {
                // ∂φ̂/∂η, and the label's forward loss −ln P(S ∈ I) on the
                // first-order logit path.
                let direction = d_score / information;
                let logit = (p / (1.0 - p)).ln();
                forgetting.learn(member_key(condition), now_ns, -(mean - n as f64 * p) * direction,
                    (variance - conditional) * direction * direction, |step| {
                        let moved = 1.0 / (1.0 + (-(logit + step * direction)).exp());
                        -truncated(n, moved, filled, upper).0
                    });
            }
        }
        match duplicate {
            Some(index) => {
                let row = &mut cohort.intervals[index];
                row.count = row.count.saturating_add(1);
                row.weight += 1.0;
            }
            None => cohort.intervals.push(IntervalCount { lower: filled, upper, count: 1, weight: 1.0, d_weight: 0.0 }),
        }
        cohort.fitted.observations = cohort.fitted.observations.saturating_add(1);
        cohort.fitted.censored = cohort.fitted.censored.saturating_add(u64::from(upper > filled));
        // The cohort is a member of the queue block: identifiable while it
        // retains more than one observation's weight.
        let retained = cohort.intervals.iter().fold(mm_core::learning::Discounted::default(), |total, row| {
            mm_core::learning::Discounted { value: total.value + row.weight, d_value: total.d_value + row.d_weight }
        });
        forgetting.register(member_key(condition), now_ns, retained, retained.value);
        // The censored-binomial score in logit(p) is E[S | interval] - np.
        // Its sign brackets the maximum of this log-concave likelihood.
        let mut low = 0.0;
        let mut high = 1.0;
        loop {
            let p = low + (high - low) / 2.0;
            if p == low || p == high { break; }
            let score: f64 = cohort.intervals.iter().map(|row| row.weight
                * (truncated(n, p, row.lower, row.upper).1 - n as f64 * p)).sum();
            if score > 0.0 { low = p; } else { high = p; }
        }
        cohort.fitted.allocation_probability = if cohort.intervals.iter().all(|row| row.lower == 0) { 0.0 }
            else if cohort.intervals.iter().all(|row| row.upper == n) { 1.0 }
            else { low + (high - low) / 2.0 };
        self.revision = self.revision.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: (usize, usize) = (usize::MAX, usize::MAX);

    fn condition(order_lots: u64) -> ServiceCondition {
        ServiceCondition { side: 0, distance_ticks: 0, order_lots, ordinary_lots: 4 }
    }

    fn fitted(calibration: &ServiceCalibration, order_lots: u64) -> f64 {
        calibration.law().probability(condition(order_lots)).unwrap()
    }

    /// Complete exposures (F < Q) are exact: the MLE is ΣF/(V·N).
    #[test]
    fn exact_service_is_the_binomial_mean() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        for (at, filled) in [1u64, 2, 0, 1].into_iter().enumerate() {
            calibration.observe(condition(10), filled, at as u64, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        let p = fitted(&calibration, 10);
        assert!((p - 4.0 / 16.0).abs() < 1e-12, "{p}");
        // Only zeros: the boundary, no mass invented.
        let mut zeros = ServiceCalibration::default();
        zeros.observe(condition(10), 0, 0, &mut forgetting, LIMITS.0, LIMITS.1);
        assert_eq!(fitted(&zeros, 10), 0.0);
    }

    /// F = Q is right-censored potential service S ∈ [Q, V]: it pulls the
    /// estimate above the plug-in F/V that would treat it as exact.
    #[test]
    fn a_full_fill_is_right_censored() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        // Q = 1: fills of 0 and 1 (= Q, censored).
        for (at, filled) in [0u64, 1, 1, 0].into_iter().enumerate() {
            calibration.observe(condition(1), filled, at as u64, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        let p = fitted(&calibration, 1);
        // Plug-in treating F as exact: 2/16. Censored MLE: P(S ≥ 1) = 1/2,
        // so 1 − (1 − p)⁴ = 1/2.
        let censored = 1.0 - 0.5f64.powf(0.25);
        assert!((p - censored).abs() < 1e-9 && p > 2.0 / 16.0, "{p}");
        assert_eq!(calibration.law().rows[0].censored, 2);
    }

    /// The weights decay at the block's η: older intervals weigh less.
    #[test]
    fn weights_follow_the_block_forgetting() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        forgetting.register(0, 0, mm_core::learning::Discounted { value: 10.0, d_value: -10.0 }, 10.0);
        forgetting.learn(0, 0, -1.0, 1.0, |step| -step);
        assert_eq!(forgetting.per_second(), 1.0);
        calibration.observe(condition(10), 0, 0, &mut forgetting, LIMITS.0, LIMITS.1);
        calibration.observe(condition(10), 4, 1_000_000_000, &mut forgetting, LIMITS.0, LIMITS.1);
        // w(0) = e^{-η}, w(4) = 1: p̂ = 4/(4(1 + e^{-η})) at η ≥ 1 moved by the forward error.
        let p = fitted(&calibration, 10);
        assert!(p > 0.5, "{p}");
    }
}
