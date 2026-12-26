//! Regularized likelihood fitting of the public marked Hawkes law on covered
//! observations. A fitted law is judged prospectively, on observations after
//! its cut, by its consumer; nothing here is held out.
use super::{
    hawkes::{Channel, EventKind, ExactEvent, Mark, MarkBin, MarkLaw, Parameters},
    numeric::{Fit, Termination},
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
    /// quantities from the last edge on form its open class.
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
    pub fisher_rank: usize,
    pub backtracks: usize,
    pub shape_null: Vec<Vec<f64>>,
    pub shape_covariance: Vec<Vec<f64>>,
    pub status: String,
    pub parameters: Option<Parameters>,
    pub fit: Option<Fit>,
    pub train_events: usize,
    pub train_packets: usize,
    pub note: String,
}
/// Retain only observed boundaries above the minimum. Every finite interval has
/// training mass, including the final open class.
pub fn supported_edges(quantities:&[i64],edges:&[i64])->Result<Vec<i64>>{
    let low=*quantities.iter().min().ok_or("missing mark observations")?;
    if low<1{return Err("nonpositive quantity".into())}

    let mut keep=vec![false;edges.len()];
    for &q in quantities{
        if q>low && let Ok(i)=edges.binary_search(&q){keep[i]=true;}
    }
    Ok(edges.iter().zip(keep).filter_map(|(&e,k)|k.then_some(e)).collect())
}

pub fn mark_law(quantities: &[i64], edges: &[i64]) -> Result<MarkLaw> {
    if edges.is_empty() || edges[0] < 2 || edges.windows(2).any(|w| w[0] >= w[1]) {
        return Err("mark edges must be ascending and start at 2 or more".into());
    }
    let edges=supported_edges(quantities,edges)?;
    let mut counts=vec![0.;edges.len()+1];
    let mut empirical=std::collections::BTreeMap::new();
    let tail_start = edges.last().copied().unwrap_or(1);
    for q in quantities {
        let i = edges.partition_point(|e| *e <= *q);
        counts[i] += 1.0;
        *empirical.entry(*q).or_insert(0.)+=1.;
    }
    let total: f64 = counts.iter().sum();
    let mut bins = Vec::with_capacity(edges.len());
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
    let tail_mass=counts[edges.len()];
    for v in empirical.values_mut(){*v/=total;}
    let law = MarkLaw {
        bins,
        tail_start,
        tail_probability: tail_mass / total,
        quantities:empirical,
        tail_offset: 0,
        fit_events: total,

    };
    law.validate()?;
    Ok(law)
}
/// A nested mark partition. A merge removes the right bin's start
/// and adds it to the left bin. Indices always refer to the finest
/// partition, including index zero for the bin starting at one lot.
pub struct MarkHierarchy {
    pub finest: Vec<i64>,
    pub merges: Vec<(usize, usize)>,
}

impl MarkHierarchy {
    pub fn edges(&self, count: usize) -> Result<Vec<i64>> {
        if count == 0 || count > self.finest.len() || self.finest.len() - count > self.merges.len() {
            return Err("unavailable mark partition".into());
        }
        let mut live = vec![true; self.finest.len()];
        for &(_, right) in self.merges.iter().take(self.finest.len() - count) {
            live[right - 1] = false;
        }
        let mut selected = Vec::with_capacity(count);
        selected.extend(self.finest.iter().zip(live).filter_map(|(&edge, keep)| keep.then_some(edge)));
        Ok(selected)
    }
}

#[derive(Clone, Copy)]
struct MarkGroup {
    start: i64,
    count: u64,
    excess: u128,
}

impl MarkGroup {
    fn join(self, right: Self) -> Self {
        Self {
            start: self.start, count: self.count + right.count,
            excess: self.excess + right.excess + (right.start - self.start) as u128 * u128::from(right.count),
        }
    }

    // Negative increase in within-group squared error. Difference
    // relative to the left boundary avoids subtracting large squares.
    fn merge_gain(self,right:Self)->f64{
        let a=self.count as f64;
        let b=right.count as f64;
        let delta=(right.start-self.start) as f64+right.excess as f64/b-self.excess as f64/a;
        -delta*delta*(a/(a+b))*b
    }
}

/// Upper bound for the live histogram, merge groups and priority set.
/// The caller separately budgets the finest edges and merge sequence.
pub fn mark_frontier_bytes(distinct: usize) -> u64 {
    use crate::control::inventory::tree_bytes;
    let histogram = tree_bytes::<i64, u64>(distinct);
    let frontier = tree_bytes::<(u64, std::cmp::Reverse<usize>), ()>(distinct);
    tree_bytes::<usize, MarkGroup>(distinct).saturating_add(histogram.max(frontier))
}

/// Store only the adjacent merges needed to reach the requested count.
/// An ordered frontier holds one live entry per edge. Deterministic ties
/// favor the smallest price-independent quantity boundary.
pub fn mark_hierarchy(
    quantities: impl IntoIterator<Item = i64>, minimum: usize, cancelled: impl Fn() -> bool,
) -> Result<MarkHierarchy> {
    use std::collections::{BTreeMap, BTreeSet};
    use std::cmp::Reverse;
    let mut counts = BTreeMap::<i64, u64>::new();
    for q in quantities {
        if cancelled() { return Err("mark partition superseded".into()); }
        if q < 1 { return Err("a mark quantity below one lot".into()); }
        *counts.entry(q).or_default() += 1;
    }
    let Some((&smallest, _)) = counts.first_key_value() else { return Err("no mark quantity".into()) };
    let mut finest = Vec::with_capacity(counts.len().saturating_sub(1).max(1));
    finest.extend(counts.keys().skip(1).copied());
    if finest.is_empty() { finest.push(smallest.max(2)); }
    let steps = finest.len().saturating_sub(minimum.max(1));
    let mut merges = Vec::with_capacity(steps);
    if steps == 0 { return Ok(MarkHierarchy { finest, merges }); }
    let mut groups = BTreeMap::new();
    let mut start = 1;
    for i in 0..=finest.len() {
        let end = finest.get(i).copied();
        let q = if i == 0 { smallest } else { start };
        let count = counts[&q];
        groups.insert(i, MarkGroup {
            start, count, excess: (q - start) as u128 * u128::from(count),
        });
        if let Some(edge) = end { start = edge; }
    }
    drop(counts);
    let key = |left: MarkGroup, right: MarkGroup, index: usize| {
        let gain = left.merge_gain(right);
        // Monotone unsigned key for a finite IEEE 754 value. Normalize
        // signed zero so the index alone breaks ties.
        let bits = if gain == 0. { 0 } else { gain.to_bits() };
        let ordered = if gain < 0. { !bits } else { bits ^ (1u64 << 63) };
        (ordered, Reverse(index))
    };
    let mut frontier = BTreeSet::new();
    for i in 0..finest.len() {
        frontier.insert(key(groups[&i], groups[&(i + 1)], i));
    }
    for _ in 0..steps {
        if cancelled() { return Err("mark partition superseded".into()); }
        let (_, Reverse(i)) = frontier.pop_last().ok_or("missing mark merge")?;
        let (&j, &right) = groups.range(i+1..).next().ok_or("missing adjacent mark group")?;
        let left = groups[&i];
        let merged = left.join(right);
        if let Some((&prev, &group)) = groups.range(..i).next_back() {
            frontier.remove(&key(group, left, prev));
            frontier.insert(key(group, merged, prev));
        }
        if let Some((_, &group)) = groups.range(j+1..).next() {
            frontier.remove(&key(right, group, j));
            frontier.insert(key(merged, group, i));
        }
        groups.remove(&j);
        groups.insert(i, merged);
        merges.push((i, j));
    }
    Ok(MarkHierarchy { finest, merges })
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

/// Fit on explicitly covered intervals. Endpoints are parallel to windows
/// and include every covered empty interval. Observations and covariate
/// changes inside a covered window must lie on batch endpoints.
/// Iterated projected empirical Fisher, with one score per covered interval.
/// A full trial rebuilds all memory coordinates and tangents at its own
/// decay and scales. Only a stable, strictly improved likelihood
/// replaces the incumbent. A stalled line search is not convergence.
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
    let _cost = super::timing::FIT.start();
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
        fisher_rank: 0, backtracks: 0,
        shape_null: Vec::new(),
        shape_covariance: Vec::new(),
        status: NO_DATA.into(),
        parameters: None,
        fit: None,
        train_events: 0,
        train_packets: 0,
        note: note.into(),
    };
    struct Part<'a> {
        window: &'a EventWindow,
        warmup: Vec<ExactEvent>,
        events: Vec<ExactEvent>,
        initial_features: Vec<f64>,
        prepared: Vec<super::hawkes::batch::PreparedBatch>,
        terms: usize,
    }
    let parts: Vec<_> = request.windows.iter().enumerate().map(|(index, window)| {
        let mut events = exact_events(&window.events);
        let changes = window.changes(window.start, window.end);
        let ends = &endpoints[index];
        let prepared = super::hawkes::batch::prepare(window.start, &events, ends, changes)?;
        // Prepared batches own the scored observations. Only the origin seeds memory.
        events.truncate(events.partition_point(|event| event.time == window.start));
        events.shrink_to_fit();
        Ok(Part {
            window,
            warmup: exact_events(&window.warmup),
            events,
            initial_features: window.features_at(window.start),
            prepared,
            terms: window.events.len() + window.warmup.len() + ends.len(),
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
    if exposure<=0.{return Ok(empty("no covered exposure"))}
    if counts.contains(&0){
        let missing:Vec<_>=counts.iter().enumerate().filter_map(|(j,n)|(*n==0).then_some(j)).collect();
        return Ok(empty(&format!("unobserved mark channels {missing:?}")));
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
        let low = q.iter().copied().min().ok_or("empty mark support")? as f64;
        let high = q.iter().copied().max().ok_or("empty mark support")? as f64;
        Ok((low, high))
    }).collect::<Result<_>>()?;
    let scale_at = |c: usize, y: f64| {
        let (low, high) = scale_support[c];
        low * (high / low).powf(super::numeric::sigmoid(y))
    };
    // x = [w_ck (n·k), ln β, sqrt a_ej (n²), y_c (n), ln cap_c (n)]. Each
    // channel's baseline cap·sigmoid(w·x) has its cap fitted with the rest:
    // Measure both clock scales relative to the observed packet
    // clock so a change of time units leaves the objective unchanged.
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
    // Centre the fast mode on packet cadence, the slow mode on the
    // geometric midpoint between that cadence and the exposure scale.
    // Both log decays are estimated jointly with all directed edges.
    let fast = (packets as f64 / exposure).min(decay_cap).ln().min(decay_cap.ln().next_down());
    let slow = (fast - exposure.ln()) * 0.5;
    if !slow.is_finite() || slow >= fast {
        return Ok(empty("covered exposure cannot resolve distinct decay scales"));
    }
    let log_decay = [slow, fast];
    let bases = log_decay.len();
    let edges = wn + bases;
    let scales = edges + n * n * bases;
    let caps = scales + n;
    // Fit the background on the pooled observed packet clock. Without
    // this domain a separated logistic fit can exchange an arbitrarily
    // large cap for a negative intercept, then saturate on a new book.
    // The endogenous Hawkes terms are not subject to this constraint.
    let max_log_cap = (packets as f64 / exposure).ln();
    let decode = |x: &[f64]| -> Result<Parameters> {
        let beta: Vec<_> = x[wn..edges].iter().map(|v| v.exp()).collect();
        if beta.iter().any(|&v| v > decay_cap) || beta.windows(2).any(|w| w[0] >= w[1]) {
            return Err("unresolved or unordered decay basis".into());
        }
        let p = Parameters {
            book_exposure_seconds: exposure,
            imbalance_memory: Default::default(),
            mean_baseline: rates.clone(),
            shared_direction,
            packet_sizes: packet_sizes.clone(),
            beta,
            excitation: (0..n)
                .map(|e| {
                    (0..n)
                        .map(|j| {
                            let offset = edges + (e * n + j) * bases;
                            x[offset..offset + bases].iter().map(|a| a.powi(2)).collect()
                        })
                        .collect()
                })
                .collect(),
            channels: (0..n)
                .map(|c| Channel {
                    kind: request.kinds[c],
                    cap: x[caps + c].exp(),
                    weights: x[c * k..(c + 1) * k].to_vec(),
                    mark_scale: scale_at(c, x[scales + c]),
                    marks: laws[c].clone(),
                })
                .collect(),
        };
        p.validate(0.0, 10000)?;
        // The likelihood is maximized over the stable laws only: a candidate
        // whose integrated kernel has no Collatz–Wielandt certificate of
        // spectral radius < 1 is infeasible. The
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
    use super::hawkes::batch::BatchScore;
    let nll = |p: &Parameters, mut score: Option<&mut BatchScore>| -> Result<f64> {
        let _timing = if score.is_some() { super::timing::FISHER.start() }
                      else { super::timing::BACKTRACK.start() };
        parts.iter().try_fold(0.0, |acc, part| {
            let nll = super::hawkes::batch::nll(
                p, part.window.start, &part.initial_features, &part.warmup, &part.events, &part.prepared,
                score.as_deref_mut(),
            )?;
            Ok(acc + nll)
        })
    };
    // Centre the starting sigmoid, with the same feasible domain as the solve.
    let mut start: Vec<f64> = std::iter::repeat_n(0.0, n * k).collect();
    start.extend(log_decay);
    // Split the initial branching mass across bases and account for
    // multiplicity in the dominating kernel.
    let initial_edge = (0.1 / (n * bases) as f64 * (packets as f64 / marks as f64)).sqrt();
    start.extend(std::iter::repeat_n(initial_edge, n * n * bases));
    // Start each scale at the geometric midpoint of its observed quantities.
    start.extend(std::iter::repeat_n(0.0, n));
    start.extend(rates.iter().map(|rate| (2.0 * rate).ln().min(max_log_cap)));
    // The objective sums a term per event, per batch endpoint and per
    // covariate change: its rounding is at most that many unit roundoffs
    // of its magnitude.
    let terms: usize = parts.iter().map(|part| part.terms).sum();
    let resolution = f64::EPSILON * terms.max(1) as f64;
    let evaluate = |x: &[f64], score: &mut BatchScore| -> Result<(f64, Parameters)> {
        between_evaluations();
        let law = decode(x)?;
        score.reset(x, &scale_support);
        Ok((nll(&law, Some(score))?, law))
    };
    // Each candidate is scored at its own memory basis. An accepted trial
    // already has the next Fisher factor; rejected trials cannot change the
    // incumbent or the search ray. No in-sample factor enters online learning.
    let mut score = BatchScore::new(start.len(), n, bases)
        .ok_or("Unknown: Fisher factor allocation failed")?;
    // An interrupted or rejected full step must leave the certified
    // covariance intact without another objective evaluation.
    let mut trial_score = BatchScore::new(start.len(), n, bases)
        .ok_or("Unknown: trial Fisher allocation failed")?;
    let mut backtracks = 0;
    let (mut best, mut parameters) = evaluate(&start, &mut score)?;
    if !best.is_finite() { return Err("non-finite initial objective".into()); }
    let mut evaluations = 1;
    let initial = best;
    let mut trial = start.clone();
    let max_log_beta = decay_cap.ln().next_down();
    let termination = 'fisher: loop {
        let delta = score.direction(&start, max_log_cap, max_log_beta)
            .ok_or("Unknown: projected Fisher solve failed")?;
        let gain = score.ascent(&delta);
        if !gain.is_finite() || gain < 0. { return Err("Unknown: invalid Fisher gain".into()); }
        // Stop only on the full projected step, not on an arbitrarily
        // shortened backtrack near a stability boundary.
        // Relative projected improvement at square-root floating point precision.
        if gain <= resolution.sqrt() * best.abs().max(1.) {
            break Termination::Converged;
        }
        let mut step = 1.;
        loop {
            for (j, value) in trial.iter_mut().enumerate() {
                *value = if (edges..scales).contains(&j) {
                    let a = start[j].powi(2);
                    let next = a + step * delta[j];
                    if next == a { start[j] } else { next.max(0.).sqrt() }
                } else if j >= caps {
                    // Keep a rounded boundary step feasible in log coordinates.
                    (start[j] + step * delta[j]).min(max_log_cap)
                } else {
                    start[j] + step * delta[j]
                };
            }
            if trial == start || step * gain <= resolution * best.abs() {
                if best == initial {
                    return Err("Unknown: Fisher line search made no progress".into());
                }
                break 'fisher Termination::Stalled;
            }
            if let Some(reason) = stop() {
                break 'fisher reason;
            }
            evaluations += 1;
            // Keep the common full step single-pass. Shortened trial points
            // need only the likelihood until accepted. Avoid a QR update per
            // packet for every rejected point along the same search ray.
            let proposal = if step == 1. {
                evaluate(&trial, &mut trial_score)
            } else {
                backtracks += 1;
                between_evaluations();
                decode(&trial).and_then(|law| Ok((nll(&law, None)?, law)))
            };
            if let Ok((value, law)) = proposal
                && value.is_finite() && value < best - resolution * best.abs()
            {
                if step != 1. {
                    trial_score.reset(&trial, &scale_support);
                    let checked = nll(&law, Some(&mut trial_score))?;
                    if checked != value {
                        return Err("inconsistent likelihood on accepted backtrack".into());
                    }
                }
                // A likelihood gain cannot replace an improved identifiable
                // fit with a singular one. Never certify the initial seed by
                // this rule. Keep the parameters and factor from the same cut.
                if best < initial && score.full_information() && !trial_score.full_information() {
                    break 'fisher Termination::Stalled;
                }
                std::mem::swap(&mut start, &mut trial);
                std::mem::swap(&mut score, &mut trial_score);
                parameters = law;
                best = value;
                continue 'fisher;
            }
            step *= 0.5;
        }
    };
    // Integrate only covered left limits. A new run never contributes
    // either a fictitious book change or exposure across the gap.
    let mut covered = 0.;
    let mut mass = vec![0.; n];
    for w in &request.windows {
        let mut left = w.start;
        let mut held = w.features_at(left);
        for (at, next) in w.changes(left, w.end).into_iter()
            .chain(std::iter::once((w.end, w.features_at(w.end))))
        {
            if at > left {
                if let (Some(&x),Some(&y)) = (held.last(),next.last()) {
                    parameters.imbalance_memory.observe(x,y,at-left,covered,1.);
                }
                covered += at-left;
                for (sum, rate) in mass.iter_mut().zip(parameters.baseline(&held)?) {
                    *sum += rate * (at - left);
                }
            }
            held = next;
            left = at;
        }
    }
    parameters.mean_baseline = mass.into_iter().map(|v| v / exposure).collect();
    parameters.validate(0., 10_000)?;
    let (shape_covariance, shape_null)=score.shape_covariance(n*k)?;
    let fit = Fit { parameters: start, objective: best, evaluations, termination };
    Ok(HawkesFit {
        fisher_rank: score.final_rank, backtracks,
        shape_covariance,
        shape_null,
        status: FITTED.into(),
        fit: Some(fit),
        train_events: marks,
        train_packets: packets,
        note: "visible packet likelihood conditional on multiplicity with integrated exposure".into(),
        parameters: Some(parameters),
    })
}

#[cfg(test)]
fn separated_request() -> HawkesRequest {
    HawkesRequest {
        kinds: vec![EventKind::ConsumeAsk, EventKind::ConsumeBid],
        windows: vec![EventWindow {
            start: 0., end: 4., warmup: vec![],
            events: vec![(1.,0,1), (2.,1,1), (3.,0,1), (4.,1,1)],
            covariates: vec![(0.,vec![1.]), (1.,vec![-1.]), (2.,vec![1.]), (3.,vec![-1.])],
        }],
        mark_edges: vec![2], time_resolution: 0.001, execution_latency: 0., covariates: 1,
    }
}

#[test]
fn iterative_fisher_preserves_the_best_certified_point_on_interruption() {
    use super::numeric::Termination;
    let request = separated_request();
    let run = |budget: usize, reason: Termination| {
        let mut calls = 0;
        let result = fit_hawkes_batches(&request, &[vec![1.,2.,3.,4.]], || {}, &mut || {
            calls += 1;
            (calls >= budget).then_some(reason)
        }).unwrap();
        result.parameters.unwrap().validate(0., 10000).unwrap();
        let fit = result.fit.unwrap();
        assert_eq!(fit.termination, reason);
        assert_eq!(fit.evaluations, budget);
        fit
    };
    let seed = run(1, Termination::ResourceRefused);
    let mut previous = seed.clone();
    let mut accepted = 0;
    // Vary the cut rather than assuming the first trial is accepted. A
    // rejected trial or a backtrack must never displace a better incumbent.
    for budget in 2..=16 {
        let next = run(budget, Termination::Deadline);
        assert!(next.objective <= previous.objective);
        assert_eq!(&next.parameters[14..16], &seed.parameters[14..16]); // singleton scales
        if next.objective < previous.objective {
            // A bound can hold the decay fixed at a better solution.
            assert_ne!(next.parameters, previous.parameters);
            accepted += 1;
            if accepted == 2 { break; }
        } else {
            assert_eq!(previous.parameters, next.parameters);
        }
        previous = next;
    }
    assert_eq!(accepted, 2);
}

#[test]
fn separated_directions_do_not_send_the_opposite_baseline_to_zero() {
    let request = separated_request();
    let fit = fit_hawkes_batches(&request, &[vec![1.,2.,3.,4.]], || {}, &mut || None).unwrap();
    let p = fit.parameters.unwrap();
    let ask = p.baseline(&[1.,1.]).unwrap();
    let bid = p.baseline(&[1.,-1.]).unwrap();
    assert!(ask[0] > bid[0] && bid[1] > ask[1]);
    for (i, channel) in p.channels.iter().enumerate() {
        assert!(channel.cap <= fit.train_packets as f64 / p.book_exposure_seconds);
        assert!(ask[i].min(bid[i]) > 0. && ask[i].max(bid[i]) < channel.cap);
    }
}
