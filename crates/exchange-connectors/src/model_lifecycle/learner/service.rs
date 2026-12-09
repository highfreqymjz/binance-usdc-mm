//! Censored likelihood for the model's conditional service allocation
//! (final design §3 FIFO, §6.3).
//!
//! The production law serves S ~ Binomial(V, p_c) of a print's ordinary
//! quantity V at the own price from the front of the level, and the own
//! order fills F = min(Q, max(S − A, 0)) behind A external lots
//! (`kernel::market_events`; the declared approximation: allocation
//! independent of queue position given c). A matured step ended by exactly
//! one print at the order's price observes F. The queue ahead A is never an
//! exchange fact: the label pairs F with the Trader's conditional belief
//! π_A at that print (`ExecutionBelief`, the belief the decision acted on,
//! not a hidden true queue), so one observation has the likelihood
//! Σ_a π(a) P(S ∈ I_a) with
//! * F = 0: I_a = [0, a] (nothing reached the order);
//! * 0 < F < Q: I_a = {a + F} (a complete exposure: mass P(K = F));
//! * F = Q: I_a = [a + Q, V] (right-censored potential service).
//! Atoms whose interval is empty under V carry no likelihood. A known
//! front (π = δ₀) is the single interval of the earlier front-only
//! calibration; any resting order with a covered belief now contributes.
//!
//! Each observation's weight is discounted by ρ = exp(−η Δt) with η of the
//! queue block (`Forgetting`, shared with the removal odds ω) and carries
//! ∂w/∂η. The fit maximizes Σ_i w_i ln Σ_j π_ij P_p(S ∈ I_ij) by EM over the
//! latent atom (each M-step a log-concave censored-binomial problem solved
//! by bisection of its score in logit), a monotone ascent from the previous
//! fit within the admitted work. Before a new observation is taken, its
//! score s = Σ_j r_j(E[S | I_j] − Vp) and observed information
//! Σ_j r_j(Var S − Var(S | I_j)) − Var_r(E[S | I_j]) at the fit, with
//! ∂φ̂/∂η = Σ ∂w_i s_i / Σ w_i J_i, move the block's η (skipped where the
//! mixture's observed information is not positive).
use super::private_calibration::Forgetting;
use mm_core::control::model::{ConditionalServiceLaw, ServiceCondition, ServiceRow};
use serde::{Deserialize, Serialize};

/// One latent queue atom's service interval and its belief mass.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Component {
    lower: u64,
    upper: u64,
    mass: f64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    components: Vec<Component>,
    /// Observations with these components (evidence, undiscounted).
    count: u64,
    /// F = Q: right-censored.
    censored: bool,
    /// Discounted likelihood weight and its η-derivative.
    weight: f64,
    d_weight: f64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cohort {
    fitted: ServiceRow,
    observations: Vec<Observation>,
    /// Core clock of the weights.
    last_ns: u64,
    /// The fit is identified (p̂ inside (0, 1) with positive observed
    /// information) and so published; otherwise the parent law stays.
    identified: bool,
    /// Observations (and censored ones) dropped once their weight fell
    /// below the representation of the cohort's total weight.
    pruned: u64,
    pruned_censored: u64,
    /// The cohort's fit no longer fits the admitted work or memory: it
    /// stops updating, and the status says so.
    frozen: bool,
}

impl Cohort {
    fn discount(&mut self, now_ns: u64, forgetting: &mut Forgetting) {
        forgetting.project(now_ns);
        if now_ns > self.last_ns {
            let seconds = (now_ns - self.last_ns) as f64 / 1e9;
            let rho = forgetting.rho(seconds);
            if rho.is_finite() {
                for row in &mut self.observations {
                    row.d_weight = rho * (row.d_weight - seconds * row.weight);
                    row.weight *= rho;
                }
            }
            self.last_ns = now_ns;
        }
        // An observation whose weight is below half an ulp of the total
        // adds nothing to any weighted sum in binary64: drop it.
        let total: f64 = self.observations.iter().map(|row| row.weight).sum();
        let floor = total * f64::EPSILON / 2.0;
        let (mut pruned, mut censored) = (0u64, 0u64);
        self.observations.retain(|row| {
            let keep = row.weight >= floor && row.weight > 0.0;
            if !keep {
                pruned = pruned.saturating_add(row.count);
                censored = censored.saturating_add(if row.censored { row.count } else { 0 });
            }
            keep
        });
        self.pruned = self.pruned.saturating_add(pruned);
        self.pruned_censored = self.pruned_censored.saturating_add(censored);
    }

    fn retained(&self) -> mm_core::learning::Discounted {
        self.observations.iter().fold(mm_core::learning::Discounted::default(), |total, row| {
            mm_core::learning::Discounted { value: total.value + row.weight, d_value: total.d_value + row.d_weight }
        })
    }

    /// Interval traversals of one pass over the cohort.
    fn pass_cost(&self) -> Option<usize> {
        self.observations.iter().flat_map(|row| &row.components).try_fold(0usize, |total, component| {
            total.checked_add(usize::try_from(component.upper - component.lower + 1).ok()?)
        })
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

/// The posterior over an observation's components at p, and per component
/// (E[S | I], Var(S | I)). None when no component has mass at p.
fn posterior(n: u64, p: f64, components: &[Component]) -> Option<Vec<(f64, f64, f64)>> {
    let moments: Vec<(f64, f64, f64)> = components.iter().map(|component| {
        let (ln_mass, mean, variance) = truncated(n, p, component.lower, component.upper);
        (component.mass.ln() + ln_mass, mean, variance)
    }).collect();
    let largest = moments.iter().map(|m| m.0).fold(f64::NEG_INFINITY, f64::max);
    if !largest.is_finite() {
        return None;
    }
    let total: f64 = moments.iter().map(|m| (m.0 - largest).exp()).sum();
    Some(moments.into_iter().map(|(ln, mean, variance)| ((ln - largest).exp() / total, mean, variance)).collect())
}

/// Score s = Σ r (E[S|I] − np) and observed information
/// Σ r (Var S − Var(S|I)) − Var_r(E[S|I]) of one observation in logit p.
fn score_information(n: u64, p: f64, components: &[Component]) -> Option<(f64, f64)> {
    let posterior = posterior(n, p, components)?;
    let variance = n as f64 * p * (1.0 - p);
    let mean: f64 = posterior.iter().map(|(r, m, _)| r * m).sum();
    let spread: f64 = posterior.iter().map(|(r, m, _)| r * (m - mean).powi(2)).sum();
    let within: f64 = posterior.iter().map(|(r, _, v)| r * (variance - v)).sum();
    Some((mean - n as f64 * p, within - spread))
}

/// Halvings of [0, 1] until no binary64 midpoint is left (the subnormal
/// range included): the bisection of the score runs to the resolution of
/// the representation, not to a chosen count.
const BISECTIONS: usize = f64::MANTISSA_DIGITS as usize + 1023;

const SERVICE_SAMPLE_VERSION: u32 = 3;

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "StoredServiceCalibration")]
pub(super) struct ServiceCalibration {
    sample_version: u32,
    cohorts: Vec<Cohort>,
    pub revision: u64,
    resource_omissions: u64,
    inconsistent: u64,
    /// Fits whose EM ascent ended at the admitted work before converging
    /// (the ascent kept: the likelihood never decreased).
    unconverged: u64,
    /// Observations whose likelihood is constant in p (every atom's
    /// interval is all of [0, V]): no row, no count.
    uninformative: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredServiceCalibration {
    sample_version: u32,
    cohorts: Vec<Cohort>,
    revision: u64,
    resource_omissions: u64,
    inconsistent: u64,
    unconverged: u64,
    uninformative: u64,
}

impl Default for ServiceCalibration {
    fn default() -> Self {
        Self { sample_version: SERVICE_SAMPLE_VERSION, cohorts: Vec::new(), revision: 0,
            resource_omissions: 0, inconsistent: 0, unconverged: 0, uninformative: 0 }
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
            for (index, row) in cohort.observations.iter().enumerate() {
                if row.count == 0 || row.components.is_empty()
                    || !(row.weight.is_finite() && row.weight >= 0.0 && row.weight <= row.count as f64)
                    || !row.d_weight.is_finite()
                    || row.components.windows(2).any(|pair| (pair[0].lower, pair[0].upper) >= (pair[1].lower, pair[1].upper))
                    || row.components.iter().any(|component| component.lower > component.upper
                        || component.upper > condition.ordinary_lots
                        || !(component.mass.is_finite() && component.mass > 0.0))
                    || cohort.observations[..index].iter().any(|held| held.components == row.components && held.censored == row.censored)
                {
                    return Err("invalid conditional service observation");
                }
                observations = observations.checked_add(row.count).ok_or("conditional service observation count overflow")?;
                if row.censored {
                    censored = censored.checked_add(row.count).ok_or("conditional service censor count overflow")?;
                }
            }
            if observations.checked_add(cohort.pruned) != Some(cohort.fitted.observations)
                || censored.checked_add(cohort.pruned_censored) != Some(cohort.fitted.censored)
                || cohort.fitted.observations == 0
            {
                return Err("conditional service cohort counts do not match its observations");
            }
        }
        Ok(Self {
            sample_version: stored.sample_version,
            cohorts: stored.cohorts,
            revision: stored.revision,
            resource_omissions: stored.resource_omissions,
            inconsistent: stored.inconsistent,
            unconverged: stored.unconverged,
            uninformative: stored.uninformative,
        })
    }
}

impl ServiceCalibration {
    /// The identified private rows only: an unidentified cohort leaves its
    /// condition to the parent law.
    pub fn law(&self) -> ConditionalServiceLaw {
        ConditionalServiceLaw {
            rows: self.cohorts.iter().filter(|cohort| cohort.identified).map(|cohort| cohort.fitted.clone()).collect(),
        }
    }

    pub fn status(&self) -> ServiceStatus {
        ServiceStatus {
            cohorts: self.cohorts.len(),
            identified: self.cohorts.iter().filter(|cohort| cohort.identified).count(),
            frozen: self.cohorts.iter().filter(|cohort| cohort.frozen).count(),
            retained_observations: self.cohorts.iter().map(|cohort| cohort.observations.len()).sum(),
            largest_pass_cost: self.cohorts.iter().filter_map(Cohort::pass_cost).max().unwrap_or(0),
            pruned: self.cohorts.iter().map(|cohort| cohort.pruned).sum(),
            resource_omissions: self.resource_omissions,
            inconsistent: self.inconsistent,
            unconverged: self.unconverged,
            uninformative: self.uninformative,
        }
    }

    pub fn observations_for(&self, condition: ServiceCondition) -> u64 {
        self.cohorts.binary_search_by_key(&condition, |cohort| cohort.fitted.condition)
            .ok().map_or(0, |index| self.cohorts[index].fitted.observations)
    }

    /// One matured step: fill `filled` of an order of `condition.order_lots`
    /// lots behind the Trader's belief `ahead` (lots, mass) at the ending
    /// print, at `now_ns`.
    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &mut self, condition: ServiceCondition, filled: u64, ahead: &[(i64, f64)], now_ns: u64,
        forgetting: &mut Forgetting, work_limit: usize, byte_limit: usize,
    ) {
        let n = condition.ordinary_lots;
        let q = condition.order_lots;
        if n == 0 || n > (1u64 << 53) || q == 0 || filled > n || filled > q || ahead.is_empty()
            || ahead.iter().any(|(lots, mass)| *lots < 0 || !(mass.is_finite() && *mass > 0.0))
        {
            self.inconsistent = self.inconsistent.saturating_add(1);
            return;
        }
        // The service interval of each atom a.
        let mut components: Vec<Component> = Vec::new();
        if components.try_reserve(ahead.len()).is_err() {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        for &(lots, mass) in ahead {
            let a = lots as u64;
            let interval = if filled == 0 {
                Some((0, a.min(n)))
            } else if filled < q {
                a.checked_add(filled).filter(|&s| s <= n).map(|s| (s, s))
            } else {
                a.checked_add(q).filter(|&s| s <= n).map(|s| (s, n))
            };
            let Some((lower, upper)) = interval else { continue };
            match components.binary_search_by_key(&(lower, upper), |c| (c.lower, c.upper)) {
                Ok(index) => components[index].mass += mass,
                Err(index) => components.insert(index, Component { lower, upper, mass }),
            }
        }
        if components.is_empty() {
            // The fill is impossible behind every atom of the belief.
            self.inconsistent = self.inconsistent.saturating_add(1);
            return;
        }
        if components.iter().all(|c| c.lower == 0 && c.upper == n) {
            // P(S ∈ [0, V]) = 1 for every p: the step says nothing.
            self.uninformative = self.uninformative.saturating_add(1);
            return;
        }
        let censored = filled == q;
        let key = self.cohorts.binary_search_by_key(&condition, |cohort| cohort.fitted.condition);
        let duplicate = key.ok().and_then(|index| self.cohorts[index].observations.iter()
            .position(|row| row.components == components && row.censored == censored));
        let new_cost = components.iter().try_fold(0usize, |total, c| total.checked_add(usize::try_from(c.upper - c.lower + 1).ok()?));
        let pass = key.ok().map_or(Some(0), |index| self.cohorts[index].pass_cost())
            .zip(new_cost).and_then(|(held, new)| held.checked_add(if duplicate.is_some() { 0 } else { new }));
        // One EM iteration is one E pass and the M-step bisection; before
        // it, the η pass over the cohort and the backtracking evaluations of
        // the new observation.
        let iteration = pass.and_then(|pass| pass.checked_mul(BISECTIONS + 1));
        let forward = pass.zip(new_cost).and_then(|(pass, new)| pass.checked_add(new.checked_mul(BISECTIONS + 1)?));
        let bytes = self.cohorts.iter().try_fold(0usize, |total, cohort| {
            cohort.observations.iter().try_fold(total.checked_add(std::mem::size_of::<Cohort>())?, |total, row| {
                total.checked_add(std::mem::size_of::<Observation>())?
                    .checked_add(row.components.len().checked_mul(std::mem::size_of::<Component>())?)
            })
        }).and_then(|size| size.checked_add(std::mem::size_of::<Cohort>() + std::mem::size_of::<Observation>()))
            .and_then(|size| size.checked_add(components.len().checked_mul(std::mem::size_of::<Component>())?))
            .and_then(|size| size.checked_mul(2));
        let admitted = iteration.zip(forward).filter(|&(iteration, forward)| iteration > 0
            && forward.checked_add(iteration).is_some_and(|total| total <= work_limit));
        let Some((iteration, forward)) = admitted.filter(|_| bytes.is_some_and(|bytes| bytes <= byte_limit)) else {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            if let Ok(index) = key {
                self.cohorts[index].frozen = true;
            }
            return;
        };
        // Admit allocations before modifying the fitted cohort. A failed
        // allocation must leave both its likelihood and revision untouched.
        if key.is_err() && self.cohorts.try_reserve(1).is_err() {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        if let Ok(index) = key
            && duplicate.is_none() && self.cohorts[index].observations.try_reserve(1).is_err()
        {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        let index = match key {
            Ok(index) => index,
            Err(index) => {
                self.cohorts.insert(index, Cohort {
                    fitted: ServiceRow { condition, allocation_probability: 0.0, observations: 0, censored: 0 },
                    observations: Vec::new(),
                    last_ns: now_ns,
                    identified: false,
                    pruned: 0,
                    pruned_censored: 0,
                    frozen: false,
                });
                index
            }
        };
        let cohort = &mut self.cohorts[index];
        cohort.discount(now_ns, forgetting);
        // The new observation's forward score at the fit formed before it.
        let p = cohort.fitted.allocation_probability;
        if !cohort.observations.is_empty() && p > 0.0 && p < 1.0 {
            let (mut d_score, mut information) = (0.0, 0.0);
            for row in &cohort.observations {
                if let Some((score, info)) = score_information(n, p, &row.components) {
                    d_score += row.d_weight * score;
                    information += row.weight * info;
                }
            }
            if let Some((score, info)) = score_information(n, p, &components)
                && information > 0.0 && info > 0.0
            {
                // ∂φ̂/∂η, and the observation's forward loss
                // −ln Σ π P(S ∈ I) on the first-order logit path.
                let direction = d_score / information;
                let logit = (p / (1.0 - p)).ln();
                forgetting.learn(now_ns, -score * direction, info * direction * direction, |step| {
                    let moved = 1.0 / (1.0 + (-(logit + step * direction)).exp());
                    let terms: Vec<f64> = components.iter()
                        .map(|c| c.mass.ln() + truncated(n, moved, c.lower, c.upper).0).collect();
                    let largest = terms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    if largest.is_finite() {
                        -(largest + terms.iter().map(|t| (t - largest).exp()).sum::<f64>().ln())
                    } else {
                        f64::INFINITY
                    }
                });
            }
        }
        match duplicate {
            Some(index) => {
                let row = &mut cohort.observations[index];
                row.count = row.count.saturating_add(1);
                row.weight += 1.0;
            }
            None => cohort.observations.push(Observation { components, count: 1, censored, weight: 1.0, d_weight: 0.0 }),
        }
        cohort.fitted.observations = cohort.fitted.observations.saturating_add(1);
        cohort.fitted.censored = cohort.fitted.censored.saturating_add(u64::from(censored));
        let (fitted, converged) = fit(n, cohort, ((work_limit - forward) / iteration).max(1));
        cohort.fitted.allocation_probability = fitted;
        // Identified only inside (0, 1) with positive observed information:
        // a boundary or flat likelihood is not an estimate to publish over
        // the parent law (final design §3: keep the parent without
        // identifying evidence).
        let information: f64 = cohort.observations.iter()
            .filter_map(|row| score_information(n, fitted, &row.components).map(|(_, info)| row.weight * info))
            .sum();
        cohort.identified = fitted > 0.0 && fitted < 1.0 && information > 0.0;
        if !converged {
            self.unconverged = self.unconverged.saturating_add(1);
        }
        // The cohort is a member of the queue block: identifiable while it
        // retains more than one observation's weight.
        let retained = cohort.retained();
        forgetting.register(member_key(condition), now_ns, retained, retained.value);
        self.revision = self.revision.saturating_add(1);
    }
}

/// Service calibration counts for the Learner status.
#[derive(Serialize)]
pub(super) struct ServiceStatus {
    cohorts: usize,
    identified: usize,
    frozen: usize,
    retained_observations: usize,
    largest_pass_cost: usize,
    pruned: u64,
    resource_omissions: u64,
    inconsistent: u64,
    unconverged: u64,
    uninformative: u64,
}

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

/// The weighted mixture MLE of p: the boundary when every interval holds
/// it (the likelihood is then one there), otherwise EM from the previous
/// fit for at most `iterations`.
fn fit(n: u64, cohort: &Cohort, iterations: usize) -> (f64, bool) {
    let components = || cohort.observations.iter().flat_map(|row| &row.components);
    if components().all(|c| c.lower == 0) {
        return (0.0, true);
    }
    if components().all(|c| c.upper == n) {
        return (1.0, true);
    }
    let previous = cohort.fitted.allocation_probability;
    let mut p = if previous > 0.0 && previous < 1.0 { previous } else { 0.5 };
    for _ in 0..iterations {
        // E-step: posterior weights of each observation's components.
        let weights: Vec<Option<Vec<(f64, f64, f64)>>> = cohort.observations.iter()
            .map(|row| posterior(n, p, &row.components)).collect();
        // M-step: the root of Σ w Σ r (E_{p'}[S | I] − n p') in p'.
        let score = |candidate: f64| -> f64 {
            cohort.observations.iter().zip(&weights).map(|(row, posterior)| {
                let Some(posterior) = posterior else { return 0.0 };
                row.weight * row.components.iter().zip(posterior).map(|(c, (r, ..))| {
                    r * (truncated(n, candidate, c.lower, c.upper).1 - n as f64 * candidate)
                }).sum::<f64>()
            }).sum()
        };
        let (mut low, mut high) = (0.0_f64, 1.0_f64);
        loop {
            let middle = low + (high - low) / 2.0;
            if middle == low || middle == high { break; }
            if score(middle) > 0.0 { low = middle; } else { high = middle; }
        }
        let next = low + (high - low) / 2.0;
        if (next - p).abs() <= 4.0 * f64::EPSILON * p.max(1.0 - p) {
            return (next, true);
        }
        p = next;
    }
    (p, false)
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

    const FRONT: &[(i64, f64)] = &[(0, 1.0)];

    /// Complete exposures at the front (F < Q) are exact: the MLE is ΣF/(V·N).
    #[test]
    fn exact_service_is_the_binomial_mean() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        for (at, filled) in [1u64, 2, 0, 1].into_iter().enumerate() {
            calibration.observe(condition(10), filled, FRONT, at as u64, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        let p = fitted(&calibration, 10);
        assert!((p - 4.0 / 16.0).abs() < 1e-9, "{p}");
        // Only a zero at the front: the likelihood is largest at the
        // boundary p = 0, which is not an identified estimate: no private
        // row, the parent law stays.
        let mut zeros = ServiceCalibration::default();
        zeros.observe(condition(10), 0, FRONT, 0, &mut forgetting, LIMITS.0, LIMITS.1);
        assert!(zeros.law().rows.is_empty());
        assert_eq!(zeros.observations_for(condition(10)), 1);
    }

    /// F = Q is right-censored potential service S ∈ [Q, V]: it pulls the
    /// estimate above the plug-in F/V that would treat it as exact.
    #[test]
    fn a_full_fill_is_right_censored() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        for (at, filled) in [0u64, 1, 1, 0].into_iter().enumerate() {
            calibration.observe(condition(1), filled, FRONT, at as u64, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        let p = fitted(&calibration, 1);
        // Censored MLE: P(S ≥ 1) = 1/2, so 1 − (1 − p)⁴ = 1/2.
        let censored = 1.0 - 0.5f64.powf(0.25);
        assert!((p - censored).abs() < 1e-9 && p > 2.0 / 16.0, "{p}");
        assert_eq!(calibration.law().rows[0].censored, 2);
    }

    /// Behind the Trader's belief: a fill of one lot behind A ∈ {0, 1}
    /// (equal mass) observes S ∈ {1, 2}; the same fill read as if at the
    /// front would understate the service.
    #[test]
    fn the_queue_belief_enters_the_likelihood() {
        let mut forgetting = Forgetting::default();
        let mut behind = ServiceCalibration::default();
        let mut front = ServiceCalibration::default();
        for at in 0..4u64 {
            behind.observe(condition(10), 1, &[(0, 0.5), (1, 0.5)], at, &mut forgetting, LIMITS.0, LIMITS.1);
            front.observe(condition(10), 1, FRONT, at, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        assert!(fitted(&behind, 10) > fitted(&front, 10));
        // The EM fixed point is a stationary point of Σ ln(½P(S=1) + ½P(S=2)).
        let p = fitted(&behind, 10);
        let l = |p: f64| (0.5 * 4.0 * p * (1.0 - p).powi(3) + 0.5 * 6.0 * p * p * (1.0 - p).powi(2)).ln();
        assert!(l(p) >= l(p * 1.001) && l(p) >= l(p * 0.999), "{p}");
        // A fill impossible behind every atom (A = 4 of V = 4) is no observation.
        let mut impossible = ServiceCalibration::default();
        impossible.observe(condition(10), 1, &[(4, 1.0)], 0, &mut forgetting, LIMITS.0, LIMITS.1);
        assert!(impossible.law().rows.is_empty());
        // The review's counterexample: every atom a ≥ V and no fill, so
        // P(S ∈ [0, V]) = 1 for every p. No row, no count, the parent law
        // stays.
        let mut deep = ServiceCalibration::default();
        deep.observe(condition(10), 0, &[(4, 0.5), (7, 0.5)], 0, &mut forgetting, LIMITS.0, LIMITS.1);
        assert!(deep.law().rows.is_empty());
        assert_eq!((deep.observations_for(condition(10)), deep.uninformative), (0, 1));
    }

    /// The weights decay at the block's η: older observations weigh less.
    #[test]
    fn weights_follow_the_block_forgetting() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        forgetting.register(0, 0, mm_core::learning::Discounted { value: 10.0, d_value: -10.0 }, 10.0);
        forgetting.learn(0, -1.0, 1.0, |step| -step);
        assert_eq!(forgetting.per_second(), 1.0);
        calibration.observe(condition(10), 0, FRONT, 0, &mut forgetting, LIMITS.0, LIMITS.1);
        calibration.observe(condition(10), 4, FRONT, 1_000_000_000, &mut forgetting, LIMITS.0, LIMITS.1);
        // w(S = 0) = e^{-η}, w(S = 4) = 1: p̂ = 1/(1 + e^{-η}) > 1/2.
        let p = fitted(&calibration, 10);
        assert!(p > 0.5, "{p}");
    }
}
