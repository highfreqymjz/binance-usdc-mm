//! Offline constrained fitting, data augmentation, block uncertainty and purged
//! time selection. No action labels or order-size/spread coefficients are fitted.
use super::{
    Budget,
    hawkes::{ExactEvent, MarkBin, MarkContext, MarkLaw, Parameters, exact_nll_with_context},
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
    let start = encode(initial);
    let fit = minimize(&start, options, |x| {
        let p = decode(initial, x)?;
        p.validate(budget.tolerance, budget.iterations)?;
        let mut nll = 0.0;
        for w in windows {
            nll += w.weight
                * exact_nll_with_context(
                    &p,
                    &w.initial_features,
                    w.origin,
                    w.end,
                    &w.events,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarginalFit {
    pub model: HiddenModel,
    pub fit: Fit,
    pub seed: u64,
    pub paths: usize,
}
/// Maximize the bridge marginal likelihood, using common random numbers during
/// comparison. This is a particle likelihood estimate, not an exact EM posterior.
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
    start.extend(&initial.prior);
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
        for p in &mut model.prior {
            *p = next()?;
        }
        let sum = super::numeric::positive_mass(&model.prior)?;
        for p in &mut model.prior {
            *p /= sum;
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
    let fit = minimize(&start, options, |x| {
        let model = decode_all(x)?;
        let mut b = rewarm(belief, &model)?;
        let mut rng = Random::new(seed);
        let mut loss = 0.0;
        for observation in batches {
            loss -= b
                .update(&model, observation, paths, &mut rng, budget)?
                .log_evidence;
        }
        Ok(loss)
    })?;
    Ok(MarginalFit {
        model: decode_all(&fit.parameters)?,
        fit,
        seed,
        paths,
    })
}
pub fn rewarm(belief: &Belief, model: &HiddenModel) -> Result<Belief> {
    let mut next = belief.clone();
    for h in &mut next.hypotheses {
        let p = model
            .parameters
            .get(h.parameter)
            .ok_or("posterior parameter version mismatch")?;
        let mut memory = super::hawkes::Memory::empty(p, h.origin)?;
        for e in &h.history {
            memory.advance(p, e.time)?;
            memory.excite(p, e.channel, &e.mark)?;
        }
        memory.advance(p, h.market.time)?;
        h.memory = memory;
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
            validation_nll += w.weight
                * exact_nll_with_context(
                    &parameters,
                    &w.initial_features,
                    w.origin,
                    w.end,
                    &w.events,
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
    let mut memory = super::hawkes::Memory::empty(p, market.time)?;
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
    for step in &w.events {
        let e = &step.event;
        if e.time > w.end {
            return Err("augmented event after cutoff".into());
        }
        nll += integrated(&market, &memory, e.time)?;
        memory.advance(p, e.time)?;
        let c = p
            .channels
            .get(e.channel)
            .ok_or("invalid augmented channel")?;
        let rate = super::market::conditioned_rates(p, &memory, &market)?[e.channel];
        let lp = super::market::mark_log_probability(&market, c.kind, &c.marks, &e.mark)?;
        if rate <= 0.0 || !lp.is_finite() {
            return Err("unsupported augmented marked event".into());
        }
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
        memory.excite(p, e.channel, &e.mark)?;
        market = step.after.clone();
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
    let fit = minimize(&encode(initial), options, |x| {
        let p = decode(initial, x)?;
        p.validate(budget.tolerance, budget.iterations)?;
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
