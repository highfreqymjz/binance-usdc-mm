//! Censored likelihood for the model's conditional service allocation
//! (final design §3 FIFO, §6.3).
//!
//! The production law serves S ~ Binomial(V, p_c) of a print's ordinary
//! quantity V at the own price from the front of the level, and the own
//! order fills behind the external lots A ahead of it by the one FIFO rule
//! of `control::execution::QueueBelief` (the declared approximation:
//! allocation independent of queue position given c). A matured step ended
//! by exactly one print at the order's price observes its fill F. The queue
//! ahead is never an exchange fact: the label pairs F with the Trader's
//! conditional belief π_A at that print (`ExecutionBelief`, the belief the
//! decision acted on, not a hidden true queue). The observation is the
//! likelihood vector ℓ(s) = P(F | S = s, π_A) over s ∈ [0, V], computed by
//! `QueueBelief::serve_outcomes` with the service point S = s (no second
//! copy of the FIFO rule here). F = Q is right-censored potential service
//! and F < Q a complete exposure, both through that rule; zero entries are
//! dropped. A known front (π = δ₀) gives the indicator of the interval the
//! front-only calibration used; any resting order with a covered belief
//! contributes.
//!
//! An observation whose ℓ is the same at every s ∈ [0, V] says nothing about
//! p: no row, no count. Each kept observation's weight is discounted by
//! ρ = exp(−η Δt) with η of the queue block (`ForgettingRate`, shared with
//! the removal odds ω) and carries ∂w/∂η. The fit maximizes
//! Σ_i w_i ln Σ_s Bin(s; V, p) ℓ_i(s) by EM over the latent S: the E-step
//! gives E_i[S] under the posterior ∝ Bin·ℓ_i, the M-step is closed form,
//! p′ = Σ w_i E_i[S] / (V Σ w_i); a monotone ascent from the previous fit,
//! stopped at the representation's resolution or at the admitted work.
//! With S an exponential family in logit p, an observation's score is
//! E_i[S] − Vp and its observed information Var S − Var_i(S). A cohort is
//! published only when identified: p̂ inside (0, 1), converged, positive
//! observed information, and a likelihood above that of each boundary the
//! observations allow; otherwise the parent law stays (final design §3).
//! Before a new observation is taken, its forward score and information at
//! the fit, with ∂φ̂/∂η = Σ ∂w_i s_i / Σ w_i J_i, move the block's η.
use super::private_calibration::Forgetting;
use mm_core::learning::{CANDIDATES, CandidateLabel, SHARED};
use mm_core::control::execution::QueueBelief;
use mm_core::control::model::{ConditionalServiceLaw, ServiceCondition, ServiceRow};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    /// ℓ as runs (lower, upper, ℓ) of equal positive value, increasing and
    /// disjoint: ℓ changes only where an atom of the belief starts or ends
    /// a run, so the storage is O(atoms), not O(V).
    likelihood: Vec<(u64, u64, f64)>,
    /// Observations with this likelihood (evidence, undiscounted).
    count: u64,
    /// F = Q: right-censored.
    censored: bool,
    /// Discounted likelihood weight and its η-derivative, one per
    /// candidate η of the queue block.
    weight: [f64; CANDIDATES],
    d_weight: [f64; CANDIDATES],
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cohort {
    condition: ServiceCondition,
    /// Observations taken (evidence, undiscounted), and the censored ones.
    observed: u64,
    censored_count: u64,
    observations: Vec<Observation>,
    /// Core clock of the weights.
    last_ns: u64,
    /// The fit of each copy (one per candidate η of the queue block).
    fits: [CopyFit; CANDIDATES],
    /// Observations (and censored ones) dropped once their weight fell
    /// below the representation of the cohort's total weight.
    pruned: u64,
    pruned_censored: u64,
    /// The cohort's fit no longer fits the admitted work or memory: it
    /// stops updating, and the status says so.
    frozen: bool,
}

/// One copy's fit: p̂, whether it is identified (and so published when the
/// block publishes this copy; otherwise the parent law stays), and
/// √(2Δλ²/((1 − λ²) I)) in p at EM's stop, before its Newton step.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CopyFit {
    probability: f64,
    identified: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    resolution: Option<f64>,
}

impl Cohort {
    fn discount(&mut self, now_ns: u64, forgetting: &mut Forgetting) {
        let key = member_key(self.condition);
        let seconds = (now_ns > self.last_ns).then(|| (now_ns - self.last_ns) as f64 / 1e9);
        for candidate in 0..CANDIDATES {
            forgetting.project(candidate, key, now_ns);
            let Some(seconds) = seconds else { continue };
            let rho = forgetting.rho(candidate, seconds);
            if rho.is_finite() {
                for row in &mut self.observations {
                    row.d_weight[candidate] = rho * (row.d_weight[candidate] - seconds * row.weight[candidate]);
                    row.weight[candidate] *= rho;
                }
            }
        }
        self.last_ns = self.last_ns.max(now_ns);
        // An observation whose weight is below half an ulp of the total in
        // every copy adds nothing to any of their weighted sums in
        // binary64: drop it.
        let floor: [f64; CANDIDATES] = std::array::from_fn(|candidate| {
            self.observations.iter().map(|row| row.weight[candidate]).sum::<f64>() * f64::EPSILON / 2.0
        });
        let (mut pruned, mut censored) = (0u64, 0u64);
        self.observations.retain(|row| {
            let keep = (0..CANDIDATES).any(|candidate| row.weight[candidate] >= floor[candidate] && row.weight[candidate] > 0.0);
            if !keep {
                pruned = pruned.saturating_add(row.count);
                censored = censored.saturating_add(if row.censored { row.count } else { 0 });
            }
            keep
        });
        self.pruned = self.pruned.saturating_add(pruned);
        self.pruned_censored = self.pruned_censored.saturating_add(censored);
        // The block's record of this member follows every discount, also
        // one that is not followed by an observation (a frozen cohort), so
        // its next projection starts from what it holds now.
        if !self.observations.is_empty() {
            self.register(now_ns, forgetting);
        }
    }

    /// Register every copy with the queue block: identifiable while it
    /// retains more than one observation's weight.
    fn register(&self, now_ns: u64, forgetting: &mut Forgetting) {
        for candidate in 0..CANDIDATES {
            let retained = self.retained(candidate);
            forgetting.register(candidate, member_key(self.condition), now_ns, retained, retained.value);
        }
    }

    /// The larger of the retained weights of the two copies the cohort can
    /// publish — the shared one and its group's — each aged to `now_ns`
    /// (the lazily discounted weight of a cohort not seen since): a copy the
    /// split has decayed is not all the cohort holds, since a merge back
    /// publishes the shared one. A copy ages at its candidate's η; a group
    /// that has never learned has no η of its own (it holds the zero it
    /// began at, which would keep every cohort forever), so its copy ages
    /// at the shared η. The other group's copy is not published for this
    /// member.
    fn aged(&self, now_ns: u64, forgetting: &Forgetting) -> f64 {
        let seconds = now_ns.saturating_sub(self.last_ns) as f64 / 1e9;
        [SHARED, forgetting.group(member_key(self.condition))].into_iter()
            .map(|candidate| {
                let rate = if forgetting.learned(candidate) { candidate } else { SHARED };
                self.retained(candidate).value * forgetting.rho(rate, seconds)
            })
            .fold(0.0, f64::max)
    }

    /// Whether the cohort's aged weight cannot fall: its shared η and the η
    /// its group's copy ages at are both zero.
    fn undecaying(&self, forgetting: &Forgetting) -> bool {
        let group = forgetting.group(member_key(self.condition));
        let rate = if forgetting.learned(group) { group } else { SHARED };
        forgetting.per_second(SHARED) == 0.0 && forgetting.per_second(rate) == 0.0
    }

    /// Heap bytes this cohort holds behind its slot in the cohorts vector,
    /// at the capacities of its vectors.
    fn heap_bytes(&self) -> Option<usize> {
        self.observations.iter().try_fold(
            self.observations.capacity().checked_mul(std::mem::size_of::<Observation>())?,
            |total, row| total.checked_add(row.likelihood.capacity().checked_mul(std::mem::size_of::<(u64, u64, f64)>())?),
        )
    }

    fn retained(&self, candidate: usize) -> mm_core::learning::Discounted {
        self.observations.iter().fold(mm_core::learning::Discounted::default(), |total, row| {
            mm_core::learning::Discounted {
                value: total.value + row.weight[candidate],
                d_value: total.d_value + row.d_weight[candidate],
            }
        })
    }

    /// Entries of one pass over the cohort's likelihoods.
    fn pass_cost(&self) -> Option<usize> {
        self.observations.iter().flat_map(|row| &row.likelihood).try_fold(0usize, |total, &(lower, upper, _)| {
            total.checked_add(usize::try_from(upper - lower + 1).ok()?)
        })
    }
}

/// ln Binomial(n, p) over 0..=n: log ratios of consecutive masses from
/// the mode, normalized by their log-sum-exp, so no mass underflows (an
/// observation far from p keeps its finite log likelihood). −∞ only off
/// the support at p ∈ {0, 1}.
fn log_binomial(n: u64, p: f64) -> Vec<f64> {
    let size = n as usize + 1;
    if p <= 0.0 || p >= 1.0 {
        let mut out = vec![f64::NEG_INFINITY; size];
        out[if p <= 0.0 { 0 } else { size - 1 }] = 0.0;
        return out;
    }
    let mut logs = vec![0.0; size];
    let mode = (((n as f64 + 1.0) * p).floor() as u64).min(n);
    let (ln_p, ln_q) = (p.ln(), (1.0 - p).ln());
    for k in mode..n {
        logs[k as usize + 1] = logs[k as usize] + ((n - k) as f64 / (k + 1) as f64).ln() + ln_p - ln_q;
    }
    for k in (1..=mode).rev() {
        logs[k as usize - 1] = logs[k as usize] + (k as f64 / (n - k + 1) as f64).ln() + ln_q - ln_p;
    }
    // The mode's term is 1 and every other at most 1: the sum is in [1, n+1].
    let normalizer = logs.iter().map(|value| value.exp()).sum::<f64>().ln();
    logs.into_iter().map(|value| value - normalizer).collect()
}

/// A bound on the absolute rounding error of every entry of
/// `log_binomial(n, p)` = `logs`: the recursion from the mode adds one
/// ratio per step (each of |ln((n−k)/(k+1))| + |ln p| + |ln q| ≤ S, a few
/// roundings) to an entry of magnitude ≤ L, at most n steps; then n + 1
/// exponentials summed, a logarithm, and one subtraction.
fn log_binomial_rounding(n: u64, p: f64, logs: &[f64]) -> f64 {
    if !(p > 0.0 && p < 1.0) {
        return 0.0;
    }
    let largest = logs.iter().map(|value| value.abs()).fold(0.0, f64::max);
    let size = n as f64 + 1.0;
    let step = size.ln() + p.ln().abs() + (1.0 - p).ln().abs();
    f64::EPSILON * (2.0 * n as f64 * (largest + 4.0 * step) + size + 3.0 + 2.0 * size.ln() + largest)
}

/// ln L = ln Σ Bin(s)ℓ(s), and the posterior mean and variance of S, by
/// log-sum-exp, and a bound on the rounding of ln L beyond that of the
/// log masses (`log_binomial_rounding`, which enters twice: once in each
/// x = ln Bin(s) + ln ℓ(s) and once through the largest x): per entry the
/// roundings of x and of exp(x − max), the m-term sum, its logarithm and
/// the final addition. None only when no s of ℓ has mass at p (a boundary
/// p).
fn posterior(log_masses: &[f64], likelihood: &[(u64, u64, f64)]) -> Option<(f64, f64, f64, f64)> {
    let largest = likelihood.iter().flat_map(|&(lower, upper, l)| {
        (lower..=upper).map(move |s| (s, l))
    }).map(|(s, l)| log_masses[s as usize] + l.ln()).fold(f64::NEG_INFINITY, f64::max);
    if !largest.is_finite() {
        return None;
    }
    let (mut total, mut first, mut second) = (0.0, 0.0, 0.0);
    let (mut entries, mut term) = (0.0, 0.0_f64);
    for &(lower, upper, l) in likelihood {
        let ln_l = l.ln();
        for s in lower..=upper {
            let x = log_masses[s as usize] + ln_l;
            let weight = (x - largest).exp();
            total += weight;
            first += weight * s as f64;
            second += weight * (s as f64) * (s as f64);
            entries += 1.0;
            term = term.max(2.0 * ln_l.abs() + 2.0 * x.abs() + (x - largest).abs());
        }
    }
    let mean = first / total;
    let ln_total = largest + total.ln();
    let rounding = f64::EPSILON * (term + entries + 1.0 + total.ln().abs() + largest.abs() + ln_total.abs());
    Some((ln_total, mean, (second / total - mean * mean).max(0.0), rounding))
}

/// Score E[S | obs] − np and observed information Var S − Var(S | obs) of
/// one observation in logit p.
fn score_information(n: u64, p: f64, log_masses: &[f64], likelihood: &[(u64, u64, f64)]) -> Option<(f64, f64)> {
    let (_, mean, variance, _) = posterior(log_masses, likelihood)?;
    Some((mean - n as f64 * p, n as f64 * p * (1.0 - p) - variance))
}

/// Σ w ln L at p under `candidate`'s weights; −∞ where some observation
/// has no mass.
fn log_likelihood(n: u64, p: f64, observations: &[Observation], candidate: usize) -> f64 {
    log_likelihood_bounded(n, p, observations, candidate).0
}

/// Σ w ln L at p and a bound on its rounding: each observation's
/// (`posterior`, with the log masses' bound twice), its product with w,
/// and the sum over the observations.
fn log_likelihood_bounded(n: u64, p: f64, observations: &[Observation], candidate: usize) -> (f64, f64) {
    let log_masses = log_binomial(n, p);
    let masses = 2.0 * log_binomial_rounding(n, p, &log_masses);
    let (mut sum, mut bound, mut magnitude) = (0.0, 0.0, 0.0);
    for row in observations {
        let Some((ln_total, _, _, rounding)) = posterior(&log_masses, &row.likelihood) else {
            return (f64::NEG_INFINITY, 0.0);
        };
        let term = row.weight[candidate] * ln_total;
        sum += term;
        magnitude += term.abs();
        bound += row.weight[candidate] * (rounding + masses);
    }
    (sum, bound + f64::EPSILON * (observations.len() as f64 + 1.0) * magnitude)
}

const SERVICE_SAMPLE_VERSION: u32 = 5;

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
    /// Observations whose likelihood is constant in p: no row, no count.
    uninformative: u64,
    /// Fits whose admitted work allowed a single EM pass (no convergence
    /// can be seen, nothing published).
    single_pass: u64,
    /// Cohorts evicted under the memory budget, and their observations.
    evicted: u64,
    evicted_observations: u64,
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
    single_pass: u64,
    evicted: u64,
    evicted_observations: u64,
}

impl Default for ServiceCalibration {
    fn default() -> Self {
        Self { sample_version: SERVICE_SAMPLE_VERSION, cohorts: Vec::new(), revision: 0,
            resource_omissions: 0, inconsistent: 0, unconverged: 0, uninformative: 0, single_pass: 0, evicted: 0, evicted_observations: 0 }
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
            let condition = cohort.condition;
            if condition.ordinary_lots == 0
                || condition.ordinary_lots > (1u64 << 53)
                || condition.order_lots == 0
                || condition.side > 1
                || cohort.fits.iter().any(|fit| !(fit.probability.is_finite() && (0.0..=1.0).contains(&fit.probability)))
                || previous_condition.is_some_and(|previous| previous >= condition)
            {
                return Err("invalid conditional service cohort");
            }
            previous_condition = Some(condition);
            let mut observations = 0u64;
            let mut censored = 0u64;
            for (index, row) in cohort.observations.iter().enumerate() {
                if row.count == 0 || row.likelihood.is_empty()
                    || row.weight.iter().any(|weight| !(weight.is_finite() && *weight >= 0.0 && *weight <= row.count as f64))
                    || row.d_weight.iter().any(|d_weight| !d_weight.is_finite())
                    || row.likelihood.windows(2).any(|pair| pair[0].1 >= pair[1].0)
                    || row.likelihood.iter().any(|&(lower, upper, l)| lower > upper || upper > condition.ordinary_lots
                        || !(l.is_finite() && l > 0.0))
                    || cohort.observations[..index].iter().any(|held| held.likelihood == row.likelihood && held.censored == row.censored)
                {
                    return Err("invalid conditional service observation");
                }
                observations = observations.checked_add(row.count).ok_or("conditional service observation count overflow")?;
                if row.censored {
                    censored = censored.checked_add(row.count).ok_or("conditional service censor count overflow")?;
                }
            }
            if observations.checked_add(cohort.pruned) != Some(cohort.observed)
                || censored.checked_add(cohort.pruned_censored) != Some(cohort.censored_count)
                || cohort.observed == 0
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
            single_pass: stored.single_pass,
            evicted: stored.evicted,
            evicted_observations: stored.evicted_observations,
        })
    }
}

impl ServiceCalibration {
    /// The fit each cohort publishes: its copy the queue block publishes.
    fn published<'a>(cohort: &'a Cohort, forgetting: &Forgetting) -> &'a CopyFit {
        &cohort.fits[forgetting.publishing(member_key(cohort.condition))]
    }

    /// The identified, current private rows only: an unidentified cohort,
    /// or one frozen by its budget (its fit no longer follows its
    /// observations), leaves its condition to the parent law.
    pub(super) fn law(&self, forgetting: &Forgetting) -> ConditionalServiceLaw {
        ConditionalServiceLaw {
            rows: self.cohorts.iter().filter(|cohort| Self::published(cohort, forgetting).identified && !cohort.frozen)
                .map(|cohort| ServiceRow {
                    condition: cohort.condition,
                    allocation_probability: Self::published(cohort, forgetting).probability,
                    observations: cohort.observed,
                    censored: cohort.censored_count,
                }).collect(),
            public: None,
        }
    }

    pub(super) fn status(&self, forgetting: &Forgetting) -> ServiceStatus {
        ServiceStatus {
            cohorts: self.cohorts.len(),
            identified: self.cohorts.iter().filter(|cohort| Self::published(cohort, forgetting).identified).count(),
            frozen: self.cohorts.iter().filter(|cohort| cohort.frozen).count(),
            retained_observations: self.cohorts.iter().map(|cohort| cohort.observations.len()).sum(),
            largest_pass_cost: self.cohorts.iter().filter_map(Cohort::pass_cost).max().unwrap_or(0),
            pruned: self.cohorts.iter().map(|cohort| cohort.pruned).sum(),
            resource_omissions: self.resource_omissions,
            inconsistent: self.inconsistent,
            unconverged: self.unconverged,
            uninformative: self.uninformative,
            single_pass: self.single_pass,
            evicted: self.evicted,
            evicted_observations: self.evicted_observations,
            undecaying: self.cohorts.iter().filter(|cohort| cohort.undecaying(forgetting)).count(),
            largest_resolution: self.cohorts.iter().map(|cohort| Self::published(cohort, forgetting))
                .filter(|fit| fit.identified).filter_map(|fit| fit.resolution).fold(0.0, f64::max),
        }
    }

    /// Σ w of a cohort's retained observations in its `candidate` copy.
    #[cfg(test)]
    pub(super) fn retained_weight(&self, condition: ServiceCondition, candidate: usize) -> f64 {
        self.cohorts.binary_search_by_key(&condition, |cohort| cohort.condition)
            .ok().map_or(0.0, |index| self.cohorts[index].retained(candidate).value)
    }

    pub(super) fn observations_for(&self, condition: ServiceCondition) -> u64 {
        self.cohorts.binary_search_by_key(&condition, |cohort| cohort.condition)
            .ok().map_or(0, |index| self.cohorts[index].observed)
    }

    /// One matured step: fill `filled` of an order of `condition.order_lots`
    /// lots behind the Trader's belief `ahead` at the ending print, at
    /// `now_ns`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn observe(
        &mut self, condition: ServiceCondition, filled: u64, ahead: &QueueBelief, now_ns: u64,
        forgetting: &mut Forgetting, work_limit: usize, byte_limit: usize,
    ) {
        let n = condition.ordinary_lots;
        let q = condition.order_lots;
        let (Ok(q_lots), Ok(f_lots)) = (i64::try_from(q), i64::try_from(filled)) else {
            self.inconsistent = self.inconsistent.saturating_add(1);
            return;
        };
        if n == 0 || n > (1u64 << 53) || q == 0 || filled > n || filled > q || ahead.validate().is_err() {
            self.inconsistent = self.inconsistent.saturating_add(1);
            return;
        }
        // Building ℓ: one FIFO service per s.
        let build = usize::try_from(n).ok().and_then(|n| n.checked_add(1))
            .and_then(|size| size.checked_mul(ahead.atoms().len()));
        if build.is_none_or(|cost| cost > work_limit) {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        let mut likelihood: Vec<(u64, u64, f64)> = Vec::new();
        // ℓ changes only where an atom's interval starts or ends: at most two
        // breakpoints per atom, so 2·atoms + 1 runs, never O(V).
        let runs = ahead.atoms().len().checked_mul(2).and_then(|runs| runs.checked_add(1));
        if runs.is_none_or(|runs| likelihood.try_reserve_exact(runs).is_err()) {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        for s in 0..=n {
            let Ok(served) = i64::try_from(s) else { break };
            match ahead.serve_outcomes(&[(served, 1.0)], q_lots) {
                Ok(outcomes) => {
                    let mass: f64 = outcomes.iter().filter(|(fill, ..)| *fill == f_lots).map(|(_, mass, _)| mass).sum();
                    if mass > 0.0 {
                        match likelihood.last_mut() {
                            Some(run) if run.1 + 1 == s && run.2 == mass => run.1 = s,
                            _ => likelihood.push((s, s, mass)),
                        }
                    }
                }
                Err(_) => {
                    self.inconsistent = self.inconsistent.saturating_add(1);
                    return;
                }
            }
        }
        if likelihood.is_empty() {
            // The fill is impossible behind every atom of the belief.
            self.inconsistent = self.inconsistent.saturating_add(1);
            return;
        }
        let first = likelihood[0].2;
        if likelihood.first().is_some_and(|run| run.0 == 0) && likelihood.last().is_some_and(|run| run.1 == n)
            && likelihood.windows(2).all(|pair| pair[0].1 + 1 == pair[1].0)
            && likelihood.iter().all(|&(_, _, l)| (l - first).abs() <= 4.0 * f64::EPSILON * first)
        {
            // ℓ is the same for every s: the step says nothing about p.
            self.uninformative = self.uninformative.saturating_add(1);
            return;
        }
        // Stored as built: the memory admitted below is its capacity.
        likelihood.shrink_to_fit();
        let censored = filled == q;
        let key = self.cohorts.binary_search_by_key(&condition, |cohort| cohort.condition);
        // Discount and prune before admission: the work admitted is that of
        // the observations that still count, so a cohort whose old weight
        // has gone below representation can leave its frozen state.
        if let Ok(index) = key {
            self.cohorts[index].discount(now_ns, forgetting);
        }
        let duplicate = key.ok().and_then(|index| self.cohorts[index].observations.iter()
            .position(|row| row.likelihood == likelihood && row.censored == censored));
        let pass = key.ok().map_or(Some(0), |index| self.cohorts[index].pass_cost())
            .and_then(|held| held.checked_add(if duplicate.is_some() { 0 } else {
                likelihood.iter().try_fold(0usize, |total, &(lower, upper, _)| total.checked_add(usize::try_from(upper - lower + 1).ok()?))?
            }))
            // `posterior` sweeps each entry twice (its maximum, then its sum).
            .and_then(|entries| entries.checked_mul(2)?.checked_add(n as usize + 1));
        // One EM iteration is one pass with the binomial masses; before it,
        // the η pass and the backtracking evaluations of the new
        // observation (each a binomial and one likelihood), bounded by the
        // halvings binary64 allows. Each copy of the queue block does both,
        // and at least one EM pass.
        const HALVINGS: usize = f64::MANTISSA_DIGITS as usize + 1023;
        // The block's boundary is chosen on the label (`ForgettingRate`):
        // its members sorted and scanned, m(⌈log₂ m⌉ + 1) for m members.
        let members = forgetting.members().len().saturating_add(usize::from(key.is_err()));
        let boundary = members.checked_mul(members.checked_next_power_of_two().map_or(usize::BITS, |power| power.trailing_zeros()) as usize + 1);
        let forward = pass.zip(build).zip(boundary).and_then(|((pass, build), boundary)| {
            pass.checked_add((n as usize + 1 + likelihood.len()).checked_mul(HALVINGS)?)?
                .checked_mul(CANDIDATES)?.checked_add(build)?.checked_add(boundary)
        });
        let admitted = pass.zip(forward).filter(|&(pass, forward)| pass > 0
            && pass.checked_mul(CANDIDATES).and_then(|passes| forward.checked_add(passes)).is_some_and(|total| total <= work_limit));
        let freeze = |calibration: &mut Self| {
            calibration.resource_omissions = calibration.resource_omissions.saturating_add(1);
            if let Ok(index) = key {
                calibration.cohorts[index].frozen = true;
            }
        };
        // Work is decided first: no cohort is evicted for an observation the
        // admitted work would refuse anyway.
        let Some((pass, forward)) = admitted else {
            freeze(self);
            return;
        };
        // Memory: every cohort's slot (the cohorts vector's capacity) and
        // its heap at its vectors' capacities, the block's member table,
        // and what this observation adds — a slot and a member for a new
        // condition, a row and its likelihood unless it repeats a held row,
        // each reserved exactly — all twice (a learner snapshot clones the
        // state).
        let slot = std::mem::size_of::<Cohort>();
        let member = Forgetting::MEMBER_BYTES;
        let row = std::mem::size_of::<Observation>() + likelihood.capacity() * std::mem::size_of::<(u64, u64, f64)>();
        let row_added = match key {
            Ok(index) if duplicate.is_none() => {
                let rows = &self.cohorts[index].observations;
                row - if rows.len() < rows.capacity() { std::mem::size_of::<Observation>() } else { 0 }
            }
            Ok(_) => 0,
            Err(_) => row,
        };
        // The total after evicting `evicted` cohorts holding `freed` heap
        // bytes: an eviction shrinks the cohorts vector to its length.
        let held_heap = self.cohorts.iter().try_fold(0usize, |total, cohort| total.checked_add(cohort.heap_bytes()?));
        let total = |evicted: usize, freed: usize| -> Option<usize> {
            let length = self.cohorts.len() - evicted;
            let capacity = if evicted > 0 { length } else { self.cohorts.capacity() };
            let new_slot = if key.is_err() && length == capacity { slot } else { 0 };
            let members = forgetting.members().len().saturating_sub(evicted) + usize::from(key.is_err());
            capacity.checked_mul(slot)?.checked_add(new_slot)?.checked_add(held_heap?.checked_sub(freed)?)?
                .checked_add(members.checked_mul(member)?)?.checked_add(row_added)?.checked_mul(2)
        };
        // Under the memory budget, evict only cohorts that hold less than
        // this observation's condition will after it: the smallest retained
        // weight aged to now first (the lazily discounted weight of a cohort
        // not seen since, at the current η — when it returns its own
        // projection may keep more, but an evicted member also stops
        // holding the block's η down), then the longest unseen; never this
        // condition's own. Only if evicting them makes room are they
        // evicted; otherwise none is and the observation is refused, so the
        // store always keeps the conditions that hold most. An evicted
        // cohort's condition returns to the parent law, its member leaves
        // the block and its counts stay in the status totals.
        let mut evict: Vec<ServiceCondition> = Vec::new();
        if total(0, 0).is_none_or(|bytes| bytes > byte_limit) {
            let incoming = key.ok().map_or(0.0, |index| self.cohorts[index].aged(now_ns, forgetting)) + 1.0;
            let aged = |cohort: &Cohort| cohort.aged(now_ns, forgetting);
            let mut order: Vec<(f64, u64, ServiceCondition, Option<usize>)> = self.cohorts.iter()
                .filter(|cohort| cohort.condition != condition)
                .map(|cohort| (aged(cohort), cohort.last_ns, cohort.condition, cohort.heap_bytes()))
                .filter(|held| held.0 < incoming)
                .collect();
            order.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            let mut freed = Some(0usize);
            for (_, _, evicted, heap) in order {
                freed = freed.zip(heap).and_then(|(freed, heap)| freed.checked_add(heap));
                evict.push(evicted);
                if freed.and_then(|freed| total(evict.len(), freed)).is_some_and(|bytes| bytes <= byte_limit) {
                    break;
                }
            }
            if !freed.and_then(|freed| total(evict.len(), freed)).is_some_and(|bytes| bytes <= byte_limit) {
                freeze(self);
                return;
            }
        }
        for evicted in &evict {
            if let Ok(at) = self.cohorts.binary_search_by_key(evicted, |cohort| cohort.condition) {
                let gone = self.cohorts.remove(at);
                self.evicted = self.evicted.saturating_add(1);
                self.evicted_observations = self.evicted_observations.saturating_add(gone.observed);
                forgetting.retire(member_key(*evicted));
            }
        }
        if !evict.is_empty() {
            self.cohorts.shrink_to_fit();
        }
        let key = self.cohorts.binary_search_by_key(&condition, |cohort| cohort.condition);
        // Admit allocations before modifying the fitted cohort. A failed
        // allocation must leave both its likelihood and revision untouched.
        let mut fresh = Vec::new();
        if key.is_err() && (self.cohorts.try_reserve_exact(1).is_err() || fresh.try_reserve_exact(1).is_err()) {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        if let Ok(index) = key
            && duplicate.is_none() && self.cohorts[index].observations.try_reserve_exact(1).is_err()
        {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        let index = match key {
            Ok(index) => index,
            Err(index) => {
                self.cohorts.insert(index, Cohort {
                    condition,
                    observed: 0,
                    censored_count: 0,
                    observations: fresh,
                    last_ns: now_ns,
                    fits: [CopyFit::default(); CANDIDATES],
                    pruned: 0,
                    pruned_censored: 0,
                    frozen: false,
                });
                index
            }
        };
        let cohort = &mut self.cohorts[index];
        cohort.discount(now_ns, forgetting);
        cohort.frozen = false;
        // The new observation's forward score at each copy's fit formed
        // before it.
        let paths: [Option<(f64, f64, f64, f64)>; CANDIDATES] = std::array::from_fn(|candidate| {
            let fit = &cohort.fits[candidate];
            let p = fit.probability;
            if !(fit.identified && p > 0.0 && p < 1.0) {
                return None;
            }
            let masses = log_binomial(n, p);
            let (mut d_score, mut information) = (0.0, 0.0);
            for row in &cohort.observations {
                if let Some((score, info)) = score_information(n, p, &masses, &row.likelihood) {
                    d_score += row.d_weight[candidate] * score;
                    information += row.weight[candidate] * info;
                }
            }
            let (score, info) = score_information(n, p, &masses, &likelihood)?;
            // ∂φ̂/∂η, and the observation's forward loss −ln Σ Bin ℓ on the
            // first-order logit path.
            (information > 0.0 && info > 0.0).then(|| (score, info, d_score / information, (p / (1.0 - p)).ln()))
        });
        let losses: [Option<_>; CANDIDATES] = std::array::from_fn(|candidate| {
            let (_, _, direction, logit) = paths[candidate]?;
            let likelihood = &likelihood;
            Some(move |step: f64| {
                let moved = 1.0 / (1.0 + (-(logit + step * direction)).exp());
                posterior(&log_binomial(n, moved), likelihood).map_or(f64::INFINITY, |(ln_total, ..)| -ln_total)
            })
        });
        forgetting.learn(member_key(condition), now_ns, std::array::from_fn(|candidate| {
            let (score, info, direction, _) = paths[candidate]?;
            Some(CandidateLabel {
                gradient: -score * direction,
                information: info * direction * direction,
                loss: losses[candidate].as_ref()?,
            })
        }));
        match duplicate {
            Some(index) => {
                let row = &mut cohort.observations[index];
                row.count = row.count.saturating_add(1);
                for weight in &mut row.weight {
                    *weight += 1.0;
                }
            }
            None => cohort.observations.push(Observation {
                likelihood, count: 1, censored, weight: [1.0; CANDIDATES], d_weight: [0.0; CANDIDATES],
            }),
        }
        cohort.observed = cohort.observed.saturating_add(1);
        cohort.censored_count = cohort.censored_count.saturating_add(u64::from(censored));
        // EM needs two passes over the same observations to see that it
        // has converged, and its Newton refinement one more to check the
        // likelihood: the passes admitted for EM are the rest, shared by
        // the copies. A budget that leaves fewer than two is reported,
        // never published.
        let passes = ((work_limit - forward) / pass / CANDIDATES).saturating_sub(1);
        if passes < 2 {
            self.single_pass = self.single_pass.saturating_add(1);
        }
        for candidate in 0..CANDIDATES {
            let fitted = fit(n, cohort, candidate, passes.max(1));
            cohort.fits[candidate] = CopyFit {
                probability: fitted.probability,
                identified: fitted.converged && identified(n, fitted.probability, &cohort.observations, candidate),
                resolution: fitted.resolution,
            };
            if !fitted.converged {
                self.unconverged = self.unconverged.saturating_add(1);
            }
        }
        cohort.register(now_ns, forgetting);
        self.revision = self.revision.saturating_add(1);
    }
}

/// p̂ is an estimate to publish over the parent law: inside (0, 1), with
/// positive observed information, and a likelihood above that of each
/// boundary the observations allow (an ascent that only approaches a
/// boundary maximum is not an interior estimate).
fn identified(n: u64, p: f64, observations: &[Observation], candidate: usize) -> bool {
    if !(p > 0.0 && p < 1.0) {
        return false;
    }
    let masses = log_binomial(n, p);
    let information: f64 = observations.iter()
        .filter_map(|row| score_information(n, p, &masses, &row.likelihood).map(|(_, info)| row.weight[candidate] * info))
        .sum();
    let at = log_likelihood(n, p, observations, candidate);
    information > 0.0 && at.is_finite()
        && at > log_likelihood(n, 0.0, observations, candidate) && at > log_likelihood(n, 1.0, observations, candidate)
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
    single_pass: u64,
    evicted: u64,
    evicted_observations: u64,
    /// Cohorts whose aged weight cannot fall (shared η and their copy's
    /// η both zero): the memory budget cannot evict them for a newcomer.
    undecaying: usize,
    /// The largest EM stop resolution among published rows, in p.
    largest_resolution: f64,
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

/// The weighted mixture MLE of p by EM from the previous fit (or ½), for at
/// most `iterations` passes: E-step E_i[S] ∝ Bin·ℓ_i in the log domain
/// (every observation takes part, however far from p), M-step
/// p′ = Σw E_i[S] / (V Σw). EM never lowers Σ w ln L: it has converged once
/// an iteration over the same observations raises it by no more than its
/// rounding (0 ≤ Δ ≤ 8ε Σ|w ln L_i|). The stop is then refined by one
/// Newton step in logit p on the score and the observed information of
/// that last pass (Louis), kept unless it lowers the likelihood by more
/// than the rounding bound of the two evaluations compared
/// (`log_likelihood_bounded`, which grows with the entries and the
/// magnitudes of the log masses, so it is not 8ε Σ|w ln L|): EM's stop
/// leaves p within √(2Δλ²/((1 − λ²) I)) of the maximum, λ the
/// missing-information fraction, the Newton step brings it to the
/// representation's resolution, and that distance — with Δ = 0 read as
/// its bound 8ε Σ|w ln L| — is reported as the fit's resolution in p.
fn fit(n: u64, cohort: &Cohort, candidate: usize, iterations: usize) -> Fitted {
    let previous = cohort.fits[candidate].probability;
    let mut p = if previous > 0.0 && previous < 1.0 { previous } else { 0.5 };
    let mut last: Option<(f64, usize)> = None;
    for _ in 0..iterations {
        let log_masses = log_binomial(n, p);
        let masses = 2.0 * log_binomial_rounding(n, p, &log_masses);
        let mut bound = 0.0;
        let (mut expected, mut weight, mut log_likelihood, mut magnitude) = (0.0, 0.0, 0.0, 0.0);
        let (mut score, mut information, mut complete, mut counted) = (0.0, 0.0, 0.0, 0usize);
        for row in &cohort.observations {
            if let Some((ln_total, mean, variance, rounding)) = posterior(&log_masses, &row.likelihood) {
                bound += row.weight[candidate] * (rounding + masses);
                expected += row.weight[candidate] * mean;
                weight += row.weight[candidate];
                let term = row.weight[candidate] * ln_total;
                log_likelihood += term;
                magnitude += term.abs();
                score += row.weight[candidate] * (mean - n as f64 * p);
                information += row.weight[candidate] * (n as f64 * p * (1.0 - p) - variance);
                complete += row.weight[candidate] * n as f64 * p * (1.0 - p);
                counted += 1;
            }
        }
        if !(weight > 0.0 && log_likelihood.is_finite()) {
            return Fitted { probability: p, converged: false, resolution: None };
        }
        if let Some((held, held_count)) = last {
            let gain = log_likelihood - held;
            let rounding = 8.0 * f64::EPSILON * magnitude.max(f64::MIN_POSITIVE);
            if held_count == counted && gain >= 0.0 && gain <= rounding {
                // EM converges linearly at the missing-information fraction
                // λ = 1 − I_obs/I_complete: with Δ the last gain, the
                // likelihood still to gain is Δλ²/(1 − λ²) and the distance to
                // the maximum in logit √(2Δλ²/((1 − λ²) I_obs)). A gain of
                // zero is a gain below the rounding: Δ is bounded by it, and
                // the figure is the bound's.
                let lambda = if complete > 0.0 { 1.0 - information / complete } else { f64::NAN };
                let gain = if gain > 0.0 { gain } else { rounding };
                let resolution = (information > 0.0 && (0.0..1.0).contains(&lambda)).then(|| {
                    p * (1.0 - p) * (2.0 * gain * lambda * lambda / ((1.0 - lambda * lambda) * information)).sqrt()
                });
                let mut probability = p;
                if information > 0.0 {
                    let logit = (p / (1.0 - p)).ln() + score / information;
                    let refined = 1.0 / (1.0 + (-logit).exp());
                    // Accepted unless it lowers the likelihood beyond the
                    // rounding of both evaluations (`log_likelihood_bounded`).
                    if refined > 0.0 && refined < 1.0 {
                        let (at, refined_bound) = log_likelihood_bounded(n, refined, &cohort.observations, candidate);
                        let sum_rounding = f64::EPSILON * (counted as f64 + 1.0) * magnitude;
                        if at >= log_likelihood - (bound + sum_rounding + refined_bound) {
                            probability = refined;
                        }
                    }
                }
                return Fitted { probability, converged: true, resolution };
            }
        }
        last = Some((log_likelihood, counted));
        let next = (expected / (n as f64 * weight)).clamp(0.0, 1.0);
        if !next.is_finite() {
            return Fitted { probability: p, converged: false, resolution: None };
        }
        p = next;
    }
    Fitted { probability: p, converged: false, resolution: None }
}

/// One fit: p, whether EM converged within its passes, and the resolution
/// in p its stop left before the Newton step.
struct Fitted {
    probability: f64,
    converged: bool,
    resolution: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::learning::FAST;

    const LIMITS: (usize, usize) = (usize::MAX, usize::MAX);

    fn condition(order_lots: u64) -> ServiceCondition {
        ServiceCondition { side: 0, distance_ticks: 0, order_lots, ordinary_lots: 4 }
    }

    fn fitted(calibration: &ServiceCalibration, order_lots: u64) -> f64 {
        calibration.law(&Forgetting::default()).probability(condition(order_lots)).unwrap()
    }

    fn belief(atoms: &[(i64, f64)]) -> QueueBelief {
        // Serve a point belief down to each atom: the belief type has no
        // public constructor from atoms, so a mixture is built through the
        // same FIFO rule (unfilled outcomes of a service law).
        if atoms.len() == 1 {
            return QueueBelief::point(atoms[0].0);
        }
        let deepest = atoms.iter().map(|(a, _)| *a).max().unwrap();
        let service: Vec<(i64, f64)> = atoms.iter().map(|&(a, mass)| (deepest - a, mass)).collect();
        let outcomes = QueueBelief::point(deepest).serve_outcomes(&service, 0).unwrap();
        outcomes.into_iter().find(|(fill, ..)| *fill == 0).unwrap().2
    }

    /// Complete exposures at the front (F < Q) are exact: the MLE is ΣF/(V·N).
    #[test]
    fn exact_service_is_the_binomial_mean() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        let front = QueueBelief::point(0);
        for (at, filled) in [1u64, 2, 0, 1].into_iter().enumerate() {
            calibration.observe(condition(10), filled, &front, at as u64, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        let p = fitted(&calibration, 10);
        assert!((p - 4.0 / 16.0).abs() < 1e-9, "{p}");
        // Only a zero at the front: the likelihood is largest at the
        // boundary p = 0, which is not an identified estimate: no private
        // row, the parent law stays.
        let mut zeros = ServiceCalibration::default();
        zeros.observe(condition(10), 0, &front, 0, &mut forgetting, LIMITS.0, LIMITS.1);
        assert!(zeros.law(&forgetting).rows.is_empty());
        assert_eq!(zeros.observations_for(condition(10)), 1);
    }

    /// F = Q is right-censored potential service S ≥ Q: it pulls the
    /// estimate above the plug-in F/V that would treat it as exact.
    #[test]
    fn a_full_fill_is_right_censored() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        let front = QueueBelief::point(0);
        // All four at one instant: the same weight under any forgetting rate
        // the block learns (a rate per ns would weigh later steps more).
        for filled in [0u64, 1, 1, 0] {
            calibration.observe(condition(1), filled, &front, 0, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        let p = fitted(&calibration, 1);
        // Censored MLE: P(S ≥ 1) = 1/2, so 1 − (1 − p)⁴ = 1/2. EM stops on
        // the likelihood's rounding (p within O(√ε)); the Newton step on the
        // last pass's score and information brings it to O(ε).
        let censored = 1.0 - 0.5f64.powf(0.25);
        assert!((p - censored).abs() < 1e-12 && p > 2.0 / 16.0, "{p}");
        assert_eq!(calibration.law(&forgetting).rows[0].censored, 2);
    }

    /// Behind the Trader's belief: a fill of one lot behind A ∈ {0, 1}
    /// observes S ∈ {1, 2}; read as if at the front it would understate the
    /// service. The review's counterexample — every atom a ≥ V and no fill —
    /// is constant in p: no row, no count.
    #[test]
    fn the_queue_belief_enters_the_likelihood() {
        let mut forgetting = Forgetting::default();
        let mut behind = ServiceCalibration::default();
        let mut front = ServiceCalibration::default();
        let mixed = belief(&[(0, 0.5), (1, 0.5)]);
        for at in 0..4u64 {
            behind.observe(condition(10), 1, &mixed, at, &mut forgetting, LIMITS.0, LIMITS.1);
            front.observe(condition(10), 1, &QueueBelief::point(0), at, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        assert!(fitted(&behind, 10) > fitted(&front, 10));
        let p = fitted(&behind, 10);
        let l = |p: f64| (0.5 * 4.0 * p * (1.0 - p).powi(3) + 0.5 * 6.0 * p * p * (1.0 - p).powi(2)).ln();
        assert!(l(p) >= l(p * 1.001) && l(p) >= l(p * 0.999), "{p}");
        let mut deep = ServiceCalibration::default();
        deep.observe(condition(10), 0, &belief(&[(4, 0.5), (7, 0.5)]), 0, &mut forgetting, LIMITS.0, LIMITS.1);
        assert!(deep.law(&forgetting).rows.is_empty());
        assert_eq!((deep.observations_for(condition(10)), deep.uninformative), (0, 1));
    }

    /// The weights decay at the block's η: older observations weigh less.
    #[test]
    fn weights_follow_the_block_forgetting() {
        let mut calibration = ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        forgetting.register(SHARED, 0, 0, mm_core::learning::Discounted { value: 10.0, d_value: -10.0 }, 10.0);
        forgetting.learn(0, 0, [Some(CandidateLabel { gradient: -1.0, information: 1.0, loss: &|step| -step }), None, None]);
        assert_eq!(forgetting.per_second(SHARED), 1.0);
        let front = QueueBelief::point(0);
        calibration.observe(condition(10), 0, &front, 0, &mut forgetting, LIMITS.0, LIMITS.1);
        calibration.observe(condition(10), 4, &front, 1_000_000_000, &mut forgetting, LIMITS.0, LIMITS.1);
        // w(S = 0) = e^{−1}, w(S = 4) = 1: p̂ = 1/(1 + e^{−1}) > 1/2.
        let p = calibration.law(&forgetting).probability(condition(10)).unwrap();
        assert!(p > 0.5, "{p}");
    }

    const MEMBER: usize = Forgetting::MEMBER_BYTES;
    const SLOT: usize = std::mem::size_of::<Cohort>();

    fn at(ordinary_lots: u64) -> ServiceCondition {
        ServiceCondition { side: 0, distance_ticks: 0, order_lots: 10, ordinary_lots }
    }

    /// Under the memory budget the cohort that holds least is evicted, and
    /// only as many as make room: at η = 1/s, A seen at 0 s and B at 1 s
    /// (aged weights e^{−2} and e^{−1} when C arrives at 2 s, both below C's
    /// one observation); with the budget set to what B and C need, A alone
    /// is evicted and retired, B and C are kept.
    #[test]
    fn the_weakest_longest_unseen_cohort_is_evicted() {
        let mut forgetting = Forgetting::default();
        // η = 1/s in the shared candidate and in the group the cohorts sit in.
        for candidate in [SHARED, FAST] {
            forgetting.register(candidate, 0, 0, mm_core::learning::Discounted { value: 10.0, d_value: -10.0 }, 10.0);
        }
        let label = || Some(CandidateLabel { gradient: -1.0, information: 1.0, loss: &|step| -step });
        forgetting.learn(0, 0, [label(), label(), None]);
        assert_eq!((forgetting.per_second(SHARED), forgetting.per_second(FAST)), (1.0, 1.0));
        forgetting.retire(0);
        let front = QueueBelief::point(0);
        let (a, b, c) = (at(4), at(5), at(6));
        let mut calibration = ServiceCalibration::default();
        calibration.observe(a, 1, &front, 0, &mut forgetting, LIMITS.0, LIMITS.1);
        calibration.observe(b, 1, &front, 1_000_000_000, &mut forgetting, LIMITS.0, LIMITS.1);
        assert_eq!(calibration.cohorts.len(), 2);
        // After A leaves: two slots (B's and C's, reserved exactly), B's
        // heap, two members, and C's row with its one-run likelihood.
        let row = std::mem::size_of::<Observation>() + std::mem::size_of::<(u64, u64, f64)>();
        let budget = 2 * (2 * SLOT + calibration.cohorts[1].heap_bytes().unwrap() + 2 * MEMBER + row);
        calibration.observe(c, 1, &front, 2_000_000_000, &mut forgetting, LIMITS.0, budget);
        assert_eq!(calibration.evicted, 1);
        let conditions: Vec<ServiceCondition> = calibration.cohorts.iter().map(|cohort| cohort.condition).collect();
        assert_eq!(conditions, vec![b, c]);
        assert!(!forgetting.members().contains_key(&member_key(a)));
        assert!(forgetting.members().contains_key(&member_key(b)));
    }

    /// When this condition's own cohort cannot fit the budget, no other
    /// cohort is evicted for it: the observation is refused and the cohort
    /// frozen, the other kept.
    #[test]
    fn an_oversized_own_cohort_evicts_nobody() {
        let mut forgetting = Forgetting::default();
        let front = QueueBelief::point(0);
        let (a, b) = (at(4), at(5));
        let mut calibration = ServiceCalibration::default();
        for (time, filled) in [0u64, 1, 2].into_iter().enumerate() {
            calibration.observe(a, filled, &front, time as u64, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        calibration.observe(b, 1, &front, 3, &mut forgetting, LIMITS.0, LIMITS.1);
        let own = calibration.cohorts[0].heap_bytes().unwrap();
        calibration.observe(a, 3, &front, 4, &mut forgetting, LIMITS.0, 2 * own);
        assert_eq!((calibration.evicted, calibration.cohorts.len(), calibration.resource_omissions), (0, 2, 1));
        assert!(calibration.cohorts[0].frozen);
        assert_eq!(calibration.observations_for(b), 1);
    }

    /// A newcomer never displaces a cohort that holds more: at η = 0 an
    /// identified condition with three observations stays, and a new
    /// condition's single observation that would need its room is refused.
    #[test]
    fn a_newcomer_does_not_displace_a_cohort_holding_more() {
        let mut forgetting = Forgetting::default();
        let front = QueueBelief::point(0);
        let (a, c) = (at(4), at(6));
        let mut calibration = ServiceCalibration::default();
        for (time, filled) in [1u64, 2, 1].into_iter().enumerate() {
            calibration.observe(a, filled, &front, time as u64, &mut forgetting, LIMITS.0, LIMITS.1);
        }
        assert_eq!(calibration.law(&forgetting).rows.len(), 1);
        let held = 2 * (calibration.cohorts.capacity() * SLOT + calibration.cohorts[0].heap_bytes().unwrap() + MEMBER);
        calibration.observe(c, 1, &front, 3, &mut forgetting, LIMITS.0, held);
        assert_eq!((calibration.evicted, calibration.resource_omissions), (0, 1));
        assert_eq!(calibration.cohorts.len(), 1);
        assert_eq!(calibration.law(&forgetting).rows[0].condition, a);
    }

    /// A cohort is judged by every copy it can publish: with its group's η
    /// learned at 1/s and the shared η at zero, a cohort of 50 observations
    /// unseen for 60 s has decayed in its group's copy (50e^{−60}) but
    /// holds 50 in the shared one a merge back publishes, so a new
    /// condition's single observation that would need its room is refused.
    #[test]
    fn a_cohort_decayed_in_one_copy_is_kept_for_the_other() {
        let mut forgetting = Forgetting::default();
        forgetting.register(FAST, 0, 0, mm_core::learning::Discounted { value: 10.0, d_value: -10.0 }, 10.0);
        forgetting.learn(0, 0, [None, Some(CandidateLabel { gradient: -1.0, information: 1.0, loss: &|step| -step }), None]);
        assert_eq!((forgetting.per_second(SHARED), forgetting.per_second(FAST)), (0.0, 1.0));
        forgetting.retire(0);
        let (calibration, ..) = crowd(&mut forgetting);
        assert_eq!((calibration.evicted, calibration.resource_omissions), (0, 1));
        assert_eq!(calibration.cohorts.len(), 1);
    }

    /// A group that never learned has no η of its own: its copy ages at the
    /// shared η (1/s here), so the cohort of 50 observations unseen for 60 s
    /// holds 50e^{−60} and gives its room to the new condition.
    #[test]
    fn a_group_that_never_learned_ages_at_the_shared_eta() {
        let mut forgetting = Forgetting::default();
        forgetting.register(SHARED, 0, 0, mm_core::learning::Discounted { value: 10.0, d_value: -10.0 }, 10.0);
        forgetting.learn(0, 0, [Some(CandidateLabel { gradient: -1.0, information: 1.0, loss: &|step| -step }), None, None]);
        assert!(!forgetting.learned(FAST));
        forgetting.retire(0);
        let (calibration, a, c) = crowd(&mut forgetting);
        assert_eq!(calibration.evicted, 1);
        let conditions: Vec<ServiceCondition> = calibration.cohorts.iter().map(|cohort| cohort.condition).collect();
        assert_eq!(conditions, vec![c]);
        assert!(!forgetting.members().contains_key(&member_key(a)));
    }

    /// Condition A with 50 observations at 0 s (no elapsed time, so no η
    /// moves), then condition C once at 60 s with the budget A alone fills.
    fn crowd(forgetting: &mut Forgetting) -> (ServiceCalibration, ServiceCondition, ServiceCondition) {
        let front = QueueBelief::point(0);
        let (a, c) = (at(4), at(6));
        let mut calibration = ServiceCalibration::default();
        for k in 0..50u64 {
            calibration.observe(a, 1 + k % 2, &front, 0, forgetting, LIMITS.0, LIMITS.1);
        }
        let held = 2 * (calibration.cohorts.capacity() * SLOT + calibration.cohorts[0].heap_bytes().unwrap() + MEMBER);
        // C's slot, member and row on top of what A holds: room only if A goes.
        calibration.observe(c, 1, &front, 60_000_000_000, forgetting, LIMITS.0, held + 2 * (SLOT + MEMBER));
        (calibration, a, c)
    }

}
