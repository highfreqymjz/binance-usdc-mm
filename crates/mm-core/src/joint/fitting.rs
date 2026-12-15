//! Maximum-likelihood fitting of the public marked Hawkes law on covered
//! observations. A fitted law is judged prospectively, on observations after
//! its cut, by its consumer; nothing here is held out.
use super::{
    hawkes::{Channel, EventKind, ExactEvent, Mark, MarkBin, MarkLaw, Parameters},
    numeric::{Fit, minimize},
};
use crate::Result;
use serde::{Deserialize, Serialize};

pub const NO_DATA: &str = "no_data";
pub const FITTED: &str = "fitted";

// ------------------------------------------------------------------ Hawkes

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventWindow {
    pub start: f64,
    pub end: f64,
    /// (time, channel, marked quantity in lots), time-ordered.
    pub events: Vec<(f64, usize, i64)>,
    /// Recorded events of the same stream strictly before `start`, time
    /// ordered. They only set the memory h(start) (`hawkes::warmed_memory`)
    /// and never enter the likelihood; empty means the record starts from
    /// rest (h(start) = 0, which under-excites its first events by about
    /// n Lambda / beta).
    pub warmup: Vec<(f64, usize, i64)>,
    /// Baseline covariates of a queue-reactive fit (`HawkesRequest::
    /// covariates` values each): time-ordered (time, values), each holding
    /// until the next; the first at or before `start`. Empty without
    /// covariates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub covariates: Vec<(f64, Vec<f64>)>,
}
impl EventWindow {
    /// Baseline features at `t`: 1, then the covariates holding at `t`.
    fn features_at(&self, t: f64) -> Vec<f64> {
        let end = self.covariates.partition_point(|(at, _)| *at <= t);
        let values = self
            .covariates
            .get(end.saturating_sub(1))
            .or_else(|| self.covariates.first());
        Self::baseline(values.map_or(&[], |row| row.1.as_slice()))
    }
    fn baseline(values: &[f64]) -> Vec<f64> {
        let mut features = Vec::with_capacity(1 + values.len());
        features.push(1.0);
        features.extend_from_slice(values);
        features
    }
    /// Covariate changes in (from, to], as baseline feature vectors.
    fn changes(&self, from: f64, to: f64) -> Vec<(f64, Vec<f64>)> {
        let first = self.covariates.partition_point(|(at, _)| *at <= from);
        let rows = &self.covariates[first..];
        let end = rows.partition_point(|(at, _)| *at <= to);
        rows[..end]
            .chunk_by(|a, b| a.0 == b.0)
            .map(|group| {
                // All updates at this timestamp share their left limit.
                let (at, values) = &group[group.len() - 1];
                (*at, Self::baseline(values))
            })
            .collect()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HawkesRequest {
    pub kinds: Vec<EventKind>,
    pub windows: Vec<EventWindow>,
    /// Ascending mark-quantity bin edges (lots) of the empirical mark law;
    /// quantities from the last edge on form its geometric tail.
    pub mark_edges: Vec<i64>,
    /// Recording time resolution delta in seconds (timestamp granularity).
    pub time_resolution: f64,
    /// Number of baseline covariates (queue-reactive baseline
    /// cap·sigmoid(w₀ + Σ w_k x_k), x from `EventWindow::covariates`); 0 is
    /// a constant baseline.
    pub covariates: usize,
    /// Execution latency in seconds. The decay is constrained to
    /// beta <= 1 / max(time_resolution, execution_latency): a kernel faster
    /// than the record granularity is not identified, and one faster than
    /// the latency cannot be acted on.
    pub execution_latency: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HawkesFit {
    pub status: String,
    pub parameters: Option<Parameters>,
    pub fit: Option<Fit>,
    pub train_events: usize,
    pub train_packets: usize,
    /// Packet rate times each channel's conditional mark share: the homogeneous
    /// Poisson law the fitted law is tested against prospectively.
    pub poisson_rates: Vec<f64>,
    pub note: String,
}
/// The mark law of `quantities` on the bins `edges` define: Jeffreys
/// smoothed bin frequencies and a geometric tail from the last edge.
pub fn mark_law(quantities: &[i64], edges: &[i64]) -> Result<MarkLaw> {
    if edges.is_empty() || edges[0] < 2 || edges.windows(2).any(|w| w[0] >= w[1]) {
        return Err("mark edges must be ascending and start at 2 or more".into());
    }
    // Jeffreys (add one half) smoothing: a bin unseen in training keeps a
    // finite likelihood on later observations.
    let mut counts = vec![0.5; edges.len() + 1];
    let mut tail_excess = 0.0;
    let mut tail_n = 0.0;
    let tail_start = *edges.last().ok_or("no mark edges")?;
    for q in quantities {
        let i = edges.partition_point(|e| *e <= *q);
        counts[i] += 1.0;
        if *q >= tail_start {
            tail_excess += (q - tail_start) as f64;
            tail_n += 1.0;
        }
    }
    let total: f64 = counts.iter().sum();
    let mut bins = Vec::new();
    let mut lower = 1;
    for (i, e) in edges.iter().enumerate() {
        bins.push(MarkBin {
            lower,
            upper: e - 1,
            offset: 0,
            probability: counts[i] / total,
        });
        lower = *e;
    }
    // Geometric tail on q - tail_start: the Jeffreys posterior mean of the
    // success, (n + 1/2)/(n + excess + 1), strictly inside (0, 1): without
    // any excess seen, 1 - s = 1/2/(n + 1), the order of the observed
    // frequency, so a quantity beyond the largest seen keeps its mass.
    let success = (tail_n + 0.5) / (tail_n + tail_excess + 1.0);
    let law = MarkLaw {
        bins,
        tail_start,
        tail_probability: counts[edges.len()] / total,
        tail_success: success,
        tail_offset: 0,
        fit_events: total,
        fit_tail_events: tail_n + 0.5,
    };
    law.validate()?;
    Ok(law)
}
/// The bin edges of a mark law for every bin count the quantities allow,
/// nested and decided by the data (final design §3, §7: no fixed bins).
/// The finest has a bin at every observed quantity, its tail at the
/// largest; each next removes the one edge whose merge of two adjacent
/// bins (or of the last bin into the tail) loses the least log likelihood
/// of the quantities under `mark_law` — the bins' smoothed counts per lot
/// and the tail's geometric law. Every merge shares the change of the
/// smoothing's denominator, so the bins' terms decide among bin merges.
/// Element k − 1 holds k edges; the last element is the finest.
pub fn mark_edges_family(quantities: &[i64]) -> Result<Vec<Vec<i64>>> {
    let mut counts = std::collections::BTreeMap::<i64, f64>::new();
    for &quantity in quantities {
        if quantity < 1 {
            return Err("a mark quantity below one lot".into());
        }
        *counts.entry(quantity).or_default() += 1.0;
    }
    let distinct: Vec<i64> = counts.keys().copied().collect();
    let Some(&largest) = distinct.last() else { return Err("no mark quantity".into()) };
    // The finest edges: every observed quantity above the smallest, the
    // tail at the largest (at least 2, the smallest edge a law takes).
    let mut edges: Vec<i64> = distinct.iter().copied().skip(1).collect();
    if edges.is_empty() {
        edges.push(largest.max(2));
    }
    // A bin [lower, upper] and the data in it: (lower, width, count).
    let bins_of = |edges: &[i64]| -> Vec<(i64, f64, f64)> {
        let mut lower = 1;
        edges.iter().map(|&edge| {
            let count = counts.range(lower..edge).map(|(_, count)| count).sum();
            let bin = (lower, (edge - lower) as f64, count);
            lower = edge;
            bin
        }).collect()
    };
    let bin_term = |width: f64, count: f64| if count > 0.0 { count * ((count + 0.5).ln() - width.ln()) } else { 0.0 };
    // The tail from `start`: its count's term and the geometric law of the
    // excess over `start`, as `mark_law` smooths it.
    let tail_term = |start: i64| -> f64 {
        let (mut n, mut excess) = (0.0, 0.0);
        for (&quantity, &count) in counts.range(start..) {
            n += count;
            excess += count * (quantity - start) as f64;
        }
        let success = (n + 0.5) / (n + excess + 1.0);
        let geometric = if n > 0.0 { n * success.ln() + excess * (-success).ln_1p() } else { 0.0 };
        if n > 0.0 { n * (n + 0.5).ln() + geometric } else { geometric }
    };
    let mut family = vec![edges.clone()];
    while edges.len() > 1 {
        let bins = bins_of(&edges);
        let mut best: Option<(f64, usize)> = None;
        for removed in 0..edges.len() {
            let change = if removed + 1 < edges.len() {
                // Merge bin `removed` with the next one.
                let (a, b) = (bins[removed], bins[removed + 1]);
                bin_term(a.1 + b.1, a.2 + b.2) - bin_term(a.1, a.2) - bin_term(b.1, b.2)
            } else {
                // The last bin joins the tail, which starts at its lower end.
                let last = bins[removed];
                if last.0 < 2 {
                    continue;
                }
                tail_term(last.0) - tail_term(edges[removed]) - bin_term(last.1, last.2)
            };
            if best.is_none_or(|(top, _)| change > top) {
                best = Some((change, removed));
            }
        }
        let Some((_, removed)) = best else { break };
        edges.remove(removed);
        family.push(edges.clone());
    }
    family.reverse();
    Ok(family)
}
fn exact_events(events: &[(f64, usize, i64)]) -> Vec<ExactEvent> {
    events
        .iter()
        .map(|(t, c, q)| ExactEvent {
            time: *t,
            channel: *c,
            mark: Mark {
                quantity: *q,
                offset: 0,
            },
        })
        .collect()
}
#[cfg(test)]
/// Exponential Hawkes with one decay rate shared by all channels, a
/// constant baseline per channel (`cap · sigmoid(w)`, feature vector `[1]`),
/// nonnegative excitation and a fitted mark scale per channel. Marks are
/// the actual event quantities.
///
/// * Decay: beta <= 1 / max(time_resolution, execution_latency); faster
///   candidates are rejected.
/// * Ties in the scored interval require a batch observation likelihood.
///   Tied observations used solely to seed memory are allowed.
/// * Memory: every window starts from the memory warmed by its `warmup`
///   records; a window without warm-up starts from rest.
/// * Every covered observation enters the likelihood: the law's quality is
///   scored on what follows its cut, predicted before it is observed.
pub fn fit_hawkes(request: &HawkesRequest) -> Result<HawkesFit> {
    fit_hawkes_observations(request, Observations::Exact, || {}, &mut || None)
}

/// Fit on explicitly covered intervals. Endpoints are parallel to windows
/// and include every covered empty interval. Observations and covariate
/// changes inside a covered window must lie on batch endpoints.
/// `between_evaluations` is called before each evaluation of the training
/// objective: a caller that fits in the background may stand still there.
/// `stop`, read before each evaluation, ends the search at its best point
/// (`numeric::Termination`).
pub fn fit_hawkes_batches(
    request: &HawkesRequest,
    endpoints: &[Vec<f64>],
    between_evaluations: fn(),
    stop: &mut dyn FnMut() -> Option<super::numeric::Termination>,
) -> Result<HawkesFit> {
    if endpoints.len() != request.windows.len() {
        return Err("batch endpoints do not match observation windows".into());
    }
    for (window, ends) in request.windows.iter().zip(endpoints) {
        if ends.first().is_none_or(|end| *end <= window.start)
            || ends.last().copied() != Some(window.end)
            || ends.iter().any(|end| !end.is_finite())
            || ends.windows(2).any(|pair| pair[0] >= pair[1])
            || window.events.iter().any(|event| {
                event.0 != window.start && ends.binary_search_by(|end| end.total_cmp(&event.0)).is_err()
            })
            || window.covariates.iter().any(|(time, _)| {
                *time > window.start && *time <= window.end
                    && ends.binary_search_by(|end| end.total_cmp(time)).is_err()
            })
        {
            return Err("invalid covered batch endpoints or covariate boundary".into());
        }
    }
    fit_hawkes_observations(request, Observations::Batches(endpoints), between_evaluations, stop)
}

enum Observations<'a> {
    Batches(&'a [Vec<f64>]),
    #[cfg(test)]
    Exact,
}

fn fit_hawkes_observations(
    request: &HawkesRequest,
    observations: Observations<'_>,
    between_evaluations: fn(),
    stop: &mut dyn FnMut() -> Option<super::numeric::Termination>,
) -> Result<HawkesFit> {
    let n = request.kinds.len();
    if n == 0 {
        return Err("Hawkes fit needs channels".into());
    }
    let (resolution, latency) = (request.time_resolution, request.execution_latency);
    if !(resolution.is_finite() && resolution > 0.0 && latency.is_finite() && latency >= 0.0) {
        return Err("Hawkes fit needs a positive time resolution and a latency".into());
    }
    let decay_cap = 1.0 / resolution.max(latency);
    let m = request.covariates;
    // Weights per channel: the constant, then one per covariate.
    let k = 1 + m;
    for w in &request.windows {
        if (m == 0) != w.covariates.is_empty()
            || w.covariates.windows(2).any(|c| c[1].0 < c[0].0)
            || w.covariates
                .iter()
                .any(|(t, v)| !t.is_finite() || v.len() != m || v.iter().any(|x| !x.is_finite()))
            || w.covariates.first().is_some_and(|(t, _)| *t > w.start)
        {
            return Err("invalid Hawkes covariate path".into());
        }
        if !w.end.is_finite()
            || !w.start.is_finite()
            || w.end <= w.start
            || w.events
                .windows(2)
                .any(|e| e[1].0 < e[0].0 || e[0].1 >= n || e[0].2 <= 0)
            || w.events
                .iter()
                .any(|e| !e.0.is_finite() || e.0 < w.start || e.0 > w.end || e.1 >= n || e.2 <= 0)
            || w.warmup.windows(2).any(|e| e[1].0 < e[0].0)
            || w.warmup
                .iter()
                .any(|e| !e.0.is_finite() || e.0 >= w.start || e.1 >= n || e.2 <= 0)
        {
            return Err("invalid Hawkes event window".into());
        }
    }
    let empty = |note: &str| HawkesFit {
        status: NO_DATA.into(),
        parameters: None,
        fit: None,
        train_events: 0,
        train_packets: 0,
        poisson_rates: Vec::new(),
        note: note.into(),
    };
    #[cfg(test)]
    if matches!(observations, Observations::Exact) && request.windows.iter().any(|window| {
        window.events.windows(2).any(|events| {
            events[0].0 > window.start && events[0].0 == events[1].0
        })
    }) {
        return Ok(empty("same-time observations require a batch likelihood"));
    }
    enum Prepared {
        Batches(Vec<super::hawkes::batch::PreparedBatch>),
        #[cfg(test)]
        Exact(Vec<(f64, Vec<f64>)>),
    }
    struct Part<'a> {
        window: &'a EventWindow,
        warmup: Vec<ExactEvent>,
        events: Vec<ExactEvent>,
        initial_features: Vec<f64>,
        prepared: Prepared,
        terms: usize,
    }
    let parts: Vec<_> = request.windows.iter().enumerate().map(|(index, window)| {
        let mut events = exact_events(&window.events);
        let changes = window.changes(window.start, window.end);
        let (prepared, boundaries) = match observations {
            Observations::Batches(rows) => {
                let batches = super::hawkes::batch::prepare(window.start, &events, &rows[index], changes)?;
                // Prepared batches own the scored observations. Only the origin seeds memory.
                let origin = events.partition_point(|event| event.time == window.start);
                events.truncate(origin);
                events.shrink_to_fit();
                (Prepared::Batches(batches), rows[index].len())
            }
            #[cfg(test)]
            Observations::Exact => {
                let count = changes.len();
                (Prepared::Exact(changes), count)
            }
        };
        Ok(Part {
            window,
            warmup: exact_events(&window.warmup),
            events,
            initial_features: window.features_at(window.start),
            prepared,
            terms: window.events.len() + window.warmup.len() + boundaries,
        })
    }).collect::<Result<_>>()?;
    let exposure: f64 = parts.iter().map(|part| part.window.end - part.window.start).sum();
    let mut counts = vec![0usize; n];
    let mut quantities = vec![Vec::new(); n];
    for part in &parts {
        for &(time, channel, quantity) in &part.window.events {
            if time > part.window.start {
                counts[channel] += 1;
                quantities[channel].push(quantity);
            }
        }
    }
    if counts.iter().any(|c| *c < 2) || exposure <= 0.0 {
        return Ok(empty("a channel has fewer than two events"));
    }
    // One clock arrival per visible packet. Conditional on packet sizes
    // the constant-law channel shares are the observed mark proportions.
    let packets = parts.iter().map(|part| {
        let mut last = part.window.start;
        part.window.events.iter().filter(|&&(time, _, _)| {
            let arrived = time > last;
            last = time;
            arrived
        }).count()
    }).sum::<usize>();
    let marks = counts.iter().sum::<usize>();
    let rates: Vec<f64> = counts.iter().map(|c| (*c as f64 * (packets as f64 / marks as f64)) / exposure).collect();
    let laws = quantities
        .iter()
        .map(|q| mark_law(q, &request.mark_edges))
        .collect::<Result<Vec<_>>>()?;
    // The mark scale is the half-saturation quantity of g(q) = q/(q + scale).
    // Outside the observed quantities it only trades off against the
    // excitation coefficient (g → 1 or g → q/scale), which left fitted laws
    // with degenerate channels. It is kept within each channel's observed
    // quantity range: scale = q_min (q_max/q_min)^σ(y).
    let scale_support: Vec<(f64, f64)> = quantities.iter().map(|q| {
        let low = q.iter().copied().min().unwrap_or(1).max(1) as f64;
        let high = (q.iter().copied().max().unwrap_or(1).max(1) as f64).max(low);
        (low, high)
    }).collect();
    let scale_at = |c: usize, y: f64| {
        let (low, high) = scale_support[c];
        low * (high / low).powf(super::numeric::sigmoid(y))
    };
    // x = [w_ck (n·k), ln β, sqrt a_ej (n²), y_c (n), ln cap_c (n)]. Each
    // channel's baseline cap·sigmoid(w·x) has its cap fitted with the rest:
    // the likelihood decides it, no multiple of an empirical rate bounds
    // it. Where the covariates never saturate the sigmoid the cap and the
    // intercept trade off along a flat direction, which leaves the fitted
    // law on the observed covariates unchanged.
    let packet_sizes = Parameters::packet_histogram(request.windows.iter().flat_map(|w| {
        let start = w.events.partition_point(|x| x.0 == w.start);
        w.events[start..].chunk_by(|a, b| a.0 == b.0).map(|packet| packet.len())
    }))?;
    let shared_direction = Parameters::fit_shared_direction(request.windows.iter().flat_map(|w| {
        let start = w.events.partition_point(|x| x.0 == w.start);
        w.events[start..].chunk_by(|a,b| a.0==b.0).filter(|p| p.len()>1)
            .map(|p| p.iter().map(|x| x.1).collect())
    }), &rates)?;
    let wn = n * k;
    let caps = wn + 1 + n * n + n;
    let decode = |x: &[f64]| -> Result<Parameters> {
        let beta = x[wn].exp();
        if beta > decay_cap {
            return Err("decay faster than the time resolution or the latency".into());
        }
        let p = Parameters {
            shared_direction,
            packet_sizes: packet_sizes.clone(),
            beta: vec![beta],
            excitation: (0..n)
                .map(|e| {
                    (0..n)
                        .map(|j| vec![x[wn + 1 + e * n + j].powi(2)])
                        .collect()
                })
                .collect(),
            channels: (0..n)
                .map(|c| Channel {
                    kind: request.kinds[c],
                    cap: x[caps + c].exp(),
                    weights: x[c * k..(c + 1) * k].to_vec(),
                    mark_scale: scale_at(c, x[wn + 1 + n * n + c]),
                    marks: laws[c].clone(),
                })
                .collect(),
        };
        p.validate(0.0, 10000)?;
        // The likelihood is maximized over the stable laws only: a candidate
        // whose integrated kernel has no Collatz–Wielandt certificate of
        // spectral radius < 1 is infeasible (`minimize` rejects it). The
        // certificate is itself the floating-point proof: every product and
        // sum of max_i (Bw)_i / w_i is rounded outward, so an accepted bound
        // is a true upper bound of ρ(B) and no extra margin is needed (the
        // same certificate `Parameters::validate` and the Learner's
        // stationary memory bound apply). A kernel near the boundary stays
        // admissible; what it costs is carried where it is read, through
        // 1/(1−ρ) in the stationary memory bound.
        // validate above already certifies this same integrated matrix
        // with the same margin and term budget.
        Ok(p)
    };
    let nll = |p: &Parameters| -> Result<f64> {
        parts.iter().try_fold(0.0, |acc, part| {
            let nll = match &part.prepared {
                Prepared::Batches(batches) => super::hawkes::batch::nll(
                    p, part.window.start, &part.initial_features, &part.warmup, &part.events, batches,
                )?,
                #[cfg(test)]
                Prepared::Exact(changes) => super::hawkes::exact_nll_covariates(
                    p, &part.initial_features, part.window.start, part.window.end,
                    &part.warmup, &part.events, changes,
                )?,
            };
            Ok(acc + nll)
        })
    };
    // Start every channel at its empirical rate at the sigmoid's centre:
    // cap 2r, weights zero (the start does not constrain the optimum).
    let mut start: Vec<f64> = std::iter::repeat_n(0.0, n * k).collect();
    // Start at beta = 1 or half the cap, whichever is smaller.
    start.push((0.5 * decay_cap).ln().min(0.0));
    start.extend(std::iter::repeat_n((0.1 / n as f64).sqrt(), n * n));
    // Start each scale at the geometric midpoint of its observed quantities.
    start.extend(std::iter::repeat_n(0.0, n));
    start.extend(rates.iter().map(|rate| (2.0 * rate).ln()));
    // The objective sums a term per event, per batch endpoint and per
    // covariate change: its rounding is at most that many unit roundoffs
    // of its magnitude (`minimize`).
    let terms: usize = parts.iter().map(|part| part.terms).sum();
    let fit = minimize(&start, f64::EPSILON * terms.max(1) as f64, stop, |x| {
        between_evaluations();
        nll(&decode(x)?)
    })?;
    let parameters = decode(&fit.parameters)?;
    Ok(HawkesFit {
        status: FITTED.into(),
        fit: Some(fit),
        train_events: marks,
        train_packets: packets,
        poisson_rates: rates,
        note: match observations {
            Observations::Batches(_) => "visible packet likelihood conditional on multiplicity with integrated exposure",
            #[cfg(test)]
            Observations::Exact => "one shared decay capped by observation resolution and execution latency",
        }.into(),
        parameters: Some(parameters),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The family runs from one edge to the finest (a bin at every observed
    /// quantity, the tail at the largest), each a subset of the next, and
    /// every element is a valid mark law of the data.
    #[test]
    fn the_mark_bins_are_nested_and_decided_by_the_data() {
        let quantities = [1, 1, 2, 3, 5, 9, 4, 1, 2];
        let family = mark_edges_family(&quantities).unwrap();
        assert_eq!(family.last().unwrap(), &vec![2, 3, 4, 5, 9]);
        assert_eq!(family.len(), 5);
        for (k, edges) in family.iter().enumerate() {
            assert_eq!(edges.len(), k + 1);
            assert!(mark_law(&quantities, edges).is_ok());
            if let Some(finer) = family.get(k + 1) {
                assert!(edges.iter().all(|edge| finer.contains(edge)));
            }
        }
        assert_eq!(mark_edges_family(&[1, 1]).unwrap(), vec![vec![2]]);
    }

    /// The fitted mark law states the evidence it rests on: its category
    /// probabilities times `fit_events` are the smoothed counts, and the
    /// tail's successes `fit_tail_events` with the failures they imply are
    /// the smoothed successes and the excess lots with the Jeffreys half.
    #[test]
    fn the_mark_law_states_its_fit_events() {
        let quantities = [1, 1, 2, 3, 5, 9, 4];
        let law = mark_law(&quantities, &[2, 4]).unwrap();
        // Counts: below 2: 2 + 0.5; 2..3: 2 + 0.5; tail (4 and over): 3 + 0.5.
        assert!((law.fit_events - 8.5).abs() < 1e-12);
        let counts: Vec<f64> = law.bins.iter().map(|bin| bin.probability * law.fit_events)
            .chain(std::iter::once(law.tail_probability * law.fit_events)).collect();
        assert!(counts.iter().zip([2.5, 2.5, 3.5]).all(|(count, expected)| (count - expected).abs() < 1e-12));
        assert!((law.fit_tail_events - 3.5).abs() < 1e-12);
        let failures = law.fit_tail_events * (1.0 - law.tail_success) / law.tail_success;
        assert!((failures - 6.5).abs() < 1e-9);
        // Without excess the tail keeps mass beyond the largest quantity:
        // one tail event at 3, 1 − s = 1/2/2, implied failures 1/2.
        let law = mark_law(&[1, 2, 2, 3], &[2, 3]).unwrap();
        assert!((1.0 - law.tail_success - 0.25).abs() < 1e-12);
        assert!((law.fit_tail_events * (1.0 - law.tail_success) / law.tail_success - 0.5).abs() < 1e-12);
    }

    #[test]
    fn fit_reads_every_covered_event_and_reports_its_poisson_rates() {
        let request = HawkesRequest {
            kinds: vec![EventKind::ConsumeAsk, EventKind::ConsumeBid],
            windows: vec![EventWindow {
                start: 0.0,
                end: 10.0,
                events: vec![(1.0, 0, 1), (2.5, 1, 2), (3.0, 0, 3), (5.5, 1, 1), (7.0, 0, 2), (9.0, 1, 4)],
                warmup: vec![],
                covariates: vec![],
            }],
            mark_edges: vec![2],
            time_resolution: 0.001,
            covariates: 0,
            execution_latency: 0.01,
        };
        let fit = fit_hawkes(&request).unwrap();
        assert_eq!(fit.status, FITTED);
        assert_eq!(fit.train_events, 6);
        assert_eq!(fit.poisson_rates, vec![0.3, 0.3]);
        assert!(fit.parameters.is_some());
    }

    #[test]
    fn simultaneous_trades_do_not_qualify_for_continuous_time_fit() {
        let request = HawkesRequest {
            kinds: vec![EventKind::ConsumeAsk],
            windows: vec![EventWindow {
                start: 0.0,
                end: 4.0,
                events: vec![(1.0, 0, 1), (1.0, 0, 2), (2.0, 0, 1), (3.0, 0, 2)],
                warmup: vec![],
                covariates: vec![],
            }],
            mark_edges: vec![2],
            time_resolution: 0.001,
            covariates: 0,
            execution_latency: 0.01,
        };
        let fit = fit_hawkes(&request).unwrap();
        assert_eq!(fit.status, NO_DATA);
        assert!(fit.parameters.is_none());
        assert!(fit.note.contains("batch likelihood"));
    }
}
