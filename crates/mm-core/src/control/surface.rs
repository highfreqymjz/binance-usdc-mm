//! Conditional execution surface. Quantities are lots, prices ticks and time ns.
//! One decision and its counterfactual share every outcome and terminal book.
mod scale;
use serde::{Deserialize, Serialize};
use std::{array, sync::Arc};
const D: usize = 32;
type X = [f64; D];
// A bounded empirical support, shared across all prices, quantities and actions.
// These are storage limits, never minimum observations or trade permissions.
pub const SUPPORT: usize = 256;
// Split the storage budget between coverage across time and within
// one holding + release interval. No sample count is a trading threshold.
const ORIGINS: usize = SUPPORT.isqrt();
pub const STORAGE_BYTES: usize = (SUPPORT + ORIGINS) * std::mem::size_of::<Sample>()
    + std::mem::size_of::<scale::Scale>() + 2 * std::mem::size_of::<Expert>();
pub const DEPTH: usize = 8;
// Distinct legal anchors depend on the observed spread. Each window
// matches that spread exactly, preserving relative tick offsets.
pub const GRID: usize = 6;
/// One source of truth for both live quote prices and the published
/// off-touch queue diagnostics. Positive ticks improve the quote.
pub fn passive_offsets(spread: i64) -> [i64; GRID] {
    let spread = spread.max(1);
    [0, -1, 1, spread / 2, spread - 1, -spread]
}
fn sign(s: usize) -> i64 {
    if s == 0 { 1 } else { -1 }
}
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct BookCut {
    pub at: u64,
    pub price: [i64; 2],
    pub depth: [i64; 2],
    pub levels: [[(i64, i64); DEPTH]; 2],
    pub imbalance: f64,
    pub pressure: f64,
    pub channels: [f64; 12],
    pub flow_features: [f64; 11],
}
impl BookCut {
    pub fn mid(&self) -> f64 {
        (self.price[0] as f64 + self.price[1] as f64) * 0.5
    }
    pub fn px(&self, s: usize, k: usize) -> i64 {
        let spread = self.price[1].saturating_sub(self.price[0]).max(1);
        let offset = passive_offsets(spread)[k];
        self.price[s].saturating_add(sign(s) * offset)
    }
    fn ahead(&self, s: usize, p: i64) -> Option<i64> {
        if (self.price[1 - s] - p) * sign(s) <= 0 {
            return None;
        }
        if (self.price[s] - p) * sign(s) < 0 {
            return Some(0);
        }
        for &(price, q) in &self.levels[s] {
            if price == 0 {
                break;
            }
            if p == price {
                return Some(q);
            }
            if (price - p) * sign(s) < 0 {
                return Some(0);
            }
        }
        None
    }
    fn sweep(&self, s: usize, mut q: f64, tick: f64, fees: &Fees) -> Option<(f64, f64)> {
        let mut c = 0.;
        let mut paid = 0.;
        for (i, &(p, size)) in self.levels[s].iter().enumerate() {
            if p <= 0 || size <= 0 {
                break;
            }
            let f = q.min(size as f64);
            c += f * ((self.mid() - p as f64) * sign(s) as f64 * tick + fees.exit[s][i]);
            paid += f * fees.exit[s][i];
            q -= f;
            if q <= 0. {
                return Some((c, paid));
            }
        }
        None
    }
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct Print {
    at: f64,
    through: f64,
    // Same-price service observed up to the first extinction of the
    // queue ahead. Later liquidity joins behind a surviving passive order.
    cleared: Option<f64>,
}
impl Print {
    fn add(&mut self, s: usize, p: i64, px: i64, n: f64) {
        if p == px {
            self.at += n
        } else if (px - p) * sign(s) > 0 {
            self.clear_ahead();
            self.through += n
        }
    }
    fn clear_ahead(&mut self) {
        self.cleared.get_or_insert(self.at);
    }
    fn append(&mut self, next: Self) {
        if self.cleared.is_none() {
            self.cleared = next.cleared.map(|at| self.at + at);
        }
        self.at += next.at;
        self.through += next.through;
    }
    fn fill(self, a: f64) -> f64 {
        let consumed_ahead = a.min(self.cleared.unwrap_or(self.at));
        self.through + (self.at - consumed_ahead).max(0.)
    }
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct Level {
    early: Print,
    mid: Print,
    late: Print,
    queue: Option<i64>,
    outside: bool,
    first: Option<u64>,
    visible: bool,
    epoch: u64,
    arrival_epoch: Option<u64>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ExitPath {
    steps: [(u64, f64); DEPTH],
    len: usize,
}
impl Default for ExitPath {
    fn default() -> Self {
        Self {
            steps: [(0, 0.); DEPTH],
            len: 0,
        }
    }
}
impl ExitPath {
    fn record(&mut self, time: u64, volume: f64) {
        if volume <= 0. || self.len > 0 && self.steps[self.len - 1].1 >= volume {
            return;
        }
        // Merge at the later time, so lost resolution can only increase occupancy.
        let i = self.len.min(DEPTH - 1);
        self.steps[i] = (time, volume);
        self.len = i + 1;
    }
    fn exposure(&self, n: f64, end: u64) -> (f64, f64) {
        let (mut last, mut area, mut left) = (0, 0., n);
        for &(time, done) in &self.steps[..self.len] {
            area += left * left * (time - last) as f64;
            last = time;
            left = (n - done).max(0.);
            if left == 0. {
                return (time as f64 / 1e9, area / 1e9);
            }
        }
        (
            end as f64 / 1e9,
            (area + left * left * (end - last) as f64) / 1e9,
        )
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Sample {
    #[serde(default)]
    frozen: scale::Frozen,
    exits: [ExitPath; 2],
    start: BookCut,
    end: BookCut,
    last: BookCut,
    leg: [[Level; GRID]; 2],
    release: [Level; 2],
    x: X,
    h: u64,
    release_ns: u64,
    lag: u64,
    prediction: [f64; 2],
    arrival: bool,
    exit_arrival: bool,
}
impl Sample {
    // Touch only the fixed set of active prices. The canonical book, not
    // the truncated cost ladder, determines whether a price disappeared.
    fn depth(&mut self, now: u64, present: impl Fn(usize, i64) -> Option<bool>) {
        let age = now.saturating_sub(self.start.at);
        if age >= self.h + self.release_ns {
            return;
        }
        for side in 0..2 {
            let entry = age < self.h;
            let count = if entry { GRID } else { 1 };
            for k in 0..count {
                let (level, px, arrived) = if entry {
                    (&mut self.leg[side][k], self.start.px(side, k), self.arrival)
                } else {
                    (
                        &mut self.release[side],
                        self.end.price[side],
                        self.exit_arrival,
                    )
                };
                let Some(visible) = present(side, px) else {
                    if arrived {
                        level.outside = true
                    }
                    continue;
                };
                if visible && !level.visible {
                    level.epoch = level.epoch.saturating_add(1);
                    // Losing coverage is distinct from an observed zero. A
                    // changed epoch with no boundary cannot inherit rank.
                    if arrived
                        && level.arrival_epoch != Some(level.epoch)
                        && level.queue.is_some_and(|q| q > 0)
                        && level.late.cleared.is_none()
                    {
                        level.outside = true;
                    }
                }
                if level.visible && !visible {
                    if arrived {
                        level.late.clear_ahead();
                        if entry && age < self.lag + (self.h - self.lag) / 2 {
                            level.mid.clear_ahead()
                        }
                    } else if entry {
                        level.early.clear_ahead()
                    }
                }
                level.visible = visible;
            }
        }
    }
    fn advance(&mut self, now: u64, book: &BookCut) {
        let age = now.saturating_sub(self.start.at);
        if !self.arrival && age >= self.lag {
            self.arrival = true;
            for s in 0..2 {
                for k in 0..GRID {
                    let px = self.start.px(s, k);
                    let l = &mut self.leg[s][k];
                    l.arrival_epoch = Some(l.epoch);
                    l.queue = book.ahead(s, px);
                    l.outside = l.queue.is_none() && (book.price[1 - s] - px) * sign(s) > 0;
                }
            }
        }
        if age >= self.h && self.end.at == 0 {
            self.end = *book
        }
        if age >= self.h.saturating_add(self.lag) && !self.exit_arrival {
            self.exit_arrival = true;
            for s in 0..2 {
                let l = &mut self.release[s];
                l.arrival_epoch = Some(l.epoch);
                l.queue = book.ahead(s, self.end.price[s]);
                l.visible = l.queue.is_some_and(|q| q > 0);
                l.outside =
                    l.queue.is_none() && (book.price[1 - s] - self.end.price[s]) * sign(s) > 0;
            }
        }
        if age >= self.h.saturating_add(self.release_ns) {
            self.last = *book
        }
    }
    fn print(&mut self, now: u64, s: usize, p: i64, n: f64) {
        let age = now.saturating_sub(self.start.at);
        if age < self.h {
            for k in 0..GRID {
                let l = &mut self.leg[s][k];
                let v = if self.arrival {
                    &mut l.late
                } else {
                    &mut l.early
                };
                v.add(s, p, self.start.px(s, k), n);
                if self.arrival && age < self.lag + (self.h - self.lag) / 2 {
                    l.mid.add(s, p, self.start.px(s, k), n)
                }
                if l.first.is_none() && l.queue.is_some_and(|a| l.late.fill(a as f64) > 0.) {
                    l.first = Some(age)
                }
            }
        } else if age < self.h.saturating_add(self.release_ns) && self.exit_arrival {
            let l = &mut self.release[s];
            l.late.add(s, p, self.end.price[s], n);
            if let Some(z) = l.queue {
                self.exits[s].record(age - self.h, l.late.fill(z as f64))
            }
        }
    }
}
fn dot(a: &X, b: &X) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}
// Square-root information filter. Append a weighted row by Givens rotations.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Expert {
    r: [X; D],
    rhs: X,
    beta: X,
    loss: f64,
    hazard: [[[X; 2]; 2]; 2],
    diag: [[[X; 2]; 2]; 2],
}
impl Default for Expert {
    fn default() -> Self {
        Self {
            r: array::from_fn(|i| array::from_fn(|j| if i == j { 1. } else { 0. })),
            rhs: [0.; D],
            beta: [0.; D],
            loss: 0.,
            hazard: Default::default(),
            diag: Default::default(),
        }
    }
}
impl Expert {
    fn learn(&mut self, s: &Sample, forget: f64, forecast: f64) {
        let mut x = s.x;
        let mut y = s.end.mid() - s.start.mid();
        self.loss = forget * self.loss + (1. - forget) * (y - forecast).abs();
        let root = forget.sqrt();
        for i in 0..D {
            let a = self.r[i][i] * root;
            let norm = a.hypot(x[i]);
            if norm == 0. {
                continue;
            }
            let (co, si) = (a / norm, x[i] / norm);
            for j in i..D {
                let t = self.r[i][j] * root;
                self.r[i][j] = co * t + si * x[j];
                x[j] = co * x[j] - si * t
            }
            let b = self.rhs[i] * root;
            self.rhs[i] = co * b + si * y;
            y = co * y - si * b;
        }
        for i in (0..D).rev() {
            let mut b = self.rhs[i];
            for j in i + 1..D {
                b -= self.r[i][j] * self.beta[j]
            }
            self.beta[i] = b / self.r[i][i].max(f64::EPSILON.sqrt())
        }
        for side in 0..2 {
            let l = s.leg[side][0];
            for bin in 0..2 {
                let until = if bin == 0 {
                    s.lag + (s.h - s.lag) / 2
                } else {
                    s.h
                };
                if l.outside {
                    break;
                }
                let outcome = if l.queue.is_none() {
                    1
                } else if l.first.is_some_and(|t| t < until) {
                    0
                } else {
                    2
                };
                let p = self.incidence(side, bin, &s.x);
                for c in 0..2 {
                    for i in 0..D {
                        let g = (p[c] - f64::from(c == outcome)) * s.x[i];
                        let d = &mut self.diag[side][bin][c][i];
                        *d = forget * *d + g * g;
                        let b = &mut self.hazard[side][bin][c][i];
                        *b = forget * *b - g / (1. + d.sqrt());
                    }
                }
                if outcome != 2 {
                    break;
                }
            }
        }
    }
    fn probability(&self, s: usize, x: &X) -> f64 {
        let first = self.incidence(s, 0, x);
        first[0] + first[2] * self.incidence(s, 1, x)[0]
    }
    fn incidence(&self, side: usize, bin: usize, x: &X) -> [f64; 3] {
        let a = dot(&self.hazard[side][bin][0], x);
        // A post-only crossing can reject only at arrival. Survivors
        // cannot transition to a second arrival in the next interval.
        let b = if bin == 0 {
            dot(&self.hazard[side][bin][1], x)
        } else {
            f64::NEG_INFINITY
        };
        let hi = a.max(b).max(0.);
        let p = [(a - hi).exp(), (b - hi).exp(), (-hi).exp()];
        let total = p.iter().sum::<f64>();
        p.map(|v| v / total)
    }
}
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Surface {
    last: BookCut,
    flow: [f64; 2],
    refill: f64,
    residual: f64,
    active: Arc<Vec<Sample>>,
    #[serde(default)]
    scale: Arc<scale::Scale>,
    started: u64,
    skipped_capacity: u64,
    skipped_spacing: u64,
    interrupted: [u64; INTERRUPTS.len()],
    resets: [u64; INTERRUPTS.len()],
    last_window: [u64; 3],
    samples: imbl::Vector<Arc<Sample>>,
    experts: [Arc<Expert>; 2],
    pub matured: u64,
    pub dropped: u64,
}
// Order: neither, bid only, ask only, both. Preserve empirical odds
// inside the Frechet interval; the log odds are monotone in P(both).
fn touch_table(m: [f64; 4], h: [f64; 2], known: [bool; 2]) -> Option<[f64; 4]> {
    if h.iter().any(|p| !p.is_finite() || !(0.0..=1.0).contains(p)) {
        return None;
    }
    if known != [true, true] {
        // When just one marginal is observable, keep its two conditional
        // distributions intact. Neither a missing rank nor a missing cell
        // justifies extrapolating a new execution.
        let Some(s) = known.iter().position(|ok| *ok) else {
            return Some(m);
        };
        let bit = 1 << s;
        let yes = m[bit] + m[3];
        let no = m[0] + m[3 - bit];
        if yes == 0. || no == 0. {
            return Some(m);
        }
        return Some(array::from_fn(|i| {
            let (mass, prior) = if i & bit == 0 {
                (no, 1. - h[s])
            } else {
                (yes, h[s])
            };
            (m[i] + m[i] / mass * prior) * 0.5
        }));
    }
    if m.contains(&0.) {
        // Restrict the independent prior to observed cells before pooling.
        // This makes the resulting margins feasible even for diagonal support.
        let [a, b] = h;
        let mut prior = [(1. - a) * (1. - b), a * (1. - b), (1. - a) * b, a * b];
        for i in 0..4 {
            if m[i] == 0. {
                prior[i] = 0.;
            }
        }
        let z = prior.iter().sum::<f64>();
        if z == 0. {
            return Some(m);
        }
        return Some(array::from_fn(|i| (m[i] + prior[i] / z) * 0.5));
    }
    let a = (m[1] + m[3] + h[0]) * 0.5;
    let b = (m[2] + m[3] + h[1]) * 0.5;
    let odds = m[0].ln() + m[3].ln() - m[1].ln() - m[2].ln();
    let cell = |z: f64| [((1. - a) - (b - z)).max(0.), a - z, b - z, z];
    let mut lo = (b - (1. - a)).max(0.);
    let mut hi = a.min(b);
    if hi < lo {
        return None;
    }
    for _ in 0..f64::MANTISSA_DIGITS {
        let z = lo + (hi - lo) * 0.5;
        if z == lo || z == hi {
            break;
        }
        let [n, x, y, j] = cell(z);
        if n.ln() + j.ln() - x.ln() - y.ln() < odds {
            lo = z
        } else {
            hi = z
        }
    }
    Some(cell(lo + (hi - lo) * 0.5))
}

// Index order is persisted in the checkpoint.
const INTERRUPTS: [&str; 13] = [
    "model", "gap", "book", "timing", "observation", "features", "flow",
    "ambiguous", "clock", "print", "disconnect", "ladder", "other",
];
// Endpoints and offsets define the label. Different spreads or clocks
// cannot be pooled without reconstructing their actual counterfactual.
fn mismatch(row: &Sample, b: &BookCut, h: u64, lag: u64, release: u64) -> Option<usize> {
    [row.h != h, row.release_ns != release, row.lag != lag,
        row.start.price[1] - row.start.price[0] != b.price[1] - b.price[0]]
        .iter().position(|different| *different)
}

impl Surface {
    pub fn metrics(&self, out: &mut Vec<(&'static str, i128)>) {
        out.extend([
            ("surface_started", i128::from(self.started)),
            ("surface_active", self.active.len() as i128),
            ("surface_matured", i128::from(self.matured)),
            ("surface_dropped", i128::from(self.dropped)),
            ("surface_skipped_capacity", i128::from(self.skipped_capacity)),
            ("surface_skipped_spacing", i128::from(self.skipped_spacing)),
            ("surface_retained", self.len() as i128),
        ]);
        for (i, (reset, drop)) in [
            ("surface_reset_model", "surface_dropped_model"),
            ("surface_reset_gap", "surface_dropped_gap"),
            ("surface_reset_book", "surface_dropped_book"),
            ("surface_reset_timing", "surface_dropped_timing"),
            ("surface_reset_observation", "surface_dropped_observation"),
            ("surface_reset_features", "surface_dropped_features"),
            ("surface_reset_flow", "surface_dropped_flow"),
            ("surface_reset_ambiguous", "surface_dropped_ambiguous"),
            ("surface_reset_clock", "surface_dropped_clock"),
            ("surface_reset_print", "surface_dropped_print"),
            ("surface_reset_disconnect", "surface_dropped_disconnect"),
            ("surface_reset_ladder", "surface_dropped_ladder"),
            ("surface_reset_other", "surface_dropped_other"),
        ].into_iter().enumerate() {
            out.push((reset, i128::from(self.resets[i])));
            out.push((drop, i128::from(self.interrupted[i])));
        }
        let [h, lag, release] = self.last_window;
        if self.last.at == 0 { return; }
        let mut exclusions = [0; 4];
        let query = self.window(self.last, h, lag, release, &mut exclusions);
        for (key, count) in ["surface_skip_h", "surface_skip_release", "surface_skip_lag", "surface_skip_spread"]
            .into_iter().zip(exclusions)
        {
            out.push((key, count as i128));
        }
        out.push(("surface_matching", (self.len() - exclusions.iter().sum::<usize>()) as i128));
        // Observation-time support. The live scan reports its own reweighted support.
        if let Ok(q) = query {
            out.extend([
                ("surface_weighted_paths", q.paths() as i128),
                ("surface_ess_milli", (q.effective_paths() * 1e3).round() as i128),
                ("surface_max_weight_ppm", (q.max_weight() * 1e6).round() as i128),
                ("surface_theo_microticks", (q.theo * 1e6).round() as i128),
            ]);
        }
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn reset(&mut self) {
        self.interrupt("other")
    }
    pub fn interrupt(&mut self, cause: &str) {
        let i = INTERRUPTS.iter().position(|&v| v == cause).unwrap_or(INTERRUPTS.len() - 1);
        self.resets[i] = self.resets[i].saturating_add(1);
        let dropped = self.active.len() as u64;
        self.interrupted[i] = self.interrupted[i].saturating_add(dropped);
        self.dropped = self.dropped.saturating_add(dropped);
        self.active = Arc::default();
        self.last_window = [0; 3];
        self.last = BookCut::default();
        self.flow = [0.; 2];
        self.refill = 0.;
        self.residual = 0.
    }
    fn x(&self, b: &BookCut) -> X {
        let a = b.depth[0] as f64;
        let z = b.depth[1] as f64;
        let p = b.pressure;
        let r = self.refill;
        let e = self.residual;
        let mut x = [0.; D];
        x[0] = 1.;
        x[1..12].copy_from_slice(&b.flow_features);
        x[12..24].copy_from_slice(&b.channels);
        x[24..].copy_from_slice(&[
            p, r, e, p * e, b.flow_features[9] * b.flow_features[10], b.imbalance,
            ((b.price[1] - b.price[0]) as f64).ln_1p(), (a + z).ln_1p(),
        ]);
        x
    }
    pub fn print(&mut self, at: u64, side: usize, price: i64, lots: i64) {
        if side > 1 || at < self.last.at || lots < 0 || price <= 0 {
            self.interrupt(if at < self.last.at { "clock" } else { "print" });
            return;
        }
        if lots == 0 {
            return;
        }
        if price == self.last.price[side] {
            self.flow[side] += lots as f64
        }
        for a in Arc::make_mut(&mut self.active) {
            a.advance(at, &self.last);
            a.print(at, side, price, lots as f64)
        }
    }
    pub fn observe(
        &mut self,
        b: BookCut,
        h: u64,
        lag: u64,
        release_ns: u64,
        present: impl Fn(usize, i64) -> Option<bool>,
    ) {
        if b.at == 0 || b.at <= self.last.at {
            return self.interrupt("clock");
        }
        if b.price[0] <= 0 || b.price[1] <= b.price[0] || b.depth.iter().any(|v| *v <= 0) {
            return self.interrupt("ladder");
        }
        if h <= lag || release_ns <= lag || h.checked_add(release_ns).is_none() {
            return self.interrupt("timing");
        }
        if b.flow_features.iter().any(|v| !v.is_finite()) {
            return self.interrupt("flow");
        }
        if b.channels.iter().any(|v| !v.is_finite()) || !b.pressure.is_finite() || !b.imbalance.is_finite() {
            return self.interrupt("features");
        }
        if self.last.at != 0 {
            let mut refill = 0.;
            for s in 0..2 {
                if self.last.price[s] == b.price[s] {
                    refill += sign(s) as f64
                        * ((b.depth[s] - self.last.depth[s]) as f64 + self.flow[s])
                        / self.last.depth[s] as f64
                }
            }
            self.refill = refill.tanh();
        }
        self.flow = [0.; 2];
        // All frozen starts consume the same book and prints. Retain only
        // compressed level statistics, never a copy of the event stream.
        let mut active = std::mem::take(&mut self.active);
        let starts = Arc::make_mut(&mut active);
        starts.retain_mut(|a| {
            a.advance(b.at, &self.last);
            a.depth(b.at, &present);
            if a.last.at != 0 {
                let row = Arc::new(*a);
                Arc::make_mut(&mut self.scale).learn(&row);
                self.residual =
                    (row.end.mid() - row.start.mid() - row.prediction.iter().sum::<f64>() * 0.5)
                        .tanh();
                for (i, scale) in [(SUPPORT as f64).sqrt(), SUPPORT as f64]
                    .into_iter()
                    .enumerate()
                {
                    Arc::make_mut(&mut self.experts[i]).learn(
                        &row,
                        (-1. / scale).exp(),
                        row.prediction[i],
                    )
                }
                if self.len() >= SUPPORT {
                    self.samples.pop_front();
                }
                self.samples.push_back(row);
                self.matured = self.matured.saturating_add(1);
                return false;
            }
            true
        });
        let spacing = (h + release_ns).div_ceil(ORIGINS as u64);
        if starts.len() >= ORIGINS {
            self.skipped_capacity = self.skipped_capacity.saturating_add(1);
        } else if starts.last().is_some_and(|a| {
            (a.h, a.lag, a.release_ns) == (h, lag, release_ns) && b.at - a.start.at < spacing
        }) {
            self.skipped_spacing = self.skipped_spacing.saturating_add(1);
        } else {
            let x = self.x(&b);
            let mut sample = Sample {
                frozen: self.scale.freeze(&x, &b, &self.last, h, lag, release_ns, &self.experts, &self.samples),
                exits: Default::default(),
                start: b,
                end: Default::default(),
                last: Default::default(),
                leg: Default::default(),
                release: Default::default(),
                x,
                h,
                release_ns,
                lag,
                prediction: array::from_fn(|i| dot(&self.experts[i].beta, &x)),
                arrival: false,
                exit_arrival: false,
            };
            sample.depth(b.at, &present);
            sample.advance(b.at, &b);
            starts.push(sample);
            self.started = self.started.saturating_add(1);
        }
        self.active = active;
        self.last_window = [h, lag, release_ns];
        self.last = b;
    }
    pub fn window(&self, b: BookCut, h: u64, lag: u64, release_ns: u64, excluded: &mut [usize; 4]) -> Result<Query<'_>, &'static str> {
        let x = self.x(&b);
        let mut rows = Vec::with_capacity(self.len());
        let mut total = 0.;
        let w = 1. / (1. + (self.experts[0].loss - self.experts[1].loss).exp());
        let mix =
            |f: &dyn Fn(&Expert) -> f64| w * f(&self.experts[0]) + (1. - w) * f(&self.experts[1]);
        let theo = mix(&|e| dot(&x, &e.beta));
        let hazard: [f64; 2] = array::from_fn(|s| mix(&|e| e.probability(s, &x)));
        *excluded = [0; 4];
        let mut minimum = f64::INFINITY;
        let mut invalid_distance = false;
        for row in &self.samples {
            if let Some(i) = mismatch(row, &b, h, lag, release_ns) {
                excluded[i] += 1;
                continue;
            }
            // Finish counting exclusions even if a matched distance is invalid.
            if invalid_distance { continue; }
            let distance = self.scale.distance(&x, &row.x);
            if !distance.is_finite() || distance < 0. {
                invalid_distance = true;
                continue;
            }
            minimum = minimum.min(distance);
            rows.push((row.as_ref(), distance));
        }
        if invalid_distance { return Err("Unknown: path kernel mass or projection"); }
        if self.len() < 2 { return Err("Unknown: path sample immature"); }
        if rows.len() + excluded[3] < 2 { return Err("Unknown: path horizon mismatch"); }
        if rows.len() < 2 { return Err("Unknown: path spread mismatch"); }
        // Subtract the minimum distance before exponentiating. This
        // preserves ratios even when every unshifted weight underflows.
        for (_, value) in &mut rows {
            *value = (-0.5 * (*value - minimum)).exp();
            total += *value;
        }
        rows.retain(|(_, weight)| *weight > 0.);
        if !(2..=SUPPORT).contains(&rows.len())
            || !total.is_finite()
            || total <= 0.
            || !theo.is_finite()
        {
            return Err("Unknown: path kernel mass or projection");
        }
        for (_, v) in &mut rows {
            *v /= total
        }
        // Fit the touch table once. Never change one target while fitting
        // the other. A path without observable rank is not a negative label.
        let group = |r: &Sample| {
            usize::from(r.leg[0][0].first.is_some()) + 2 * usize::from(r.leg[1][0].first.is_some())
        };
        let mut mass = [0.; 4];
        let mut known = [true; 2];
        for &(r, w) in &rows {
            mass[group(r)] += w;
            for (s, ok) in known.iter_mut().enumerate() {
                *ok &= !r.leg[s][0].outside;
            }
        }
        let fitted = touch_table(mass, hazard, known).ok_or("Unknown: path touch calibration")?;
        for (r, w) in &mut rows {
            let g = group(r);
            *w = (*w / mass[g]) * fitted[g];
        }
        rows.retain(|(_, w)| *w > 0.);
        let norm = rows.iter().map(|v| v.1).sum::<f64>();
        if rows.len() < 2 || !norm.is_finite() || norm <= 0. {
            return Err("Unknown: path calibrated support");
        }
        let mut hazard = [0.; 2];
        for (r, w) in &mut rows {
            *w /= norm;
            for (s, h) in hazard.iter_mut().enumerate() {
                *h += *w * f64::from(r.leg[s][0].first.is_some());
            }
        }
        Ok(Query {
            fees: Vec::new(),
            initial: 0.,
            b,
            rows,
            theo,
            hazard,
        })
    }
}
#[derive(Default)]
struct Fees {
    maker: [f64; 2],
    exit: [[f64; DEPTH]; 2],
}
pub const SCRATCH_BYTES: usize = SUPPORT * (256 + std::mem::size_of::<Fees>())
    + GRID
        * GRID
        * 8
        * (std::mem::size_of::<[Option<Action>; 2]>() + 2 * std::mem::size_of::<(Action, Option<bool>)>());
pub struct Query<'a> {
    fees: Vec<Fees>,
    initial: f64,
    pub b: BookCut,
    rows: Vec<(&'a Sample, f64)>,
    pub theo: f64,
    pub hazard: [f64; 2],
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Leg {
    pub k: usize,
    pub n: i64,
    pub fee: f64,
}
#[derive(Clone, Copy, Debug)]
pub struct Economics {
    pub wealth: f64,
    pub tick: f64,

    pub inventory: i64,
}
#[derive(Default, Clone, Copy, Debug)]
pub struct Score {
    /// Entry spread before fees. Gross less spread is markout when flat.
    pub entry_spread: f64,
    pub gain: f64,
    /// Cash in the same units as Economics::wealth, including the
    /// initial immediate-exit benchmark credit in raw and net.
    pub raw_cash: f64,
    pub fees_paid: f64,
    pub release_cost: f64,
    pub net_cash: f64,
    pub maker_notional: f64,
    pub error: f64,
    pub cumulative: [[f64; 2]; 2],
    pub fills: [f64; 2],
    pub lots: [f64; 2],
    pub lots2: [f64; 2],
    pub mark: [f64; 2],
    pub joint: f64,
    pub cross: f64,
    pub waiting: f64,
    pub exposure: f64,
    pub remaining: f64,
    pub sensitivity: [[f64; 2]; 2],
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Action {
    pub old: Option<(Leg, i64)>,
    pub change: bool,
    pub new: Option<Leg>,
}
impl Action {
    pub fn post(l: Leg) -> Self {
        Self {
            old: None,
            change: true,
            new: Some(l),
        }
    }
    fn filled(self, row: &Sample, s: usize) -> (f64, f64, f64) {
        self.at(row, s, 2)
    }
    fn at(self, row: &Sample, s: usize, bin: usize) -> (f64, f64, f64) {
        let prints = |l: &Level| match bin {
            0 => Print::default(),
            1 => l.mid,
            _ => l.late,
        };
        let mut f = 0.;
        let mut entry = 0.;
        let mut cost = 0.;
        if let Some((leg, z)) = self.old {
            let l = row.leg[s][leg.k];
            let mut v = l.early;
            if !self.change || self.new.is_some_and(|n| row.leg[s][n.k].queue.is_none()) {
                v.append(prints(&l));
            }
            f = v.fill(z as f64).min(leg.n as f64);
            entry = f * (row.start.px(s, leg.k) as f64 - row.start.mid());
            cost = f * leg.fee;
        }
        if self.change
            && self.old.is_none_or(|(old, _)| f < old.n as f64)
            && let Some(leg) = self.new
        {
            let l = row.leg[s][leg.k];
            if let Some(z) = l.queue {
                let add = prints(&l).fill(z as f64).min((leg.n as f64 - f).max(0.));
                entry += add * (row.start.px(s, leg.k) as f64 - row.start.mid());
                cost += add * leg.fee;
                f += add;
            }
        }
        (f, entry, cost)
    }
}
fn utility(c: f64, w: f64) -> f64 {
    let z = c / w;
    if c < 0. { z - z * z * 0.5 } else { z.ln_1p() }
}
pub(super) type KeepValue = std::cell::OnceCell<Option<f64>>;
type Fills = [(f64, f64, f64); 2];

// Entry offsets already include the actual partial lots at each price,
// including the old generation before an amendment. Translate once to
// the live origin. Release activity after H is outside the comparison.
fn maker_notional(fills: Fills, mid: f64, tick: f64) -> f64 {
    fills
        .into_iter()
        .map(|(n, entry, _)| n * mid + entry)
        .sum::<f64>()
        * tick
}
impl Sample {
    fn fills(&self, actions: [Action; 2]) -> Fills {
        array::from_fn(|s| actions[s].filled(self, s))
    }
    fn cash(
        &self,
        fills: Fills,
        e: Economics,
        fees: &Fees,
        diagnostic: Option<(&mut Score, f64)>,
    ) -> Option<f64> {
        let m = self.end.mid() - self.start.mid();
        let mut q = e.inventory as f64;
        let mut c = q * m * e.tick;
        let mut paid = 0.;
        for (s, (v, entry, cost)) in fills.into_iter().enumerate() {
            c += (v * m - entry) * sign(s) as f64 * e.tick - cost;
            paid += cost;
            q += sign(s) as f64 * v;
        }
        let gross = c + paid;
        let mut occupancy = None;
        if q != 0. {
            let s = usize::from(q > 0.);
            let l = self.release[s];
            if l.outside {
                return None;
            }
            let out = l.queue.map_or(0., |z| l.late.fill(z as f64).min(q.abs()));
            let rest = q.abs() - out;
            let side = q.signum();
            c += side * out * (self.end.price[s] as f64 - self.end.mid()) * e.tick
                - out * fees.maker[s];
            paid += out * fees.maker[s];
            if diagnostic.is_some() {
                occupancy = Some((self.exits[s].exposure(q.abs(), self.release_ns), rest));
            }
            if rest > 0. {
                let (sweep, taker_fee) = self.last.sweep(1 - s, rest, e.tick, fees)?;
                c += rest * side * (self.last.mid() - self.end.mid()) * e.tick - sweep;
                paid += taker_fee;
            }
        }
        if let Some((score, w)) = diagnostic {
            score.raw_cash += w * gross;
            score.fees_paid += w * paid;
            score.release_cost += w * (gross - paid - c);
            score.net_cash += w * c;
            if let Some(((wait, area), rest)) = occupancy {
                score.waiting += w * wait;
                score.exposure += w * area;
                score.remaining += w * rest;
            }
        }
        c.is_finite().then_some(c)
    }
}
impl Query<'_> {
    pub fn effective_paths(&self) -> f64 {
        self.rows.iter().map(|(_, w)| w * w).sum::<f64>().recip()
    }
    pub fn max_weight(&self) -> f64 {
        self.rows.iter().fold(0_f64, |v, &(_, w)| v.max(w))
    }
    pub fn paths(&self) -> usize {
        self.rows.len()
    }
    // Translate each path to today's price level. The spread at origin
    // is identical by construction, so this translation is an integer.
    pub fn price_fees(
        &mut self,
        e: Economics,
        maker: super::reward::MakerFee,
        taker: super::reward::MakerFee,
    ) -> Option<()> {
        let mut cache = [[(0i64, 0.); SUPPORT]; 2];
        let mut fee = |op: usize, price: i64| -> Option<f64> {
            if price <= 0 {
                return None;
            }
            let cell = &mut cache[op][price as usize % SUPPORT];
            if cell.0 != price {
                *cell = (price, [maker, taker][op].split_lot(price)?.upper)
            }
            Some(cell.1)
        };
        let mut costs = |start: &BookCut, end: &BookCut, last: &BookCut| -> Option<Fees> {
            let shift = self.b.price[0].checked_sub(start.price[0])?;
            let mut f = Fees::default();
            for s in 0..2 {
                f.maker[s] = fee(0, end.price[s].checked_add(shift)?)?;
                for (i, &(p, _)) in last.levels[s].iter().enumerate() {
                    if p <= 0 {
                        break;
                    }
                    f.exit[s][i] = fee(1, p.checked_add(shift)?)?;
                }
            }
            Some(f)
        };
        if e.inventory != 0 {
            self.initial = self.b.sweep(
                usize::from(e.inventory < 0),
                e.inventory.unsigned_abs() as f64,
                e.tick,
                &costs(&self.b, &self.b, &self.b)?,
            )?.0;
        }
        self.fees.try_reserve_exact(self.rows.len()).ok()?;
        for (row, _) in &self.rows {
            self.fees.push(costs(&row.start, &row.end, &row.last)?)
        }
        Some(())
    }
    pub fn tilted(
        &self,
        a: [Action; 2],
        e: Economics,
        trials: usize,
        tilt: [f64; 2],
        post_shift: [f64; 2],
        // Only valuation needs cash. Each FIFO pair owns its own slice
        // of unweighted Keep utilities for the lifetime of this cut.
        baseline: Option<&[KeepValue]>,
    ) -> Result<Score, &'static str> {
        if !(e.wealth > 0.
            && e.tick > 0.
            && baseline.is_none_or(|k| k.len() == self.rows.len() && self.fees.len() == k.len())
            && e.wealth.is_finite())
            || a.iter().any(|p| {
                p.new
                    .into_iter()
                    .chain(p.old.map(|v| v.0))
                    .any(|l| l.k >= GRID || l.n <= 0)
            })
        {
            return Err("Unknown: invalid valuation inputs");
        }
        let keep = a.map(|p| Action {
            change: false,
            new: None,
            ..p
        });
        let opening = e.inventory == 0 && a.iter().all(|leg| leg.old.is_none());
        let mut result = Score::default();
        let mut var = 0.;
        let mut sq = 0.;
        let initial = self.initial;
        // Price calibration is conditional on the joint execution class.
        // It must not alter the probability of either fill or their intersection.
        let mut data = [(0usize, [(0., 0., 0.); 2], 0.); SUPPORT];
        let mut mass = [0.; 4];
        let mut high = [f64::NEG_INFINITY; 4];
        let mut norm = [0.; 4];
        let mut mean = [[0.; 2]; 4];
        for (idx, &(row, base)) in self.rows.iter().enumerate() {
            if (0..2).any(|s| {
                a[s].new.is_some_and(|n| row.leg[s][n.k].outside)
                    || a[s].old.is_some_and(|(n, _)| row.leg[s][n.k].outside)
            }) {
                return Err("Unknown: entry queue coverage");
            }
            let fills = row.fills(a);
            let v = fills.map(|f| f.0);
            let group = usize::from(v[0] > 0.) + 2 * usize::from(v[1] > 0.);
            let f = v.map(|n| n * (row.end.mid() - row.start.mid()));
            let logit = f[0] * tilt[0] + f[1] * tilt[1];
            if !logit.is_finite() {
                return Err("Unknown: nonfinite price tilt");
            }
            high[group] = high[group].max(logit);
            mass[group] += base;
            data[idx] = (group, fills, logit);
        }
        // Apply policy calibration only on new posts. Within each
        // command/FIFO branch preserve structural zeros and the joint
        // odds ratio. Rejected commands and Keep have no post correction.
        let [x, y] = array::from_fn(|s| {
            if a[s].old.is_none() && a[s].new.is_some() {
                post_shift[s]
            } else {
                0.
            }
        });
        if x != 0. || y != 0. {
            for (m, l) in mass.iter_mut().zip([0., x, y, x + y]) {
                *m *= l.exp();
            }
            let z = mass.iter().sum::<f64>();
            if !z.is_finite() || z <= 0. {
                return Err("Unknown: invalid calibrated mass");
            }
            for m in &mut mass {
                *m /= z;
            }
        }
        for (&(_, base), (g, _, l)) in self.rows.iter().zip(&mut data) {
            *l = base * (*l - high[*g]).exp();
            norm[*g] += *l;
        }
        // Matched rows share one horizon and mature in origin order.
        // Cluster by elapsed holding + release time, not event count.
        // A single occupied block cannot identify sampling uncertainty.
        let mut blocks = [(0., 0.); SUPPORT];
        let mut block = 0;
        let mut block_start = self.rows.first().ok_or("Unknown: empty path support")?.0.start.at;
        let mid = self.b.mid();
        for (idx, (&(row, _), &(g, fills, weight))) in self.rows.iter().zip(&data).enumerate() {
            let w = (weight / norm[g]) * mass[g];
            if !w.is_finite() || w < 0. {
                return Err("Unknown: invalid conditional path weight");
            }
            let v = fills.map(|f| f.0);
            let Some(cache) = baseline else {
                let f = v.map(|n| n * (row.end.mid() - row.start.mid()));
                for i in 0..2 {
                    result.lots[i] += w * v[i];
                    result.fills[i] += w * f64::from(v[i] > 0.);
                    result.lots2[i] += w * v[i] * v[i];
                    result.mark[i] += w * v[i] * (row.end.mid() - row.start.mid());
                    mean[g][i] += w * f[i];
                    for j in 0..2 {
                        result.sensitivity[i][j] += w * f[i] * f[j];
                        result.cumulative[i][j] += w * f64::from(a[i].at(row, i, j).0 > 0.);
                    }
                }
                result.joint += w * f64::from(g == 3);
                result.cross += w * v[0] * v[1];
                continue;
            };
            for i in 0..2 {
                result.fills[i] += w * f64::from(v[i] > 0.);
            }
            result.joint += w * f64::from(g == 3);
            result.maker_notional += w * maker_notional(fills, mid, e.tick);
            let fees = &self.fees[idx];
            let c = row.cash(fills, e, fees, Some((&mut result, w)))
                .ok_or("Unknown: candidate terminal cash or depth")? + initial;
            let k = (*cache[idx].get_or_init(|| {
                row.cash(row.fills(keep), e, fees, None)
                    .map(|cash| utility(cash + initial, e.wealth))
            })).ok_or("Unknown: Keep terminal cash or depth")?;
            if !k.is_finite() {
                return Err("Unknown: nonfinite Keep utility");
            }
            if opening && g != 0 {
                result.entry_spread += w * (fills[1].1 - fills[0].1) * e.tick;
            }
            let diff = utility(c, e.wealth) - k;
            if row.start.at.checked_sub(block_start).ok_or("Unknown: path clock regression")?
                >= row.h.checked_add(row.release_ns).ok_or("Unknown: path horizon overflow")? {
                block += 1;
                block_start = row.start.at;
            }
            blocks[block].0 += w;
            blocks[block].1 += w * diff;
            result.gain += w * diff;
            var += w * diff * diff;
            sq += w * w;
        }
        if baseline.is_none() {
            for g in 0..4 {
                if mass[g] > 0. {
                    for i in 0..2 {
                        for j in 0..2 {
                            result.sensitivity[i][j] -= mean[g][i] * mean[g][j] / mass[g];
                        }
                    }
                }
            }
            if result
                .sensitivity
                .iter()
                .flatten()
                .chain(&result.mark)
                .chain(&result.lots2)
                .chain(&result.lots)
                .chain(&result.fills)
                .chain([&result.cross, &result.joint])
                .any(|v| !v.is_finite())
            {
                return Err("Unknown: nonfinite forecast moments");
            }
            return Ok(result);
        }
        if sq >= 1. || !var.is_finite() {
            return Err("Unknown: insufficient effective paths or nonfinite moments");
        }
        // Only occupied blocks contribute to either sum.
        result.raw_cash += initial;
        result.net_cash += initial;
        let blocks = &blocks[..=block];
        let b2 = blocks.iter().map(|(p, _)| p * p).sum::<f64>();
        if block == 0 || b2 >= 1. {
            return Err("Unknown: insufficient effective blocks");
        }
        let clustered = blocks
            .iter()
            .map(|(p, d)| (d - p * result.gain).powi(2))
            .sum::<f64>()
            / (1. - b2);
        let independent = (var - result.gain.powi(2)).max(0.) * sq / (1. - sq);
        result.error = (clustered.max(independent) * 2. * (2. * trials.max(1) as f64).ln()).sqrt();
        if !result.error.is_finite() || !result.gain.is_finite() {
            return Err("Unknown: nonfinite utility moments");
        }
        Ok(result)
    }
    pub fn reference(&self, s: usize, fee: f64, e: Economics) -> Option<f64> {
        // Conditional marginal release and curvature are proposal terms.
        // Reprice every accepted tick and quantity against actual Keep.
        let (mut sum, mut mass, mut sq) = (0., 0., 0.);
        let mut second = 0.;
        let mut action = [Action::default(); 2];
        action[s] = Action::post(Leg { k: 0, n: 1, fee });
        for (&(r, w), cost) in self.rows.iter().zip(&self.fees) {
            if r.leg[s][0].first.is_none() {
                continue;
            }
            let cash = |a| r.cash(r.fills(a), e, cost, None);
            let keep = cash([Action::default(); 2])? + self.initial;
            let delta = cash(action)? + self.initial - keep;
            let derivative = if keep < 0. {
                1. - keep / e.wealth
            } else {
                e.wealth / (e.wealth + keep)
            };
            sum += w * derivative * delta;
            second += w * delta * delta;
            mass += w;
            sq += w * w;
        }
        let sign = sign(s) as f64;
        let px = self.b.price[s] as f64;
        let prior = self.hazard[s].max(f64::EPSILON);
        let theo = sign * (self.b.mid() + self.theo - px) * e.tick - fee;
        let edge = if mass > 0. {
            let n = mass * mass / sq;
            (n * (sum - second / (2. * e.wealth)) / mass + prior * theo) / (n + prior)
        } else {
            theo
        };
        let price = px + sign * edge / e.tick;
        price.is_finite().then_some(price)
    }
    // Local affine continuation of paired wealth around the lower corner.
    // Return lattice neighbours only. Every proposal still needs full repricing.
    pub fn joint_sizes(
        &self,
        legs: [Leg; 2],
        upper: [i64; 2],
        old: [Option<(Leg, i64)>; 2],
        e: Economics,
    ) -> Vec<[i64; 2]> {
        let min = legs.map(|l| l.n);
        let mut h = [[0.; 2]; 2];
        let mut g = [0.; 2];
        let initial = self.initial;
        for (&(row, w), cost) in self.rows.iter().zip(&self.fees) {
            let value = |l: [Leg; 2]| {
                let actions = array::from_fn(|s| Action {
                    old: old[s],
                    ..Action::post(l[s])
                });
                row.cash(row.fills(actions), e, cost, None)
            };
            let Some(base) = value(legs) else {
                return vec![];
            };
            let mut slopes = [0.; 2];
            for s in 0..2 {
                if upper[s] > min[s] {
                    let mut next = legs;
                    next[s].n += 1;
                    let Some(v) = value(next) else { return vec![] };
                    slopes[s] = v - base;
                }
            }
            // Gradient and negative Hessian of W * U at the actual
            // lower corner. Positive cash uses log utility curvature.
            let cash = base + initial;
            let (gradient, curvature) = if cash < 0. {
                (e.wealth - cash, 1.)
            } else {
                let ratio = e.wealth / (e.wealth + cash);
                (e.wealth * ratio, ratio * ratio)
            };
            for s in 0..2 {
                g[s] += w * slopes[s] * gradient;
                for t in 0..2 {
                    h[s][t] += w * slopes[s] * slopes[t] * curvature
                }
            }
        }
        let room = [(upper[0] - min[0]) as f64, (upper[1] - min[1]) as f64];
        let mut best = (0., [0.; 2]);
        let mut consider = |v: [f64; 2]| {
            if (0..2).any(|s| !v[s].is_finite() || v[s] < 0. || v[s] > room[s]) {
                return;
            }
            let u = (0..2)
                .map(|s| v[s] * (g[s] - 0.5 * (h[s][0] * v[0] + h[s][1] * v[1])))
                .sum::<f64>();
            if u > best.0 {
                best = (u, v)
            }
        };
        let det = h[0][0] * h[1][1] - h[0][1] * h[1][0];
        if det > f64::EPSILON * h[0][0] * h[1][1] {
            consider([
                (g[0] * h[1][1] - g[1] * h[0][1]) / det,
                (g[1] * h[0][0] - g[0] * h[1][0]) / det,
            ])
        }
        for i in 0..2 {
            let j = 1 - i;
            for edge in [0., room[i]] {
                let mut v = [0.; 2];
                v[i] = edge;
                if h[j][j] > 0. {
                    v[j] = ((g[j] - h[j][i] * edge) / h[j][j]).clamp(0., room[j])
                }
                consider(v)
            }
        }
        let mut out = vec![];
        for mask in 0..4 {
            let n = array::from_fn(|s| {
                min[s]
                    .saturating_add(if mask & (1 << s) == 0 {
                        best.1[s].floor()
                    } else {
                        best.1[s].ceil()
                    } as i64)
                    .min(upper[s])
            });
            if !out.contains(&n) {
                out.push(n)
            }
        }
        out
    }
    // Linear scan at a common price-comparison scale. This first-lot
    // mark is only a reason to refine. Final scoring always includes
    // the actual joint release and the full queue posterior.
    pub fn first_marginal(&self, s: usize, leg: Leg, e: Economics) -> Option<(i64, f64)> {
        let mut max = 0;
        let mut marginal = 0.;
        for &(row, w) in &self.rows {
            let l = row.leg[s][leg.k];
            if l.outside {
                return None;
            }
            let Some(z) = l.queue else { continue };
            let d = l.late.fill(z as f64) as i64;
            if d <= 0 {
                continue;
            }
            max = max.max(d);
            let y =
                sign(s) as f64 * (row.end.mid() - row.start.px(s, leg.k) as f64) * e.tick - leg.fee;
            let carry = e.inventory as f64 * (row.end.mid() - row.start.mid()) * e.tick;
            marginal += w * y * (1. - (carry + 0.5 * y) / e.wealth);
        }
        marginal.is_finite().then_some((max, marginal))
    }
    pub fn sizes(
        &self,
        s: usize,
        k: usize,
        min: i64,
        cap: i64,
        fee: f64,
        e: Economics,
    ) -> Vec<i64> {
        if min <= 0 || cap < min || s > 1 || k >= GRID {
            return vec![];
        }
        let mut knots = Vec::with_capacity(self.rows.len());
        let mut partial = false;
        let mut initial_marginal = 0.;
        for &(r, w) in &self.rows {
            let l = r.leg[s][k];
            let Some(z) = l.queue else { continue };
            let d = (l.late.fill(z as f64) as i64).min(cap);
            if d == 0 {
                continue;
            }
            let y = sign(s) as f64 * (r.end.mid() - r.start.px(s, k) as f64) * e.tick - fee;
            // Each bin is a positive measure. Compute the raw tail moments
            // together, with the starting inventory mark as the cash base.
            let carry = e.inventory as f64 * (r.end.mid() - r.start.mid()) * e.tick;
            // Accumulate the feasible lower boundary including all
            // partial fills. Above it only unsaturated paths have slope.
            let f = d.min(min - 1) as f64;
            let cash = f * y;
            initial_marginal += w * (cash - (2. * carry * cash + cash * cash) / (2. * e.wealth));
            if d < min {
                partial = true;
                continue;
            }
            knots.push((d, w, w * y, w * y * y, w * carry * y));
        }
        knots.sort_unstable_by_key(|v| v.0);
        if knots.is_empty() {
            return if partial { vec![min] } else { vec![] };
        }
        let endpoint = knots.last().unwrap().0;
        // Reverse addition avoids losing rare large fills to 1-CDF cancellation.
        let mut tail = [0.; 4];
        for (_, p, g, h, cross) in knots.iter_mut().rev() {
            for (i, m) in [p, g, h, cross].into_iter().enumerate() {
                tail[i] += *m;
                *m = tail[i]
            }
        }
        let mut left = min;
        let mut sum = initial_marginal;
        let mut best = (f64::NEG_INFINITY, min);
        for (end, mass, raw, h, cross) in knots {
            // E[D] - (2 E[C_prev D] + E[D²])/(2W) for affine carry.
            // Nonlinear release, amendments and opposite fills are repriced in cash().
            if mass <= 0.
                || !mass.is_finite()
                || !raw.is_finite()
                || !h.is_finite()
                || !cross.is_finite()
            {
                return vec![];
            }
            let g = raw - cross / e.wealth;
            if end >= left {
                let root = if h > 0. {
                    (e.wealth * g / h).clamp(left as f64, end as f64)
                } else {
                    left as f64
                };
                for n in [left, root.floor() as i64, root.ceil() as i64, end] {
                    let u = left as f64 - 1.;
                    let v = n as f64;
                    let j = sum + (v - u) * g - (v * v - u * u) * h / (2. * e.wealth);
                    if j > best.0 {
                        best = (j, n)
                    }
                }
                let u = left as f64 - 1.;
                let v = end as f64;
                sum += (v - u) * g - (v * v - u * u) * h / (2. * e.wealth);
                left = end.saturating_add(1);
            }
        }
        // The caller already evaluated the minimum and deduplicates
        // against inventory, old remainder and the refinement cap.
        vec![best.1, endpoint]
    }
}
impl Surface {
    pub fn current(&self) -> BookCut {
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Sample {
        let mut b = BookCut {
            at: 1,
            price: [99, 101],
            depth: [2, 2],
            ..Default::default()
        };
        b.levels[0][0] = (99, 2);
        b.levels[1][0] = (101, 2);
        let mut surface = Surface::default();
        surface.observe(b, 8, 2, 8, |_, _| Some(true));
        let mut row = surface.active[0];
        row.advance(3, &b);
        row.print(4, 0, 99, 3.);
        row.advance(17, &b);
        row
    }

    fn query<'a>(row: &'a Sample, next: &'a Sample) -> Query<'a> {
        Query {
            b: row.start,
            rows: vec![(row, 0.5), (next, 0.5)],
            fees: vec![Fees::default(), Fees::default()],
            initial: 0.,
            theo: 0.,
            hazard: [0.; 2],
        }
    }

    const E: Economics = Economics {
        wealth: 100.,
        tick: 1.,
        inventory: 0,
    };
    const LEG: Leg = Leg {
        k: 0,
        n: 2,
        fee: 0.25,
    };

    #[test]
    fn cached_keep_prices_actual_rank_and_matches_fresh_comparison() {
        let row = sample();
        let mut next = row;
        next.start.at += row.h + row.release_ns;
        let q = query(&row, &next);
        for ahead in [0, 2, 3] {
            let keep = Action {
                old: Some((LEG, ahead)),
                ..Default::default()
            };
            let cancel = Action {
                change: true,
                ..keep
            };
            let cache = [KeepValue::new(), KeepValue::new()];
            let evaluate = |action, cells: &[KeepValue]| {
                q.tilted(
                    [action, Action::default()],
                    E,
                    2,
                    [0.; 2],
                    [0.; 2],
                    Some(cells),
                )
                .unwrap()
            };
            assert_eq!(evaluate(keep, &cache).gain, 0.);
            let warm = evaluate(cancel, &cache);
            let fresh = evaluate(cancel, &[KeepValue::new(), KeepValue::new()]);
            assert_eq!(warm.gain, fresh.gain);
            assert_eq!(warm.error, fresh.error);
            // Spread capture cancels the terminal sweep. Only the entry fee remains.
            let n = (3 - ahead).min(2) as f64;
            assert_eq!(warm.gain, -utility(-n * LEG.fee, E.wealth));
        }
    }

    #[test]
    fn observable_fill_survives_unknown_exit_but_cannot_authorize_risk() {
        let mut row = sample();
        row.last.levels[0] = [(0, 0); DEPTH];
        let mut next = row;
        next.start.at += row.h + row.release_ns;
        let mut q = query(&row, &next);
        let a = [Action::post(LEG), Action::default()];
        let cache = [KeepValue::new(), KeepValue::new()];
        assert!(q.tilted(a, E, 1, [0.; 2], [0.; 2], Some(&cache)).is_err());
        q.fees.clear();
        let forecast = q.tilted(a, E, 1, [0.; 2], [0.; 2], None).unwrap();
        assert_eq!(forecast.fills, [1., 0.]);
        assert_eq!(forecast.lots, [1., 0.]);
        assert_eq!(forecast.cumulative[0], [0., 1.]);
    }

    #[test]
    fn overlapping_origins_share_prints_and_interrupt_once() {
        let mut surface = Surface::default();
        let mut b = sample().start;
        for at in [1, 2] {
            b.at = at;
            surface.observe(b, 8, 2, 8, |_, _| Some(true));
        }
        assert_eq!(surface.active.len(), 2);
        surface.print(5, 0, 99, 3);
        assert_eq!(surface.active[0].leg[0][0].first, Some(4));
        assert_eq!(surface.active[1].leg[0][0].first, Some(3));
        b.at = 17;
        surface.observe(b, 8, 2, 8, |_, _| Some(true));
        assert_eq!(surface.matured, 1);
        let mut excluded = [0; 4];
        let _ = surface.window(b, 9, 2, 8, &mut excluded);
        assert_eq!(excluded, [1, 0, 0, 0]);
        surface.interrupt("gap");
        surface.interrupt("clock");
        assert_eq!(surface.started, surface.matured + surface.dropped);
        assert_eq!(surface.dropped, 2);
        let mut out = Vec::new();
        surface.metrics(&mut out);
        assert!(out.contains(&("surface_dropped_gap", 2)));
        assert!(out.contains(&("surface_dropped_clock", 0)));
    }

    #[test]
    fn effective_support_is_not_independent_time_support() {
        let row = sample();
        let mut next = row;
        next.start.at += 1;
        let q = query(&row, &next);
        assert_eq!(q.effective_paths(), 2.);
        assert_eq!(q.max_weight(), 0.5);
        let actions = [Action::post(LEG), Action::default()];
        let cache = [KeepValue::new(), KeepValue::new()];
        let refusal = q.tilted(actions, E, 1, [0.; 2], [0.; 2], Some(&cache)).unwrap_err();
        assert_eq!(refusal, "Unknown: insufficient effective blocks");
        let mut later = row;
        later.start.at += row.h + row.release_ns;
        let q = query(&row, &later);
        let score = q.tilted(actions, E, 1, [0.; 2], [0.; 2], Some(&cache)).unwrap();
        assert_eq!(score.fills, [1., 0.]);
        assert_eq!(score.joint, 0.);
        assert_eq!(score.fees_paid, LEG.fee);
        assert_eq!(score.raw_cash - score.fees_paid - score.release_cost, score.net_cash);
    }

    #[test]
    fn equal_lots_do_not_imply_equal_maker_notional() {
        let amended = [(2., -3., 0.5), (0., 0., 0.)];
        let ask = [(0., 0., 0.), (2., 2., 0.5)];
        assert_eq!(maker_notional(amended, 100., 0.5), (99. + 98.) * 0.5);
        assert_eq!(maker_notional(ask, 100., 0.5), 101.);
    }
}
