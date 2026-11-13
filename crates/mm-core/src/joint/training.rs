//! Offline constrained fitting, data augmentation, block uncertainty and purged
//! time selection. No action labels or order-size/spread coefficients are fitted.
use super::{
    Budget,
    hawkes::{
        ExactEvent, MarkBin, MarkContext, MarkLaw, Parameters, exact_nll_conditional,
        spread_tied_events, spread_tied_times,
    },
    inference::{Belief, HiddenModel, Observation},
    numeric::{Fit, FitOptions, Random, minimize},
};
use serde::{Deserialize, Serialize};
use trading_types::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventWindow {
    pub origin: f64,
    pub end: f64,
    pub initial_features: Vec<f64>,
    #[serde(default)]
    pub initial_mark_context: Option<MarkContext>,
    pub events: Vec<ExactEvent>,
    pub weight: f64,
    /// Recording time resolution in seconds (the larger of the timestamp
    /// granularity and the execution latency, design 5.2). Memory decay is
    /// constrained to beta_k <= 1/time_resolution: a kernel faster than the
    /// record granularity is not identified by the data.
    pub time_resolution: f64,
    /// Recorded events before `origin` (time ordered, strictly earlier). They
    /// set the memory h(origin) and never enter the likelihood; without them
    /// the window is scored as if it started from rest (h(origin)=0).
    #[serde(default)]
    pub warmup: Vec<ExactEvent>,
}
/// Largest identifiable decay rate over a training set: 1/max resolution.
fn decay_cap(resolutions: impl Iterator<Item = f64>) -> Result<f64> {
    let mut worst = 0.0_f64;
    for r in resolutions {
        if !r.is_finite() || r <= 0.0 {
            return Err("training window needs a positive time resolution".into());
        }
        worst = worst.max(r);
    }
    if worst == 0.0 {
        return Err("training window needs a positive time resolution".into());
    }
    Ok(1.0 / worst)
}
fn check_decay(p: &Parameters, cap: f64) -> Result<()> {
    if p.beta.iter().any(|b| *b > cap) {
        return Err("memory decay faster than the recording resolution".into());
    }
    Ok(())
}
fn encode(p: &Parameters) -> Vec<f64> {
    let mut x = p.beta.iter().map(|b| b.ln()).collect::<Vec<_>>();
    for c in &p.channels {
        x.push(c.cap.ln());
        x.push(c.mark_scale.ln());
        x.extend(&c.weights);
        x.extend(c.marks.bins.iter().map(|b| b.probability));
        x.push(c.marks.tail_probability);
        x.push((c.marks.tail_success / (1.0 - c.marks.tail_success)).ln());
    }
    for row in &p.excitation {
        for kernels in row {
            x.extend(kernels);
        }
    }
    x
}
fn decode(template: &Parameters, x: &[f64]) -> Result<Parameters> {
    let mut p = template.clone();
    let mut i = 0;
    let mut next = || {
        let v = x.get(i).copied();
        i += 1;
        v.ok_or("short parameter vector")
    };
    for b in &mut p.beta {
        *b = next()?.exp();
    }
    for c in &mut p.channels {
        c.cap = next()?.exp();
        c.mark_scale = next()?.exp();
        for w in &mut c.weights {
            *w = next()?;
        }
        for b in &mut c.marks.bins {
            b.probability = next()?;
        }
        c.marks.tail_probability = next()?;
        let masses: Vec<f64> = c
            .marks
            .bins
            .iter()
            .map(|b| b.probability)
            .chain([c.marks.tail_probability])
            .collect();
        let total = super::numeric::positive_mass(&masses)?;
        for b in &mut c.marks.bins {
            b.probability /= total;
        }
        c.marks.tail_probability /= total;
        c.marks.tail_success = super::numeric::sigmoid(next()?);
    }
    for row in &mut p.excitation {
        for kernels in row {
            for a in kernels {
                *a = next()?;
            }
        }
    }
    if i != x.len() {
        return Err("long parameter vector".into());
    }
    Ok(p)
}
pub fn fit_exact(
    initial: &Parameters,
    windows: &[EventWindow],
    ridge: f64,
    options: &FitOptions,
    budget: &Budget,
) -> Result<(Parameters, Fit)> {
    initial.validate(budget.tolerance, budget.iterations)?;
    if windows.is_empty()
        || !ridge.is_finite()
        || ridge < 0.0
        || windows
            .iter()
            .any(|w| !w.weight.is_finite() || w.weight < 0.0)
        || windows.iter().all(|w| w.weight == 0.0)
    {
        return Err("invalid event training data".into());
    }
    let cap = decay_cap(windows.iter().map(|w| w.time_resolution))?;
    check_decay(initial, cap)?;
    let start = encode(initial);
    // Tied records are scored at their expected within-cell positions.
    let spread = windows
        .iter()
        .map(|w| spread_tied_events(&w.events, w.time_resolution, w.end))
        .collect::<Result<Vec<_>>>()?;
    let fit = minimize(&start, options, |x| {
        let p = decode(initial, x)?;
        p.validate(budget.tolerance, budget.iterations)?;
        check_decay(&p, cap)?;
        let mut nll = 0.0;
        for (w, events) in windows.iter().zip(&spread) {
            nll += w.weight
                * exact_nll_conditional(
                    &p,
                    &w.initial_features,
                    w.origin,
                    w.end,
                    &w.warmup,
                    events,
                    w.initial_mark_context.as_ref(),
                )?;
        }
        let shrink: f64 = p
            .excitation
            .iter()
            .flatten()
            .flatten()
            .map(|v| v * v)
            .sum::<f64>()
            + p.channels
                .iter()
                .flat_map(|c| &c.weights)
                .map(|v| v * v)
                .sum::<f64>();
        Ok(nll + ridge * shrink)
    })?;
    Ok((decode(initial, &fit.parameters)?, fit))
}

/// Refine finite mark bins at actual observed discontinuities; retain an explicit
/// geometric tail. The tail start is a selected model boundary, not a hard cap.
/// Raw frequencies are the MLE only for channels whose support is never
/// truncated by the book (consumption, reference/mark moves); cancellations
/// and additions observed under state-dependent support must use
/// `fit_marks_truncated`.
pub fn fit_marks(
    samples: &[(i64, i64, f64)],
    tail_start: i64,
    tail_offset: i64,
    maximum_bins: usize,
    pseudocount: f64,
) -> Result<MarkLaw> {
    if samples.is_empty()
        || tail_start <= 1
        || maximum_bins == 0
        || !pseudocount.is_finite()
        || pseudocount <= 0.0
        || samples
            .iter()
            .any(|(q, _, w)| *q <= 0 || !w.is_finite() || *w < 0.0)
    {
        return Err("invalid mark training data/prior".into());
    }
    let offsets: std::collections::BTreeSet<i64> = samples
        .iter()
        .filter(|(q, _, _)| *q < tail_start)
        .map(|(_, o, _)| *o)
        .collect();
    if offsets.len() > maximum_bins {
        return Err("mark offset support exceeds bin budget".into());
    }
    if samples
        .iter()
        .any(|(q, o, _)| *q >= tail_start && *o != tail_offset)
    {
        return Err("tail offset outside selected joint support".into());
    }
    let mut bins: Vec<MarkBin> = offsets
        .into_iter()
        .map(|offset| MarkBin {
            lower: 1,
            upper: tail_start - 1,
            offset,
            probability: 0.0,
        })
        .collect();
    // Split where weighted empirical mass differs most from a uniform bin.
    while bins.len() < maximum_bins {
        let mut best: Option<(usize, i64, f64)> = None;
        for (i, b) in bins.iter().enumerate() {
            let observations: Vec<_> = samples
                .iter()
                .filter(|(q, o, _)| *o == b.offset && *q >= b.lower && *q <= b.upper)
                .collect();
            let total: f64 = observations.iter().map(|x| x.2).sum();
            for (q, _, _) in &observations {
                if *q >= b.upper {
                    continue;
                }
                let left: f64 = observations.iter().filter(|x| x.0 <= *q).map(|x| x.2).sum();
                let expected = total * (*q - b.lower + 1) as f64 / (b.upper - b.lower + 1) as f64;
                let score = (left - expected).abs();
                if best.as_ref().is_none_or(|x| score > x.2) {
                    best = Some((i, *q, score));
                }
            }
        }
        let Some((i, cut, score)) = best else {
            break;
        };
        if score == 0.0 {
            break;
        }
        let old = bins.remove(i);
        bins.push(MarkBin {
            upper: cut,
            ..old.clone()
        });
        bins.push(MarkBin {
            lower: cut + 1,
            ..old
        });
    }
    let total: f64 =
        samples.iter().map(|x| x.2).sum::<f64>() + pseudocount * (bins.len() + 1) as f64;
    for b in &mut bins {
        b.probability = (pseudocount
            + samples
                .iter()
                .filter(|(q, o, _)| *o == b.offset && *q >= b.lower && *q <= b.upper)
                .map(|x| x.2)
                .sum::<f64>())
            / total;
    }
    let tail_count: f64 = samples
        .iter()
        .filter(|x| x.0 >= tail_start)
        .map(|x| x.2)
        .sum();
    let excess: f64 = samples
        .iter()
        .filter(|x| x.0 >= tail_start)
        .map(|x| (x.0 - tail_start) as f64 * x.2)
        .sum();
    // Beta(pseudocount,pseudocount) prior for geometric success probability.
    let result = MarkLaw {
        bins,
        tail_start,
        tail_probability: (tail_count + pseudocount) / total,
        tail_success: (tail_count + pseudocount) / (tail_count + excess + 2.0 * pseudocount),
        tail_offset,
    };
    result.validate()?;
    Ok(result)
}

/// A mark observed while the channel's support was truncated to `bounds`
/// (cancellations: removable external quantity per offset; additions: legal
/// offsets). `None` means the full law applied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoundedMark {
    pub quantity: i64,
    pub offset: i64,
    pub weight: f64,
    pub bounds: Option<std::collections::BTreeMap<i64, i64>>,
}
/// Maximum a posteriori mark law under per-sample truncation. A sample drawn
/// while the support was B_i follows F(q)/Z_i with
///   Z_i = sum_b p_b c_ib + p_T C_i(s),
///   c_ib = #{q in bin b, q <= B_i(offset_b)} / width_b,
///   C_i(s) = 1 - (1-s)^{K_i},  K_i = max(B_i(tail_offset) - tail_start + 1, 0),
/// so the likelihood is sum_i w_i [ln F(q_i) - ln Z_i], not the raw
/// frequency (which is its maximiser only when every Z_i = 1).
///
/// It is maximised by EM on the rejection representation: each kept sample is
/// the first legal draw of i.i.d. draws from F, so before it there are
/// Geometric(Z_i) - 1 rejected draws. E-step (expected rejected draws):
///   bin b:  w_i p_b (1 - c_ib) / Z_i
///   tail:   w_i p_T (1 - C_i) / Z_i, each with expected tail excess
///           E[k | k >= K_i] = K_i + (1-s)/s  (geometric memorylessness).
/// M-step: the Dirichlet/Beta(pseudocount) MAP of the complete counts,
///   p_b = (pc + n_b + m_b) / (sum + pc (bins+1)),
///   s   = (N_T + pc) / (N_T + X_T + 2 pc).
/// EM never decreases the posterior. Bin boundaries come from `fit_marks`
/// (raw-mass splits); only probabilities and the tail are re-estimated, and
/// categories that were never feasible keep their prior mass (see below).
pub fn fit_marks_truncated(
    samples: &[BoundedMark],
    tail_start: i64,
    tail_offset: i64,
    maximum_bins: usize,
    pseudocount: f64,
) -> Result<MarkLaw> {
    let raw: Vec<(i64, i64, f64)> = samples
        .iter()
        .map(|s| (s.quantity, s.offset, s.weight))
        .collect();
    let mut law = fit_marks(&raw, tail_start, tail_offset, maximum_bins, pseudocount)?;
    let n = law.bins.len();
    let mut observed = vec![0.0; n];
    let (mut tail_count, mut tail_excess) = (0.0, 0.0);
    // Truncation states aggregated by their bound vector.
    let mut states: std::collections::BTreeMap<Vec<(i64, i64)>, f64> = Default::default();
    for s in samples {
        if s.quantity >= tail_start && s.offset == tail_offset {
            tail_count += s.weight;
            tail_excess += (s.quantity - tail_start) as f64 * s.weight;
        } else {
            let k = law
                .bins
                .iter()
                .position(|b| {
                    b.offset == s.offset && b.lower <= s.quantity && s.quantity <= b.upper
                })
                .ok_or("mark outside fitted bins")?;
            observed[k] += s.weight;
        }
        if let Some(b) = &s.bounds {
            if s.quantity > b.get(&s.offset).copied().unwrap_or(0) {
                return Err("observed mark outside its recorded support".into());
            }
            *states
                .entry(b.iter().map(|(k, v)| (*k, *v)).collect())
                .or_default() += s.weight;
        }
    }
    // A category with zero feasible mass in every recorded state (and no
    // untruncated sample) leaves the likelihood flat: scaling it changes F(q_i)
    // and Z_i by the same factor. It is not identified by these data and is
    // held at its prior smoothing mass from `fit_marks`; EM re-estimates the
    // identified categories within the remaining mass.
    let untruncated = samples.iter().any(|s| s.bounds.is_none());
    let mut identified = vec![untruncated; n + 1];
    for bounds in states.keys() {
        let map: std::collections::BTreeMap<i64, i64> = bounds.iter().copied().collect();
        for (k, b) in law.bins.iter().enumerate() {
            identified[k] |= map.get(&b.offset).copied().unwrap_or(0) >= b.lower;
        }
        identified[n] |= map.get(&tail_offset).copied().unwrap_or(0) >= tail_start;
    }
    let fixed: f64 = law
        .bins
        .iter()
        .map(|b| b.probability)
        .chain([law.tail_probability])
        .zip(&identified)
        .filter(|(_, id)| !**id)
        .map(|(p, _)| p)
        .sum();
    for _ in 0..100_000 {
        let mut missing = vec![0.0; n];
        let (mut missing_tail, mut missing_excess) = (0.0, 0.0);
        let s_tail = law.tail_success;
        for (bounds, weight) in &states {
            let map: std::collections::BTreeMap<i64, i64> = bounds.iter().copied().collect();
            let z = law.bounded_mass(&map)?;
            if z <= 0.0 {
                return Err("observed mark has zero truncated support".into());
            }
            for (k, b) in law.bins.iter().enumerate() {
                let hi = b.upper.min(map.get(&b.offset).copied().unwrap_or(0));
                let c = if hi >= b.lower {
                    (hi - b.lower + 1) as f64 / (b.upper - b.lower + 1) as f64
                } else {
                    0.0
                };
                missing[k] += weight * b.probability * (1.0 - c) / z;
            }
            let feasible = (map.get(&tail_offset).copied().unwrap_or(0) - tail_start + 1).max(0);
            let kept = -(feasible as f64 * (-s_tail).ln_1p()).exp_m1();
            let rejected = weight * law.tail_probability * (1.0 - kept) / z;
            missing_tail += rejected;
            missing_excess += rejected * (feasible as f64 + (1.0 - s_tail) / s_tail);
        }
        let count = |k: usize| {
            if k < n {
                pseudocount + observed[k] + missing[k]
            } else {
                pseudocount + tail_count + missing_tail
            }
        };
        let total: f64 = (0..=n).filter(|k| identified[*k]).map(count).sum();
        let mut change = 0.0_f64;
        for (k, b) in law.bins.iter_mut().enumerate() {
            if identified[k] {
                let p = (1.0 - fixed) * count(k) / total;
                change = change.max((p - b.probability).abs());
                b.probability = p;
            }
        }
        if identified[n] {
            let p_tail = (1.0 - fixed) * count(n) / total;
            let success = (tail_count + missing_tail + pseudocount)
                / (tail_count + missing_tail + tail_excess + missing_excess + 2.0 * pseudocount);
            change = change
                .max((p_tail - law.tail_probability).abs())
                .max((success - law.tail_success).abs());
            law.tail_probability = p_tail;
            law.tail_success = success;
        }
        if !change.is_finite() {
            return Err("truncated mark EM diverged".into());
        }
        if change < 1e-12 {
            law.validate()?;
            return Ok(law);
        }
    }
    Err("truncated mark EM did not converge within budget".into())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarginalFit {
    pub model: HiddenModel,
    pub fit: Fit,
    pub seed: u64,
    pub paths: usize,
    /// Estimated variance of the particle log-likelihood at the optimum,
    /// sum_t (1/ESS_t - 1/N). The objective is bias-corrected to second
    /// order; the omitted remainder is O(variance^2).
    pub log_likelihood_variance: f64,
    /// Upper bound G = ln(1 + R_T) on how far the in-support
    /// log-likelihood of all batches at the optimum lies below the full one
    /// (paths leaving the modelled depth; R_T is the out-of-support odds
    /// carried to the last batch, see `fit_aggregated`).
    #[serde(default)]
    pub log_likelihood_support_gap: f64,
}
/// Largest total log-likelihood variance for which the second-order
/// (delta-method) bias correction is used; beyond it the bias is not bounded
/// by the expansion and the estimate is refused.
pub const MAXIMUM_LOG_LIKELIHOOD_VARIANCE: f64 = 1.0;
/// Largest total support gap G = ln(1 + R_T) of a pilot run for which
/// `fit_aggregated` scores a candidate (see there). Every update already
/// fails closed above R = MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO, so G is at
/// most ln(1.01) when this gate is reached; it is kept as an explicit
/// check of the bound the fit reports.
pub const MAXIMUM_LOG_LIKELIHOOD_SUPPORT_GAP: f64 = 0.1;
/// Bias-corrected log of an unbiased particle evidence estimate.
///
/// Z_hat_t is an unbiased mean over N paths; its relative variance is
/// estimated from the normalised weights as v_t = 1/ESS_t - 1/N. A
/// second-order expansion of ln around Z gives
///   E[ln Z_hat_t] = ln Z_t - v_t/2 + O(v_t^2),
/// so ln Z_hat_t + v_t/2 is unbiased up to O(v_t^2). Returns
/// (corrected log evidence, v_t).
pub fn corrected_log_evidence(
    log_evidence: f64,
    effective: f64,
    paths: usize,
) -> Result<(f64, f64)> {
    if !log_evidence.is_finite() || !effective.is_finite() || effective < 1.0 || paths == 0 {
        return Err("invalid particle evidence diagnostics".into());
    }
    let v = (1.0 / effective - 1.0 / paths as f64).max(0.0);
    Ok((log_evidence + 0.5 * v, v))
}
/// Largest per-batch relative variance v_t = 1/ESS_t - 1/N for which the
/// particle count is judged sufficient (ESS_t >= about 33 for large N).
///
/// The delta expansion `E[ln Z_hat] = ln Z - v/2 + O(v^2)` needs v << 1 in
/// every batch, not only in the sum: a batch where one particle matches has
/// v = 1 - 1/N and passes a total gate of 1. The gate must NOT be decided on
/// the same particles that produce the estimate. With K ~ Binomial(N, q)
/// matching particles, the estimate ln(K/N) + v(K)/2 and the rule
/// "accept iff v(K) <= v_max" (i.e. K >= k_min) give
///   E[estimate | K >= k_min] - ln q > 0,
/// a truncation of the lower tail of the very K that sets the value: exact
/// binomial sums give +0.226 nats at 26% acceptance for N=64, q=0.3 and
/// +0.180 nats at 36% for N=1024, q=0.03 (products 0.06), a step in the
/// likelihood surface wherever N q is near k_min.
///
/// `pilot_admits` therefore applies this gate to an independent pilot run
/// (different random stream, same parameters). The pilot count K' is
/// independent of K, so
///   E[estimate | pilot accepted] = E[estimate | K > 0] = ln q + O(v^2),
/// with the K > 0 conditioning of probability (1-q)^N <= exp(-N q), which is
/// below exp(-25) wherever the pilot accepts with appreciable probability.
/// Exact binomial sums (particle tests, grid N in {64, ..., 4096}, N q in
/// [10, 45]) give a conditional bias below 1e-3 nats wherever N q >= 11.2,
/// i.e. wherever the pilot accepts with probability above 5e-4 (the largest
/// acceptance with a bias of 1e-3 or more is 4.1e-4, at N = 64, N q = 10.6;
/// the O(v^2) remainder is about 6.0e-4 to 6.7e-4 at N q = 13). Below that the
/// bias reaches 1.2e-3 to 1.4e-3 at N q = 10, where acceptance is at most
/// 1.8e-4.
pub const MAXIMUM_BATCH_LOG_LIKELIHOOD_VARIANCE: f64 = 0.03;
/// Pilot-side sufficiency check: Ok(v_t) when the pilot batch has
/// v_t = 1/ESS_t - 1/N <= MAXIMUM_BATCH_LOG_LIKELIHOOD_VARIANCE, an error
/// asking for more paths otherwise. Never apply it to the run whose
/// evidence is used (see MAXIMUM_BATCH_LOG_LIKELIHOOD_VARIANCE).
pub fn pilot_admits(effective: f64, paths: usize) -> Result<f64> {
    if !effective.is_finite() || effective < 1.0 || paths == 0 {
        return Err("particle pilot batch matched no path: increase paths".into());
    }
    let v = (1.0 / effective - 1.0 / paths as f64).max(0.0);
    if v > MAXIMUM_BATCH_LOG_LIKELIHOOD_VARIANCE {
        return Err("particle batch has too few effective paths: increase paths".into());
    }
    Ok(v)
}
/// Seed of the pilot stream, a murmur3 finalizer of `seed`. `Random` is a
/// SplitMix64 counter, so seeds that differ by a multiple of its increment
/// share a shifted stream; the finalizer makes the pilot stream's offset an
/// unstructured 64-bit value, so it does not overlap the estimate's draws.
fn pilot_seed(seed: u64) -> u64 {
    let mut z = seed ^ 0x5851_f42d_4c95_7f2d;
    z = (z ^ (z >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    z = (z ^ (z >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    z ^ (z >> 33)
}
/// Maximize the bridge marginal likelihood, using common random numbers during
/// comparison. This is a particle likelihood estimate, not an exact EM posterior.
///
/// Each batch contributes the bias-corrected ln Z_hat_t (see
/// `corrected_log_evidence`). Whether N paths are enough for a candidate is
/// decided by an independent pilot run (seed `pilot_seed(seed)`): the
/// candidate is refused when any pilot batch has
/// v_t > MAXIMUM_BATCH_LOG_LIKELIHOOD_VARIANCE (`pilot_admits`) or the pilot
/// total exceeds MAXIMUM_LOG_LIKELIHOOD_VARIANCE. The estimate run (seed
/// `seed`) is never gated on its own variance, so acceptance does not select
/// on the estimate; its total variance is reported. A batch
/// that no path matches has Z_hat_t = 0, i.e. an infinite loss: that
/// candidate is rejected, and at the starting point the fit fails rather than
/// being scored by a truncated estimate.
///
/// Paths leaving the modelled depth support are dropped by `Belief::update`
/// and each batch term is the in-support part ln Z_in,t. The prior dropped
/// mass epsilon does not bound the error, and neither does a per-batch
/// ratio: a path dropped at batch s keeps explaining batches s+1..T. The
/// update carries the out-of-support odds
///   R_t = (R_{t-1} L_out,t + sum_dropped w_j L_j,t) / Z_in,t,  R_0 = 0,
/// (`Diagnostics::unsupported_evidence_ratio`, at most
/// MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO or the update fails), and the whole
/// training set satisfies
///   0 <= ln Z_1..T - sum_t ln Z_in,t <= ln(1 + R_T).
/// The omitted part depends on the parameters, so the objective is
/// uncertain by up to G = ln(1 + R_T) nats and candidates are only resolved
/// to that. The pilot run decides it, as it decides sufficiency: a
/// candidate whose pilot G exceeds MAXIMUM_LOG_LIKELIHOOD_SUPPORT_GAP is
/// refused, and the estimate run's G is reported
/// (`log_likelihood_support_gap`).
///
/// The hypothesis weights of `belief` are data for this fit, not parameters:
/// the likelihood starts from the supplied particle weights, so
/// `HiddenModel.prior` is not identified here and is returned unchanged.
/// For the same reason both runs start from R_0 = 0: the objective is the
/// likelihood of the batches given those weights, and odds the belief
/// carried from its own earlier batches are not part of it.
pub fn fit_aggregated(
    initial: &HiddenModel,
    belief: &Belief,
    batches: &[Observation],
    paths: usize,
    seed: u64,
    options: &FitOptions,
    budget: &Budget,
) -> Result<MarginalFit> {
    initial.validate(budget)?;
    if batches.is_empty() {
        return Err("empty aggregate training set".into());
    }
    let lengths: Vec<usize> = initial.parameters.iter().map(|p| encode(p).len()).collect();
    let mut start: Vec<f64> = initial.parameters.iter().flat_map(encode).collect();
    for c in &initial.cancellations {
        start.extend([c.age_coefficient, c.rank_coefficient]);
    }
    for h in &initial.deliveries {
        start.extend(&h.log_rates);
        start.extend(&h.coefficients);
    }
    let decode_all = |x: &[f64]| -> Result<HiddenModel> {
        let mut model = initial.clone();
        let mut offset = 0;
        for (i, n) in lengths.iter().enumerate() {
            model.parameters[i] = decode(&initial.parameters[i], &x[offset..offset + n])?;
            offset += n;
        }
        let mut next = || {
            let value = x.get(offset).copied().ok_or("short joint parameter vector");
            offset += 1;
            value
        };
        for c in &mut model.cancellations {
            c.age_coefficient = next()?;
            c.rank_coefficient = next()?;
        }
        for h in &mut model.deliveries {
            for r in &mut h.log_rates {
                *r = next()?;
            }
            for b in &mut h.coefficients {
                *b = next()?;
            }
        }
        if offset != x.len() {
            return Err("long joint parameter vector".into());
        }
        model.validate(budget)?;
        Ok(model)
    };
    let evaluate = |x: &[f64]| -> Result<(f64, f64, f64)> {
        let model = decode_all(x)?;
        // Pilot: decides sufficiency and support only; its evidence is discarded.
        let mut pilot = rewarm(belief, &model)?;
        pilot.unsupported_odds = 0.0;
        let mut pilot_rng = Random::new(pilot_seed(seed));
        let (mut pilot_variance, mut pilot_gap) = (0.0, 0.0);
        for observation in batches {
            let d = pilot.update(&model, observation, paths, &mut pilot_rng, budget)?;
            pilot_variance += pilot_admits(d.effective_samples, paths)?;
            // Cumulative: ln(1 + R_t) of the batches so far.
            pilot_gap = d.log_evidence_gap_bound;
        }
        if pilot_variance > MAXIMUM_LOG_LIKELIHOOD_VARIANCE {
            return Err("particle log-likelihood variance too large: increase paths".into());
        }
        if pilot_gap.is_nan() || pilot_gap > MAXIMUM_LOG_LIKELIHOOD_SUPPORT_GAP {
            return Err(
                "paths leaving the modelled depth bias the likelihood too much: expand support"
                    .into(),
            );
        }
        // Estimate: independent of the pilot given the parameters.
        let mut b = rewarm(belief, &model)?;
        b.unsupported_odds = 0.0;
        let mut rng = Random::new(seed);
        let (mut loss, mut variance, mut gap) = (0.0, 0.0, 0.0);
        for observation in batches {
            let d = b.update(&model, observation, paths, &mut rng, budget)?;
            let (corrected, v) =
                corrected_log_evidence(d.log_evidence, d.effective_samples, paths)?;
            loss -= corrected;
            variance += v;
            gap = d.log_evidence_gap_bound;
        }
        Ok((loss, variance, gap))
    };
    let fit = minimize(&start, options, |x| Ok(evaluate(x)?.0))?;
    let (_, log_likelihood_variance, log_likelihood_support_gap) = evaluate(&fit.parameters)?;
    Ok(MarginalFit {
        model: decode_all(&fit.parameters)?,
        fit,
        seed,
        paths,
        log_likelihood_variance,
        log_likelihood_support_gap,
    })
}
pub fn rewarm(belief: &Belief, model: &HiddenModel) -> Result<Belief> {
    let mut next = belief.clone();
    for h in &mut next.hypotheses {
        let p = model
            .parameters
            .get(h.parameter)
            .ok_or("posterior parameter version mismatch")?;
        // Same conditioning as the belief itself: warm-up before origin, then
        // the retained history (see `Hypothesis::rebuild_memory`).
        h.memory = h.rebuild_memory(p)?;
    }
    next.kernel_sha256 = model.fingerprint()?;
    Ok(next)
}

/// Resample complete time blocks, preserving within-block clustered events.
pub fn block_ensemble(
    initial: &Parameters,
    blocks: &[EventWindow],
    replicates: usize,
    ridge: f64,
    seed: u64,
    options: &FitOptions,
    budget: &Budget,
) -> Result<Vec<Parameters>> {
    if blocks.is_empty() || replicates == 0 {
        return Err("invalid block ensemble".into());
    }
    let mut rng = Random::new(seed);
    let mut out = Vec::new();
    for _ in 0..replicates {
        let mut sample = Vec::with_capacity(blocks.len());
        for _ in blocks {
            let i = (rng.uniform() * blocks.len() as f64).floor() as usize;
            sample.push(blocks[i].clone());
        }
        out.push(fit_exact(initial, &sample, ridge, options, budget)?.0);
    }
    Ok(out)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionScore {
    pub candidate: usize,
    pub training_nll: f64,
    pub validation_nll: f64,
    pub penalized_validation: f64,
    pub parameters: Parameters,
}
/// Caller supplies structural candidates (kernel count/mark bins); every one is
/// fitted using only pre-cutoff windows. Overlapping label intervals are purged.
pub fn select_structure(
    candidates: &[Parameters],
    windows: &[EventWindow],
    cutoff: f64,
    purge: f64,
    complexity_cost: f64,
    options: &FitOptions,
    budget: &Budget,
) -> Result<Vec<SelectionScore>> {
    if !cutoff.is_finite()
        || !purge.is_finite()
        || purge < 0.0
        || !complexity_cost.is_finite()
        || complexity_cost < 0.0
    {
        return Err("invalid time selection contract".into());
    }
    let train: Vec<_> = windows
        .iter()
        .filter(|w| w.end <= cutoff - purge)
        .cloned()
        .collect();
    let valid: Vec<_> = windows
        .iter()
        .filter(|w| w.origin >= cutoff + purge)
        .collect();
    if train.is_empty() || valid.is_empty() || candidates.is_empty() {
        return Err("insufficient disjoint training/validation intervals".into());
    }
    let mut scores = Vec::new();
    for (i, initial) in candidates.iter().enumerate() {
        let (parameters, fit) = fit_exact(initial, &train, 0.0, options, budget)?;
        let mut validation_nll = 0.0;
        for w in &valid {
            let events = spread_tied_events(&w.events, w.time_resolution, w.end)?;
            validation_nll += w.weight
                * exact_nll_conditional(
                    &parameters,
                    &w.initial_features,
                    w.origin,
                    w.end,
                    &w.warmup,
                    &events,
                    w.initial_mark_context.as_ref(),
                )?;
        }
        let cost = complexity_cost * encode(&parameters).len() as f64;
        scores.push(SelectionScore {
            candidate: i,
            training_nll: fit.objective,
            validation_nll,
            penalized_validation: validation_nll + cost,
            parameters,
        });
    }
    scores.sort_by(|a, b| a.penalized_validation.total_cmp(&b.penalized_validation));
    Ok(scores)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Calibration {
    pub count: usize,
    pub mean: f64,
    pub standard_error: f64,
    pub pit_ks: f64,
}
/// Time-rescaled interarrival integrals should be Exp(1); the PIT statistic is
/// descriptive unless dependence and parameter fitting are accounted for.
pub fn time_rescaling(integrals: &[f64]) -> Result<Calibration> {
    if integrals.len() < 2 || integrals.iter().any(|x| !x.is_finite() || *x < 0.0) {
        return Err("insufficient/invalid time residuals".into());
    }
    let n = integrals.len() as f64;
    let mean = integrals.iter().sum::<f64>() / n;
    let variance = integrals.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let mut pits: Vec<f64> = integrals.iter().map(|x| -(-x).exp_m1()).collect();
    pits.sort_by(f64::total_cmp);
    let mut ks = 0.0_f64;
    for (i, p) in pits.iter().enumerate() {
        ks = ks
            .max(((i + 1) as f64 / n - p).abs())
            .max((p - i as f64 / n).abs());
    }
    Ok(Calibration {
        count: integrals.len(),
        mean,
        standard_error: (variance / n).sqrt(),
        pit_ks: ks,
    })
}

/// Augmented latent paths retain the complete FIFO allocation after each event.
/// Public L2/trade messages alone do not qualify as these exact training labels.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketStep {
    pub event: super::market::LatentEvent,
    pub after: super::market::Market,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketWindow {
    pub initial: super::market::Market,
    pub end: f64,
    pub events: Vec<MarketStep>,
    pub weight: f64,
    /// As `EventWindow::time_resolution`.
    pub time_resolution: f64,
    /// As `EventWindow::warmup`: latent events strictly before
    /// `initial.time` that only set the initial memory.
    #[serde(default)]
    pub warmup: Vec<super::market::LatentEvent>,
}
pub fn market_path_nll(
    p: &Parameters,
    w: &MarketWindow,
    cancel: &super::market::Cancellation,
    budget: &Budget,
) -> Result<f64> {
    p.validate(budget.tolerance, budget.iterations)?;
    w.initial.validate()?;
    if !w.end.is_finite() || w.end < w.initial.time || w.events.len() > budget.events {
        return Err("invalid augmented market window".into());
    }
    let mut market = w.initial.clone();
    let warmup: Vec<ExactEvent> = w
        .warmup
        .iter()
        .map(|e| ExactEvent {
            time: e.time,
            channel: e.channel,
            mark: e.mark.clone(),
            features_after: Vec::new(),
            mark_context_after: None,
        })
        .collect();
    let mut memory = super::hawkes::warmed_memory(p, market.time, &warmup)?;
    let mut nll = 0.0;
    let integrated =
        |m: &super::market::Market, h: &super::hawkes::Memory, end: f64| -> Result<f64> {
            let dt = end - h.time;
            if !end.is_finite() || dt < 0.0 {
                return Err("noncausal augmented event".into());
            }
            let baseline = p.baseline(&m.features()?)?;
            let mut total = 0.0;
            for (i, c) in p.channels.iter().enumerate() {
                if super::market::mark_normalizer(m, c.kind, &c.marks)? == 0.0 {
                    continue;
                }
                total += baseline[i] * dt;
                for (j, a) in p.excitation[i].iter().enumerate() {
                    for (k, v) in a.iter().enumerate() {
                        total += v * h.h[j][k] * (-(-p.beta[k] * dt).exp_m1()) / p.beta[k];
                    }
                }
            }
            Ok(total)
        };
    // Tied records are first placed at their expected within-cell positions
    // (`spread_tied_times`) for the memory and the compensator; the book
    // itself keeps the recorded times. Only a tie left at one time
    // (zero-width cell at the window end) is a batch. Predictable intensity, as in
    // `exact_nll_with_context`: records sharing a
    // timestamp are scored at the left limit (memory and book features before
    // the batch) and excite only strictly later times; the FIFO book itself is
    // updated sequentially because the allocation law is physical. Whether a
    // record's channel is open is a support question, answered on the same
    // sequential book as its mark law: the record is scored as
    //   ln lambda_c(t-) + ln [F(m) 1{m legal in book_i} / Z_c(book_i)],
    // where book_i is the book after the earlier records of the batch, and
    // the channel is open iff Z_c(book_i) > 0. Gating it on the pre-batch book
    // instead refused a legal record (an inside-spread post after a take that
    // widened the spread at the same rounded time). The compensator is
    // unaffected: the batch has zero duration.
    let mut batch_market = market.clone();
    let mut pending: Vec<(usize, super::hawkes::Mark)> = Vec::new();
    for step in &w.events {
        if step.event.time > w.end {
            return Err("augmented event after cutoff".into());
        }
    }
    let recorded: Vec<f64> = w.events.iter().map(|s| s.event.time).collect();
    let spread = spread_tied_times(&recorded, w.time_resolution, w.end)
        .map_err(|_| "noncausal augmented event")?;
    for (step, time) in w.events.iter().zip(spread) {
        let e = &step.event;
        if time < memory.time {
            return Err("noncausal augmented event".into());
        }
        if time > memory.time {
            for (channel, mark) in pending.drain(..) {
                memory.excite(p, channel, &mark)?;
            }
            nll += integrated(&market, &memory, time)?;
            memory.advance(p, time)?;
            batch_market = market.clone();
        }
        let c = p
            .channels
            .get(e.channel)
            .ok_or("invalid augmented channel")?;
        let open = market.mark_context(p)?.enabled(p)?;
        let rate = if open[e.channel] {
            memory.rates(p, &batch_market.features()?)?[e.channel]
        } else {
            0.0
        };
        let lp = super::market::mark_log_probability(&market, c.kind, &c.marks, &e.mark)?;
        if rate <= 0.0 || !lp.is_finite() {
            return Err("unsupported augmented marked event".into());
        }
        // The book keeps the recorded time (order ages, allocation); only
        // the Hawkes memory and compensator use the imputed time.
        market.time = e.time;
        let target = serde_json::to_vec(&step.after).map_err(|e| e.to_string())?;
        let mut probability = 0.0;
        for (after, mass) in market.event_branches(c.kind, &e.mark, cancel, budget)? {
            if serde_json::to_vec(&after).map_err(|e| e.to_string())? == target {
                probability += mass;
            }
        }
        if probability <= 0.0 {
            return Err("augmented path violates shared matching/allocation law".into());
        }
        nll -= rate.ln() + lp + probability.ln();
        if e.mark.quantity <= 0 {
            return Err("invalid event mark".into());
        }
        pending.push((e.channel, e.mark.clone()));
        market = step.after.clone();
    }
    for (channel, mark) in pending.drain(..) {
        memory.excite(p, channel, &mark)?;
    }
    nll += integrated(&market, &memory, w.end)?;
    if !nll.is_finite() {
        return Err("augmented likelihood overflow".into());
    }
    Ok(nll)
}
pub fn fit_market(
    initial: &Parameters,
    windows: &[MarketWindow],
    cancel: &super::market::Cancellation,
    ridge: f64,
    options: &FitOptions,
    budget: &Budget,
) -> Result<(Parameters, Fit)> {
    if windows.is_empty()
        || !ridge.is_finite()
        || ridge < 0.0
        || windows
            .iter()
            .any(|w| !w.weight.is_finite() || w.weight < 0.0)
        || windows.iter().all(|w| w.weight == 0.0)
    {
        return Err("invalid augmented training contract".into());
    }
    let cap = decay_cap(windows.iter().map(|w| w.time_resolution))?;
    check_decay(initial, cap)?;
    let fit = minimize(&encode(initial), options, |x| {
        let p = decode(initial, x)?;
        p.validate(budget.tolerance, budget.iterations)?;
        check_decay(&p, cap)?;
        let mut nll = 0.0;
        for w in windows {
            nll += w.weight * market_path_nll(&p, w, cancel, budget)?;
        }
        Ok(nll
            + ridge
                * p.channels
                    .iter()
                    .flat_map(|c| &c.weights)
                    .chain(p.excitation.iter().flatten().flatten())
                    .map(|v| v * v)
                    .sum::<f64>())
    })?;
    Ok((decode(initial, &fit.parameters)?, fit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::hawkes::{ExactEvent, Mark, Memory, tests::single};

    /// Ogata thinning for the single-channel test kernel (unit marks).
    pub(crate) fn simulate(p: &Parameters, end: f64, seed: u64) -> Vec<f64> {
        let mut rng = Random::new(seed);
        let mut memory = Memory::empty(p, 0.0).unwrap();
        let mark = Mark {
            quantity: 1,
            offset: 0,
        };
        let mut times = Vec::new();
        loop {
            let upper = memory.rates(p, &[1.0]).unwrap()[0];
            let t = memory.time + rng.exponential(upper).unwrap();
            if t >= end {
                return times;
            }
            memory.advance(p, t).unwrap();
            if rng.uniform() * upper < memory.rates(p, &[1.0]).unwrap()[0] {
                memory.excite(p, 0, &mark).unwrap();
                times.push(t);
            }
        }
    }
    pub(crate) fn window(times: &[f64], end: f64, resolution: f64) -> EventWindow {
        EventWindow {
            origin: 0.0,
            end,
            initial_features: vec![1.0],
            initial_mark_context: None,
            events: times
                .iter()
                .map(|t| ExactEvent {
                    time: *t,
                    channel: 0,
                    mark: Mark {
                        quantity: 1,
                        offset: 0,
                    },
                    features_after: vec![1.0],
                    mark_context_after: None,
                })
                .collect(),
            weight: 1.0,
            time_resolution: resolution,
            warmup: Vec::new(),
        }
    }
    pub(crate) fn budget() -> Budget {
        Budget {
            events: 100_000,
            states: 1000,
            iterations: 1000,
            tolerance: 1e-9,
        }
    }
    pub(crate) fn options(iterations: usize) -> FitOptions {
        FitOptions {
            iterations,
            initial_step: 0.5,
            parameter_tolerance: 1e-3,
            objective_tolerance: 1e-6,
        }
    }

    /// Millisecond-rounded timestamps (many exact ties) of a true Hawkes path
    /// with mu=1, A=0.5, beta=2. Under the predictable likelihood with the
    /// resolution cap beta <= 1/delta the objective is bounded below on a
    /// compact decay range, so the fit has a finite optimum, and it lands near
    /// the generating values instead of at the timestamp granularity.
    #[test]
    fn millisecond_ties_give_a_finite_optimum_near_the_truth() {
        let truth = single(1.0, 0.5, 2.0, 1.0);
        let end = 3000.0;
        let times: Vec<f64> = simulate(&truth, end, 7)
            .into_iter()
            .map(|t| (t * 1e3).floor() / 1e3)
            .collect();
        let ties = times.windows(2).filter(|w| w[0] == w[1]).count();
        assert!(ties > 0, "rounded data should contain exact ties");
        let start = single(1.0, 0.2, 1.0, 1.0);
        let (fitted, fit) = fit_exact(
            &start,
            &[window(&times, end, 1e-3)],
            0.0,
            &options(200),
            &budget(),
        )
        .unwrap();
        assert!(fit.objective.is_finite());
        let beta = fitted.beta[0];
        // With unit marks only the branching ratio n = A*g, g = 1/(1+scale),
        // is identified (A and mark_scale trade off); the truth is n = 0.25.
        let n = fitted.excitation[0][0][0] / (1.0 + fitted.channels[0].mark_scale);
        assert!(beta <= 1e3, "decay must respect the resolution cap: {beta}");
        assert!((beta - 2.0).abs() < 0.6, "beta {beta} far from 2");
        assert!((n - 0.25).abs() < 0.05, "branching {n} far from 0.25");
        // A candidate faster than the record resolution is rejected outright.
        let fast = single(1.0, 0.5, 2e3, 1.0);
        assert!(
            fit_exact(
                &fast,
                &[window(&times, end, 1e-3)],
                0.0,
                &options(1),
                &budget()
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod warmup_tests {
    use super::tests::{budget, options, simulate, window};
    use super::*;
    use crate::joint::hawkes::tests::single;

    /// Short windows cut from one stationary path (mu=1, n=A*g=0.3, beta=1,
    /// W=2s). Scored from rest, each window misses about n*Lambda/beta
    /// inherited events, so the fitted baseline is biased up by O(n/(beta W));
    /// conditioning each window on its 20s of preceding records (warm-up,
    /// truncation exp(-20) in h) makes the product of window likelihoods the
    /// full-path likelihood, so the estimate equals the long-window MLE.
    #[test]
    fn warm_up_removes_cold_start_baseline_bias() {
        let truth = single(1.0, 0.6, 1.0, 1.0);
        let end = 4000.0;
        let times = simulate(&truth, end, 11);
        let width = 2.0;
        let mut cold = Vec::new();
        let mut warm = Vec::new();
        let mut origin = 20.0;
        while origin + width <= end {
            let inside: Vec<f64> = times
                .iter()
                .copied()
                .filter(|t| *t >= origin && *t < origin + width)
                .map(|t| t - origin)
                .collect();
            let before: Vec<f64> = times
                .iter()
                .copied()
                .filter(|t| *t < origin && *t >= origin - 20.0)
                .map(|t| t - origin)
                .collect();
            let mut w = window(&inside, width, 1e-6);
            cold.push(w.clone());
            w.warmup = window(&before, 0.0, 1e-6).events;
            warm.push(w);
            origin += width;
        }
        let start = single(1.0, 0.6, 1.0, 1.0);
        let fit = |windows: &[EventWindow]| {
            let (p, _) = fit_exact(&start, windows, 0.0, &options(300), &budget()).unwrap();
            p.channels[0].cap * crate::joint::numeric::sigmoid(p.channels[0].weights[0])
        };
        let mu_cold = fit(&cold);
        let mu_warm = fit(&warm);
        // Reference: the same records scored as one window from t=0, whose
        // own cold start is only O(n/(beta*T)) with T=4000s.
        let mu_long = fit(&[window(&times, end, 1e-6)]);
        assert!(
            (mu_warm - mu_long).abs() < 0.02,
            "warm-up windows should reproduce the full-path MLE: {mu_warm} vs {mu_long}"
        );
        assert!(
            mu_cold > mu_long + 0.2,
            "cold start should inflate the baseline: {mu_cold} vs {mu_long}"
        );
    }
}

#[cfg(test)]
mod mark_tests {
    use super::*;
    use crate::joint::hawkes::Mark;
    use std::collections::BTreeMap;

    /// Counterexample from the review: F uniform on 1..10, half of the
    /// cancellations happen with at most 2 removable lots, half with 10.
    /// Raw frequencies give P(q<=2) = 0.6 under the bound-10 state; the
    /// truncated likelihood sum_i w_i [ln F(q_i) - ln Z(bounds_i)] recovers
    /// the true 0.2.
    #[test]
    fn truncated_marks_recover_the_untruncated_law() {
        let mut rng = Random::new(5);
        let mut samples = Vec::new();
        for i in 0..20_000 {
            let bound = if i % 2 == 0 { 2 } else { 10 };
            let q = 1 + (rng.uniform() * bound as f64).floor() as i64;
            samples.push(BoundedMark {
                quantity: q,
                offset: 0,
                weight: 1.0,
                bounds: Some(BTreeMap::from([(0, bound)])),
            });
        }
        let law = fit_marks_truncated(&samples, 11, 0, 2, 1e-3).unwrap();
        let deep = BTreeMap::from([(0, 10)]);
        let small: f64 = (1..=2)
            .map(|q| {
                law.bounded_log_probability(
                    &Mark {
                        quantity: q,
                        offset: 0,
                    },
                    &deep,
                )
                .unwrap()
                .exp()
            })
            .sum();
        assert!((small - 0.2).abs() < 0.02, "P(q<=2 | bound 10) = {small}");
    }
}

#[cfg(test)]
mod particle_tests {
    use super::*;

    /// Hit-or-miss particle likelihood: K ~ Binomial(N, q) particles match,
    /// Z_hat = K/N is unbiased for q but E[ln Z_hat | K>0] < ln q (Jensen),
    /// ~ -(1-q)/(2Nq). With K equal weights ESS = K and the relative variance
    /// estimate v = 1/ESS - 1/N; the delta-method correction ln Z_hat + v/2
    /// removes the leading bias term. Exact expectation over K.
    #[test]
    fn corrected_particle_log_evidence_has_smaller_bias() {
        let (n, q) = (64usize, 0.2_f64);
        let log_p: Vec<f64> = (0..=n)
            .map(|k| {
                let c: f64 = (0..k)
                    .map(|i| ((n - i) as f64).ln() - ((i + 1) as f64).ln())
                    .sum();
                c + k as f64 * q.ln() + (n - k) as f64 * (-q).ln_1p()
            })
            .collect();
        let success: f64 = log_p[1..].iter().map(|l| l.exp()).sum();
        let (mut raw, mut corrected) = (0.0, 0.0);
        for (k, l) in log_p.iter().enumerate().skip(1) {
            let w = l.exp() / success;
            let z = (k as f64 / n as f64).ln();
            raw += w * z;
            corrected += w * corrected_log_evidence(z, k as f64, n).unwrap().0;
        }
        let (raw_bias, corrected_bias) = (raw - q.ln(), corrected - q.ln());
        assert!(raw_bias < -0.02, "{raw_bias}");
        assert!(
            corrected_bias.abs() < raw_bias.abs() / 3.0,
            "{corrected_bias} vs {raw_bias}"
        );
    }

    /// Low-hit regime from the review: with only the total variance gated
    /// (sum_t v_t <= 1), one batch with a single matching particle has
    /// v = 1 - 1/N < 1 and is accepted, and conditioning on K > 0 makes the
    /// corrected estimate biased UP (N = 64, q = 0.02: +0.547 nats at 73%
    /// acceptance). Gating each batch on the same K (K >= k_min) instead
    /// truncates the lower tail of the estimate's own count and is biased up
    /// near N q = k_min (N = 64, q = 0.3: +0.226 nats at 26% acceptance).
    /// The fit gates on an independent pilot count K' (`pilot_admits`) and
    /// estimates from K with only K > 0 required. Exact binomial sums over
    /// (K', K) on a grid that includes N q in [10, 45]: the bias conditional
    /// on acceptance is below 1e-3 nats wherever the pilot accepts with
    /// probability above 5e-4 (N = 64, N q = 10: acceptance 1.7e-4 with a
    /// bias of 1.2e-3, so a 1e-6 acceptance cut would be false).
    #[test]
    fn batch_gate_bounds_the_low_hit_selection_bias() {
        for n in [64usize, 256, 1024, 4096] {
            // N*q in [10, 45] straddles the gate K >= ~33 (review counterexamples:
            // N=64 q=0.3, N=256 q=0.1, N=1024 q=0.03, N=4096 q=0.01).
            let critical = [
                10.0, 10.6, 11.2, 12.0, 13.0, 15.0, 20.0, 25.0, 30.0, 33.0, 36.0, 40.0, 45.0,
            ]
            .map(|m| m / n as f64);
            for q in [0.9, 0.5, 0.2, 0.05, 0.02, 0.002, 0.0002_f64]
                .into_iter()
                .chain(critical.into_iter().filter(|q| *q < 1.0))
            {
                let ln_choose = |k: usize| -> f64 {
                    (0..k)
                        .map(|i| ((n - i) as f64).ln() - ((i + 1) as f64).ln())
                        .sum()
                };
                let weight = |k: usize| {
                    (ln_choose(k) + k as f64 * q.ln() + (n - k) as f64 * (-q).ln_1p()).exp()
                };
                // Pilot acceptance probability P(A) = P(pilot_admits(K')).
                let admitted: f64 = (1..=n)
                    .filter(|k| pilot_admits(*k as f64, n).is_ok())
                    .map(weight)
                    .sum();
                // Estimate from an independent K, defined when K > 0.
                let (mut matched, mut sum) = (0.0, 0.0);
                for k in 1..=n {
                    let z = (k as f64 / n as f64).ln();
                    let (corrected, _) = corrected_log_evidence(z, k as f64, n).unwrap();
                    matched += weight(k);
                    sum += weight(k) * corrected;
                }
                if admitted <= 5e-4 {
                    continue;
                }
                let bias = sum / matched - q.ln();
                assert!(
                    bias.abs() < 1e-3,
                    "N={n} q={q}: P(accept)={admitted} bias={bias}"
                );
            }
        }
        // The same-sample rule the pilot replaces is biased at the review's
        // point N=64, q=0.3 (accept iff v(K) <= v_max on the estimating K).
        let (n, q) = (64usize, 0.3_f64);
        let (mut accepted, mut sum) = (0.0, 0.0);
        for k in 1..=n {
            if pilot_admits(k as f64, n).is_ok() {
                let ln_c: f64 = (0..k)
                    .map(|i| ((n - i) as f64).ln() - ((i + 1) as f64).ln())
                    .sum();
                let w = (ln_c + k as f64 * q.ln() + (n - k) as f64 * (-q).ln_1p()).exp();
                let z = (k as f64 / n as f64).ln();
                accepted += w;
                sum += w * corrected_log_evidence(z, k as f64, n).unwrap().0;
            }
        }
        let same_sample_bias = sum / accepted - q.ln();
        assert!(same_sample_bias > 0.2, "{same_sample_bias}");
    }

    /// The pilot stream is not a shifted copy of the estimate stream.
    #[test]
    fn pilot_stream_is_not_the_estimate_stream() {
        for seed in [0u64, 1, 7, u64::MAX] {
            let mut a = Random::new(seed);
            let first: Vec<f64> = (0..64).map(|_| a.uniform()).collect();
            let mut b = Random::new(pilot_seed(seed));
            let pilot: Vec<f64> = (0..64).map(|_| b.uniform()).collect();
            assert!(pilot.iter().all(|p| !first.contains(p)));
        }
    }

    /// The fitted vector excludes the hypothesis prior (its derivative is
    /// identically zero because the likelihood starts from the belief's
    /// particle weights), the prior is returned unchanged, and the variance
    /// of the particle log-likelihood is reported.
    #[test]
    fn aggregated_fit_reports_variance_and_does_not_fake_a_prior() {
        use crate::joint::inference::tests::{budget, market, model};
        let initial = model();
        let belief = Belief::new(&initial, market(), &budget()).unwrap();
        let observation = Observation {
            local_sequence: 1,
            received_at: 0.5,
            source_lower: 0.5,
            source_upper: 0.5,
            depth: vec![],
            trades: vec![],
            private: vec![],
            source: "public".into(),
            latency_features: vec![],
        };
        let fit = fit_aggregated(
            &initial,
            &belief,
            &[observation],
            2000,
            1,
            &FitOptions {
                iterations: 2,
                initial_step: 0.1,
                parameter_tolerance: 1e-3,
                objective_tolerance: 0.0,
            },
            &budget(),
        )
        .unwrap();
        let expected = encode(&initial.parameters[0]).len() + 2 + 1;
        assert_eq!(fit.fit.parameters.len(), expected);
        assert_eq!(fit.model.prior, initial.prior);
        assert!(fit.log_likelihood_variance.is_finite() && fit.log_likelihood_variance >= 0.0);
        assert!(fit.log_likelihood_variance <= MAXIMUM_LOG_LIKELIHOOD_VARIANCE);
    }
}

#[cfg(test)]
mod dense_tie_tests {
    use super::tests::{budget, options, simulate, window};
    use super::*;
    use crate::joint::hawkes::tests::single;

    /// Independent acceptance check (reviewer): a fast, busy stream where
    /// millisecond rounding ties a few percent of the records (mu = 20/s,
    /// branching n = A g = 0.48, beta = 30/s, so about 38 events/s). The
    /// left-limit likelihood with the resolution cap must have a finite
    /// optimum that still finds the kernel. Scored at the left limit, tied
    /// records did not excite each other, which lost the shortest
    /// parent-child lags and biased beta DOWN (about -15% in an independent
    /// python fit). With within-cell imputation (`spread_tied_times`) this
    /// fit gives beta 29.1, branching 0.49, mu 20.1; the tolerance is
    /// tightened accordingly.
    #[test]
    fn dense_millisecond_ties_recover_the_kernel_with_a_stated_bias() {
        let truth = single(20.0, 0.6, 30.0, 0.25);
        let end = 100.0;
        let times: Vec<f64> = simulate(&truth, end, 13)
            .into_iter()
            .map(|t| (t * 1e3).floor() / 1e3)
            .collect();
        let ties = times.windows(2).filter(|w| w[0] == w[1]).count();
        assert!(ties * 100 > times.len(), "{ties} ties in {}", times.len());
        let start = single(30.0, 0.3, 10.0, 0.25);
        let (fitted, fit) = fit_exact(
            &start,
            &[window(&times, end, 1e-3)],
            0.0,
            &options(300),
            &budget(),
        )
        .unwrap();
        assert!(fit.objective.is_finite());
        let beta = fitted.beta[0];
        let n = fitted.excitation[0][0][0] / (1.0 + fitted.channels[0].mark_scale);
        let mu =
            fitted.channels[0].cap * crate::joint::numeric::sigmoid(fitted.channels[0].weights[0]);
        assert!(beta < 1e3 && (25.0..=35.0).contains(&beta), "beta {beta}");
        assert!((n - 0.48).abs() < 0.05, "branching {n}");
        assert!((mu - 20.0).abs() < 3.0, "baseline {mu}");
    }

    /// Review counterexample for the left-limit tie likelihood: truth
    /// mu = 20/s, A = 1.2 with g = 1/2 (branching 0.6), beta = 50/s, records
    /// floored to 10 ms (beta * delta = 0.5, about a third of the records
    /// tied). Scoring a tie at the left limit drops every parent-child pair
    /// inside one cell; the independent python fit gives beta -65.7%,
    /// branching -17.5%, mu +25.7%, while exact times give beta 49.3.
    /// Within-cell imputation (`spread_tied_times`) must recover the kernel
    /// to within the stated tolerance (python: beta -5%, branching +/-0.02).
    #[test]
    fn coarse_ties_keep_within_cell_excitation() {
        let truth = single(20.0, 1.2, 50.0, 1.0);
        let end = 150.0;
        let times: Vec<f64> = simulate(&truth, end, 29)
            .into_iter()
            .map(|t| (t * 1e2).floor() / 1e2)
            .collect();
        let ties = times.windows(2).filter(|w| w[0] == w[1]).count();
        assert!(ties * 5 > times.len(), "{ties} ties in {}", times.len());
        let start = single(30.0, 0.6, 10.0, 1.0);
        let (fitted, _) = fit_exact(
            &start,
            &[window(&times, end, 1e-2)],
            0.0,
            &options(300),
            &budget(),
        )
        .unwrap();
        let beta = fitted.beta[0];
        let n = fitted.excitation[0][0][0] / (1.0 + fitted.channels[0].mark_scale);
        let mu =
            fitted.channels[0].cap * crate::joint::numeric::sigmoid(fitted.channels[0].weights[0]);
        assert!((40.0..=60.0).contains(&beta), "beta {beta}");
        assert!((n - 0.6).abs() < 0.05, "branching {n}");
        assert!((mu - 20.0).abs() < 3.0, "baseline {mu}");
    }
}

#[cfg(test)]
mod same_time_support_tests {
    use super::*;
    use crate::joint::hawkes::{Channel, EventKind, Mark, MarkBin, MarkLaw};
    use crate::joint::market::{LatentEvent, mark_log_probability, tests::book};

    fn law(offset: i64) -> MarkLaw {
        MarkLaw {
            bins: vec![MarkBin {
                lower: 1,
                upper: 1,
                offset,
                probability: 0.5,
            }],
            tail_start: 2,
            tail_probability: 0.5,
            tail_success: 0.5,
            tail_offset: offset,
        }
    }

    /// Two records share a rounded timestamp: a market buy takes the whole
    /// best ask (spread 1 -> 2), then a bid improves inside the new spread.
    /// The improvement law only has offset +1, so before the batch its
    /// normaliser Z is 0 and the channel is closed. The record is legal on
    /// the sequential book, so its support comes from the book after the
    /// take. With a zero-width cell (the tie sits at the window end) the
    /// batch is scored at the left limit:
    ///   ln lambda_add(t-) + ln P(mark | book after the take),
    /// with no compensator for the batch. With a positive cell width the
    /// two records are imputed at t + delta/3 and t + 2 delta/3
    /// (`spread_tied_times`), so the improvement is scored at the rate of
    /// the widened book and the compensator runs over both sub-intervals.
    #[test]
    fn same_time_batch_opens_a_channel_on_the_sequential_book() {
        let mut add_weights = vec![0.0; 8];
        add_weights[1] = 1.0; // depends on ln(1 + spread): left limit is visible
        let p = Parameters {
            beta: vec![1.0],
            excitation: vec![vec![vec![0.0]; 2]; 2],
            channels: vec![
                Channel {
                    kind: EventKind::ConsumeAsk,
                    cap: 2.0,
                    weights: vec![0.0; 8],
                    mark_scale: 1.0,
                    marks: law(0),
                },
                Channel {
                    kind: EventKind::AddBid,
                    cap: 2.0,
                    weights: add_weights,
                    mark_scale: 1.0,
                    marks: law(1),
                },
            ],
        };
        let budget = Budget {
            events: 10_000,
            states: 1000,
            iterations: 1000,
            tolerance: 1e-9,
        };
        let cancel = crate::joint::market::Cancellation {
            age_coefficient: 0.0,
            rank_coefficient: 0.0,
        };
        let initial = book(1);
        let take = Mark {
            quantity: 5,
            offset: 0,
        };
        let improve = Mark {
            quantity: 1,
            offset: 1,
        };
        let mut taken = initial
            .event_branches(EventKind::ConsumeAsk, &take, &cancel, &budget)
            .unwrap()
            .remove(0)
            .0;
        taken.time = 0.5;
        let mut improved = taken
            .event_branches(EventKind::AddBid, &improve, &cancel, &budget)
            .unwrap()
            .remove(0)
            .0;
        improved.time = 0.5;
        let step = |channel, mark: &Mark, after: &crate::joint::market::Market| MarketStep {
            event: LatentEvent {
                time: 0.5,
                channel,
                mark: mark.clone(),
            },
            after: after.clone(),
        };
        let window = |end: f64| MarketWindow {
            initial: initial.clone(),
            end,
            events: vec![step(0, &take, &taken), step(1, &improve, &improved)],
            weight: 1.0,
            time_resolution: 1e-3,
            warmup: vec![],
        };
        // Closed form with zero excitation: rates are baselines.
        let before = p.baseline(&initial.features().unwrap()).unwrap();
        let widened = p.baseline(&taken.features().unwrap()).unwrap();
        let after = p.baseline(&improved.features().unwrap()).unwrap();
        let lp_take =
            mark_log_probability(&initial, EventKind::ConsumeAsk, &law(0), &take).unwrap();
        let lp_improve =
            mark_log_probability(&taken, EventKind::AddBid, &law(1), &improve).unwrap();
        assert_eq!(improved.best().unwrap(), (100, 101));
        // The left-limit value differs from the rate on the widened book.
        assert!((widened[1] - before[1]).abs() > 0.1);
        // Zero-width cell: left-limit batch, compensator only on [0, 0.5).
        let nll = market_path_nll(&p, &window(0.5), &cancel, &budget).unwrap();
        let expected = before[0] * 0.5 - before[0].ln() - lp_take - before[1].ln() - lp_improve;
        assert!((nll - expected).abs() < 1e-9, "{nll} vs {expected}");
        // Positive width: imputed at 0.5 + 1e-3/3 and 0.5 + 2e-3/3. The
        // improvement channel is closed (Z_add = 0) on the initial and the
        // improved book (one-tick spread) and open on the widened book.
        let open = |m: &crate::joint::market::Market, rates: &[f64]| -> f64 {
            let enabled = m.mark_context(&p).unwrap().enabled(&p).unwrap();
            rates
                .iter()
                .zip(enabled)
                .filter(|(_, e)| *e)
                .map(|(r, _)| r)
                .sum()
        };
        assert!(!initial.mark_context(&p).unwrap().enabled(&p).unwrap()[1]);
        assert!(taken.mark_context(&p).unwrap().enabled(&p).unwrap()[1]);
        let (t1, t2) = (0.5 + 1e-3 / 3.0, 0.5 + 2e-3 / 3.0);
        let nll = market_path_nll(&p, &window(1.0), &cancel, &budget).unwrap();
        let expected = open(&initial, &before) * t1
            + open(&taken, &widened) * (t2 - t1)
            + open(&improved, &after) * (1.0 - t2)
            - before[0].ln()
            - lp_take
            - widened[1].ln()
            - lp_improve;
        assert!((nll - expected).abs() < 1e-9, "{nll} vs {expected}");
    }
}

#[cfg(test)]
mod rewarm_tests {
    use super::*;
    use crate::joint::hawkes::{ExactEvent, Mark};
    use crate::joint::inference::tests::{budget, market, model};
    use crate::joint::market::LatentEvent;

    /// A belief conditioned on latent events before its origin starts from
    /// h(origin) = sum_e beta g(e) exp(-beta (origin - t_e)), not from rest,
    /// and re-warming it under another kernel (as fit_aggregated does for
    /// every candidate) must recompute that conditioning under the new beta
    /// instead of resetting h(origin) to 0.
    #[test]
    fn rewarm_keeps_the_warm_up_conditioning() {
        let a = model();
        let mark = Mark {
            quantity: 1,
            offset: 0,
        };
        let warmup: Vec<LatentEvent> = [-0.5, -0.1]
            .iter()
            .map(|t| LatentEvent {
                time: *t,
                channel: 0,
                mark: mark.clone(),
            })
            .collect();
        let exact: Vec<ExactEvent> = warmup
            .iter()
            .map(|e| ExactEvent {
                time: e.time,
                channel: 0,
                mark: mark.clone(),
                features_after: vec![],
                mark_context_after: None,
            })
            .collect();
        let belief = Belief::with_warmup(&a, market(), &warmup, &budget()).unwrap();
        belief.validate(&a, &budget()).unwrap();
        let start = &belief.hypotheses[0].memory;
        let expected = crate::joint::hawkes::warmed_memory(&a.parameters[0], 0.0, &exact).unwrap();
        assert!(expected.h[0][0] > 0.1);
        assert!((start.h[0][0] - expected.h[0][0]).abs() < 1e-12);
        let mut b = a.clone();
        b.parameters[0].beta = vec![3.0];
        let warmed = rewarm(&belief, &b).unwrap();
        warmed.validate(&b, &budget()).unwrap();
        let expected = crate::joint::hawkes::warmed_memory(&b.parameters[0], 0.0, &exact).unwrap();
        assert!(
            (warmed.hypotheses[0].memory.h[0][0] - expected.h[0][0]).abs() < 1e-12,
            "{:?} vs {:?}",
            warmed.hypotheses[0].memory.h,
            expected.h
        );
    }
}

#[cfg(test)]
mod pilot_wiring_tests {
    use super::*;
    use crate::joint::inference::PrivateEvidence;
    use crate::joint::inference::tests::{budget, market, model};
    use crate::joint::market::OrderKey;

    /// Reviewer test for the wiring of the pilot gate inside `fit_aggregated`
    /// (the binomial tests only cover `pilot_admits` in isolation).
    ///
    /// One batch reports the own lot filled by r = 0.83: a path matches iff
    /// its fill happened, q = 1 - exp(-0.5 r) = 0.34, all matching paths have
    /// equal weight, so ESS = K ~ Binomial(64, q) with N q = 21.7 next to the
    /// gate K >= 22 (v = 1/K - 1/N <= 0.03). The pilot stream and the estimate
    /// stream then disagree on admission for many seeds. The fit must be
    /// admitted exactly when the PILOT stream admits the starting point:
    /// never by the estimate's own count (selection on the estimate, bias
    /// +0.13 nats here), never without a gate, never by both.
    #[test]
    fn aggregated_fit_is_admitted_by_the_pilot_stream_only() {
        let initial = model();
        let belief = Belief::new(&initial, market(), &budget()).unwrap();
        let received = 0.83;
        let observation = Observation {
            local_sequence: 1,
            received_at: received,
            source_lower: received,
            source_upper: received,
            depth: vec![],
            trades: vec![],
            private: vec![PrivateEvidence {
                key: OrderKey {
                    id: 1,
                    generation: 0,
                },
                cumulative: 1,
            }],
            source: "private".into(),
            latency_features: vec![],
        };
        let paths = 64;
        let admitted = |stream: u64| -> bool {
            let mut b = rewarm(&belief, &initial).unwrap();
            let d = b
                .update(
                    &initial,
                    &observation,
                    paths,
                    &mut Random::new(stream),
                    &budget(),
                )
                .unwrap();
            1.0 / d.effective_samples - 1.0 / paths as f64 <= MAXIMUM_BATCH_LOG_LIKELIHOOD_VARIANCE
        };
        let options = FitOptions {
            iterations: 1,
            initial_step: 1e-3,
            parameter_tolerance: 1e-4,
            objective_tolerance: 0.0,
        };
        let (mut pilot_only, mut estimate_only) = (0, 0);
        for seed in 0..24u64 {
            let by_pilot = admitted(pilot_seed(seed));
            let by_estimate = admitted(seed);
            let fit = fit_aggregated(
                &initial,
                &belief,
                std::slice::from_ref(&observation),
                paths,
                seed,
                &options,
                &budget(),
            );
            assert_eq!(
                fit.is_ok(),
                by_pilot,
                "seed {seed}: pilot admits {by_pilot}, estimate stream admits {by_estimate}"
            );
            pilot_only += usize::from(by_pilot && !by_estimate);
            estimate_only += usize::from(!by_pilot && by_estimate);
        }
        // Both disagreements occur, so the three wrong wirings are told apart.
        assert!(
            pilot_only > 0 && estimate_only > 0,
            "{pilot_only} {estimate_only}"
        );
    }

    /// Batches of 0.2 s on the thin book (thin(0.03): P(q >= 6) = 0.0019
    /// per take), each observing the 5 external lots at 98 untouched. Per
    /// batch the dropped mass is about 0.095 * 0.0019 = 1.8e-4 (one of the
    /// 3000 paths is 3.3e-4) and Z_in about 0.9 of the delivery density f(0).
    /// A swept path is not forgotten: its batch likelihood is bounded by the
    /// delivery density alone (L_out,t = f(0)), so after the first drop the
    /// carried odds grow as R_t = R_{t-1} / 0.9 + rho_t even in batches
    /// that drop nothing, where a per-batch ratio would be 0. Every update
    /// of T = 10 stays below MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO and the fit
    /// reports G = ln(1 + R_T), equal to the replay of the estimate stream;
    /// at T = 60 (R growing by 1/0.9 per batch) the update fails closed.
    #[test]
    fn aggregated_fit_carries_and_gates_the_support_gap() {
        use crate::joint::inference::{
            DepthEvidence, MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO, tests::thin,
        };
        let (initial, book) = thin(0.03);
        let belief = Belief::new(&initial, book, &budget()).unwrap();
        let batches = |count: u64| -> Vec<Observation> {
            (1..=count)
                .map(|k| {
                    let t = 0.2 * k as f64;
                    Observation {
                        local_sequence: k,
                        received_at: t,
                        source_lower: t,
                        source_upper: t,
                        depth: vec![DepthEvidence {
                            side: 1,
                            price: 98,
                            lower: 5,
                            upper: 5,
                        }],
                        trades: vec![],
                        private: vec![],
                        source: "public".into(),
                        latency_features: vec![],
                    }
                })
                .collect()
        };
        let options = FitOptions {
            iterations: 1,
            initial_step: 1e-3,
            parameter_tolerance: 1e-4,
            objective_tolerance: 0.0,
        };
        let (paths, seed) = (3000, 11);
        let short = batches(10);
        let fit =
            fit_aggregated(&initial, &belief, &short, paths, seed, &options, &budget()).unwrap();
        let mut b = rewarm(&belief, &fit.model).unwrap();
        let mut rng = Random::new(seed);
        let (mut odds, mut masses) = (Vec::new(), Vec::new());
        for o in &short {
            let d = b.update(&fit.model, o, paths, &mut rng, &budget()).unwrap();
            assert!(d.unsupported_evidence_ratio <= MAXIMUM_UNSUPPORTED_EVIDENCE_RATIO);
            assert_eq!(
                d.log_evidence_gap_bound,
                d.unsupported_evidence_ratio.ln_1p()
            );
            assert_eq!(b.unsupported_odds, d.unsupported_evidence_ratio);
            odds.push(d.unsupported_evidence_ratio);
            masses.push(d.unsupported_mass);
        }
        // Carried, never forgotten: in a batch that drops nothing the odds
        // still grow by L_out,t / Z_in,t = f(0) / Z_in,t > 1.
        let carried = (1..odds.len())
            .filter(|&t| masses[t] == 0.0 && odds[t - 1] > 0.0)
            .inspect(|&t| assert!(odds[t] > odds[t - 1] * 1.05, "{odds:?}"))
            .count();
        assert!(carried > 0, "{odds:?} {masses:?}");
        let last = *odds.last().unwrap();
        let replay = last.ln_1p();
        assert!(replay > 0.0 && replay < MAXIMUM_LOG_LIKELIHOOD_SUPPORT_GAP);
        assert!((fit.log_likelihood_support_gap - replay).abs() < 1e-12);
        let e = fit_aggregated(
            &initial,
            &belief,
            &batches(60),
            paths,
            seed,
            &options,
            &budget(),
        )
        .unwrap_err();
        assert!(e.contains("unsupported evidence bound exceeded"), "{e}");
    }
}
