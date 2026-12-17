//! Conditional execution surface. Quantities are lots, prices ticks and time ns.
//! One decision and its counterfactual share every outcome and terminal book.
use super::interval::Interval;
mod scale;
mod projection;
mod timeline;
mod uncertainty;
pub mod prospect;
pub(super) mod refill;
use serde::{Deserialize, Serialize};
use std::{array, sync::Arc};
const COORDINATES: [&str; 10] = [
    "waiting_event_pressure", "log1p_live_marks_per_second", "live_lot_pressure",
    "release_lot_pressure", "qr_imbalance", "log1p_spread_ticks", "log1p_touch_lots",
    "absorption_imbalance", "depletion_imbalance", "touch_reversal",
];
const D: usize = COORDINATES.len();
type X = [f64; D];
// A bounded empirical support, shared across all prices, quantities and actions.
// These are storage limits, never minimum observations or trade permissions.
const HISTORY_BYTES: usize = 2 * 1024 * 1024;
// A complete shorter interval can also start at any active origin.
const MAX_ROWS: usize = HISTORY_BYTES / std::mem::size_of::<Sample>() + ORIGINS;
const ORIGINS: usize = 16;
const EXPOSURE_STEPS: usize = 8;
// Each retained path may use at most its equal share of the history
// budget for service timing. The enclosing byte cap includes these vectors.
const SERVICE_CAP: usize = HISTORY_BYTES / MAX_ROWS / std::mem::size_of::<ServiceStep>();
// Distinct legal anchors depend on the observed spread. Each window
// matches that spread exactly, preserving relative tick offsets.
// Storage bound, not the economic price domain. Base, two queue
// breakpoints, a flow/inventory reference and the live generation.
const BASE: usize = 6;
const _: () = assert!(GRID < u16::BITS as usize);
#[inline]
fn active_anchors(mask: u16, count: usize) -> impl Iterator<Item=usize> {
    let mut bits = mask & ((1u16 << count)-1);
    std::iter::from_fn(move || {
        if bits == 0 { return None; }
        let slot = bits.trailing_zeros() as usize;
        bits &= bits-1;
        Some(slot)
    })
}
pub const GRID: usize = BASE + 4;
/// Base anchors shared with depth diagnostics. Positive ticks improve.
pub fn passive_offsets(spread: i64) -> [i64; BASE] {
    let spread = spread.max(1);
    [0, -1, 1, spread / 2, spread - 1, -spread]
}
fn sign(s: usize) -> i64 {
    if s == 0 { 1 } else { -1 }
}
/// Continuous lot equivalent of engine::margin_reserve_atoms for pricing
/// only. Partial service changes both the held position and the remaining
/// obligations. A pure unwind shares principal with the held position.
pub(super) fn capital_lots(q: f64, [bid, ask]: [f64; 2]) -> f64 {
    if (bid == 0. && ask <= q) || (ask == 0. && bid <= -q) {
        return q.abs();
    }
    let extreme = (q + bid).max(ask - q);
    (q.abs() + bid + ask).max(2. * extreme)
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BookCut {
    pub at: u64,
    pub price: [i64; 2],
    pub depth: [i64; 2],
    pub levels: [Arc<Vec<(i64,i64)>>; 2],
    pub qr: [f64; 5],
    pub(super) response: [f64;3],
    pub(super) last_move: f64,
    /// Frozen offsets relative to each external touch.
    pub(super) structure: [[i64; 3]; 2],
    /// Current generation, also eligible for a same-price resize.
    pub working: [Option<i64>; 2],
    pub resting: [bool; 2],
    pub cancel: Option<u64>,
    pub amend: Option<u64>,
}
impl BookCut {
    fn origin(&self) -> Self {
        Self { levels: Default::default(), ..self.clone() }
    }
    fn level_count(&self) -> usize { self.levels.iter().map(|v| v.len()).sum() }
    pub fn mid(&self) -> f64 {
        (self.price[0] as f64 + self.price[1] as f64) * 0.5
    }
    fn anchors(&self, side: usize) -> usize {
        GRID - 1 + usize::from(self.working[side].is_some())
    }
    pub fn bind_working(&mut self, side: usize, ticks: i64) {
        self.resting[side] = true;
        self.working[side] = (!(0..BASE).any(|k| self.px(side, k) == ticks)).then_some(ticks);
    }
    pub(super) fn bind_structure(&mut self, flow: [f64; 2], inventory: i64) {
        for s in 0..2 {
            let side = sign(s);
            let offset = |p: i64| (p - self.price[s]) * side;
            let mut cumulative = 0i64;
            let mut largest = (0, 0);
            let mut boundary = 0;
            for &(price, size) in self.levels[s].iter() {
                if cumulative as f64 <= flow[s] { boundary = offset(price); }
                cumulative = cumulative.saturating_add(size);
                if offset(price) < -1 && size > largest.0 { largest = (size, offset(price)); }
            }
            let service = flow[s] + (inventory as f64 * side as f64).max(0.);
            let mut total = 0i64;
            let reference = self.levels[s].iter().find_map(|&(price, size)| {
                total = total.saturating_add(size);
                (total as f64 >= service).then_some(offset(price))
            }).unwrap_or(boundary);
            self.structure[s] = [largest.1, boundary, reference];
        }
    }
    // The funded ladder proves sizes and gaps only through its last
    // retained price. A deeper omitted level is never an empty queue.
    fn visible_depth(&self, s: usize, k: usize) -> Option<i64> {
        let px = self.px(s,k);
        if px == self.price[s] { return Some(self.depth[s]); }
        if (px-self.price[s])*sign(s) > 0 { return Some(0); }
        let levels = &self.levels[s];
        let i = levels.partition_point(|&(p,_)| (p-px)*sign(s) > 0);
        levels.get(i).map(|&(p,n)| if p == px { n } else { 0 })
    }
    // A zero structural offset aliases the fixed touch slot. The live
    // grid and existing-order lookup both select that earlier slot.
    // A working generation always owns its separate slot when present.
    fn needs_structure(&self, s: usize, k: usize) -> bool {
        k == GRID - 1 || self.structure[s][k - BASE] != 0
    }
    fn same_anchor(&self, other: &Self, s: usize, k: usize) -> bool {
        self.px(s,k) - self.price[s] == other.px(s,k) - other.price[s]
    }
    pub fn px(&self, s: usize, k: usize) -> i64 {
        if k == GRID - 1 { return self.working[s].unwrap_or(self.price[s]); }
        if k >= BASE { return self.price[s].saturating_add(sign(s) * self.structure[s][k - BASE]); }
        let spread = self.price[1].saturating_sub(self.price[0]).max(1);
        let offset = {
            // Reuse redundant/crossing spread slots to observe deeper FIFO
            // service even in a one-tick market with zero maker depth.
            let base = passive_offsets(spread);
            if base[k] >= spread || base[..k].contains(&base[k]) {
                -spread.saturating_add(1).saturating_add(base[..k].iter().enumerate()
                    .filter(|&(i, v)| *v >= spread || base[..i].contains(v)).count() as i64)
            } else { base[k] }
        };
        self.price[s].saturating_add(sign(s) * offset)
    }
    // Quantity comes from the last complete L2 observation at this
    // anchor, independent of the cash sweep's funded prefix.
    fn ahead(&self, s: usize, p: i64, observed: Option<i64>) -> Option<i64> {
        if (self.price[1 - s] - p) * sign(s) <= 0 { return None; }
        if (self.price[s] - p) * sign(s) < 0 { return Some(0); }
        observed
    }
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct Print {
    at: f64,
    through: f64,
    // Minimum of prior same-price prints + displayed external size.
    // A later refill joins behind the surviving passive order.
    rank_cap: Option<f64>,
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
        self.bound(0);
    }
    fn bound(&mut self, depth: i64) {
        let cap = self.at + depth as f64;
        self.rank_cap = Some(self.rank_cap.map_or(cap, |z| z.min(cap)));
    }
    fn residual(self, rank: f64) -> f64 {
        (rank.min(self.rank_cap.unwrap_or(rank)) - self.at).max(0.)
    }
    fn consumed(self) -> f64 {
        self.at.min(self.rank_cap.unwrap_or(self.at))
    }
    fn fill(self, a: f64) -> f64 {
        let consumed_ahead = a.min(self.rank_cap.unwrap_or(self.at));
        self.through + (self.at - consumed_ahead).max(0.)
    }
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct Arrival {
    unchanged_depth: bool,
    pending: DepthMinimum,
    before: Print,
    mid: Print,
    queue: Option<i64>,
    rank_cap: Option<f64>,
    outside: bool,
}
impl Arrival {
    fn conditional(mut self, visible: Option<i64>) -> Self {
        if self.unchanged_depth && self.queue.is_some() && let Some(depth) = visible {
            self.queue = Some(depth);
        }
        self
    }
    // Missing L2 can only change how much same-price service was ahead.
    // The complete trade stream bounds any fresh Post by all prints at
    // or through its price after arrival. Keep prefixes for Amend strict:
    // unknown acceptance can change the old generation even with no prints.
    fn identified(&self, end: Print, amend: bool) -> bool {
        if !self.outside { return true; }
        if amend { return false; }
        match self.queue {
            None => end.at == self.before.at && end.through == self.before.through,
            Some(rank) => rank == 0 || end.at == self.before.at || self.rank_cap == Some(self.before.at),
        }
    }

    fn fill(&self, end: Print) -> f64 {
        let Some(rank) = self.queue else { return 0. };
        let at = end.at - self.before.at;
        let ahead = self.rank_cap.unwrap_or(end.at).min(end.at) - self.before.at;
        end.through - self.before.through + (at - ahead.min(rank as f64)).max(0.)
    }
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct Level {
    depth_changed: bool,
    pending: DepthMinimum,
    tail: QueueTail,
    total: Print,
    before_cancel: Option<Print>,
    entries: [Arrival;2],
    outside: bool,
    observed: Option<i64>,
}
impl Level {
    // A missing hold minimum can erase the entire residual rank.
    // Keep this boundary in both rank compression and exit pricing.
    fn inherited_gap(&self) -> Option<f64> {
        if self.outside { Some(0.) } else { self.tail.carry_gap_at }
    }
}
// Wait for an ordinary print strictly later than the depth clock.
// Otherwise that trade may already be reflected in the displayed decrease.
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct DepthMinimum(Option<i64>);
impl DepthMinimum {
    fn observe(&mut self, q: Option<i64>) {
        if let Some(v) = q { self.0 = Some(self.0.map_or(v, |z| z.min(v))); }
    }
    fn take(&mut self, ordered: bool) -> Option<i64> {
        self.0.take().filter(|_| ordered)
    }
}
impl Level {
    fn before_trade(&mut self, arrived: [bool;2], through: bool, ordered: bool) {
        let depth = |pending: &mut DepthMinimum| {
            if through { Some(0) } else { pending.take(ordered) }
        };
        if let Some(q) = depth(&mut self.pending) { self.total.bound(q); }
        for (e,active) in self.entries.iter_mut().zip(arrived) {
            if active && let Some(q) = depth(&mut e.pending) {
                let cap = self.total.at + q as f64;
                e.rank_cap = Some(e.rank_cap.map_or(cap, |z| z.min(cap)));
            }
        }
    }
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct QueueTail {
    first_at_ordered: bool,
    pending: DepthMinimum,
    // Service at the original price, starting exactly at H.
    carry: Print,
    carry_gap_at: Option<f64>,
    carry_steps: [(u64, Print); EXPOSURE_STEPS],
    carry_len: usize,
}
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct Release {
    pending: DepthMinimum,
    // Same-side market lots in [H+L,H+R) and [H,H+R).
    volume: [f64;2],
    late: Print,
    queue: Option<i64>,
    gap_at: Option<f64>,
    observed: Option<i64>,
}
impl QueueTail {
    // Only the same surviving generation inherits a depth low from
    // the previous phase. Never transfer it to a newly posted order.
    fn inherited(&self, rank: f64, pending: DepthMinimum) -> f64 {
        if self.first_at_ordered && let Some(q) = pending.0 { rank.min(q as f64) }
        else { rank }
    }
    fn record_carry(&mut self, age: u64, side: usize, px: i64, touch: i64, lots: f64, ordered: bool) {
        if px == touch {
            if self.carry.at == 0. { self.first_at_ordered = ordered; }
            if let Some(q) = self.pending.take(ordered) { self.carry.bound(q); }
        }
        let before = self.carry.at + self.carry.through;
        self.carry.add(side, px, touch, lots);
        if self.carry.at + self.carry.through > before {
            let i = self.carry_len.min(EXPOSURE_STEPS - 1);
            self.carry_steps[i] = (age, self.carry);
            self.carry_len = i + 1;
        }
    }
    fn carry_exposure(&self, rank: f64, posted: f64, out: f64, inventory: f64, end: u64) -> (f64, f64, f64, f64) {
        let mut path = ExitPath::default();
        for &(age, prints) in &self.carry_steps[..self.carry_len] {
            path.record(age, prints.fill(rank).min(out));
        }
        path.exposure(inventory, posted, end)
    }
}
impl Release {
    fn identified(&self) -> bool {
        let Some(gap) = self.gap_at else { return true };
        match self.queue {
            None => self.late.at == 0. && self.late.through == 0.,
            Some(rank) => self.late.consumed().min(rank as f64) <= gap,
        }
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ExitPath {
    steps: [(u64, f64); EXPOSURE_STEPS],
    len: usize,
}
impl Default for ExitPath {
    fn default() -> Self {
        Self {
            steps: [(0, 0.); EXPOSURE_STEPS],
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
        let i = self.len.min(EXPOSURE_STEPS - 1);
        self.steps[i] = (time, volume);
        self.len = i + 1;
    }
    // The residual can change sign. A compressed time bucket delays the
    // observed transition, never the cash fill or its quantity.
    fn exposure(&self, n: f64, posted: f64, end: u64) -> (f64, f64, f64, f64) {
        // Mirror short inventory into long coordinates. A survivor larger
        // than the position can open exposure after crossing flat. The
        // outstanding obligation survives partial service until confirmed.
        let mut capital = 0.;
        let reserve = |q: f64| capital_lots(q, [0., (posted - (n - q)).max(0.)]);
        let (mut last, mut q, mut area, mut occupied, mut lots) = (0, n, 0., 0u64, 0.);
        for &(at, done) in &self.steps[..self.len] {
            if q != 0. { occupied += at - last; }
            area += q * q * (at - last) as f64;
            lots += q.abs() * (at - last) as f64;
            capital += reserve(q) * (at - last) as f64;
            last = at;
            q = n - done;
        }
        if q != 0. { occupied += end - last; }
        let dt = (end - last) as f64;
        (occupied as f64 / 1e9, (area + q * q * dt) / 1e9, (lots + q.abs() * dt) / 1e9, (capital + reserve(q) * dt) / 1e9)
    }
}
/// One public print before H, shared by all prices and generations.
#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
struct ServiceStep {
    age_ns: u64,
    midpoint: f64,
    lots: f64,
    side: u8,
    price: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sample {
    // Process-local ordered service. Reconstruct restored paths from the
    // timeline before using their protection clock.
    #[serde(skip)]
    service: Option<Arc<Vec<ServiceStep>>>,
    exits: [ExitPath; 2],
    start: BookCut,
    end: BookCut,
    last: BookCut,
    leg: [[Level; GRID]; 2],
    release: [Release; 2],
    // start.qr is immutable. Only x is expressed in the current law.
    x: X,
    origin_memory: Arc<Vec<Vec<f64>>>,
    origin_basis: [u8;32],
    projected: bool,
    h: u64,
    release_ns: u64,
    lag: u64,
    arrival_mid: f64,
    arrival: [bool; 2],
    midpoint: [bool; 2],
    exit_arrival: bool,
}
impl Sample {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.service.as_ref().map_or(0, |v| v.capacity() * std::mem::size_of::<ServiceStep>()
                + std::mem::size_of::<Vec<ServiceStep>>() + 2 * std::mem::size_of::<usize>())
            + std::mem::size_of::<Vec<Vec<f64>>>() + 2 * std::mem::size_of::<usize>()
            + self.origin_memory.capacity() * std::mem::size_of::<Vec<f64>>()
            + self.origin_memory.iter().map(|v| v.capacity() * std::mem::size_of::<f64>()).sum::<usize>()
            + self.last.levels.iter()
            .map(|v| v.capacity() * std::mem::size_of::<(i64,i64)>()
                + std::mem::size_of::<Vec<(i64,i64)>>() + 2 * std::mem::size_of::<usize>())
            .sum::<usize>()
    }
    // Prefixes are identified by time, not by the command that froze them.
    fn slot(&self, time: Option<u64>) -> usize {
        usize::from(time.is_some_and(|t| t != self.lag))
    }
    fn cancellation(&self, level: &Level, time: Option<u64>) -> Option<Print> {
        let t = time?;
        if t == self.lag { return Some(level.entries[0].before); }
        if self.start.amend == Some(t) { return Some(level.entries[1].before); }
        if self.start.cancel == Some(t) { return level.before_cancel; }
        None
    }
    fn depth(&mut self, now: u64, mut quantity: impl FnMut(usize, i64) -> Option<i64>) {
        self.depth_at(now, |s,_,p| quantity(s,p), BookCut::px, [u16::MAX;2])
    }
    fn depth_at(&mut self, now: u64, mut quantity: impl FnMut(usize, Option<usize>, i64) -> Option<i64>,
        price: impl Fn(&BookCut, usize, usize) -> i64, active: [u16;2]) {
        let age = now.saturating_sub(self.start.at);
        if age >= self.h + self.release_ns { return; }
        for s in 0..2 {
            if age >= self.h {
                let l = &mut self.release[s];
                let next = quantity(s, None, self.end.price[s]);
                for k in active_anchors(active[s], self.start.anchors(s)) {
                    let px = price(&self.start,s,k);
                    let level = &mut self.leg[s][k];
                    let size = if px == self.end.price[s] { next } else { quantity(s, Some(k), px) };
                    if size.is_none() {
                        level.tail.carry_gap_at.get_or_insert(level.tail.carry.at);
                    }
                    level.tail.pending.observe(size);
                    level.observed = size;
                }
                if self.exit_arrival {
                    // A known crossing rejection cannot become a live
                    // order when a later frame loses coverage.
                    if next.is_none() && l.queue.is_some() { l.gap_at.get_or_insert(l.late.at); }
                    l.pending.observe(next);
                }
                l.observed = next;
                continue;
            }
            for k in active_anchors(active[s], self.start.anchors(s)) {
                let px = price(&self.start,s,k);
                let next = if k > 0 && px == self.start.price[s] {
                    self.leg[s][0].observed
                } else { quantity(s, Some(k), px) };
                let l = &mut self.leg[s][k];
                if next.is_none() {
                    l.outside = true;
                    for i in 0..2 {
                        if self.arrival[i] { l.entries[i].outside = true; }
                    }
                }
                l.depth_changed |= next.is_none() || (age > 0 && next != l.observed);
                l.pending.observe(next);
                for (entry,active) in l.entries.iter_mut().zip(self.arrival) {
                    // A repeated or growing historical display cannot
                    // remove lots from a larger live starting queue.
                    if active && (!entry.unchanged_depth
                        || next.zip(l.observed).is_some_and(|(new,old)| new < old))
                    {
                        entry.pending.observe(next);
                    }
                }
                l.observed = next;
            }
        }
    }
    // All operations share one monotonically accumulated service stream.
    // Snapshot each distinct boundary before applying the event at that time.
    fn advance(&mut self, now: u64, book: &BookCut) {
        let age = now.saturating_sub(self.start.at);
        let clocks = [Some(self.lag),self.start.amend.filter(|&t| t != self.lag)];
        for (i,time) in clocks.into_iter().enumerate() {
            let Some(t) = time else { continue };
            let arriving = !self.arrival[i] && age >= t;
            let mid = !self.midpoint[i] && age >= t + (self.h-t)/2;
            if !arriving && !mid { continue; }
            if i == 0 && arriving { self.arrival_mid = book.mid(); }
            self.arrival[i] |= arriving;
            self.midpoint[i] |= mid;
            for s in 0..2 {
                for k in 0..self.start.anchors(s) {
                    let l = &mut self.leg[s][k];
                    let entry = &mut l.entries[i];
                    if arriving {
                        entry.before = l.total;
                        let px = self.start.px(s,k);
                        entry.queue = book.ahead(s,px,l.observed);
                        // A latency interval with no local innovation
                        // preserves the decision's own external queue.
                        entry.unchanged_depth = !l.depth_changed && l.total.at == 0.
                            && l.total.through == 0. && entry.queue.is_some()
                            && entry.queue == l.observed;
                        entry.outside = entry.queue.is_none() && (book.price[1-s]-px)*sign(s)>0;
                    }
                    if mid { entry.mid = l.total; }
                }
            }
        }
        if self.start.cancel.is_some_and(|t| age >= t) && self.leg[0][0].before_cancel.is_none() {
            for s in 0..2 {
                for l in &mut self.leg[s][..self.start.anchors(s)] { l.before_cancel = Some(l.total); }
            }
        }
        if age >= self.h && self.end.at == 0 {
            self.end = book.origin();
            for s in 0..2 { self.release[s].observed = Some(book.depth[s]); }
        }
        if age >= self.h.saturating_add(self.lag) && !self.exit_arrival {
            self.exit_arrival = true;
            for s in 0..2 {
                let l = &mut self.release[s];
                l.queue = book.ahead(s, self.end.price[s], l.observed);
                l.gap_at = (l.queue.is_none()
                    && (book.price[1 - s] - self.end.price[s]) * sign(s) > 0).then_some(0.);
            }
        }
        if age >= self.h.saturating_add(self.release_ns) {
            self.last = book.clone()
        }
    }
    fn print(&mut self, now: u64, s: usize, p: i64, n: f64, midpoint: f64, ordered: bool) {
        self.print_at(now, s, p, n, midpoint, ordered, BookCut::px, [u16::MAX;2])
    }
    #[allow(clippy::too_many_arguments)]
    fn print_at(&mut self, now: u64, s: usize, p: i64, n: f64, midpoint: f64, ordered: bool,
        price: impl Fn(&BookCut, usize, usize) -> i64, active: [u16;2]) {
        let age = now.saturating_sub(self.start.at);
        if age < self.h {
            for k in active_anchors(active[s], self.start.anchors(s)) {
                let l = &mut self.leg[s][k];
                let px = price(&self.start,s,k);
                let through = if s == 0 { p < px } else { p > px };
                if !through && p != px { continue; }
                l.before_trade(self.arrival,through,ordered);
                if through { l.total.through += n; } else { l.total.at += n; }
            }
            if let Some(trace) = &mut self.service
                && trace.len() < SERVICE_CAP
            {
                let trace = Arc::make_mut(trace);
                if trace.len() == trace.capacity() {
                    trace.reserve_exact(trace.len().max(1).min(SERVICE_CAP - trace.len()));
                }
                trace.push(ServiceStep { age_ns: age, midpoint, lots: n, side: s as u8, price: p });
            }
        } else if age < self.h.saturating_add(self.release_ns) {
            let l = &mut self.release[s];
            for k in active_anchors(active[s], self.start.anchors(s)) {
                self.leg[s][k].tail.record_carry(age - self.h, s, p, price(&self.start,s,k), n, ordered);
            }
            l.volume[1] += n;
            if !self.exit_arrival { return; }
            l.volume[0] += n;
            if p == self.end.price[s] && let Some(q) = l.pending.take(ordered) { l.late.bound(q); }
            l.late.add(s, p, self.end.price[s], n);
            if let Some(z) = l.queue {
                self.exits[s].record(age - self.h, l.late.fill(z as f64))
            }
        }
    }
}
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Surface {
    #[serde(skip)]
    timeline: timeline::Timeline,
    touch_service: [i64;2],
    last: BookCut,
    // Publication eligibility only. Private order updates do not alter
    // the previous exchange frame used to advance frozen observations.
    #[serde(skip)]
    private_transition_ns: Option<u64>,
    active: Arc<Vec<Sample>>,
    scale: Arc<scale::Scale>,
    parameter_hash: String,
    market_origin: u64,
    recent_clocks: Option<[u64;3]>,
    indexed_clocks: Option<[u64;3]>,
    additional_labels: u64,
    instrument: String,
    features: Vec<super::model::MarketFeature>,
    origin_basis: [u8;32],
    started: u64,
    skipped_capacity: u64,
    skipped_spacing: u64,
    interrupted: [u64; INTERRUPTS.len()],
    resets: [u64; INTERRUPTS.len()],
    retained_bytes: usize,
    unprojected: usize,
    /// Copy-on-write array. Eviction removes from the middle; a persistent
    /// vector does that by splitting and concatenating its tree, and the
    /// live Trader crashed releasing a chunk of this container holding a
    /// null element (Tokyo 2026-12-17 01:47 UTC, a1b1fcd8).
    samples: Arc<Vec<Arc<Sample>>>,
    /// Process-local, as every private calibration of this run.
    #[serde(skip)]
    prospects: Arc<prospect::Prospects>,
    pub matured: u64,
    pub dropped: u64,
}
// Index order is stable across in-memory evaluations.
const INTERRUPTS: [(&str, &str, &str); 12] = [
    ("model", "surface_reset_model", "surface_dropped_model"),
    ("gap", "surface_reset_gap", "surface_dropped_gap"),
    ("book", "surface_reset_book", "surface_dropped_book"),
    ("timing", "surface_reset_timing", "surface_dropped_timing"),
    ("observation", "surface_reset_observation", "surface_dropped_observation"),
    ("features", "surface_reset_features", "surface_dropped_features"),
    ("ambiguous", "surface_reset_ambiguous", "surface_dropped_ambiguous"),
    ("clock", "surface_reset_clock", "surface_dropped_clock"),
    ("print", "surface_reset_print", "surface_dropped_print"),
    ("disconnect", "surface_reset_disconnect", "surface_dropped_disconnect"),
    ("ladder", "surface_reset_ladder", "surface_dropped_ladder"),
    ("other", "surface_reset_other", "surface_dropped_other"),
];
// Endpoints and offsets define the label. Different spreads or clocks
// cannot be pooled without reconstructing their actual counterfactual.
fn missing_prefix(row: &Sample, b: &BookCut, lag: u64) -> bool {
    b.amend.is_some_and(|t| t != lag && Some(t) != row.start.amend)
        || b.cancel.is_some_and(|t| t != lag && Some(t) != row.start.amend && Some(t) != row.start.cancel)
}

fn mismatch(row: &Sample, b: &BookCut, h: u64, lag: u64, release: u64) -> Option<usize> {
    if row.h != h { return Some(0); }
    if row.release_ns != release { return Some(1); }
    if row.lag != lag || (b.resting.contains(&true) && missing_prefix(row, b, lag)) {
        return Some(2);
    }
    if row.start.price[1] - row.start.price[0] != b.price[1] - b.price[0] { return Some(3); }
    (0..2).any(|s| b.working[s].is_some_and(|p|
        row.start.working[s].is_none_or(|old| old - row.start.price[s] != p - b.price[s])))
        .then_some(4)
}

impl super::select::OpeningEvidence {
    fn observe_label(&mut self, row: &Sample) {
        let clocks = [row.lag,row.h,row.release_ns];
        let Some(index) = [self.packet_ns,self.queue_ns].iter()
            .position(|&label| label == Some(clocks)) else { return };
        let stats = self.windows[index].get_or_insert_with(Default::default);
        stats.hold_release_ns = [row.h,row.release_ns];
        stats.rows += 1;
        for s in 0..2 {
            let Some(min) = self.minimum_touch_lots[s] else { continue };
            let level = row.leg[s][0];
            let post = level.entries[0].conditional(self.external_lots.map(|v| v[s]));
            if !post.identified(level.total, false) {
                stats.entry_unknown[s] += 1;
                continue;
            }
            let filled = post.fill(level.total).min(min as f64);
            if filled <= 0. { continue; }
            stats.served[s] += 1;
            let exit = row.release[1-s];
            if !exit.identified() {
                stats.reverse_unknown[s] += 1;
                continue;
            }
            let out = exit.queue.map_or(0., |q| exit.late.fill(q as f64));
            if out >= filled { stats.reverse_full[s] += 1; }
            else if out > 0. { stats.reverse_partial[s] += 1; }
        }
    }
}

impl Surface {
    pub(super) fn path_counts(&self) -> [u64; 4] {
        [self.started, self.matured, self.len() as u64, self.dropped]
    }
    pub fn metrics(&self, out: &mut Vec<(&'static str, i128)>) {
        out.extend([
            ("surface_additional_labels", i128::from(self.additional_labels)),
            ("surface_incompatible", self.unprojected as i128),
            ("surface_started", i128::from(self.started)),
            ("surface_active", self.active.len() as i128),
            ("surface_matured", i128::from(self.matured)),
            ("surface_dropped", i128::from(self.dropped)),
            ("surface_skipped_capacity", i128::from(self.skipped_capacity)),
            ("surface_skipped_spacing", i128::from(self.skipped_spacing)),
            ("surface_storage_bytes", self.retained_bytes as i128),
            ("surface_retained", self.len() as i128),
        ]);
        for (i, (_, reset, drop)) in INTERRUPTS.into_iter().enumerate() {
            out.push((reset, i128::from(self.resets[i])));
            out.push((drop, i128::from(self.interrupted[i])));
        }
        self.prospects.metrics(out);
        // Matching statistics belong to the actual decision cut. Never
        // build a second valuation window just to publish a status record.
    }
    /// A path origin opened at exactly this cut.
    pub(super) fn origin_at(&self, at: u64) -> bool {
        self.active.iter().any(|a| a.start.at == at)
    }
    pub(super) fn qualified(&self, slot: usize) -> bool { self.prospects.qualified(slot) }
    /// Freeze the decision of an origin cut and score matured origins.
    /// Both are facts of public paths, whatever became of the decision.
    pub(crate) fn record_prospects(&mut self, intent: Option<prospect::Intent>,
        outcomes: &[Option<prospect::Outcome>]) {
        let frozen = intent.filter(|i| self.origin_at(i.at) && self.prospects.pending(i.at).is_none());
        if frozen.is_none() && outcomes.iter().flatten().all(|o| if o.kind == prospect::FROZEN {
            self.prospects.pending(o.at).is_none()
        } else { !self.prospects.unread(o.kind, o.at, usize::from(o.side), usize::from(o.slot)) }) {
            return;
        }
        let ledger = Arc::make_mut(&mut self.prospects);
        for outcome in outcomes.iter().flatten() { ledger.score(outcome); }
        if let Some(intent) = frozen { ledger.freeze(intent, MAX_ROWS); }
    }

    pub(super) fn incompatible(&self) -> usize { self.unprojected }
    pub(super) fn has_origins(&self) -> bool {
        !self.samples.is_empty() || !self.active.is_empty()
    }
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn interrupt(&mut self, cause: &str) {
        let i = INTERRUPTS.iter().position(|&(name, _, _)| name == cause).unwrap_or(INTERRUPTS.len() - 1);
        self.resets[i] = self.resets[i].saturating_add(1);
        let dropped = self.active.len() as u64;
        self.interrupted[i] = self.interrupted[i].saturating_add(dropped);
        self.dropped = self.dropped.saturating_add(dropped);
        self.timeline.clear();
        self.active = Arc::default();
        self.last = BookCut::default();
        self.touch_service=[0;2];
        self.recent_clocks = None;
        self.indexed_clocks = None;
    }
    pub(super) fn coordinates(b: &BookCut) -> X {
        let [rate, activity, quantity, release, imbalance] = b.qr;
        [rate, activity, quantity, release, imbalance,
            ((b.price[1] - b.price[0]) as f64).ln_1p(),
            (b.depth[0] as f64 + b.depth[1] as f64).ln_1p(),
            b.response[0],b.response[1],b.response[2]]
    }
    pub fn print(&mut self, at: u64, side: usize, price: i64, lots: i64, ordered: bool) {
        if side > 1 || at < self.last.at || lots < 0 || price <= 0 {
            self.interrupt(if at < self.last.at { "clock" } else { "print" });
            return;
        }
        if lots == 0 {
            return;
        }
        if ordered && self.last.at!=0 && price==self.last.price[side] {
            self.touch_service[side]=self.touch_service[side].saturating_add(lots);
        }
        self.timeline.print(at,side,price,lots,ordered);
        let mid = self.last.mid();
        for a in Arc::make_mut(&mut self.active) {
            a.advance(at, &self.last);
            a.print(at, side, price, lots as f64, mid, ordered)
        }
    }
    // Measure age in complete exposures. FIFO by completion time lets
    // H+R short labels evict all earlier slow labels before the next one
    // can mature. This ordering reads only clocks and basis compatibility.
    // Cross products fit u128. Retain original order among survivors.
    fn eviction_index(&self, now: u64) -> Option<usize> {
        let mut victim: Option<(usize,u128,u128)> = None;
        for (i,row) in self.samples.iter().enumerate() {
            if !row.projected { return Some(i); }
            let age = u128::from(now.saturating_sub(row.start.at));
            let span = u128::from(row.h.saturating_add(row.release_ns));
            if victim.is_none_or(|(_,a,t)| age * t > a * span) {
                victim = Some((i,age,span));
            }
        }
        victim.map(|v| v.0)
    }

    #[cfg(test)]
    pub fn observe(&mut self, b: BookCut, origin: Option<(u64,u64,u64)>,
        memory: Vec<Vec<f64>>, law: &super::model::MarketLaw,
        quantity: impl Fn(usize,i64) -> Option<i64>) {
        self.observe_clocks(b,origin.map(|t| (t,None)),memory,law,0,quantity);
    }
    pub(crate) fn observe_clocks(
        &mut self,
        mut b: BookCut,
        origin: Option<((u64, u64, u64),Option<[u64;3]>)>,
        origin_memory: Vec<Vec<f64>>,
        law: &super::model::MarketLaw,
        inventory: i64,
        quantity: impl Fn(usize, i64) -> Option<i64>,
    ) {
        if b.at == 0 || b.at <= self.last.at {
            return self.interrupt("clock");
        }
        if b.price[0] <= 0 || b.price[1] <= b.price[0] || b.depth.iter().any(|v| *v <= 0) {
            return self.interrupt("ladder");
        }
        // Causal net replenishment, not an assertion about L2 cancel location.
        // Never infer replenishment across an own-display transition.
        let service=std::mem::take(&mut self.touch_service);
        b.response=[0.;3];
        b.last_move=0.;
        if self.last.at!=0 && self.private_transition_ns.is_none() {
            for side in 0..2 {
                let old=self.last.depth[side] as f64;
                let consumed=service[side] as f64;
                let direction=sign(side) as f64;
                let delta=direction*(b.price[side]-self.last.price[side]) as f64;
                if delta>0. {continue;}
                let left=if delta<0. {0.} else {b.depth[side] as f64};
                let absorbed=if delta<0. {0.} else {(left+consumed-old).clamp(0.,consumed)};
                b.response[0]+=direction*absorbed/(old+consumed);
                b.response[1]-=direction*(old-left).max(0.)/old;
            }
            let movement=b.mid()-self.last.mid();
            if movement*self.last.last_move<0. {
                b.response[2]=movement.signum()*movement.abs().min(self.last.last_move.abs()).ln_1p();
            }
            b.last_move=if movement==0. {self.last.last_move} else {movement};
        }
        self.private_transition_ns = None;
        // Freeze the same observed quantities for all interval queries.
        // Many origins and several offsets can refer to the same price.
        // Retain the observed absence of coverage too, for this cut only.
        let mut seen = std::collections::BTreeMap::new();
        let mut at_price = |side, px| *seen.entry((side, px)).or_insert_with(|| quantity(side, px));
        let mut active = std::mem::take(&mut self.active);
        let starts = Arc::make_mut(&mut active);
        starts.retain_mut(|a| {
            a.advance(b.at, &self.last);
            a.depth(b.at, &mut at_price);
            if a.last.at != 0 {
                // Charge the retained allocation. A Vec clone discards the
                // spare capacity of the incoming market memory.
                let row = Arc::new(a.clone());
                let bytes = row.bytes();
                if bytes > HISTORY_BYTES || (!row.projected && self.retained_bytes + bytes > HISTORY_BYTES) {
                    self.dropped = self.dropped.saturating_add(1);
                    self.skipped_capacity = self.skipped_capacity.saturating_add(1);
                    return false;
                }
                // Incompatible origins always leave first, in insertion order.
                // A projection change can strand many of them in the same cut.
                if self.unprojected > 1 && self.retained_bytes + bytes > HISTORY_BYTES {
                    let mut remaining = self.retained_bytes;
                    let mut removed = 0;
                    Arc::make_mut(&mut self.samples).retain(|old| {
                        if old.projected || remaining + bytes <= HISTORY_BYTES { return true; }
                        remaining = remaining.saturating_sub(old.bytes());
                        removed += 1;
                        false
                    });
                    self.retained_bytes = remaining;
                    self.unprojected -= removed;
                }
                while self.retained_bytes + bytes > HISTORY_BYTES {
                    let Some(index) = self.eviction_index(b.at) else { break };
                    let old = Arc::make_mut(&mut self.samples).remove(index);
                    self.retained_bytes = self.retained_bytes.saturating_sub(old.bytes());
                    self.unprojected -= usize::from(!old.projected);
                }
                self.retained_bytes += bytes;
                self.unprojected += usize::from(!a.projected);
                if row.projected { Arc::make_mut(&mut self.scale).learn(&row); }
                Arc::make_mut(&mut self.samples).push(row);
                self.matured = self.matured.saturating_add(1);
                return false;
            }
            true
        });
        // A missing forecast prevents opening a new observation. It cannot
        // erase previously frozen paths when the L2 observation itself is sound.
        let Some(((h, lag, release_ns),queue)) = origin.filter(|&((h, lag, release),_)| {
            h > lag && release > lag && h.checked_add(release).is_some()
                && b.qr.iter().all(|v| v.is_finite())
        }) else {
            self.timeline.frame(&b,seen);
            self.active = active;
            self.last = b;
            return;
        };
        // Keep an index of the latest distinct clock requested BEFORE this
        // path began. Never infer a missing endpoint from a later outcome.
        let requested = [lag,h,release_ns];
        if self.recent_clocks != Some(requested) {
            self.indexed_clocks = self.recent_clocks.replace(requested);
        }
        // The active list contains only intervals whose terminal cut is
        // strictly in the future. A matching interval already covers this
        // label. Allocate the next slot to a different exposure instead of
        // letting near-identical, overlapping starts evict disjoint history.
        // Selection reads only origin data, never the unfinished outcome.
        let covered = |[l,t,r]: [u64;3]| starts.iter().rev().any(|a| {
            a.projected && mismatch(a, &b, t, l, r).is_none()
        });
        let full = starts.len() >= ORIGINS;
        let primary = !full && !covered(requested);
        // Queue service can change while the packet clock is unchanged.
        // Freeze a newly requested queue at this book. Never backdate its
        // state to the already active packet or add a duplicate packet.
        // A single physical origin owns a single accumulator. Other
        // horizons are views on the same indexed events, not extra rows.
        let extra = if primary || full { None } else {
            queue.filter(|&c| c != requested && !covered(c))
                .or_else(|| self.indexed_clocks.filter(|&c| c != requested && Some(c) != queue && !covered(c)))
        };
        if full {
            self.skipped_capacity = self.skipped_capacity.saturating_add(1);
        } else if !primary && extra.is_none() {
            self.skipped_spacing = self.skipped_spacing.saturating_add(1);
        } else {
            let x = Self::coordinates(&b);
            let mut sample = Sample {
                service: Some(Default::default()),
                exits: Default::default(),
                start: b.origin(),
                end: Default::default(),
                last: Default::default(),
                leg: Default::default(),
                release: Default::default(),
                x,
                origin_memory: Arc::new(origin_memory),
                origin_basis: self.origin_basis,
                projected: true,
                h,
                release_ns,
                lag,
                arrival_mid: 0.,
                arrival: [false; 2],
                midpoint: [false; 2],
                exit_arrival: false,
            };
            // Select the horizon before reading any level. A longer service
            // horizon changes both the reachable boundary and the inventory
            // reference. Reusing packet slots would freeze depth at a different price.
            if let Some(clock) = extra {
                let Some((mut other,flow)) = self.timeline.law.as_deref()
                    .filter(|_| self.bound_to(law))
                    .and_then(|projection| sample.alternate(projection,clock).ok()) else {
                    self.timeline.frame(&b,seen);
                    self.active = active;
                    self.last = b;
                    return;
                };
                let mut projected = b.clone();
                projected.bind_structure(flow,inventory);
                other.start.structure = projected.structure;
                sample = other;
                self.additional_labels = self.additional_labels.saturating_add(1);
            }
            sample.depth(b.at, &mut at_price);
            sample.advance(b.at, &b);
            starts.push(sample);
            self.started = self.started.saturating_add(1);
        }
        self.timeline.frame(&b,seen);
        self.active = active;
        self.last = b;
    }
    #[cfg(test)]
    fn window(&self, b: BookCut, h: u64, lag: u64, release_ns: u64, excluded: &mut [usize; 5]) -> Result<Query, &'static str> {
        let x = Self::coordinates(&b);
        self.window_at(b, h, lag, release_ns, excluded, x, None, None, &mut usize::MAX.clone())
    }
    #[cfg(test)]
    pub(super) fn supported_clocks(&self, b: &BookCut, packet: [u64;3], target: [u64;3],
        eligible: impl Fn(u64,u64)->bool) -> Vec<[u64;3]> {
        self.census(b, packet[0]).supported_clocks(packet, target, eligible)
    }
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn window_at(&self, b: BookCut, h: u64, lag: u64, release_ns: u64, excluded: &mut [usize; 5], x: X, opening: Option<&mut super::select::OpeningEvidence>, deadline: Option<std::time::Instant>,
        work: &mut dyn super::inventory::SolverWork) -> Result<Query, &'static str> {
        let census = self.census(&b, lag);
        let query = census.window(b, h, release_ns, excluded, x, deadline, work)?;
        if let Some(audit) = opening { census.observe_labels(audit); }
        Ok(query)
    }
    /// Classify every projected origin once for a decision cut. `b` supplies
    /// the touch, spread and working prices that all of the cut's clock
    /// candidates share.
    pub(super) fn census(&self, b: &BookCut, lag: u64) -> Census<'_> {
        self.timeline.release_aligned();
        let spread = b.price[1] - b.price[0];
        let extent = self.timeline.extent();
        let class = |row: &Sample| {
            let same = row.start.price[1] - row.start.price[0] == spread;
            Class {
                at: row.start.at, h: row.h, release: row.release_ns, lag: row.lag == lag, spread: same,
                taped: same && extent.is_some_and(|(front, _)| front <= row.start.at),
            }
        };
        Census {
            surface: self,
            lag,
            back: extent.map(|(_, back)| back),
            matured: self.samples.iter().enumerate().filter(|(_, row)| row.projected)
                .map(|(i, row)| (i, class(row))).collect(),
            active: self.active.iter().enumerate().filter(|(_, row)| row.projected)
                .map(|(i, row)| (i, class(row))).collect(),
        }
    }
}

/// What one origin offers a decision cut whatever clocks are asked for.
#[derive(Clone, Copy)]
struct Class {
    at: u64,
    h: u64,
    release: u64,
    /// Frozen with the cut's placement lag.
    lag: bool,
    /// Frozen at the cut's spread.
    spread: bool,
    /// The event tape reaches back to this origin at the cut's spread under
    /// a bound law. Whether it also reaches the end depends on the clocks.
    taped: bool,
}

/// The projected origins of one decision cut, classified once by memory
/// basis, spread, placement lag and tape coverage. The clock domain and
/// every candidate window read this index. A stored path is opened only when
/// its clocks can match, and the tape only for an interval it covers.
pub(super) struct Census<'a> {
    surface: &'a Surface,
    lag: u64,
    /// Last event time of the tape, when a law is bound and events are held.
    back: Option<u64>,
    /// Matured paths in storage order, then unfinished origins.
    matured: Vec<(usize, Class)>,
    active: Vec<(usize, Class)>,
}

impl Census<'_> {
    // The same answer as Timeline::covers, from the classified origin.
    fn covers(&self, class: &Class, [l, h, x]: [u64; 3]) -> bool {
        l > 0 && h > l && x > l && class.taped
            && h.checked_add(x).and_then(|span| class.at.checked_add(span))
                .is_some_and(|end| self.back.is_some_and(|back| back >= end))
    }
    /// Why no matured sample offers this cut a clock, in the order
    /// `supported_clocks` filters them: memory basis, spread, placement lag,
    /// then hold and release spans.
    pub(super) fn unsupported_reason(&self) -> &'static str {
        if self.matured.is_empty() { return "Unknown: path memory basis mismatch"; }
        let same_spread = self.matured.iter().any(|(_, class)| class.spread);
        let same_lag = self.matured.iter().any(|(_, class)| class.spread && class.lag);
        if !same_spread { "Unknown: path spread mismatch" }
        else if !same_lag { "Unknown: path placement lag mismatch" }
        else { "Unknown: path horizon mismatch" }
    }
    /// Unweighted touch service of the exact packet and queue labels.
    pub(super) fn observe_labels(&self, audit: &mut super::select::OpeningEvidence) {
        for (index, class) in &self.matured {
            if class.lag && class.spread { audit.observe_label(&self.surface.samples[*index]); }
        }
    }
    // Order by distance before accessing outcomes. The packet belongs
    // to the ordinary domain only when it is itself the target.
    pub(super) fn supported_clocks(&self, packet: [u64;3], target: [u64;3],
        eligible: impl Fn(u64,u64)->bool) -> Vec<[u64;3]> {
        let [lag,min_h,min_r] = packet;
        let mut clocks = Vec::new();
        // A different lag requires the actual interval tape. Reject
        // impossible spans before computing Hawkes integrals or cloning
        // candidate diagnostics. No realized outcome enters this filter.
        let oldest = self.matured.iter().chain(&self.active).map(|(_, class)| class)
            .filter(|class| self.covers(class, packet)).min_by_key(|class| class.at);
        let covered = |key| oldest.is_some_and(|class| self.covers(class, key));
        let eligible_key = |key: [u64;3]| {
            let [l,h,r] = key;
            (key != packet || target == packet) && l == lag && h >= min_h && r >= min_r && eligible(h,r)
        };
        if eligible_key(target) && covered(target) { clocks.push(target); }
        // Many paths share one label: decide each label once.
        let mut refused = Vec::new();
        for (_, class) in self.matured.iter().filter(|(_, class)| class.spread) {
            let key = [lag,class.h,class.release];
            if clocks.contains(&key) || refused.contains(&(key, class.lag)) { continue; }
            if (class.lag || covered(key)) && eligible_key(key) { clocks.push(key); }
            else { refused.push((key, class.lag)); }
        }
        // Completed labels need not contain the nearest observable span.
        // The oldest projected start with continuous packet coverage has
        // the most usable history. For each H keep the longest covered
        // R up to target. A shorter R cannot improve the packet integral
        // at the same H. Changing H changes excitation at release, so a
        // single greedy descent by total duration can miss valid pairs.
        if min_h > 0 && min_r > 0 && target != packet && target[0] == lag && target[1] >= min_h && target[2] >= min_r
            && let Some(origin) = oldest
        {
            // Increasing H can only reduce available R. Both clocks are
            // dyadic, so this visits at most one pass over each axis.
            let mut h = min_h;
            let mut r = target[2];
            while h <= target[1] {
                while r >= min_r && !(eligible(h,r) && self.covers(origin,[lag,h,r])) {
                    r /= 2;
                }
                if r < min_r { break; }
                let key = [lag,h,r];
                if key != packet && key != target { clocks.push(key); }
                let Some(next) = h.checked_mul(2) else { break };
                h = next;
            }
        }
        let distance = |x:u64,y:u64| x.ilog2().abs_diff(y.ilog2());
        clocks.sort_unstable_by_key(|&[_,h,r]| (distance(h,target[1])+distance(r,target[2]),h,r));
        clocks.dedup();
        clocks
    }

    /// The joint empirical law of one clock candidate. `b` is the census cut
    /// with this candidate's structure, coordinates and command prefixes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn window(&self, mut b: BookCut, h: u64, release_ns: u64, excluded: &mut [usize; 5], x: X,
        deadline: Option<std::time::Instant>, work: &mut dyn super::inventory::SolverWork) -> Result<Query, &'static str> {
        let surface = self.surface;
        let lag = self.lag;
        // The wall deadline is read on the budget's amortised schedule, here
        // and as each tape block is charged, never once per stored path.
        work.charge(surface.len()+surface.active.len()).map_err(|_| timeline::refusal(deadline))?;
        let mut rows = Vec::with_capacity(self.matured.len()+self.active.len());
        *excluded = [0; 5];
        let mut minimum = f64::INFINITY;
        let mut invalid_distance = false;
        // Membership depends on the common observation, never on whether
        // a different command has a prefix. Use one joint law for all legs.
        let resting = b.resting;
        b.resting = [false; 2];
        let mut origins = std::collections::BTreeSet::new();
        // Only a path read exactly as it was frozen scores its own intent.
        let mut native_rows = std::collections::BTreeSet::new();
        let (mut rebuilt,mut duplicate)=(0,0);
        let key = [lag, h, release_ns];
        let needs_prefix = resting.contains(&true);
        // A bad distance invalidates the law, but finish counting exclusions.
        let mut accumulate = |view: Arc<Sample>| {
            if invalid_distance { return; }
            let distance = surface.scale.distance(&x, &view.x);
            if !distance.is_finite() || distance < 0. {
                invalid_distance = true;
                return;
            }
            minimum = minimum.min(distance);
            rows.push((view, distance));
        };
        for &(index, class) in &self.matured {
            if origins.contains(&class.at) { duplicate+=1; continue; }
            let row = &surface.samples[index];
            // The classified fields decide in the order of `mismatch`. Only
            // a path frozen with these clocks, lag and spread is read for
            // its working offsets.
            let native = if class.h != h { Some(0) }
                else if class.release != release_ns { Some(1) }
                else if !class.lag { Some(2) }
                else if !class.spread { Some(3) }
                else { mismatch(row, &b, h, lag, release_ns) };
            let covered = self.covers(&class, key);
            // Align frozen levels by side and physical offset, including
            // working orders that occupied a different slot at the origin.
            let direct = native.is_none() || native == Some(4);
            let prefix_missing = direct && needs_prefix && missing_prefix(row, &b, lag);
            let mut moves = [[None; GRID]; 2];
            let mut moved = false;
            let mut missing = false;
            // Older origins can outlive the raw timeline. Keep their complete
            // service evidence in the common law. The intersection below
            // disables only commands whose prefix could not be recovered.
            let rebuild_prefix = prefix_missing && covered;
            if direct && !rebuild_prefix {
                for side in 0..2 {
                    for k in BASE..b.anchors(side) {
                        if !b.needs_structure(side,k) { continue; }
                        if k < row.start.anchors(side) && b.same_anchor(&row.start,side,k) { continue; }
                        let offset = b.px(side,k)-b.price[side];
                        match (0..row.start.anchors(side)).find(|&j|
                            row.start.px(side,j)-row.start.price[side] == offset)
                        {
                            Some(j) => { moves[side][k] = Some(j); moved = true; }
                            None => missing = true,
                        }
                    }
                }
            }
            let view = if !direct || missing || rebuild_prefix || row.service.is_none() {
                // A path the tape does not cover at these clocks has no
                // interval, whatever prices are asked for: no tape is read.
                let view = if covered { surface.timeline.interval(row,&b,key,deadline,work)? } else { None };
                let Some(view) = view else {
                    // Never substitute a stale command prefix or a partially
                    // remapped grid for a failed reconstruction.
                    if direct && covered {
                        return Err("Unknown: conditional service reconstruction");
                    }
                    excluded[native.unwrap_or(if prefix_missing { 2 } else { 4 })] += 1;
                    continue;
                };
                view
            } else if moved {
                surface.timeline.aligned(row, &b, || {
                    let mut dst = row.as_ref().clone();
                    for side in 0..2 {
                        for k in BASE..b.anchors(side) {
                            let Some(j) = moves[side][k] else { continue };
                            dst.leg[side][k] = row.leg[side][j];
                            if k == GRID-1 { dst.start.working[side] = Some(row.start.px(side,j)); }
                            else { dst.start.structure[side][k-BASE] = b.structure[side][k-BASE]; }
                        }
                    }
                    dst
                })
            } else {
                row.clone()
            };
            let unchanged = Arc::ptr_eq(&view, row);
            let cause = if unchanged { native } else { mismatch(&view,&b,h,lag,release_ns) };
            if let Some(cause) = cause {
                excluded[cause] += 1;
                continue;
            }
            origins.insert(view.start.at);
            rebuilt += u64::from(!unchanged);
            if unchanged { native_rows.insert(view.start.at); }
            accumulate(view);
        }
        // An unfinished source is never itself an outcome. Read only
        // the requested interval from the event tape, including its end
        // witness. No unfinished accumulator or future label is reused.
        for &(index, class) in &self.active {
            if origins.contains(&class.at) { duplicate += 1; continue; }
            if !self.covers(&class, key) { continue; }
            let Some(view) = surface.timeline.interval(&surface.active[index],&b,key,deadline,work)?
                else { continue };
            if let Some(cause) = mismatch(&view,&b,h,lag,release_ns) {
                excluded[cause] += 1;
                continue;
            }
            origins.insert(view.start.at);
            rebuilt += 1;
            accumulate(view);
        }
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return Err("Unknown: conditional execution deadline");
        }
        if invalid_distance { return Err("Unknown: path kernel mass"); }
        if surface.len() == 0 && rows.is_empty() { return Err("Unknown: path sample immature"); }
        if rows.len() + excluded.iter().sum::<usize>() == 0 { return Err("Unknown: path memory basis mismatch"); }
        if rows.len() + excluded[3] + excluded[4] == 0 { return Err("Unknown: path horizon mismatch"); }
        if rows.len() + excluded[4] == 0 { return Err("Unknown: path spread mismatch"); }
        if rows.is_empty() { return Err("Unknown: path working price mismatch"); }
        // Subtract the minimum distance before exponentiating. This
        // preserves ratios even when every unshifted weight underflows.
        rows.retain_mut(|(_, weight)| {
            *weight = (-0.5 * (*weight - minimum)).exp();
            *weight > 0.
        });
        // Completion order differs from start order across clock labels.
        // Views now have a common span, so sort once before the linear sweep.
        if !rows.is_sorted_by_key(|(r,_)| r.start.at) {
            rows.sort_unstable_by_key(|(r,_)| r.start.at);
        }
        let total = PathSupport::discount_overlap(&mut rows)?;
        if !total.is_finite() || total <= 0. {
            return Err("Unknown: path kernel mass");
        }
        rows.retain_mut(|(_, weight)| {
            *weight /= total;
            *weight > 0.
        });
        if !(1..=MAX_ROWS).contains(&rows.len()) {
            return Err("Unknown: path kernel support");
        }
        // One joint empirical measure. Physical service and private
        // calibration determine fills. Price error cannot tilt fill odds.
        b.resting = resting;
        if resting.contains(&true) {
            // A missing boundary disables only the operation consuming it.
            b.cancel = b.cancel.filter(|&t| t == lag || rows.iter().all(|(row,_)|
                row.start.cancel == Some(t) || row.start.amend == Some(t)));
            b.amend = b.amend.filter(|&t| t == lag || rows.iter().all(|(row,_)|
                row.start.amend == Some(t)));
        }
        let support = PathSupport::measure(&rows)?;
        let prospects = rows.iter().map(|(row,_)| native_rows.contains(&row.start.at)
            .then(|| surface.prospects.pending(row.start.at))).collect();
        let mut data = Vec::new();
        data.try_reserve_exact(rows.len()).map_err(|_| "Unknown: calibration allocation")?;
        data.resize(rows.len(), (0, [(0.,0.);2], 0.));
        Ok(Query {
            protection_ns: None,
            pending_amend_remaining: [0; 2],
            refill: None,
            association: [0.;9],
            incomplete: Default::default(),
            calibration: std::cell::RefCell::new(data),
            rebuilt,duplicate,deadline:None,
            service: Default::default(),
            support,
            depth: Vec::new(),
            initial: 0.,
            b,
            rows,
            prospects,
            ledger: surface.prospects.clone(),
            scored: Default::default(),
        })
    }
}
#[derive(Debug,Clone,Copy,Default)]
struct Renewal {
    fresh: [QueueTail;2],
    entry: [Option<i64>;2],
    post_probability: Option<f64>,
    tails: [QueueTail;2],
    mark_loss: [f64;2],
    volume: [f64;2],
    expected: [f64;2],
    ineligible: [bool;2],
}
// Approximate compound count law. The conditional count uses Hawkes
// integrated intensity as Poisson mean. Preserve zero exactly and use
// a shifted lognormal quadrature for the positive compound quantity.
#[derive(Clone,Copy)]
struct TradeSize { mean: f64, second: f64 }
impl Default for TradeSize {
    fn default() -> Self { Self {mean:1.,second:1.} }
}
impl TradeSize {
    fn from_marks(law: &crate::joint::hawkes::MarkLaw) -> crate::Result<Self> {
        let mean = law.mean_lots()?;
        let mut second = 0.;
        for bin in &law.bins {
            let (a,b) = (bin.lower as f64,bin.upper as f64);
            second += bin.probability * (((a+b)*0.5).powi(2) + ((b-a+1.).powi(2)-1.)/12.);
        }
        if law.tail_probability > 0. {
            let p = law.tail_success;
            second += law.tail_probability * ((law.tail_start as f64+(1.-p)/p).powi(2)+(1.-p)/(p*p));
        }
        if !second.is_finite() || second <= 0. { return Err("Unknown: trade mark second moment".into()); }
        Ok(Self {mean,second})
    }
    fn nodes(self, mu:f64) -> Result<ServiceNodes, &'static str> {
        if mu == 0. { return Ok(ServiceNodes::default()); }
        let intensity = mu/self.mean;
        let positive = -(-intensity).exp_m1();
        let mean = mu/positive;
        let excess = (mean-1.).max(0.);
        let variance = (intensity*self.second/positive - mean*mean*(-intensity).exp()).max(0.);
        let sigma = if excess > 0. { (variance/(excess*excess)).ln_1p().sqrt() } else { 0. };
        if !sigma.is_finite() || !mean.is_finite() { return Err("Unknown: conditional service dispersion"); }
        // Five normal quadrature nodes. Normalize the excess mean before
        // integer interpolation. Coalesce duplicate censored fills.
        let a = (5.+10_f64.sqrt()).sqrt();
        let b = (5.-10_f64.sqrt()).sqrt();
        let u = (7.-2.*10_f64.sqrt())/60.;
        let v = (7.+2.*10_f64.sqrt())/60.;
        let nodes = [(-a,u),(-b,v),(0.,8./15.),(b,v),(a,u)]
            .map(|(x,w)|(((x-a)*sigma).exp(),w));
        let norm = nodes.iter().map(|(z,w)| z*w).sum::<f64>();
        // The Gaussian nodes are ordered, but their integer interpolation
        // need not be: 1.2 and 1.6 both emit 1 then 2. Merge on the
        // service axis once, before any rank or quantity is projected.
        let mut law = ServiceNodes::default();
        let mut len = 0usize;
        for (z,w) in nodes {
            let available = 1. + excess * (z / norm);
            if !available.is_finite() { return Err("Unknown: conditional service dispersion"); }
            let fraction = available.fract();
            for (lots,share) in [(available.floor(),1.-fraction),(available.ceil(),fraction)] {
                let probability = positive * w * share;
                if probability == 0. { continue; }
                // Only the preceding ceiling can exceed this floor.
                let i = if len > 0 && law.0[len-1].0 > lots { len-1 } else { len };
                if i > 0 && law.0[i-1].0 == lots {
                    law.0[i-1].1 += probability;
                } else {
                    if i < len { law.0[len] = law.0[i]; }
                    law.0[i] = (lots, probability);
                    len += 1;
                }
            }
        }
        Ok(law)
    }
}

// Five quadrature nodes, each supported on at most two adjacent integers.
// PathDepth owns one fixed-size cache per path, side and phase, charged in SCRATCH_BYTES.
#[derive(Default,Clone,Copy)]
struct ServiceNodes([(f64,f64);10]);
impl ServiceNodes {
    // A zero own fill can still advance the surviving order. Merge only
    // states with the same fill AND the same next rank. The reference
    // probability is one minus the mass of the returned transitions.
    fn transitions<T: Copy + PartialEq>(&self, project: impl Fn(f64) -> T) -> [(T,f64);10] {
        let reference = project(0.);
        let mut out = [(reference,0.);10];
        let mut len = 0;
        for &(lots,probability) in &self.0 {
            if probability == 0. { break; }
            let state = project(lots);
            if state == reference { continue; }
            if len == 0 || out[len-1].0 != state {
                out[len].0 = state;
                len += 1;
            }
            out[len-1].1 += probability;
        }
        out
    }
}

#[derive(Default)]
struct PathDepth {
    // Per-path node count. Flush once per valuation to avoid a clock
    // read at every service node. Hits reuse values without node charges.
    evaluated_nodes: std::cell::Cell<usize>,
    nonconvex: [bool;2],
    // Per path and per query. Separate fresh and inherited exit laws so
    // interleaved one- and two-sided proposals cannot evict each other.
    release_values: [std::cell::Cell<Option<ReleaseValue>>; 2],
    // Same physical path without any orders through H. Independent of rank.
    inventory_value: std::cell::Cell<Option<(ReleaseKey, Value)>>,
    // One query owns these cells. Only aligned, identified Post entries
    // are cached. Amend, cancel and incumbent ranks use their own clocks.
    post_service: [[std::cell::Cell<Option<(f64, f64)>>; GRID]; 2],
    sizes: [TradeSize;2],
    nodes: [[std::cell::Cell<Option<(f64,ServiceNodes)>>;2];3],
    renewal: Option<Renewal>,
    fresh_limits: [(i64,i64);2],
    renewal_limits: [(i64,i64);2],
    // A bad translated quote is local to that side and execution.
    reverse_unpriced: [bool; 2],
    exit: [Vec<SweepPoint>; 2],
}

#[derive(Default,Clone,Copy)]
struct SweepPoint {
    lots: f64,
    cost: f64,
    marginal: f64,
}
impl PathDepth {
    fn metered<T>(&self, work: &mut dyn super::inventory::SolverWork,
        eval: impl FnOnce() -> Result<T, &'static str>) -> Result<T, &'static str> {
        self.evaluated_nodes.set(0);
        let value = eval();
        let n = self.evaluated_nodes.replace(0);
        if n != 0 { work.charge(n).map_err(|_| "Unknown: release work budget")?; }
        value
    }

    fn service_nodes(&self, phase:usize, side:usize, mu:f64) -> Result<ServiceNodes,&'static str> {
        let slot = &self.nodes[phase][side];
        if let Some((key,value)) = slot.get() && key == mu { return Ok(value); }
        let value = self.sizes[side].nodes(mu)?;
        slot.set(Some((mu,value)));
        Ok(value)
    }

    fn can_post(&self, side: usize, lots: f64) -> bool {
        let (min,max) = self.fresh_limits[side];
        lots >= min as f64 && lots <= max as f64
    }
    fn push(&mut self, side: usize, size: i64, marginal: f64) {
        let ladder = &mut self.exit[side];
        let prev = ladder.last().copied().unwrap_or_default();
        let size = size as f64;
        self.nonconvex[side] |= prev.lots > 0. && prev.marginal > marginal;
        ladder.push(SweepPoint {
            lots: prev.lots + size,
            cost: prev.cost + size*marginal,
            marginal,
        });
    }
    fn sweep(&self, side: usize, lots: f64) -> Option<f64> {
        let ladder = &self.exit[side];
        let i = ladder.partition_point(|point| point.lots < lots);
        let last = ladder.get(i)?;
        let prev = if i == 0 { SweepPoint::default() } else { ladder[i-1] };
        let rest = lots - prev.lots;
        Some(prev.cost + rest*last.marginal)
    }
}
pub const SCRATCH_BYTES: usize = std::mem::size_of::<PathSupport>() + MAX_ROWS * (256 + std::mem::size_of::<PathDepth>())
    + GRID
        * GRID
        * 8
        * (std::mem::size_of::<[Option<Action>; 2]>() + 2 * std::mem::size_of::<(Action, Option<(bool,f64)>)>());
// Proposal-only liquidation pressure in lot-ticks. Credit at most the
// observed FIFO capacity and the projected mean service behind that rank.
// Do not use an unsupported path subset to infer a marginal cost.
impl Sample {
    // Walk each exit ladder once for current, post-bid and post-ask inventory.
    // A shallow book may still cover the smaller of two residuals.
    fn residual_pressures(&self, inventory: [Option<i64>; 3], service: [f64; 2],
        work: &mut dyn super::inventory::SolverWork) -> crate::Result<[Option<f64>; 3]> {
        let mut out = inventory.map(|q| (q == Some(0)).then_some(0.));
        for reverse in 0..2 {
            let mut left = inventory.map(|q| match q {
                Some(n) if usize::from(n > 0) == reverse => n.unsigned_abs() as f64,
                _ => 0.,
            });
            let r = &self.release[reverse];
            if left == [0.; 3] || !r.identified() { continue; }
            if let Some(rank) = r.queue {
                let reached = r.late.at + r.late.through;
                if reached > 0. {
                    if !(r.volume[0] >= reached && service[reverse].is_finite()) { continue; }
                    let projected = service[reverse] * (reached / r.volume[0]);
                    let ahead = (rank as f64).min(r.late.consumed());
                    let capacity = (projected - ahead).max(0.).min(r.late.fill(rank as f64));
                    for (i,n) in left.iter_mut().enumerate() {
                        if *n <= 0. { continue; }
                        *n -= capacity.min(*n);
                        if *n == 0. { out[i] = Some(0.); }
                    }
                }
            }
            let exit = 1 - reverse;
            let mut cost = [0.; 3];
            for &(px,n) in self.last.levels[exit].iter() {
                if left == [0.; 3] { break; }
                work.charge(1)?;
                if px <= 0 || n <= 0 { break; }
                let spread = (self.last.mid() - px as f64) * sign(exit) as f64;
                for i in 0..3 {
                    if left[i] == 0. { continue; }
                    let used = left[i].min(n as f64);
                    cost[i] += used * spread;
                    left[i] -= used;
                    if left[i] == 0. { out[i] = Some(cost[i]); }
                }
            }
        }
        Ok(out)
    }
}

/// Diagnostics of the conditional path weights before command outcomes.
struct PathSupport {
    path_ess: f64,
    max_weight: f64,
    moves: [f64;3],
    variance: [f64;3],
}
impl PathSupport {
    // Partition each elapsed nanosecond equally among the windows covering
    // it. For identical kernels the total raw mass is union length / span.
    // Equal spans imply identical start and end ordering.
    fn discount_overlap(rows: &mut [(Arc<Sample>, f64)]) -> Result<f64, &'static str> {
        let first = &rows.first().ok_or("Unknown: empty path support")?.0;
        let span = first.h.checked_add(first.release_ns).filter(|&v| v > 0)
            .ok_or("Unknown: path horizon overflow")?;
        if rows.len() > MAX_ROWS { return Err("Unknown: path kernel support"); }
        let mut prefix = [0.; MAX_ROWS];
        let (mut left,mut right,mut previous) = (0,0,first.start.at);
        let (mut integral,mut total) = (0.,0.);
        while left < rows.len() {
            let end = rows[left].0.start.at.checked_add(span).ok_or("Unknown: path end overflow")?;
            let start = rows.get(right).map_or(u64::MAX, |(r,_)| r.start.at);
            let next = start.min(end);
            if right > left {
                integral += (next - previous) as f64 / span as f64 / (right-left) as f64;
            }
            previous = next;
            if start < end {
                prefix[right] = integral;
                right += 1;
            } else {
                let share = integral - prefix[left];
                if share <= 0. { return Err("Unknown: path overlap mass"); }
                rows[left].1 *= share;
                total += rows[left].1;
                left += 1;
                if left == right { integral = 0.; }
            }
        }
        Ok(total)
    }

    fn measure(rows: &[(Arc<Sample>, f64)]) -> Result<Self, &'static str> {
        let first = &rows.first().ok_or("Unknown: empty path support")?.0;
        let span = first.h.checked_add(first.release_ns).filter(|&v| v > 0)
            .ok_or("Unknown: path horizon overflow")?;
        // Integral of squared mass on overlapping exposure intervals,
        // divided by common span. One sweep of sorted starts and ends.
        let (mut previous, mut left, mut active) = (first.start.at, 0usize, 0_f64);
        let (mut mass, mut mean, mut variance) = (0., [0.;3], [0.;3]);
        let (mut sq, mut max_weight, mut moves) = (0., 0_f64, [0.;3]);
        for (i, (row, weight)) in rows.iter().enumerate() {
            let weight = *weight;
            if row.start.at < previous || i >= MAX_ROWS || !weight.is_finite() || weight <= 0. {
                return Err("Unknown: path order or mass");
            }
            while left < i {
                let end = rows[left].0.start.at.saturating_add(span);
                if end > row.start.at { break; }
                sq += active * active * ((end - previous) as f64 / span as f64);
                active -= rows[left].1;
                left += 1;
                previous = end;
            }
            if left == i { active = 0.; }
            sq += active * active * ((row.start.at - previous) as f64 / span as f64);
            active += weight;
            previous = row.start.at;
            mass += weight;
            let origin = row.start.mid();
            for (j,px) in [row.arrival_mid,row.end.mid(),row.last.mid()].into_iter().enumerate() {
                let movement = px - origin;
                moves[j] += weight*movement;
                let delta=movement-mean[j];
                mean[j]+=weight/mass*delta;
                variance[j]+=weight*delta*(movement-mean[j]);
            }
            max_weight = max_weight.max(weight);
        }
        for (row, weight) in &rows[left..] {
            let end = row.start.at.checked_add(span).ok_or("Unknown: path end overflow")?;
            sq += active * active * ((end - previous) as f64 / span as f64);
            active -= weight;
            previous = end;
        }
        Ok(Self { path_ess: (1. / sq).clamp(1., rows.len() as f64), max_weight, moves, variance: variance.map(|v|v/mass) })
    }
}

pub struct Query {
    pub(super) association: [f64;9],
    // Capital only. An unconfirmed increase cannot acquire the old FIFO rank.
    pub(super) protection_ns: Option<u64>,
    pub(super) pending_amend_remaining: [i64; 2],
    pub(super) service: [[f64;2];2],
    pub(super) rebuilt: u64,
    pub(super) duplicate: u64,
    pub(super) deadline: Option<std::time::Instant>,
    support: PathSupport,
    depth: Vec<PathDepth>,
    // One workspace per decision. Every calibration overwrites all active rows.
    pub(super) refill: Option<refill::Refill>,
    incomplete: [std::cell::Cell<u64>;2],
    calibration: std::cell::RefCell<Vec<(usize, Fills, f64)>>,
    initial: f64,
    pub b: BookCut,
    rows: Vec<(Arc<Sample>, f64)>,
    // Native matured rows with their frozen intents, the prospective
    // ledger they are read against, and these paths' own values.
    prospects: Vec<Option<Option<prospect::Intent>>>,
    ledger: Arc<prospect::Prospects>,
    scored: std::cell::RefCell<Vec<prospect::Outcome>>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Leg {
    pub k: usize,
    pub n: i64,
}
#[derive(Clone, Copy, Debug)]
pub struct Economics {
    pub wealth: f64,
    pub tick: f64,

    pub inventory: i64,
}
#[derive(Default, Clone, Copy, Debug)]
pub struct Score {
    pub(super) installed: [f64;4],
    pub(super) bounded: bool,
    pub(super) both_sent_gain: f64,
    pub(super) first_side: usize,
    pub(super) second_write: Option<f64>,
    pub(super) inherited_maker: f64,
    pub(super) renewal_gain: f64,
    pub(super) avoided_sweep: f64,
    pub(super) renewal_loss: f64,
    pub(super) renewal_lot_seconds: f64,
    pub(super) reserved_lot_seconds: f64,
    pub(super) release_lot_seconds: f64,
    pub(super) rate: Option<f64>,
    /// Entry spread relative to the decision midpoint, before depth.
    pub entry_spread: f64,
    pub movement: f64,
    /// Fresh Post only. Signed entry edge at service, subsequent move to H
    /// and latency, weighted by the actual partial lots on this path.
    pub service_edge: [f64;2],
    pub service_move: [f64;2],
    pub service_age_ns: [f64;2],
    pub adverse: [[f64;3];2],
    // Lots, signed moves to H and H+R, split at the existing trace midpoint.
    pub timed_response: [[[f64;3];2];2],
    pub unobserved_service: [bool;2],
    pub hold_exposure: f64,
    pub inventory_lot_seconds: f64,
    pub occupied_seconds: f64,
    pub carried: f64,
    pub reverse_maker: f64,
    pub exit_needed: f64,
    pub reverse_fill: f64,
    pub reverse_complete: f64,
    pub signed_mass: [f64;2],
    pub initial_credit: f64,
    pub gain: f64,
    /// Cash in the same units as Economics::wealth, including the
    /// initial immediate-exit benchmark credit in raw and net.
    pub raw_cash: f64,
    pub release_cost: f64,
    pub net_cash: f64,
    pub maker_notional: f64,
    /// Outward rounding of the weighted sum of finite paired utility differences.
    pub arithmetic: Option<Interval>,
    /// Identified range only when rank probabilities lack private information.
    pub rank_range: Option<[f64;2]>,
    pub keep_cash: f64,
    pub stress: f64,
    /// Paired cash at H and after reverse Maker service, before stress.
    pub hold_cash: [f64;2],
    pub hold_gain: f64,
    pub released_cash: [f64;2],
    pub marked_gain: f64,
    pub cumulative: [[f64; 2]; 2],
    pub fills: [f64; 2],
    pub lots: [f64; 2],
    pub lots2: [f64; 2],
    pub mark: [f64; 2],
    pub joint: f64,
    pub outcomes: [f64; 4],
    pub cross: f64,
    pub waiting: f64,
    pub exposure: f64,
    pub remaining: f64,
    pub sensitivity: [[f64; 2]; 2],
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Action {
    pub(super) visible: Option<i64>,
    pub old: Option<(Leg, i64)>,
    pub change: bool,
    pub termination: bool,
    pub cancel_trace: bool,
    pub amend_trace: bool,
    pub(super) amend_ns: Option<u64>,
    pub(super) cancel_ns: Option<u64>,
    pub new: Option<Leg>,
}
impl Action {
    fn bind_depth(mut self, b: &BookCut, side: usize) -> Self {
        self.visible = self.new.and_then(|l| b.visible_depth(side,l.k));
        self
    }
    pub fn post(l: Leg) -> Self {
        Self {
            visible: None,
            old: None,
            change: true,
            new: Some(l),
            termination: false,
            cancel_trace: false,
            amend_trace: false,
            amend_ns: None, cancel_ns: None,
        }
    }
    // State at H only. Do not look at future service to choose whether
    // to keep a queue. A rejected replacement leaves the old generation.
    fn survivor(self, row: &Sample, s: usize, filled: f64) -> Option<(Leg, f64, f64)> {
        if self.change {
            let leg = self.new?;
            let level = &row.leg[s][leg.k];
            let arrival = level.entries[row.slot(self.amend_ns)].conditional(self.visible);
            if let Some(z) = arrival.queue {
                if self.old.is_some_and(|(old, rank)| {
                    row.leg[s][old.k].entries[row.slot(self.amend_ns)].before.fill(rank as f64)
                        >= old.n as f64
                }) { return None; }
                let left = leg.n as f64 - filled;
                let prior = self.old.map_or(0.,|(old,rank)|
                    row.leg[s][old.k].entries[row.slot(self.amend_ns)].before.fill(rank as f64).min(old.n as f64));
                let ahead = if filled>prior {0.} else {
                    (arrival.rank_cap.unwrap_or(f64::INFINITY)
                        .min(z as f64 + arrival.before.at) - level.total.at).max(0.)
                };
                return (left > 0.).then_some((leg, left, level.tail.inherited(ahead,arrival.pending)));
            }
        }
        let (leg, z) = self.old?;
        let level = &row.leg[s][leg.k];
        let left = leg.n as f64 - filled;
        let ahead = if filled > 0. { 0. } else {
            level.tail.inherited(level.total.residual(z as f64),level.pending)
        };
        (left > 0.).then_some((leg, left, ahead))
    }
    fn filled(self, row: &Sample, s: usize) -> (f64, f64) {
        self.at(row, s, 2)
    }
    fn at(self, row: &Sample, s: usize, bin: usize) -> (f64, f64) {
        // A rejected amendment still uses the requested amendment trace.
        // Keep has no command and uses the common observation grid.
        let slot = row.slot(self.amend_ns);
        let prints = |l: &Level| match bin {
            0 => l.entries[slot].before,
            1 => l.entries[slot].mid,
            _ => l.total,
        };
        let mut f = 0.;
        let mut entry = 0.;
        if let Some((leg, z)) = self.old {
            let l = &row.leg[s][leg.k];
            let cancel_prefix = self.cancel_trace && bin < 2;
            let v = if cancel_prefix || self.change && self.new.is_none() && !self.termination {
                row.cancellation(l, self.cancel_ns).expect("cancel clock matched before scoring")
            } else if !self.change || self.new.is_some_and(|n| row.leg[s][n.k].entries[slot].queue.is_none()) {
                prints(l)
            } else { l.entries[slot].before };
            f = v.fill(z as f64).min(leg.n as f64);
            entry = f * (row.start.px(s, leg.k) as f64 - row.start.mid());
        }
        if self.change
            && self.old.is_none_or(|(old, _)| f < old.n as f64)
            && let Some(leg) = self.new
        {
            let l = &row.leg[s][leg.k];
            if l.entries[slot].queue.is_some() {
                let add = l.entries[slot].conditional(self.visible).fill(prints(l)).min((leg.n as f64 - f).max(0.));
                entry += add * (row.start.px(s, leg.k) as f64 - row.start.mid());
                f += add;
            }
        }
        (f, entry)
    }
}
fn utility(c: f64, w: f64) -> f64 {
    let z = c / w;
    if c < 0. { z - z * z * 0.5 } else { z.ln_1p() }
}
/// U(candidate + credit) - U(keep + credit). The common inventory
/// credit cancels from the numerator before rounding either wealth level.
fn utility_gain(candidate: f64, keep: f64, credit: f64, wealth: f64) -> f64 {
    let a = candidate + credit;
    let b = keep + credit;
    let delta = candidate - keep;
    if a >= 0. && b >= 0. {
        // Use the smaller denominator and a nonnegative log1p argument,
        // including when one endpoint is many orders of magnitude larger.
        let base = a.min(b);
        let ratio = if base > wealth {
            (delta.abs() / base) / (1. + wealth / base)
        } else {
            (delta.abs() / wealth) / (1. + base / wealth)
        };
        ratio.ln_1p().copysign(delta)
    } else if a < 0. && b < 0. {
        (delta / wealth) * (1. - 0.5 * (a / wealth) - 0.5 * (b / wealth))
    } else {
        utility(a, wealth) - utility(b, wealth)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct PathCash {
    // Full immediate sweep is the paired anchor. Integrate cash and
    // utility differences separately over actual residual quantities.
    expected_net: f64,
    renewal_gain: f64,
    at_hold: f64,
    after_maker: f64,
    net: f64,
}
#[derive(Clone, Copy, Default)]
pub(super) struct Value {
    anchor: PathCash,
    net: f64,
    marked: f64,
    renewal_gain: f64,
    du: f64,
    dm: f64,
    // A fresh reverse order whose queue rank the path did not observe.
    // The other fields are priced at the last admissible rank.
    open: Option<OpenRank>,
}
// `du` over every admissible rank of one reverse order. The fills and
// the surviving generation identify the order: on one path they leave
// the same inventory behind the same queue, hence the same order at
// every rank.
#[derive(Clone, Copy)]
struct OpenRank {
    fills: Fills,
    exit: ExitOrder,
    du: [f64; 2],
}
impl PartialEq for OpenRank {
    fn eq(&self, other: &Self) -> bool {
        self.fills == other.fills && self.exit.carry == other.exit.carry && self.du == other.du
    }
}
impl Value {
    fn gain_over(self, other: Self, initial: f64, wealth: f64) -> f64 {
        utility_gain(self.anchor.net, other.anchor.net, initial, wealth) + (self.du-other.du)
    }
    // Callers which price one rank only keep the refusal.
    fn exact(self) -> Result<Self, &'static str> {
        if self.open.is_some() { return Err("Unknown: reverse queue coverage"); }
        Ok(self)
    }
    fn du_span(self) -> [f64; 2] {
        self.open.map_or([self.du; 2], |open| open.du)
    }
    // Every value gain_over can take over the admissible ranks. The same
    // order on both sides has the same rank and cancels exactly. Two
    // different orders are bounded separately here: a common level would
    // couple their ranks, and any coupling lies inside the product
    // (Sample::gain_span narrows that case). Rounded addition and
    // subtraction are monotone, so the two corners enclose every rank
    // pair in the arithmetic of gain_over itself.
    fn gain_span(self, other: Self, initial: f64, wealth: f64) -> [f64; 2] {
        if self.open.is_none() && other.open.is_none() || self.open == other.open {
            return [self.gain_over(other, initial, wealth); 2];
        }
        let anchor = utility_gain(self.anchor.net, other.anchor.net, initial, wealth);
        let ([low, high], [least, most]) = (self.du_span(), other.du_span());
        [anchor + (low-most), anchor + (high-least)]
    }
}
fn utility_span([lower, upper]: [f64; 2]) -> Result<Interval, &'static str> {
    Interval::new(lower, upper).map_err(|_| "Unknown: nonfinite paired utility")
}
pub(super) type KeepValue = std::cell::OnceCell<Result<(Value, f64), &'static str>>;
// Fixed at H. Only reverse service, renewal and liquidation vary across
// conditional nodes. This value belongs to one path and one fill pair.
#[derive(Clone, Copy)]
struct HoldCash {
    inventory: f64,
    movement: f64,
    edge: f64,
    gross: f64,
}

// One physical reverse order per path, shared by every conditional
// service node. Posted lots and censored service capacity are distinct.
#[derive(Clone, Copy, Default)]
struct ExitOrder {
    retain_partial: bool,
    carry: Option<(Leg, f64, f64)>,
    prints: Print,
    rank: f64,
    posted: f64,
    price: i64,
    // A fresh order behind an unobserved queue: every effective rank
    // from `rank` to this one is admissible.
    open: Option<f64>,
}
impl ExitOrder {
    fn capacity(self) -> f64 { self.posted.min(self.prints.fill(self.rank)) }
}
#[derive(Clone, Copy)]
struct Residual<'a> {
    capacity: f64,
    ahead: f64,
    rank: f64,
    tail: Option<&'a QueueTail>,
    pending: DepthMinimum,
    depth: f64,
}
impl Residual<'_> {
    // Lots filled in the first release and the rank left for renewal.
    fn project(&self, served: f64) -> (f64, f64) {
        let filled = (served-self.ahead).clamp(0.,self.capacity);
        let remaining = if filled > 0. { 0. } else {
            self.tail.map_or(0., |tail| {
                let rank = self.rank - served.min(self.ahead);
                tail.inherited(rank.max(0.),self.pending).min(self.depth)
                    .min(tail.carry.consumed())
            })
        };
        (filled,remaining)
    }
}

// Settlement is independent of proposal identity once the actual fills
// and surviving reverse generation are fixed. The parent PathDepth binds the
// historical path, depth ladder, renewal law and translated prices.
#[derive(Clone, Copy, PartialEq)]
struct ReleaseKey {
    fills: Fills,
    carry: Option<(Leg, f64, f64)>,
    inventory: i64,
    tick: f64,
    wealth: f64,
    initial: f64,
    service: [[f64; 2]; 2],
}
#[derive(Clone, Copy)]
struct ReleaseValue {
    key: ReleaseKey,
    value: Value,
    moments: ReleaseMoments,
}

// Only the conditional settlement moments are reusable. Apply the current
// calibrated probability even on a hit. Keep timing and queue reservation
// on the candidate's own path in attribute_service.
macro_rules! release_moments {
    ($($field:ident),+ $(,)?) => {
        #[derive(Clone, Copy)]
        struct ReleaseMoments { $($field: f64),+ }
        impl ReleaseMoments {
            fn from_score(score: &Score) -> Self { Self { $($field: score.$field),+ } }
            fn add(self, score: &mut Score, mass: f64) {
                $(score.$field += mass * self.$field;)+
            }
        }
    };
}
release_moments!(
    avoided_sweep, renewal_loss, renewal_lot_seconds, exit_needed, carried,
    inherited_maker, reverse_fill, reverse_complete, stress, entry_spread,
    movement, reverse_maker, raw_cash,
    release_cost, net_cash, release_lot_seconds, inventory_lot_seconds,
    occupied_seconds, waiting, exposure, remaining,
);

type Fills = [(f64, f64); 2];

#[derive(Clone, Copy)]
struct FilledPosition {
    fills: Fills,
    inventory: f64,
}

impl FilledPosition {
    fn new(fills: Fills, e: Economics) -> Self {
        Self { fills, inventory: e.inventory as f64 + (fills[0].0 - fills[1].0) }
    }
}

// A protected generation and a funded existing sibling are distinct
// outcomes. Do not assign a probability to account evidence arriving.

fn reduces_inventory(side: usize, inventory: i64) -> bool {
    if side == 0 { inventory < 0 } else { inventory > 0 }
}

// Entry offsets already include the actual partial lots at each price,
// including the old generation before an amendment. Translate once to
// the live origin. Release activity after H is outside the comparison.
fn maker_notional(fills: Fills, mid: f64, tick: f64) -> f64 {
    fills
        .into_iter()
        .map(|(n, entry)| n * mid + entry)
        .sum::<f64>()
        * tick
}
impl Score {
    pub(super) fn capital_rate(&self, horizon: u64, share: f64) -> Result<f64, &'static str> {
        let hold = horizon as f64 * 1e-9;
        let elapsed = hold + share *
            (self.reserved_lot_seconds + self.release_lot_seconds + self.renewal_lot_seconds);
        if !elapsed.is_finite() || elapsed < hold || hold == 0. {
            return Err("Unknown: invalid capital opportunity clock");
        }
        let rate = self.gain / elapsed;
        rate.is_finite().then_some(rate).ok_or("Unknown: nonfinite capital opportunity rate")
    }

    pub(super) fn add_utility(&mut self, weight: f64, value: Interval) -> Result<(), &'static str> {
        let total = self.arithmetic.unwrap_or(Interval::point(0.));
        self.arithmetic = Some(Interval::point(weight).mul(value).and_then(|v| total.add(v))
            .map_err(|_| "Unknown: utility accumulation overflow")?);
        Ok(())
    }
}

impl Sample {
    // A surviving queue can still consume same-price prints after H.
    fn rank_limit(&self, side: usize, k: usize, renewal: Option<&Renewal>) -> i64 {
        let total = self.leg[side][k].total;
        let carry = self.leg[side][k].tail.carry;
        // A survivor can reach the next service interval only at touch.
        // Existing clearance absorbs every subsequent difference in rank.
        let next = renewal.filter(|r| !r.ineligible[side] && self.start.px(side,k) == self.last.price[side])
            .map_or(0., |r| {
                let prints = r.tails[side].carry;
                prints.consumed().min(self.last.depth[side] as f64)
            });
        let extra = carry.rank_cap.unwrap_or(f64::INFINITY).min(carry.at + next);
        let boundary = self.leg[side][k].inherited_gap().map_or(0., |at| at + 1.);
        total.rank_cap.unwrap_or(f64::INFINITY).min(total.at + extra.max(boundary)).ceil() as i64
    }
    fn fills(&self, actions: [Action; 2]) -> Fills {
        array::from_fn(|s| actions[s].filled(self, s))
    }
    // The same FIFO increments determine the fill class, cash, and the
    // subsequent inventory clock. A stop is exclusive at equal timestamps.
    fn walk_service(&self, actions: [Action; 2], mut left: [f64; 2], delay: Option<u64>,
        mut take_fill: impl FnMut(&ServiceStep, usize, i64, f64, [u64;2])) -> ([f64; 2], [u64;2], [bool;2])
    {
        let mut streams = [[Print::default(); 2]; 2];
        let mut prior = [0.; 2];
        let mut last = 0;
        let mut stop = [self.h;2];
        let mut crossed = [false;2];
        if left != [0.; 2] && let Some(trace) = &self.service {
            for step in trace.iter() {
                if step.lots == 0. { break; }
                // Each side owns its command clock. A later pending response
                // on one side cannot extend service on the other.
                for i in 0..2 { crossed[i] |= step.age_ns >= stop[i]; }
                if (0..2).all(|i| crossed[i] || left[i] == 0.) { break; }
                let side = usize::from(step.side);
                if crossed[side] || left[side] == 0. { continue; }
                let action = actions[side];
                if step.age_ns < last || step.age_ns >= self.h { break; }
                let slot = self.slot(action.amend_ns);
                let entry_time = action.amend_ns.unwrap_or(self.lag);
                let replacement = action.new.filter(|leg| action.change
                    && self.leg[side][leg.k].entries[slot].conditional(action.visible).queue.is_some());
                let boundary = if !action.change { self.h }
                    else if action.termination || replacement.is_some() { entry_time }
                    else if action.new.is_none() { action.cancel_ns.unwrap_or(self.h) }
                    else { self.h };
                let (price, cumulative) = if let Some((old, rank)) = action.old
                    && step.age_ns < boundary {
                    let px = self.start.px(side, old.k);
                    let stream = &mut streams[side][0];
                    stream.add(side, step.price, px, step.lots);
                    stream.rank_cap = self.leg[side][old.k].total.rank_cap;
                    (px, stream.fill(rank as f64).min(old.n as f64))
                } else if let Some(new) = replacement && step.age_ns >= entry_time {
                    let px = self.start.px(side, new.k);
                    let entry = self.leg[side][new.k].entries[slot].conditional(action.visible);
                    let stream = &mut streams[side][1];
                    stream.add(side, step.price, px, step.lots);
                    let mut since = entry;
                    since.rank_cap = entry.rank_cap.map(|v| v - entry.before.at);
                    since.before = Print::default();
                    let old = action.old.map_or(0., |(old, rank)| {
                        self.leg[side][old.k].entries[slot].before.fill(rank as f64).min(old.n as f64)
                    });
                    (px, old + since.fill(*stream))
                } else { continue };
                let take = left[side].min((cumulative - prior[side]).max(0.));
                if take == 0. { continue; }
                if prior == [0.; 2] && let Some(ns) = delay {
                    stop = actions.map(|a| {
                        let ack = if !a.change { 0 }
                            else if a.termination || a.new.is_some() { a.amend_ns.unwrap_or(self.lag) }
                            else { a.cancel_ns.unwrap_or(self.h) };
                        self.h.min(step.age_ns.max(ack).saturating_add(ns))
                    });
                }
                take_fill(step, side, price, take, stop);
                prior[side] += take;
                last = step.age_ns;
                left[side] -= take;
                if left == [0.; 2] { break; }
            }
        }
        (left, stop, crossed)
    }

    fn protected_fills(&self, actions: [Action; 2], full: Fills, delay: Option<u64>)
        -> Result<Fills, &'static str>
    {
        let Some(ns) = delay.filter(|&ns| ns < self.h) else { return Ok(full) };
        if full[0].0 + full[1].0 <= 1. { return Ok(full); }
        let mut prefix = [(0., 0.); 2];
        let (left, stop, crossed) = self.walk_service(actions, full.map(|f| f.0), Some(ns),
            |_, side, price, take, _| {
                prefix[side].0 += take;
                prefix[side].1 += take * (price as f64 - self.start.mid());
            });
        // A truncated trace is conclusive only for a side whose
        // service is exhausted, whose stop was witnessed, or whose
        // clock still covers the complete aggregate at H.
        if left == full.map(|f| f.0) { return Err("Unknown: protective service prefix"); }
        if (0..2).all(|i| left[i] == 0. || crossed[i] || stop[i] == self.h) {
            return Ok([0,1].map(|i| if crossed[i] { prefix[i] } else { full[i] }));
        }
        // Missing times cannot establish which remaining lots preceded
        // the protective response. Do not price them as a complete fill.
        Err("Unknown: protective service prefix")
    }

    /// Integrate inventory between actual FIFO service increments. Even when
    /// the two fills net to zero at H, the first can carry inventory until
    /// the other side trades. Reservation time also enters capital_rate.
    fn attribute_service(&self, score: &mut Score, actions: [Action; 2],
        left: [f64; 2], inventory: i64, w: f64, pending_amend_remaining: [i64; 2], protection_ns: Option<u64>)
    {
        let mut q = inventory as f64;
        let mut last = 0;
        let mut area = 0.;
        let mut lot_time = 0.;
        let mut occupied = 0u64;
        // Before each acknowledgement reserve the old generation. Afterwards
        // the path's full service plus its survivor define the reachable end.
        // Opposite fills shrink that endpoint. Integrate across both clocks.
        let boundary: [u64;2] = std::array::from_fn(|i| {
            let a = actions[i];
            if !a.change { self.h }
            else if a.new.is_some() || a.termination { a.amend_ns.unwrap_or(self.lag) }
            else { a.cancel_ns.unwrap_or(self.h) }
        });
        let endpoint: [f64;2] = std::array::from_fn(|i| left[i] +
            actions[i].survivor(self,i,left[i]).map_or(0.,|(_,n,_)| n));
        let reserve = |mut t:u64,end:u64,done:[f64;2],stop:[u64;2]| {
            let mut area = 0.;
            while t < end {
                let next = boundary.iter().chain(stop.iter()).copied().filter(|&x| x>t).min().unwrap_or(end).min(end);
                let remaining = [0, 1].map(|i| {
                    if t >= stop[i] { return 0.; }
                    let total = if t < boundary[i] { actions[i].old.map_or(0.,|(l,_)|l.n as f64) }
                        else { endpoint[i] };
                    (total.max(pending_amend_remaining[i] as f64) - done[i]).max(0.)
                });
                let held = inventory as f64 + done[0] - done[1];
                area += capital_lots(held, remaining) * (next-t) as f64;
                t = next;
            }
            area * 1e-9
        };
        let mut prior = [0.; 2];
        let (left, stop, _) = self.walk_service(actions, left, protection_ns,
            |step, side, price, take, stop| {
                score.reserved_lot_seconds += w * reserve(last,step.age_ns,prior,stop);
                prior[side] += take;
                let signed = take * sign(side) as f64;
                let dt = step.age_ns - last;
                area += q * q * dt as f64;
                lot_time += q.abs() * dt as f64;
                if q != 0. { occupied += dt; }
                last = step.age_ns;
                q += signed;
                score.service_edge[side] += w * signed * (step.midpoint - price as f64);
                let markout = w * signed * (self.end.mid() - step.midpoint);
                score.service_move[side] += markout;
                score.service_age_ns[side] += w * take * step.age_ns as f64;
                let t=actions[side].amend_ns.unwrap_or(self.lag).min(self.h);
                let bin=usize::from(step.age_ns>=t+(self.h-t)/2);
                let response=&mut score.timed_response[side][bin];
                response[0]+=w*take;
                response[1] += markout;
                response[2]+=w*signed*(self.last.mid()-step.midpoint);
            });
        score.reserved_lot_seconds += w * reserve(last,self.h,prior,stop);
        for (missing, lots) in score.unobserved_service.iter_mut().zip(left) {
            *missing |= lots > 0.;
        }
        if left == [0.; 2] {
            if q != 0. { occupied += self.h - last; }
            score.occupied_seconds += w * occupied as f64 / 1e9;
            score.inventory_lot_seconds += w * (lot_time + q.abs() * (self.h - last) as f64) / 1e9;
            score.hold_exposure += w * ((area + q * q * (self.h - last) as f64) / 1e9);
        }
    }

    #[cfg(test)]
    fn cash(
        &self,
        fills: Fills,
        e: Economics,
        depth: &PathDepth,
        diagnostic: Option<(&mut Score, f64)>,
    ) -> Option<PathCash> {
        self.checked_cash(fills, [Action::default(); 2], e, depth, diagnostic).ok()
    }

    #[cfg(test)]
    fn checked_cash(
        &self, fills: Fills, actions: [Action; 2], e: Economics, depth: &PathDepth,
        diagnostic: Option<(&mut Score, f64)>,
    ) -> Result<PathCash, &'static str> {
        let position = FilledPosition::new(fills, e);
        let exit = self.exit_order(position, actions, e, depth)?;
        if exit.open.is_some() { return Err("Unknown: reverse queue coverage"); }
        self.settle(self.hold_cash(position, e), exit, e, depth, diagnostic, (exit.capacity(), 0.), 0.)
    }

    fn rank_renewal<'a>(&self, exit: ExitOrder, q: f64, depth: &'a PathDepth) -> Option<&'a Renewal> {
        let s = usize::from(q > 0.);
        depth.renewal.as_ref().filter(|next| !next.ineligible[s]
            && exit.posted > 0. && exit.posted <= q.abs()
            && exit.price == self.last.price[s] && exit.prints.through == 0.
            && next.tails[s].carry.consumed() > 0.)
    }

    fn exit_order(&self, position: FilledPosition, actions: [Action;2], e: Economics, depth: &PathDepth)
        -> Result<ExitOrder, &'static str> {
        let FilledPosition { fills, inventory: q } = position;
        if q == 0. { return Ok(ExitOrder::default()); }
        let s = usize::from(q > 0.);
        // One H policy for Keep and every installed command. A prefix
        // stopped by protection cannot resurrect a cancelled generation.
        // Only an existing, pure unwind is eligible after a fill.
        // The pricing hypothesis never grants runtime retention authority.
        let untouched = fills.iter().all(|f|f.0==0.);
        let carry = actions[s].survivor(self,s,fills[s].0).filter(|&(leg,left,_)| {
            if untouched { return true; }
            if actions[s].change || left>q.abs()
                || actions[s].old.is_none() || self.fills(actions)!=fills {return false;}
            let other=1-s;
            // A confirmed opposite generation can survive a partial or full
            // fill. Never borrow its rank across a replacement or a stopped
            // prefix. Require pure coverage at H, including own partial fills.
            if actions[other].change || actions[other].new.is_some() { return false; }
            if let Some((open,_)) = actions[other].old {
                return (e.inventory == 0 || reduces_inventory(s,e.inventory))
                    && (self.start.px(s,leg.k)-self.start.px(other,open.k))*sign(other)>0;
            }
            reduces_inventory(s,e.inventory) && leg.n<=e.inventory.saturating_abs()
        });
        let (exit, gap) = if let Some((leg, posted, rank)) = carry {
            let level = &self.leg[s][leg.k];
            let tail = &level.tail;
            let gap = level.inherited_gap();
            (ExitOrder { retain_partial: posted<=q.abs(), carry, prints: tail.carry, rank, posted,
                price: self.start.px(s,leg.k), open: None }, gap)
        } else {
            let l = &self.release[s];
            let allowed = depth.can_post(s,q.abs());
            // The Post rested behind a level whose size no frame showed at
            // arrival, and prints at or through its price followed. Its
            // rank is any size from zero to the first proven clearance.
            let unseen = allowed && l.queue.is_none() && !l.identified();
            (ExitOrder { retain_partial: false, carry, prints: l.late, rank: l.queue.unwrap_or_default() as f64,
                posted: if allowed && (l.queue.is_some() || unseen) { q.abs() } else { 0. },
                price: self.end.price[s],
                open: unseen.then(|| l.late.rank_cap.unwrap_or(f64::INFINITY)) }, l.gap_at)
        };
        // A missing minimum after g lots cannot lower the cap below g.
        // Renewal can use residual rank even in the zero-service atom.
        if let Some(g) = gap && exit.posted > 0. && exit.open.is_none() {
            let cap = if self.rank_renewal(exit,q,depth).is_some() {
                exit.prints.rank_cap.unwrap_or(exit.rank)
            } else { exit.prints.consumed() };
            if exit.rank.min(cap) > g {
                // Only the depth lows after g are missing, so the
                // effective rank lies between g and the recorded one. A
                // surviving generation reaches this point with its fills
                // before H already identified at its rank (calibrated
                // refuses unobserved prints at its level): a gap in H
                // leaves g = 0 and the recorded residual as the last
                // rank. One larger than the position could fill past
                // flat and keeps the refusal.
                if exit.carry.is_some() && exit.posted > q.abs() {
                    return Err("Unknown: reverse queue coverage");
                }
                return Ok(ExitOrder { rank: g, open: Some(exit.rank), ..exit });
            }
        }
        Ok(exit)
    }

    // Queue state of the reverse order, fixed before any service node.
    fn residual<'a>(&self, exit: ExitOrder, q: f64, depth: &'a PathDepth) -> Residual<'a> {
        let s = usize::from(q > 0.);
        let ExitOrder { prints, rank, .. } = exit;
        Residual {
            capacity: exit.capacity(),
            // When service stops ahead of us, only the projected consumed
            // lots leave the queue. The recorded tape limits that consumption
            // but cannot supply extra service in the zero-event atom.
            ahead: rank.min(prints.consumed()),
            rank: rank.min(prints.rank_cap.unwrap_or(rank)),
            tail: self.rank_renewal(exit,q,depth).map(|next| &next.tails[s]),
            pending: exit.carry.map_or(self.release[s].pending, |(leg,_,_)| self.leg[s][leg.k].tail.pending),
            depth: self.last.depth[s] as f64,
        }
    }

    // Compound service from the projected flow and learned mark law. Condition price reach and FIFO extinction on
    // this same path. Keep and proposal integrate their own nonlinear cash.
    fn value(&self, fills: Fills, actions: [Action;2], e: Economics, depth: &PathDepth,
        service: [[f64;2];2], initial: f64, mass: f64, deadline: Option<std::time::Instant>, diagnostic: Option<&mut Score>,
    ) -> Result<Value, &'static str> {
        if deadline.is_some_and(|until| std::time::Instant::now() >= until) {
            return Err("Unknown: conditional execution deadline");
        }
        // Net-zero inventory has no reverse or terminal branch. The
        // caller still integrates the intra-H inventory and reservation.
        let position = FilledPosition::new(fills, e);
        if position.inventory == 0. {
            let anchor = self.settle(self.hold_cash(position, e), ExitOrder::default(), e, depth,
                diagnostic.map(|score| (score,mass)), (0.,0.), initial)?;
            return Ok(Value { anchor, net: anchor.net, marked: anchor.after_maker,
                du: 0., dm: 0., renewal_gain: 0., open: None });
        }
        let exit = self.exit_order(position, actions, e, depth)?;
        // An open rank is priced at its last admissible value, where the
        // order receives the least service, and carries the enclosure of
        // the utility over all of them.
        let integrate = |diagnostic: Option<&mut Score>| -> Result<Value, &'static str> {
            let Some(last) = exit.open else {
                return self.integrate_exit(position, exit, e, depth, service, initial, deadline, diagnostic);
            };
            let behind = ExitOrder { rank: last, open: None, ..exit };
            let mut value = self.integrate_exit(position, behind, e, depth, service, initial, deadline, diagnostic)?;
            value.open = self.open_release(position, exit, e, depth, service, initial, value)?
                .map(|du| OpenRank { fills, exit, du });
            Ok(value)
        };
        let Some(score) = diagnostic else { return integrate(None); };
        let key = ReleaseKey { fills, carry: exit.carry, inventory: e.inventory,
            tick: e.tick, wealth: e.wealth, initial, service };
        let slot = &depth.release_values[usize::from(exit.carry.is_some())];
        if let Some(hit) = slot.get() && hit.key == key {
            hit.moments.add(score, mass);
            return Ok(hit.value);
        }
        let mut conditional = Score::default();
        let value = integrate(Some(&mut conditional))?;
        if value.open.is_some() {
            // Capital time is not monotone in the rank. Charge the whole
            // position for the release span and again for the renewal
            // span, which no rank can exceed.
            let span = position.inventory.abs() * self.release_ns as f64 * 1e-9;
            conditional.release_lot_seconds = span;
            conditional.renewal_lot_seconds = span;
        }
        let moments = ReleaseMoments::from_score(&conditional);
        moments.add(score, mass);
        slot.set(Some(ReleaseValue { key, value, moments }));
        Ok(value)
    }

    // gain_over across the admissible ranks, with the common rank of two
    // fresh orders of different size behind one unobserved level. That
    // enclosure and the separate one both hold, so does their overlap.
    fn gain_span(&self, a: Value, b: Value, e: Economics, depth: &PathDepth, service: [[f64;2];2],
        initial: f64) -> Result<[f64; 2], &'static str> {
        let separate = a.gain_span(b, initial, e.wealth);
        let (Some(x), Some(y)) = (a.open, b.open) else { return Ok(separate) };
        if x == y { return Ok(separate); }
        let order = |open: OpenRank, value| (FilledPosition::new(open.fills, e), open.exit, value);
        let Some([lower, upper]) = self.open_pair(order(x, a), order(y, b), e, depth, service, initial)?
            else { return Ok(separate) };
        let anchor = utility_gain(a.anchor.net, b.anchor.net, initial, e.wealth);
        let common = [separate[0].max(anchor + lower), separate[1].min(anchor + upper)];
        Ok(if common[0] <= common[1] { common } else { separate })
    }

    fn inventory_value(&self, e: Economics, depth: &PathDepth, service: [[f64;2];2],
        initial: f64, deadline: Option<std::time::Instant>) -> Result<Value, &'static str> {
        if e.inventory == 0 { return Ok(Value::default()); }
        let fills = [(0.,0.);2];
        let key = ReleaseKey { fills, carry: None, inventory: e.inventory,
            tick: e.tick, wealth: e.wealth, initial, service };
        if let Some((prior, value)) = depth.inventory_value.get() && prior == key {
            return Ok(value);
        }
        let value = self.value(fills, [Action::default();2], e, depth, service,
            initial, 1., deadline, None)?;
        depth.inventory_value.set(Some((key,value)));
        Ok(value)
    }

    fn integrate_exit(&self, position: FilledPosition, exit: ExitOrder, e: Economics, depth: &PathDepth,
        service: [[f64;2];2], initial: f64, deadline: Option<std::time::Instant>, mut diagnostic: Option<&mut Score>,
    ) -> Result<Value, &'static str> {
        let q = position.inventory;
        let s = usize::from(q > 0.);
        let l = self.release[s];
        let prints = exit.prints;
        let i = usize::from(exit.carry.is_some());
        let reached = prints.at + prints.through;
        let law = self.residual(exit,q,depth);
        let project = |served: f64| law.project(served);
        let reference = project(0.);
        let needs_service = law.capacity > 0. || (reference.1 > 0. && law.ahead > 0.);
        if needs_service && (l.volume[i] < reached || !l.volume[i].is_finite()) {
            return Err("Unknown: inconsistent reverse volume");
        }
        let mu = if needs_service && reached > 0. {
            service[i][s] * (reached / l.volume[i])
        } else { 0. };
        if !mu.is_finite() || mu < 0. { return Err("Unknown: reverse service moment"); }
        let outcomes = if mu == 0. { [(reference,0.);10] }
            else { depth.service_nodes(i,s,mu)?.transitions(project) };
        let zero = (1.-outcomes.iter().map(|x|x.1).sum::<f64>()).max(0.);
        let hold = self.hold_cash(position, e);
        let anchor = self.settle(hold,exit,e,depth,diagnostic.as_deref_mut()
            .map(|d|(d,zero)),reference,initial)?;
        let mut v = Value { anchor, net: anchor.expected_net, marked: anchor.after_maker,
            du: anchor.renewal_gain, dm: 0., renewal_gain: anchor.renewal_gain, open: None };
        for (state,p) in outcomes {
            if p == 0. { break; }
            if deadline.is_some_and(|until| std::time::Instant::now()>=until) {
                return Err("Unknown: conditional execution deadline");
            }
            let cash = self.settle(hold,exit,e,depth,diagnostic.as_deref_mut()
                .map(|d|(d,p)),state,initial)?;
            v.net += p*(cash.expected_net-anchor.expected_net);
            v.marked += p*(cash.after_maker-anchor.after_maker);
            let change = cash.renewal_gain - anchor.renewal_gain;
            v.du += p*(utility_gain(cash.net,anchor.net,initial,e.wealth) + change);
            v.renewal_gain += p*change;
            v.dm += p*utility_gain(cash.after_maker,anchor.after_maker,initial,e.wealth);
        }
        // The zero-fill branch can itself contain a full renewal integral.
        if depth.renewal.is_some() && deadline.is_some_and(|until| std::time::Instant::now() >= until) {
            return Err("Unknown: conditional execution deadline");
        }
        Ok(v)
    }

    fn hold_cash(&self, position: FilledPosition, e: Economics) -> HoldCash {
        let FilledPosition { fills, inventory: q } = position;
        let m = self.end.mid() - self.start.mid();
        // Net jointly filled lots before marking. A matched bid/ask pair
        // earns the two entry offsets without any directional revaluation.
        // This avoids cancelling large opposite price moves in cash space.
        let edge = fills[1].1 - fills[0].1;
        let gross = q.mul_add(m, edge) * e.tick;
        HoldCash { inventory: q, movement: m, edge, gross }
    }

    fn settle(
        &self,
        hold: HoldCash,
        exit_order: ExitOrder,
        e: Economics,
        depth: &PathDepth,
        diagnostic: Option<(&mut Score, f64)>,
        (out, renewal_rank): (f64, f64),
        initial: f64,
    ) -> Result<PathCash, &'static str> {
        depth.evaluated_nodes.set(depth.evaluated_nodes.get()+1);
        let mut stress = 0.;
        let (mut avoided,mut adverse,mut extra_lot_seconds,mut renewal_gain) = (0.,0.,0.,0.);
        let HoldCash { inventory: q, movement: m, edge, gross } = hold;
        let at_hold = gross;
        let mut c = at_hold;
        let mut reverse_maker = 0.;
        let mut renewal_maker = 0.;
        let mut terminal_move = 0.;
        let mut occupancy = None;
        if q != 0. {
            let s = usize::from(q > 0.);
            // The reversal quote keeps its own price and residual
            // queue. Its actual remaining lots can overshoot flat.
            let ExitOrder { carry, posted, price, .. } = exit_order;
            if carry.is_none() && out > 0. && depth.reverse_unpriced[s] {
                return Err("Unknown: invalid terminal price");
            }
            let side = q.signum();
            let residual = q - side * out;
            let rest = residual.abs();
            reverse_maker = side * out * (price as f64 - self.end.mid()) * e.tick;
            c += reverse_maker;
            if diagnostic.is_some() {
                let times = match carry {
                    Some((leg, left, rank)) => self.leg[s][leg.k].tail
                        .carry_exposure(rank, left, out, q.abs(), self.release_ns),
                    None => {
                        let mut path = self.exits[s];
                        for (_, done) in &mut path.steps[..path.len] { *done = done.min(out); }
                        path.exposure(q.abs(), posted, self.release_ns)
                    }
                };
                occupancy = Some((times, rest, out, carry.is_some()));
            }
            if rest > 0. {
                let exit = usize::from(residual < 0.);
                let sweep = depth.sweep(exit,rest).ok_or("Unknown: terminal depth")?;
                terminal_move = residual * (self.last.mid() - self.end.mid()) * e.tick;
                c += terminal_move;
                stress = sweep;
                // At T the uncovered inventory is charged against the
                // sweep ladder immediately. Only the working residual
                // continues to bear mark risk and occupy capital. Price
                // both sweeps on one ladder to avoid reusing top depth.
                // Only a surviving pure unwind may carry a partial fill
                // through R. A replacement must earn fresh queue service.
                let renewal = depth.renewal.as_ref().filter(|next|
                    !next.ineligible[s] && residual.signum() == side);
                let continuation = renewal.and_then(|next| {
                    if out == 0. || (exit_order.retain_partial && out < posted) {
                        let left = posted - out;
                        let rank = if out > 0. { 0. } else { renewal_rank };
                        return (left > 0. && left <= rest && price == self.last.price[s])
                            .then_some((next, &next.tails[s], rank, left, 1.));
                    }
                    let (min,max) = depth.renewal_limits[s];
                    let accept = next.post_probability?;
                    if rest < min as f64 || rest > max as f64 || accept <= 0. { return None; }
                    Some((next, &next.fresh[s], next.entry[s]? as f64, rest, accept))
                });
                if let Some((next,tail,ahead,covered,accept)) = continuation {
                    let prints = tail.carry;
                    let k = ahead.min(prints.consumed());
                    let reached = prints.at + prints.through;
                    let capacity = prints.fill(ahead).min(covered);
                    extra_lot_seconds = covered * self.release_ns as f64 / 1e9;
                    let loss = next.mark_loss[s] * e.tick;
                    let base = c - stress;
                    adverse = covered * loss;
                    let unresolved = utility_gain(base-adverse, base, initial, e.wealth);
                    renewal_gain = unresolved;
                    if capacity > 0. && (!next.volume[s].is_finite() || next.volume[s] < reached) {
                        return Err("Unknown: inconsistent renewal volume");
                    }
                    if capacity > 0. && next.volume[s] > 0. {
                        let mu = next.expected[s] * (reached / next.volume[s]);
                        if !mu.is_finite() || mu < 0. { return Err("Unknown: renewal intensity"); }
                        let nodes = depth.service_nodes(2,s,mu)?;
                        // Zero service is the reference outcome. Integrate
                        // only nonzero fills, never a product of lot counts.
                        // At T the residual is marked at mid. A filled lot
                        // converts that mark to the survivor's fixed limit.
                        // The avoided sweep only removes liquidation costs.
                        let per_lot = side * (self.last.price[s] as f64 - self.last.mid()) * e.tick;
                        let outcomes = nodes.transitions(|lots| (lots-k).clamp(0.,capacity));
                        let mut positive = 0.;
                        for (filled, probability) in outcomes {
                            if filled == 0. { break; }
                            depth.evaluated_nodes.set(depth.evaluated_nodes.get()+1);
                            positive += probability;
                            let left = rest - filled;
                            let live = covered - filled;
                            if live < 0. { return Err("Unknown: renewal exceeds working quantity"); }
                            let cost = if left == 0. { 0. } else {
                                depth.sweep(exit,left).ok_or("Unknown: terminal depth")?
                            };
                            avoided += probability * (stress-cost);
                            adverse -= probability * filled * loss;
                            let realized = filled * per_lot;
                            renewal_maker += probability * realized;
                            let gain = utility_gain(c+realized-cost-live*loss, base, initial, e.wealth);
                            renewal_gain += probability * (gain-unresolved);
                        }
                        if diagnostic.is_some() {
                            // Both cumulative service and the discrete
                            // fill law are sorted. Walk each once to get
                            // E[min(F,B)] = E[F;F<=B] + B P(F>B).
                            let (mut cursor,mut complete) = (0,0.);
                            let mut last = 0;
                            let mut remaining = covered;
                            let mut area = 0.;
                            for &(at,prefix) in &tail.carry_steps[..tail.carry_len] {
                                area += remaining * (at-last) as f64;
                                let cap = prefix.fill(ahead).min(capacity);
                                while let Some(&(filled,p)) = outcomes.get(cursor) {
                                    if p == 0. || filled > cap { break; }
                                    complete += filled*p;
                                    positive = (positive-p).max(0.);
                                    cursor += 1;
                                }
                                remaining = covered - (complete + cap*positive).min(cap);
                                last = at;
                            }
                            extra_lot_seconds = (area + remaining*(self.release_ns-last) as f64)/1e9;
                        }
                    }
                    // Rejected refill retains the full terminal sweep.
                    // Neither outcome frees any current execution liability.
                    renewal_gain *= accept;
                    renewal_maker *= accept;
                    avoided *= accept;
                    adverse *= accept;
                    extra_lot_seconds *= accept;
                }
            }
        }
        let after_maker = c;
        let net = c - stress;
        // Preserve the instantaneous sweep anchor for utility pairing.
        // Only the expectation and the conditional Maker attribution
        // include fills beyond T.
        reverse_maker += renewal_maker;
        c = net + avoided + renewal_maker - adverse;
        if let Some((score, w)) = diagnostic {
            score.avoided_sweep += w * avoided;
            score.renewal_loss += w * adverse;
            score.renewal_lot_seconds += w * extra_lot_seconds;
            if q != 0. {
                score.exit_needed += w;
                if let Some((_, rest, out, carried)) = occupancy {
                    if carried { score.carried += w; score.inherited_maker += w * reverse_maker; }
                    if out > 0. { score.reverse_fill += w; }
                    if rest == 0. { score.reverse_complete += w; }
                }
            }
            score.stress += w * (stress-avoided);
            score.entry_spread += w * edge * e.tick;
            score.movement += w * (q * m * e.tick + terminal_move - adverse);
            score.reverse_maker += w * reverse_maker;
            score.raw_cash += w * gross;
            score.release_cost += w * (gross - c);
            score.net_cash += w * c;
            if let Some(((wait, area, lot_time, capital), rest, _, _)) = occupancy {
                score.release_lot_seconds += w * capital;
                score.inventory_lot_seconds += w * lot_time;
                score.occupied_seconds += w * wait;
                score.waiting += w * wait;
                score.exposure += w * area;
                score.remaining += w * rest;
            }
        }
        (c.is_finite() && renewal_gain.is_finite()).then_some(PathCash { at_hold, after_maker, net, expected_net: c, renewal_gain })
            .ok_or("Unknown: nonfinite terminal cash")
    }
}
#[derive(Default)]
pub(super) struct ServiceProfile {
    pub(super) renewable: bool,
    pub(super) max_hold: i64,
    knots: Vec<(i64,f64,f64,f64)>,
    incomplete: bool,
    partial: bool,
    initial: f64,
}

impl Query {
    /// Fresh reverse coverage only. Surviving legs use their own queue.
    pub(super) fn release_coverage(&self) -> ([u64; 2], [u64; 2]) {
        let mut identified = [0; 2];
        let mut eligible = [0; 2];
        for (row, _) in &self.rows {
            for (side, release) in row.release.iter().enumerate() {
                if release.identified() {
                    identified[side] += 1;
                    eligible[side] += u64::from(release.queue.is_some());
                }
            }
        }
        (identified, eligible)
    }

    /// A live change can take effect anywhere in the path. Only discard
    /// its timing from valuation when even front-of-queue service over
    /// the entire path is zero. Missing anchors never certify zero.
    pub(super) fn supported_anchor(&self, side: usize, ticks: i64) -> Option<usize> {
        (0..self.b.anchors(side)).find(|&k| self.b.px(side,k) == ticks
            && !self.rows.is_empty() && self.rows.iter().all(|(row,_)|
                self.b.same_anchor(&row.start,side,k)))
    }

    // A working order must use its own queue even if a grid price coincides.
    fn zero_hold_and(&self, side: usize, ticks: i64, tail: impl Fn(&Sample, usize) -> bool) -> bool {
        let Some(k) = (0..self.b.anchors(side)).find(|&k| self.b.px(side,k) == ticks
            && (self.b.working[side] != Some(ticks) || k == GRID - 1)) else {
            return false;
        };
        !self.rows.is_empty() && self.rows.iter().all(|(row, _)| {
            self.b.same_anchor(&row.start, side, k) && row.leg[side][k].total.fill(0.) == 0.
                && tail(row, k)
        })
    }

    pub(super) fn no_hold_service(&self, side: usize, ticks: i64) -> bool {
        self.zero_hold_and(side, ticks, |_, _| true)
    }
    // Can a delayed removal change the value of keeping this order?
    // An existing sibling may become reducing on an opening fill.
    fn carry_possible(&self, side: usize, inventory: i64) -> bool {
        reduces_inventory(side, inventory) || inventory == 0 && self.b.resting == [true,true]
    }
    pub(super) fn rank_irrelevant(&self, side: usize, ticks: i64, inventory: i64) -> bool {
        let carry = self.carry_possible(side, inventory);
        self.zero_hold_and(side, ticks, |row, k| !carry ||
            (row.leg[side][k].tail.carry.fill(0.) == 0. && row.start.px(side,k) != row.last.price[side]))
    }
    pub(super) fn no_service_at(&self, side: usize, ticks: i64, inventory: i64) -> bool {
        let carry = self.carry_possible(side, inventory);
        self.zero_hold_and(side, ticks, |row, k| !carry ||
            (row.leg[side][k].tail.carry.fill(0.) == 0. && row.release[side].late.fill(0.) == 0.))
    }
    // Largest residual rank at H that must be evaluated. Beyond
    // the final service node no further lots can reach this order.
    // Unknown coverage and renewal can still distinguish higher ranks.
    fn carry_rank_limit(&self, row: &Sample, depth: &PathDepth, side: usize, k: usize)
        -> Result<i64, &'static str> {
        let tail = &row.leg[side][k].tail;
        let prints = tail.carry;
        let physical = prints.consumed().ceil() as i64;
        if row.leg[side][k].inherited_gap().is_some() || depth.renewal.as_ref().is_some_and(|r| !r.ineligible[side]) {
            return Ok(physical);
        }
        let reached = prints.at + prints.through;
        if physical == 0 || reached == 0. { return Ok(0); }
        let volume = row.release[side].volume[1];
        if !volume.is_finite() || volume < reached { return Ok(physical); }
        let mu = self.service[1][side] * (reached/volume);
        if !mu.is_finite() || mu < 0. { return Err("Unknown: reverse service moment"); }
        let bound = depth.service_nodes(1,side,mu)?.0.iter()
            .rev().find(|(_,p)| *p > 0.).map_or(0, |(n,_)| *n as i64);
        Ok(physical.min(bound))
    }

    /// The H fill has a finite integer ramp. After H, even a saturated
    /// observed print has rank-dependent survival under random service.
    /// Include every residual rank up to the first queue extinction.
    pub(super) fn locked_rank_changes(&self, side: usize, k: usize, n: i64, ceiling: Option<i64>, inventory: i64,
        work: &mut dyn super::inventory::SolverWork) -> crate::Result<Vec<(i64,i64)>> {
        // At most one ramp per recorded service step plus the terminal
        // ramp and an uncovered-tail transition for each retained row.
        let capacity = self.rows.iter().try_fold(1usize, |sum, (row, _)|
            sum.checked_add(2 + row.service.as_ref().map_or(0, |trace| trace.len()))).ok_or("Unknown: FIFO range overflow")?;
        super::inventory::reserve_solver_items::<(i64,i64)>(work,capacity)?;
        let mut spans = Vec::new();
        spans.try_reserve_exact(capacity).map_err(|_| {
            work.refuse(super::inventory::ResourceRefusal::Memory);
            "Unknown: FIFO range allocation"
        })?;
        spans.push((0,0));
        for (i,(row,_)) in self.rows.iter().enumerate() {
            let level = &row.leg[side][k];
            let p = level.total;
            let tail = level.tail.carry;
            let hold = p.at + p.through;
            let total = hold + tail.at + tail.through;
            if !(0.0..=9007199254740991.).contains(&total) || n <= 0 || n > (1i64 << 53) {
                return Err("Unknown: pending FIFO rank precision".into());
            }
            // Equal H fills need not have equal reservation integrals.
            // Mirror attribute_service's cumulative stream. Each prefix
            // changes only where queue consumption leaves 0..n lots.
            if let Some(trace) = &row.service {
                work.charge(trace.len())?;
                let mut prefix = Print::default();
                let px = row.start.px(side,k);
                for step in trace.iter() {
                    if step.lots == 0. || step.age_ns >= row.h { break; }
                    if usize::from(step.side) != side { continue; }
                    prefix.add(side,step.price,px,step.lots);
                    let first = ((prefix.at + prefix.through - n as f64).floor() as i64).max(0) + 1;
                    let last = prefix.at.min(p.rank_cap.unwrap_or(prefix.at)).ceil() as i64;
                    if first <= last { spans.push((first,last)); }
                }
            }
            let ceiling = p.consumed().ceil() as i64;
            let lo = ((hold - n as f64).floor() as i64).max(0) + 1;
            // The reducing survivor may also be created by an opposite fill.
            if !self.carry_possible(side,inventory) || p.fill(p.consumed()) > 0. {
                if ceiling >= lo { spans.push((lo,ceiling)); }
                continue;
            }
            // A locked rank may belong to a resting survivor. Only actual
            // pending sides have renewal disabled in the shared cut.
            let renewal = self.depth.get(i).and_then(|depth| depth.renewal.as_ref());
            let mut hi = row.rank_limit(side,k,renewal);
            if p.rank_cap.is_none_or(|z| z > p.at) && level.inherited_gap().is_none()
                && let Some(depth) = self.depth.get(i)
                && depth.renewal.as_ref().is_none_or(|r| r.ineligible[side])
            {
                hi = hi.min(ceiling.saturating_add(self.carry_rank_limit(row,depth,side,k)?));
            }
            if hi >= lo {
                spans.push((lo,hi));
            }
            if level.inherited_gap().is_some() && p.rank_cap.is_none_or(|z| z > p.at) {
                spans.push((ceiling + 1, ceiling + 1));
            }
        }
        spans.sort_unstable();
        // Keep rank zero and the union of all change intervals in
        // the original buffer. No clone of the owning iterator.
        let mut used = 1;
        for i in 1..spans.len() {
            let (lo,hi) = spans[i];
            let hi = hi.min(ceiling.unwrap_or(i64::MAX));
            if lo > hi { break; }
            let last = &mut spans[used-1].1;
            if lo <= last.saturating_add(1) {
                *last = (*last).max(hi);
            } else {
                spans[used] = (lo,hi);
                used += 1;
            }
        }
        spans.truncate(used);
        Ok(spans)
    }

    /// Past the last possible consumption of original queue, all larger
    /// ranks yield identical fills, including every prefix and rejection.
    /// Through-price volume never depends on the original rank.
    pub fn rank_ceiling(&self, side: usize, k: usize, inventory: i64) -> i64 {
        self.rows.iter().enumerate().map(|(i,(r, _))| {
            let hold = r.leg[side][k].total;
            if !self.carry_possible(side,inventory) || hold.fill(hold.consumed()) > 0. {
                return hold.consumed().ceil() as i64;
            }
            r.rank_limit(side,k,self.depth.get(i).and_then(|f| f.renewal.as_ref()))
        }).max().unwrap_or(0)
    }
    /// Value of an opposite action relative to an empty opposite side,
    /// conditional on the same unresolved generation.
    /// Before H the old generation may receive any integer partial fill.
    /// After H it can have disappeared or retained any residual service.
    /// Enlarge support rather than assigning a probability to the ACK.
    pub(super) fn pending_action_bounds(&self, s: usize, old: Leg, successor: Option<Leg>, sibling: Action,
        e: Economics, tilt: [f64; 2], shift: f64, work: &mut dyn super::inventory::SolverWork)
        -> crate::Result<Interval>
    {
        let maximum = old.n.max(successor.map_or(0, |leg| leg.n));
        let replacement = successor.filter(|leg| leg.k != old.k);
        let other = 1 - s;
        let mut action = [Action::default(); 2];
        action[other] = sibling.bind_depth(&self.b,other);
        if sibling.old.is_some() && sibling.change {
            if sibling.new.is_some() || sibling.termination {
                action[other].amend_ns = Some(self.b.amend.ok_or("Unknown: amendment clock")?);
            } else {
                action[other].cancel_ns = Some(self.b.cancel.ok_or("Unknown: cancellation clock")?);
            }
        }
        let sibling_max = sibling.old.map_or(0,|(leg,_)| leg.n).max(sibling.new.map_or(0,|leg| leg.n));
        // When the pending generation survives, it is a Keep on that
        // side. Relative density spans 0, x and x+z. The absence branch
        // has no association. Take their union before normalizing.
        let shift_span = if sibling.new.is_some() {
            let mut installed=action;
            if old.n>0 { installed[s].old=Some((old,0)); }
            let joint=shift+self.pair_shift(installed);
            if !joint.is_finite() {return Err("Unknown: pending placement shift".into());}
            shift.max(joint).max(0.)-shift.min(joint).min(0.)
        } else {0.};
        let keep = [Action::default(); 2];
        let movement = self.rows.iter().map(|(r, _)| (r.end.mid() - r.start.mid()).abs())
            .fold(0., f64::max);
        // Conditional exponential normalization stays between exp(-span)
        // and exp(span). The post odds correction contributes its own span.
        let density = |radius: f64| Interval::new(-radius, radius)?.exp();
        let old_span = 2. * movement * tilt[s].abs() * maximum as f64;
        let wk = density(old_span)?;
        let wa = density(old_span + 2. * movement * tilt[other].abs() * sibling_max as f64 + shift_span)?;
        let mut sum = Interval::point(0.);
        for (&(ref row, weight), depth) in self.rows.iter().zip(&self.depth) {
            let level = &row.leg[s][old.k];
            if self.deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Err("Unknown: conditional execution deadline".into());
            }
            // An amendment replaces total quantity. A trade before the ACK
            // consumes that total too. Never add the two order capacities.
            let available = |leg: Leg| (row.leg[s][leg.k].total.fill(0.).ceil() as i64).min(leg.n);
            let hold = replacement.map_or_else(
                || (level.total.fill(0.).ceil() as i64).min(maximum),
                |new| available(old).saturating_add(available(new)).min(maximum));
            if let Some((leg,_)) = sibling.old {
                let l = &row.leg[other][leg.k];
                if !self.b.same_anchor(&row.start,other,leg.k)
                    || l.outside && l.total.fill(0.) > 0.
                    || action[other].cancel_ns.is_some() && row.cancellation(l,action[other].cancel_ns).is_none() {
                    return Err("Unknown: pending sibling generation evidence".into());
                }
            }
            if let Some(leg) = sibling.new {
                let l = &row.leg[other][leg.k];
                let arrival = l.entries[row.slot(action[other].amend_ns)].conditional(action[other].visible);
                if !self.b.same_anchor(&row.start,other,leg.k) || !arrival.identified(l.total,sibling.old.is_some()) {
                    return Err("Unknown: pending sibling arrival evidence".into());
                }
            }
            let accepted = row.protected_fills(action, row.fills(action), self.protection_ns)?;
            // An earlier pending fill may cut off the sibling sooner.
            // Enumerate only distinct observed service prefixes, never
            // the Cartesian product of the two lot axes.
            let mut prefixes = [(0.,0.); SERVICE_CAP];
            let mut count = 0;
            if let Some(delay) = self.protection_ns
                && hold > 0 && accepted[other].0 > 0.
            {
                let trace = row.service.as_ref().ok_or("Unknown: pending protection trace")?;
                let px = row.start.px(s, old.k);
                let first = trace.iter().find(|step| usize::from(step.side) == s
                    && ((px - step.price) * sign(s) >= 0 || replacement.is_some_and(|leg|
                        (row.start.px(s, leg.k) - step.price) * sign(s) >= 0)))
                    .ok_or("Unknown: pending first service")?;
                let earliest = first.age_ns.saturating_add(delay);
                if earliest < row.h {
                    work.charge(trace.len())?;
                    let mut prefix = (0.,0.);
                    let (left, _, _) = row.walk_service(action, accepted.map(|f| f.0), None,
                        |step, _, price, take, _| {
                            if step.age_ns >= earliest { prefixes[count] = prefix; count += 1; }
                            prefix.0 += take;
                            prefix.1 += take*(price as f64-row.start.mid());
                        });
                    if left[other] > 0. { return Err("Unknown: pending protection prefix".into()); }
                }
            }
            // Bound the same incremental utility as tilted(). The density
            // intervals must never reweight the common inventory return.
            work.charge(1)?;
            let common = depth.metered(work,|| row.inventory_value(e,depth,self.service,self.initial,self.deadline)
                .and_then(Value::exact))?;
            let gain = |cash| uncertainty::paired_gain(cash, common, self.initial, e.wealth);
            // No pending fill: the sibling can still execute and inherit
            // priority. Include both absence and survival of the pending leg.
            work.charge(2)?;
            let mut baseline = |actions, fills| -> crate::Result<Interval> {
                let v=depth.metered(work,|| row.value(fills,actions,e,depth,self.service,self.initial,1.,self.deadline,None)
                    .and_then(Value::exact))?;
                Ok(Interval::point(v.gain_over(common,self.initial,e.wealth)))
            };
            let zero=[(0.,0.);2];
            let mut va=baseline(action,accepted)?;
            let mut vk=baseline(keep,zero)?;
            if old.n>0 && reduces_inventory(s,e.inventory) {
                if level.inherited_gap().is_some() {return Err("Unknown: pending reverse depth".into());}
                let carry=gain(uncertainty::carry_cash_hull(row,depth,e,s,old,work)?)?;
                vk=vk.hull(carry);
                if accepted[other].0==0. {va=va.hull(carry);}
            }
            let mut range=wa.mul(va)?.sub(wk.mul(vk)?)?;
            if hold>0 {
                let mut positive=|sibling| uncertainty::pending_positive(
                    row,depth,e,s,old,replacement,hold,sibling,work).and_then(gain);
                let base=wk.mul(positive(zero[other])?)?;
                for sibling in std::iter::once(accepted[other]).chain(prefixes[..count].iter().copied()) {
                    range=range.hull(wa.mul(positive(sibling)?)?.sub(base)?);
                }
            }
            sum = sum.add(range.scale(weight)?)?;
        }
        Ok(sum)
    }

    pub fn fair_ticks(&self) -> [f64;3] { self.support.moves.map(|m|self.b.mid()+m) }
    pub(super) fn expected_move(&self) -> f64 { self.support.moves[1] }
    pub(super) fn price_variance(&self) -> [f64;3] { self.support.variance }
    pub fn effective_paths(&self) -> f64 { self.support.path_ess }
    pub fn max_weight(&self) -> f64 { self.support.max_weight }
    pub fn paths(&self) -> usize {
        self.rows.len()
    }
    // Translate each path to today's price level. The spread at origin
    // is identical by construction, so this translation is an integer.
    pub fn depth_workspace(&self, inventory: i64) -> (usize,usize) {
        let initial = if inventory == 0 { 0 } else { self.b.levels[usize::from(inventory < 0)].len() };
        let n = initial + self.rows.iter().map(|(r,_)| r.last.level_count()).sum::<usize>();
        (n,n.saturating_mul(std::mem::size_of::<SweepPoint>()))
    }
    pub(super) fn renewals(&mut self, surface: &Surface, expected: [f64;2], pending: [bool;2], post_probability: Option<f64>,
        work: &mut dyn super::inventory::SolverWork) -> crate::Result<usize> {
        let mut supported = 0;
        for ((row,_),depth) in self.rows.iter().zip(&mut self.depth) {
            depth.renewal = None;
            depth.release_values = Default::default();
            depth.inventory_value.set(None);
            depth.nodes[2] = Default::default();
            if let Some(mut next) = surface.timeline.continuation(row,self.deadline,work)? {
                next.expected = expected;
                next.post_probability = post_probability;
                // A gap at the inherited price invalidates continuation
                // evidence on that side only. Keep the full sweep there.
                next.ineligible = std::array::from_fn(|s| pending[s] || next.tails[s].carry_gap_at.is_some());
                if next.ineligible == [true; 2] { continue; }
                depth.renewal = Some(next);
                supported += 1;
            }
        }
        Ok(supported)
    }
    pub(super) fn bind_trade_sizes(&mut self, law: &super::model::MarketLaw) -> crate::Result<()> {
        let sizes = [law.channel_for_aggressor(-1)?,law.channel_for_aggressor(1)?]
            .map(|i|TradeSize::from_marks(&law.parameters.channels[i].marks));
        let [bid,ask] = sizes;
        let sizes = [bid?,ask?];
        for depth in &mut self.depth {
            depth.release_values = Default::default();
            depth.inventory_value.set(None);
            depth.sizes = sizes;
            depth.nodes = Default::default();
        }
        Ok(())
    }
    pub fn price_depth(
        &mut self,
        e: Economics,
        contract: &crate::contracts::Contract,
    ) -> Result<(), &'static str> {
        let costs = |start: &BookCut, end: &BookCut, last: &BookCut, initial: Option<usize>|
            -> Result<PathDepth, &'static str> {
            let shift = self.b.price[0].checked_sub(start.price[0]).ok_or("Unknown: path price translation")?;
            let mut f = PathDepth::default();
            for s in 0..2 {
                if initial.is_some_and(|side| side != s) { continue; }
                if initial.is_none() {
                    // A hypothetical fresh reverse is an ordinary Post.
                    // A surviving order may legally have a smaller remainder.
                    let px = end.price[s].checked_add(shift).filter(|p| *p > 0);
                    let rules = &contract.limits;
                    if let Some(atoms) = last.price[s].checked_add(shift)
                        .and_then(|p| p.checked_mul(rules.units.tick))
                        && atoms >= rules.min_price && (rules.max_price == 0 || atoms <= rules.max_price)
                        && let Ok(min) = contract.minimum_post_lots(atoms)
                    {
                        f.renewal_limits[s] = (min,rules.max_quantity/rules.units.lot);
                    }
                    if let Some(atoms) = px.and_then(|p| p.checked_mul(rules.units.tick))
                        && atoms >= rules.min_price && (rules.max_price == 0 || atoms <= rules.max_price)
                        && let Ok(min) = contract.minimum_post_lots(atoms)
                    {
                        f.fresh_limits[s] = (min,rules.max_quantity/rules.units.lot);
                    }
                    f.reverse_unpriced[s] = px.is_none();
                }
                f.exit[s].try_reserve_exact(last.levels[s].len())
                    .map_err(|_| "Unknown: terminal depth workspace")?;
                for &(p, size) in last.levels[s].iter() {
                    if p <= 0 || size <= 0 { break; }
                    // Keep the usable prefix. Never skip a bad level to use
                    // cheaper or deeper liquidity beyond it.
                    if p.checked_add(shift).and_then(|px| px.checked_mul(contract.limits.units.tick))
                        .is_none_or(|atoms| atoms <= 0) { break; }
                    let marginal = (last.mid() - p as f64)*sign(s) as f64*e.tick;
                    f.push(s,size,marginal);
                    if initial.is_some() && f.exit[s].last().is_some_and(|point|
                        point.lots >= e.inventory.unsigned_abs() as f64) {
                        break;
                    }
                }
            }
            Ok(f)
        };
        self.depth.clear();
        self.initial = if e.inventory == 0 { 0. } else {
            let side = usize::from(e.inventory < 0);
            let initial = costs(&self.b, &self.b, &self.b, Some(side))?;
            initial.sweep(side, e.inventory.unsigned_abs() as f64)
                .ok_or("Unknown: insufficient starting liquidation depth")?
        };
        self.depth.try_reserve_exact(self.rows.len()).map_err(|_| "Unknown: terminal depth workspace")?;
        for (row, _) in &self.rows {
            self.depth.push(costs(&row.start, &row.end, &row.last, None)?)
        }
        Ok(())
    }
    pub(super) fn pair_kind(a:[Action;2]) -> Option<usize> {
        let mut key=0;
        for leg in a {
            let kind=match (leg.change,leg.old.is_some(),leg.new.is_some()) {
                (false,true,false)=>0,
                (true,false,true)=>1,
                (true,true,true)=>2,
                _=>return None,
            };
            key=3*key+kind;
        }
        (key!=0).then_some(key)
    }
    fn pair_shift(&self,a:[Action;2])->f64 {
        Self::pair_kind(a).map_or(0.,|k|self.association[k])
    }
    fn calibrated(&self, a: [Action; 2], tilt: [f64; 2], placement_shift: [f64; 2],
        data: &mut [(usize, Fills, f64)]) -> Result<(), &'static str> {
        // Price calibration is conditional on the joint execution class.
        // It must not alter the probability of either fill or their intersection.
        let mut mass = [0_f64; 4];
        // Apply the matching Post or Amend command correction. Within each
        // command/FIFO branch preserve structural zeros and the joint
        // support. Rejected commands, terminations and Keep have no placement correction.
        let [x, y] = array::from_fn(|s| {
            if a[s].change && a[s].new.is_some() {
                placement_shift[s]
            } else {
                0.
            }
        });
        let z = self.pair_shift(a);
        let shifted = x != 0. || y != 0. || z != 0.;
        if [x,y,z].into_iter().chain(tilt).any(|v| !v.is_finite()) {
            return Err("Unknown: nonfinite execution calibration");
        }
        let tilted = tilt != [0.; 2];
        let mut high = [f64::NEG_INFINITY; 4];
        let mut norm = [0.; 4];
        for (idx, &(ref row, base)) in self.rows.iter().enumerate() {
            if idx % 8 == 0 && self.deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Err("Unknown: conditional execution deadline");
            }
            let mut fills = [(0.,0.);2];
            for s in 0..2 {
                let action = a[s];
                if action.old.is_none() && action.new.is_none() { continue; }
                if action.old.is_none() && action.change && action.amend_ns.is_none()
                    && let Some(leg) = action.new
                    && let Some((available,offset)) = self.depth.get(idx)
                        .and_then(|depth| depth.post_service[s][leg.k].get())
                {
                    let lots = available.min(leg.n as f64);
                    fills[s] = (lots, lots*offset);
                    continue;
                }
                if ((action.cancel_trace || action.change && !action.termination && action.new.is_none())
                    && action.old.is_some_and(|(n,_)| row.cancellation(&row.leg[s][n.k], action.cancel_ns).is_none()))
                    || action.new.is_some_and(|n| {
                        if !self.b.same_anchor(&row.start,s,n.k) { return true; }
                        let level = &row.leg[s][n.k];
                        !level.entries[row.slot(action.amend_ns)].conditional(action.visible).identified(level.total, action.old.is_some())
                    })
                    || action.old.is_some_and(|(n, _)| !self.b.same_anchor(&row.start,s,n.k) || {
                        // A complete tape with zero service at or through
                        // the incumbent cannot fill even rank zero in H.
                        let level = &row.leg[s][n.k];
                        level.outside && level.total.fill(0.) > 0.
                    })
                {
                    return Err("Unknown: entry queue coverage");
                }
                fills[s] = action.filled(row,s);
            }
            let fills = row.protected_fills(a, fills, self.protection_ns)?;
            let v = fills.map(|f| f.0);
            let group = usize::from(v[0] > 0.) + 2 * usize::from(v[1] > 0.);
            // Center the full log weight, including the kernel. Centering
            // just the tilt can underflow before the two factors cancel.
            // With no fills every tilt feature is zero. Preserve the
            // conditional kernel directly instead of taking log then exp.
            let logit = if tilted && group != 0 {
                let movement = row.end.mid() - row.start.mid();
                base.ln() + (v[0] * movement * tilt[0] + v[1] * movement * tilt[1])
            } else { base };
            if !logit.is_finite() {
                return Err("Unknown: nonfinite price tilt");
            }
            if !tilted && !shifted {
                if base < 0. { return Err("Unknown: invalid conditional path weight"); }
                data[idx] = (group, fills, base);
                continue;
            }
            if tilted && group != 0 { high[group] = high[group].max(logit); }
            mass[group] += base;
            data[idx] = (group, fills, logit);
        }
        if !tilted && !shifted { return Ok(()); }
        let original_mass = mass;
        if shifted {
            let logits = [0., x, y, x + y + z];
            // Each nonempty class contributes one log mass. Reuse it for
            // both centering and normalization, preserving structural zeros.
            let mut max = f64::NEG_INFINITY;
            for (m, logit) in mass.iter_mut().zip(logits) {
                if *m > 0. {
                    *m = m.ln() + logit;
                    max = max.max(*m);
                }
            }
            for (m, original) in mass.iter_mut().zip(original_mass) {
                if original > 0. { *m = (*m - max).exp(); }
            }
            let z = mass.iter().sum::<f64>();
            if !z.is_finite() || z <= 0. {
                return Err("Unknown: invalid calibrated mass");
            }
            for m in &mut mass { *m /= z; }
        }
        if tilted {
            for (g, _, l) in &mut data[..self.paths()] {
                if *g == 0 { continue; }
                *l = (*l - high[*g]).exp();
                norm[*g] += *l;
            }
        }
        for ((_, base), (g, _, weight)) in self.rows.iter().zip(data.iter_mut()) {
            *weight = if tilted && *g != 0 { (*weight / norm[*g]) * mass[*g] }
                else if shifted { (*base / original_mass[*g]) * mass[*g] }
                else { *base };
            if !weight.is_finite() || *weight < 0. || (*base > 0. && *weight == 0.) {
                return Err("Unknown: invalid or underflowed conditional path weight");
            }
        }
        Ok(())
    }
    // One Keep law per FIFO pair. Its calibration cannot inherit the
    // candidate's fill classes, post shift or amendment clock.
    // Populate in row order. An interrupted prefix is never a complete law.
    fn keep_law(&self, a: [Action; 2], e: Economics, tilt: [f64; 2], cache: &[KeepValue],
        data: &mut [(usize, Fills, f64)], work: &mut dyn super::inventory::SolverWork) -> Result<(), &'static str> {
        if cache.last().is_none_or(|cell| cell.get().is_some()) { return Ok(()); }
        let keep = a.map(|p| Action { old: p.old, ..Action::default() });
        self.calibrated(keep, tilt, [0.; 2], data)?;
        for ((cell, (row, _)), ((_, fills, weight), depth)) in cache.iter().zip(&self.rows)
            .zip(data.iter().zip(&self.depth))
        {
            if cell.get().is_some() { continue; }
            let value = depth.metered(work,|| row.value(*fills,keep,e,depth,self.service,self.initial,1.,self.deadline,None))
                .map(|cash| (cash,*weight));
            if let Err(reason @ ("Unknown: conditional execution deadline" | "Unknown: release work budget")) = value {
                return Err(reason);
            }
            let _ = cell.set(value);
        }
        Ok(())
    }
    #[cfg(test)]
    fn tilted(&self, a:[Action;2], e:Economics, tilt:[f64;2], shift:[f64;2],
        baseline:Option<&[KeepValue]>) -> Result<Score,&'static str> {
        let mut work=usize::MAX;
        self.tilted_metered(a,e,tilt,shift,baseline,&mut work)
    }
    // The path at `idx` was not in the measure of the decision frozen at
    // its origin. Its paired utility is that decision's own outcome, and
    // one reading of this slot over every origin. Among the sizes valued
    // at this cut keep the one nearest the frozen size, else the largest.
    pub(super) fn score_prospect(&self, idx: usize, shadow: Option<(usize, Leg)>, gain: f64) {
        let (Some((side, leg)), Some(intent)) = (shadow, self.prospects.get(idx).copied().flatten()) else { return };
        if self.ledger.unread(prospect::ALWAYS, self.rows[idx].0.start.at, side, leg.k) {
            self.keep_outcome(idx, prospect::ALWAYS, side, leg, i64::MAX, gain);
        }
        if let Some(intent) = intent.filter(|i| usize::from(i.side) == side && usize::from(i.slot) == leg.k) {
            self.keep_outcome(idx, prospect::FROZEN, side, leg, intent.lots, gain);
        }
    }
    pub(super) fn keep_outcome(&self, idx: usize, kind: u8, side: usize, leg: Leg, target: i64, gain: f64) {
        if leg.n <= 0 { return; }
        let per_lot = (gain / leg.n as f64 * 1e15).round();
        if !per_lot.is_finite() || per_lot.abs() >= i64::MAX as f64 { return; }
        let row = &self.rows[idx].0;
        let outcome = prospect::Outcome { at: row.start.at, span_ns: row.h.saturating_add(row.release_ns),
            kind, side: side as u8, slot: leg.k as u8, lots: leg.n, per_lot_femto: per_lot as i64 };
        let mut scored = self.scored.borrow_mut();
        match scored.iter_mut().find(|o| (o.at, o.kind, o.side, o.slot) == (outcome.at, kind, outcome.side, outcome.slot)) {
            Some(old) => if (leg.n - target).abs() < (old.lots - target).abs() { *old = outcome; },
            None => scored.push(outcome),
        }
    }
    /// Matured outcomes read by this cut's valuations. Frozen intents
    /// first, then every origin in origin order.
    pub(super) fn scored_prospects(&self) -> [Option<prospect::Outcome>; prospect::REPORT] {
        let mut scored = self.scored.borrow_mut();
        scored.sort_unstable_by_key(|o| (o.kind != prospect::FROZEN, o.at, o.kind, o.side, o.slot));
        array::from_fn(|i| scored.get(i).copied())
    }
    pub(super) fn tilted_metered(
        &self,
        a: [Action; 2],
        e: Economics,
        tilt: [f64; 2],
        placement_shift: [f64; 2],
        // Only valuation needs cash. Each FIFO pair owns its own slice
        // of calibrated Keep masses and cash for the lifetime of this cut.
        baseline: Option<&[KeepValue]>,
        work:&mut dyn super::inventory::SolverWork,
    ) -> Result<Score, &'static str> {
        let no_incumbent = a.iter().all(|leg| leg.old.is_none());
        let opening = baseline.is_some() && no_incumbent && e.inventory == 0 && self.initial == 0.
            && a.iter().all(|leg| leg.amend_ns.is_none()
                && leg.change == leg.new.is_some() && !leg.termination);
        if !(e.wealth > 0.
            && e.tick.is_finite() && e.tick > 0.
            && baseline.is_none_or(|k| self.depth.len() == self.rows.len()
                && (k.len() == self.rows.len() || opening && k.is_empty()))
            && e.wealth.is_finite())
            || a.iter().enumerate().any(|(s,p)| {
                (p.old.is_some() && (p.new.is_some() || p.termination || p.amend_trace) && self.b.amend.is_none())
                    || p.new.is_some_and(|l| l.k >= self.b.anchors(s) || l.n <= 0)
                    || p.old.is_some_and(|(l,_)| l.k >= self.b.anchors(s) || l.n <= 0)
            })
        {
            return Err("Unknown: invalid valuation inputs");
        }
        let a: [Action;2] = array::from_fn(|s| {
            let mut p = a[s].bind_depth(&self.b,s);
            p.cancel_ns = self.b.cancel;
            if p.amend_trace || p.old.is_some() && (p.new.is_some() || p.termination) {
                p.amend_ns = self.b.amend;
            }
            p
        });
        let mut result = Score::default();
        let initial = self.initial;
        // A single opening Post on a passive slot is the frozen class.
        let shadow = opening.then(|| match [a[0].new, a[1].new] {
            [Some(leg), None] => Some((0, leg)),
            [None, Some(leg)] => Some((1, leg)),
            _ => None,
        }).flatten().filter(|(_, leg)| leg.k < prospect::CLASSES);
        // Only one fixed new leg with no sibling can replenish. All rows
        // of this proposal therefore update the same two size policies.
        let mut policies = [Some(refill::Policy::default()); 2];
        let mut data = self.calibration.try_borrow_mut().map_err(|_| "Unknown: nested calibration")?;
        if !opening && let Some(cache) = baseline {
            self.keep_law(a, e, tilt, cache, &mut data, work)?;
        }
        self.calibrated(a, tilt, placement_shift, &mut data)?;
        let mut mean = [[0.; 2]; 4];
        let mut seen = [0.; 4];
        let mid = self.b.mid();
        for (idx, (&(ref row, _), &(g, fills, w))) in self.rows.iter().zip(data.iter()).enumerate() {
            if w == 0. && baseline.is_none() { continue; }
            result.outcomes[g] += w;
            let v = fills.map(|f| f.0);
            if opening && g == 0 {
                // Both the post and flat Keep have zero cash in this class.
                // A surviving post still reserves capital from ACK through H.
                // A missing arrival has no resting generation on that path.
                let reserved = [0,1].map(|s| a[s].new.map_or(0, |leg|
                    if row.leg[s][leg.k].entries[0].queue.is_some() { leg.n } else { 0 }));
                result.reserved_lot_seconds += w * (capital_lots(0., reserved.map(|n| n as f64))
                    * row.h.saturating_sub(row.lag) as f64 * 1e-9);
                result.arithmetic.get_or_insert(Interval::point(0.));
                self.score_prospect(idx, shadow, 0.);
                self.score_front(idx, shadow, a, e, work)?;
                continue;
            }
            let origin = row.start.mid();
            let movement = row.end.mid() - origin;
            result.joint += w * f64::from(g == 3);
            let adverse = (g != 0).then(|| {
                let moves = [row.arrival_mid - origin, movement, row.last.mid() - origin];
                array::from_fn::<_, 3, _>(|j| self.support.moves[j] - moves[j])
            });
            for (i, lots) in v.into_iter().enumerate() {
                result.fills[i] += w * f64::from(lots > 0.);
                result.lots[i] += w * lots;
                if lots > 0. && let Some(moves) = adverse {
                    let mass = w * lots * sign(i) as f64;
                    for (total, change) in result.adverse[i].iter_mut().zip(moves) {
                        *total += mass * change;
                    }
                }
            }
            // Preserve the product order of each estimator for rounding.
            let Some(cache) = baseline else {
                let f = v.map(|n| n * movement);
                // Within a fixed fill class the tilt derivative is its
                // unnormalised centered scatter. Merge a point with the
                // running measure; singleton and constant classes are
                // exactly zero, even with fractional class probability.
                let prior = seen[g];
                seen[g] += w;
                let delta = [f[0] - mean[g][0], f[1] - mean[g][1]];
                let scatter = w * (prior / seen[g]);
                for i in 0..2 {
                    result.lots2[i] += w * v[i] * v[i];
                    result.mark[i] += w * f[i];
                    mean[g][i] += (w / seen[g]) * delta[i];
                    for j in 0..2 {
                        result.sensitivity[i][j] += scatter * (delta[i] * delta[j]);
                        if !a[i].cancel_trace || j == 0 {
                            result.cumulative[i][j] += w * f64::from(v[i] > 0. && a[i].at(row, i, j).0 > 0.);
                        }
                    }
                }
                result.cross += w * v[0] * v[1];
                continue;
            };
            row.attribute_service(&mut result, a, v, e.inventory, w, self.pending_amend_remaining, self.protection_ns);
            for i in 0..2 {
                result.mark[i] += w * v[i] * movement;
            }
            result.maker_notional += w * maker_notional(fills, mid, e.tick);
            let depth = &self.depth[idx];
            let before_capital = [result.release_lot_seconds, result.renewal_lot_seconds];
            let cash = depth.metered(work,|| row.value(fills,a,e,depth,self.service,initial,w,self.deadline,Some(&mut result)))?;
            if opening {
                // The replenishment comparison prices one reverse rank.
                if cash.open.is_some() { policies = [None; 2]; }
                if let Some(refill) = self.refill && matches!(g,1|2) && w > 0. {
                    let s = g-1;
                    // Only a complete opening with no other installed
                    // generation can support two fresh placements at H.
                    // A surviving sibling stays in the carried-order model.
                    if a[1-s].new.is_none() && a[s].new.is_some_and(|leg| v[s] == leg.n as f64)
                    {
                        let original = [result.release_lot_seconds-before_capital[0],
                            result.renewal_lot_seconds-before_capital[1]];
                        refill.observe(&mut policies, row, depth, self.service[0], e, s, v[s], w, cash, original);
                    }
                }
                // U(0) and all Keep cash attributions vanish under any
                // calibrated measure. Retain the proposal's own weight.
                // An open reverse rank moves only the conditional part.
                let level = utility(cash.anchor.net,e.wealth);
                let span = cash.du_span().map(|du| level + du);
                let diff = span[0];
                if span.iter().any(|v| !v.is_finite()) { return Err("Unknown: nonfinite paired utility"); }
                result.bounded |= cash.open.is_some();
                result.hold_cash[0] += w * cash.anchor.at_hold;
                result.released_cash[0] += w * cash.marked;
                result.hold_gain += w * utility(cash.anchor.at_hold,e.wealth);
                result.marked_gain += w * (utility(cash.anchor.after_maker,e.wealth) + cash.dm);
                result.renewal_gain += w * cash.renewal_gain;
                result.gain += w * diff;
                result.add_utility(w, utility_span(span)?)?;
                if diff != 0. { result.signed_mass[usize::from(diff < 0.)] += w; }
                self.score_prospect(idx, shadow, diff);
                self.score_front(idx, shadow, a, e, work)?;
                continue;
            }
            let (k,wk) = (*cache[idx].get().ok_or("Unknown: missing Keep measure")?)?;
            {
                let dw = w - wk;
                // Calibration changes fill likelihoods, not the unconditional
                // return of inventory already owned. Compare each policy to
                // the same path B with no orders through H and normal release.
                // w(A-B) - wk(K-B) = w(A-K) + (w-wk)(K-B).
                if dw != 0. && !no_incumbent {
                    let common = depth.metered(work,|| row.inventory_value(e,depth,self.service,initial,self.deadline))?;
                    let span = depth.metered(work,|| row.gain_span(k,common,e,depth,self.service,initial))?;
                    let correction = span[0];
                    result.bounded |= span[0] != span[1];
                    result.gain += dw * correction;
                    result.add_utility(dw, utility_span(span)?)?;
                    result.marked_gain += dw * (utility_gain(k.anchor.after_maker,
                        common.anchor.after_maker,initial,e.wealth) + (k.dm-common.dm));
                    result.hold_gain += dw * utility_gain(k.anchor.at_hold,common.anchor.at_hold,initial,e.wealth);
                    result.renewal_gain += dw * (k.renewal_gain-common.renewal_gain);
                    result.keep_cash -= dw * (k.net-common.net);
                    result.released_cash[1] -= dw * (k.marked-common.marked);
                    result.hold_cash[1] -= dw * (k.anchor.at_hold-common.anchor.at_hold);
                }
                // Each term is enclosed over its own open ranks. The
                // weights are fixed by the fills, never by the rank.
                let span = depth.metered(work,|| row.gain_span(cash,k,e,depth,self.service,initial))?;
                let diff = span[0];
                let marked = utility_gain(cash.anchor.after_maker,k.anchor.after_maker,initial,e.wealth) + (cash.dm-k.dm);
                if span.iter().any(|v| !v.is_finite()) {
                    return Err("Unknown: nonfinite paired utility");
                }
                result.bounded |= span[0] != span[1];
                // Attribution only. A nonfinite mark suppresses the optional
                // attribution vector in decide::attribution, never the gain.
                for (i, path) in [cash, k].iter().enumerate() {
                    result.hold_cash[i] += w * (path.anchor.at_hold + initial);
                    result.released_cash[i] += w * (path.marked + initial);
                }
                result.hold_gain += w * utility_gain(cash.anchor.at_hold, k.anchor.at_hold, initial, e.wealth);
                result.marked_gain += w * marked;
                result.renewal_gain += w * (cash.renewal_gain-k.renewal_gain);
                result.keep_cash += w * (k.net + initial);
                result.gain += w * diff;
                result.add_utility(w, utility_span(span)?)?;
                let fill_sign = [g != 0 && diff > 0., g != 0 && diff < 0.];
                for (mass, active) in result.signed_mass.iter_mut().zip(fill_sign) {
                    if active { *mass += w; }
                }
            }
        }
        if self.deadline.is_some_and(|until| std::time::Instant::now() >= until) {
            return Err("Unknown: conditional execution deadline");
        }
        if baseline.is_none() {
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
        if result.bounded {
            // Publish the lower endpoint, as the missing-entry interval
            // does. Service attribution belongs to one rank only.
            result.gain = result.arithmetic.map_or(result.gain, |v| v.lower);
            result.unobserved_service = [true; 2];
        }
        if opening && let Some(refill) = self.refill {
            let (first, _) = self.rows.first().ok_or("Unknown: empty refill horizon")?;
            refill::Refill::choose(policies, &mut result, first.h, refill.capital_share)?;
        }
        result.initial_credit = initial;
        result.raw_cash += initial;
        result.net_cash += initial;
        if !result.gain.is_finite() || !result.keep_cash.is_finite() || !result.net_cash.is_finite() {
            return Err("Unknown: nonfinite paired moments");
        }
        Ok(result)
    }
    // The first two structural slots belong to the reservation neighbours.
    // Keep the service boundary, working generation and pending side intact.
    pub(super) fn project_prices(&mut self, surface: &Surface, target: [Option<f64>; 2],
        work: &mut dyn super::inventory::SolverWork) -> crate::Result<()> {
        let mut b = self.b.clone();
        for s in 0..2 {
            let Some(center) = target[s] else { continue };
            if !center.is_finite() { return Err("Unknown: invalid reservation price".into()); }
            let ticks = [center.floor(), center.ceil()];
            for price in ticks {
                if price < 1. || price >= i64::MAX as f64 { continue; }
                let px = price as i64;
                if (px - b.price[1-s]) * sign(s) >= 0 ||
                    (0..b.anchors(s)).any(|j| b.px(s,j) == px) { continue; }
                let Some(k) = (BASE..GRID-2).find(|&k| !ticks.contains(&(b.px(s,k) as f64))) else { continue };
                let prior = b.structure[s][k-BASE];
                b.structure[s][k-BASE] = (px - b.price[s]) * sign(s);
                if b.visible_depth(s,k).is_none() { b.structure[s][k-BASE] = prior; }
            }
        }
        if b.structure==self.b.structure {return Ok(());}
        work.charge(self.rows.len())?;
        if !self.rows.iter().all(|(row,_)|surface.timeline.covers(row,&b,[row.lag,row.h,row.release_ns])) {
            // The additional tick is not in the common observation domain.
            return Ok(());
        }
        // An optional price is all-or-nothing. A failed mapping must not
        // mix two grids or invalidate the original set of executable ticks.
        let mut projected = Vec::new();
        super::inventory::reserve_solver_items::<(Arc<Sample>, f64)>(work,self.rows.len())?;
        projected.try_reserve_exact(self.rows.len()).map_err(|_| "Unknown: price workspace")?;
        for (row,w) in &self.rows {
            let key=[row.lag,row.h,row.release_ns];
            let Some(mapped)=surface.timeline.interval(row,&b,key,self.deadline,work)? else {
                if self.deadline.is_some_and(|d|std::time::Instant::now()>=d) {
                    return Err("Unknown: conditional execution deadline".into());
                }
                return Ok(());
            };
            if mapped.start.at!=row.start.at || mapped.end.price!=row.end.price ||
                mapped.last.price!=row.last.price || mapped.arrival_mid!=row.arrival_mid ||
                mapped.x!=row.x {
                return Ok(());
            }
            projected.push((mapped,*w));
        }
        self.rebuilt+=projected.len() as u64;
        self.rows=projected;
        self.b=b;
        Ok(())
    }
    // Continuous reservation prices are proposals, never an additional
    // P&L term. Integrate marginal utility at the midpoint inventory of
    // each proposed transaction. Include every path, even without prints.
    pub(super) fn reservations(&self,e:Economics, lots:[Option<i64>;2], work:&mut dyn super::inventory::SolverWork) -> crate::Result<[f64;2]> {
        if !(e.wealth>0. && e.wealth.is_finite() && e.tick>0. && e.tick.is_finite()) {
            return Err("Unknown: reservation units".into());
        }
        let q = [0,1].map(|s|e.inventory as f64+0.5*sign(s) as f64*lots[s].unwrap_or(0) as f64);
        let fair = self.fair_ticks()[1];
        let mut mass = [0.;2];
        let mut premium = [0.;2];
        let after = [0,1].map(|s| lots[s].filter(|&n| n > 0)
            .and_then(|n| e.inventory.checked_add(sign(s) * n)));
        let mut pressure = after.map(|q| q.map(|_| 0.));
        for (row,w) in &self.rows {
            let costs = if pressure.iter().any(Option::is_some) {
                let next = [0,1].map(|s| pressure[s].and(after[s]));
                row.residual_pressures([Some(e.inventory), next[0], next[1]], self.service[0], work)?
            } else { [None; 3] };
            let movement = row.end.mid()-row.start.mid();
            for s in 0..2 {
                let z = (q[s]*movement*e.tick+self.initial)/e.wealth;
                let marginal = if z<0. {1.-z} else {1./(1.+z)};
                mass[s] += w*marginal;
                premium[s] += w*marginal*(movement-self.support.moves[1]);
                pressure[s] = if let (Some(total), Some(before), Some(n), Some(cost)) =
                    (pressure[s], costs[0], lots[s], costs[s+1])
                {
                    Some(total+w*marginal*(cost-before)/(sign(s) as f64*n as f64))
                } else {None};
            }
        }
        let price = [0,1].map(|s|fair+(premium[s]-pressure[s].unwrap_or(0.))/mass[s]);
        if price.iter().all(|v|v.is_finite()) { Ok(price) }
        else { Err("Unknown: reservation support".into()) }
    }
    // Local affine continuation of paired wealth around the lower corner.
    // Return lattice neighbours only. Every proposal still needs full repricing.
    pub fn joint_sizes(
        &self,
        legs: [Leg; 2],
        upper: [i64; 2],
        old: [Option<(Leg, i64)>; 2],
        e: Economics,
        work:&mut dyn super::inventory::SolverWork,
    ) -> Result<Vec<[i64; 2]>, &'static str> {
        let min = legs.map(|l| l.n);
        // Missing curvature at one corner does not erase independent
        // candidates or renormalize the path measure.
        let corners = || vec![upper, [min[0], upper[1]], [upper[0], min[1]]];
        let mut h = [[0.; 2]; 2];
        let mut g = [0.; 2];
        let initial = self.initial;
        let actions = array::from_fn(|s| Action {
            old: old[s],
            amend_ns: old[s].and(self.b.amend),
            ..Action::post(legs[s]).bind_depth(&self.b,s)
        });
        for (&(ref row, w), cost) in self.rows.iter().zip(&self.depth) {
            let Ok(fills) = row.protected_fills(actions, row.fills(actions), self.protection_ns) else { return Ok(corners()) };
            let inventory = e.inventory as f64 + (fills[0].0 - fills[1].0);
            let mut base = None;
            let mut slopes = [0.; 2];
            for s in 0..2 {
                if upper[s] == min[s] { continue; }
                let mut next = actions;
                next[s].new = Some(Leg { n: min[s] + 1, ..legs[s] });
                let Ok(changed) = row.protected_fills(next, row.fills(next), self.protection_ns) else { return Ok(corners()) };
                // At unchanged fills only the surviving reverse order
                // can change terminal cash. The other side's extra lot
                // affects capital, which the full scorer prices separately.
                if changed == fills
                    && (fills.iter().any(|f| f.0 > 0.) || inventory == 0. || s != usize::from(inventory > 0.)) {
                    continue;
                }
                let anchor = match base {
                    Some(value) => value,
                    None => {
                        let v = match cost.metered(work, || row.value(fills,actions,e,cost,self.service,initial,1.,self.deadline,None)
                            .and_then(Value::exact)) {
                    Ok(v) => v,
                    Err(reason @ ("Unknown: conditional execution deadline" | "Unknown: release work budget")) => return Err(reason),
                    Err(_) => return Ok(corners()),
                };
                        base = Some(v.net);
                        v.net
                    }
                };
                let v = match cost.metered(work, || row.value(changed,next,e,cost,self.service,initial,1.,self.deadline,None)
                    .and_then(Value::exact)) {
                    Ok(v) => v,
                    Err(reason @ ("Unknown: conditional execution deadline" | "Unknown: release work budget")) => return Err(reason),
                    Err(_) => return Ok(corners()),
                };
                slopes[s] = v.net - anchor;
            }
            let Some(base) = base else { continue; };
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
        Ok(out)
    }
    // Linear scan at a common price-comparison scale. This first-lot
    // mark is only a reason to refine. Final scoring always includes
    // the actual joint release and the full queue posterior.
    pub(super) fn service_profile(&self, s: usize, leg: Leg, cap: i64, e: Economics, reservation: f64,
        audit: &mut super::select::ServiceEvidence)
        -> Option<(i64, ServiceProfile)> {
        if self.b.resting[s] && self.b.amend.is_none() { return None; }
        let mut profile = ServiceProfile::default();
        let mut max = 0;
        let visible = self.b.visible_depth(s,leg.k);
        let (mut unknown, mut positive) = (0., 0.);
        let mut bounded = true;
        for (i, &(ref row,w)) in self.rows.iter().enumerate() {
            let level = &row.leg[s][leg.k];
            let entry = level.entries[row.slot(if self.b.resting[s] { self.b.amend } else { None })].conditional(visible);
            if !self.b.same_anchor(&row.start,s,leg.k) || !entry.identified(level.total, self.b.resting[s])
                || entry.outside && reduces_inventory(s,e.inventory) {
                audit.unknown_paths += 1;
                unknown += w;
                // A fresh Post beside an order resting on the other side
                // is valued by the same interval. An amendment of this
                // side has no enclosure and stays uncovered.
                bounded &= !self.b.resting[s]
                    && self.b.same_anchor(&row.start,s,leg.k);
                let support = (level.total.at-entry.before.at)+(level.total.through-entry.before.through);
                if !support.is_finite() || support < 0. { return None; }
                max = max.max(cap.min(support.ceil() as i64));
                if reduces_inventory(s,e.inventory) {
                    max=max.max(cap.min(level.tail.carry.fill(0.).ceil() as i64));
                }
                continue;
            }
            audit.resolved_paths += u32::from(entry.outside);
            let available = entry.fill(level.total);
            if !self.b.resting[s] && let Some(depth) = self.depth.get(i) {
                let offset = row.start.px(s,leg.k) as f64 - row.start.mid();
                depth.post_service[s][leg.k].set(Some((available,offset)));
            }
            let d = (available as i64).min(cap);
            // A post with no fills by H may still release inventory during R.
            if entry.queue.is_some() { profile.max_hold = profile.max_hold.max(d); }
            if entry.queue.is_some() && available == 0. && reduces_inventory(s,e.inventory) {
                let mut extra = level.tail.carry.fill(0.).ceil() as i64;
                // This is a support bound, never a forecast. Only the
                // surviving generation at T's touch can serve during renewal.
                if row.start.px(s,leg.k) == row.last.price[s]
                    && let Some(next) = self.depth.get(i).and_then(|f| f.renewal.as_ref())
                    && !next.ineligible[s]
                {
                    profile.renewable = true;
                    if next.expected[s] > 0. {
                        // Service in R and renewal are mutually exclusive
                        // for the surviving generation under fill protection.
                        extra = extra.max(next.tails[s].carry.fill(0.).ceil() as i64);
                    }
                }
                max = max.max(extra.min(cap));
            }
            if d <= 0 { continue; }
            audit.positive_paths += 1;
            positive += w;
            max = max.max(d);
            let y = sign(s) as f64 * (row.end.mid() - row.start.px(s,leg.k) as f64) * e.tick;
            // Shift the unconditional mean to the inventory reservation.
            // Preserve the fill-conditioned residual, including adverse selection.
            // The reservation already prices inventory, so no second carry term.
            let g = w * (y + sign(s) as f64 * (reservation - self.fair_ticks()[1]) * e.tick);
            let h = w * y * y;
            if !g.is_finite() || !h.is_finite() { return None; }
            let f = d.min(leg.n - 1) as f64;
            profile.initial += f*(g - 0.5*f*h/e.wealth);
            if d < leg.n { profile.partial = true; }
            else {
                if profile.knots.len() == profile.knots.capacity() {
                    profile.knots.try_reserve(1).ok()?;
                }
                profile.knots.push((d,w,g,h));
            }
        }
        audit.unknown_pico = (unknown * 1e12).round() as u64;
        audit.positive_pico = (positive * 1e12).round() as u64;
        audit.max_hold_lots = profile.max_hold;
        audit.max_lots = max;
        // Never drop unidentified mass or renormalize the observed paths.
        if audit.unknown_paths > 0 {
            if !bounded { return None; }
            profile.incomplete = true;
            self.incomplete[s].set(self.incomplete[s].get() | (1u64 << leg.k));
        }
        profile.initial.is_finite().then_some((max,profile))
    }
}
impl ServiceProfile {
    pub(super) fn bytes(&self) -> usize {
        self.knots.capacity() * std::mem::size_of::<(i64, f64, f64, f64)>()
    }
    pub(super) fn target(self, min: i64, e: Economics) -> Option<(f64, i64)> {
        if self.incomplete { return None; }
        let Self { mut knots, partial, initial: initial_marginal, .. } = self;
        knots.sort_unstable_by_key(|v| v.0);
        if knots.is_empty() {
            return partial.then_some((initial_marginal, min));
        }

        // Reverse addition avoids losing rare large fills to 1-CDF cancellation.
        let mut tail = [0.; 3];
        for (_, p, g, h) in knots.iter_mut().rev() {
            for (i, m) in [p, g, h].into_iter().enumerate() {
                tail[i] += *m;
                *m = tail[i]
            }
        }
        let mut left = min;
        let mut sum = initial_marginal;
        let mut best = (f64::NEG_INFINITY, min);
        for (end, mass, g, h) in knots {
            // Piecewise quadratic in executable lots, including partial fills.
            // Nonlinear release, amendments and opposite fills are repriced in cash().
            if mass <= 0.
                || !mass.is_finite()
                || !g.is_finite()
                || !h.is_finite()
            {
                return None;
            }
            if end >= left {
                let root = if h > 0. {
                    (e.wealth * g / h).clamp(left as f64, end as f64)
                } else {
                    left as f64
                };
                for n in [left, root.floor() as i64, root.ceil() as i64, end] {
                    let u = left as f64 - 1.;
                    let v = n as f64;
                    let j = sum + (v - u) * g - (v - u) * (v + u) * h / (2. * e.wealth);
                    if j > best.0 {
                        best = (j, n)
                    }
                }
                let u = left as f64 - 1.;
                let v = end as f64;
                sum += (v - u) * g - (v - u) * (v + u) * h / (2. * e.wealth);
                left = end.saturating_add(1);
            }
        }
        best.0.is_finite().then_some(best)
    }
}
impl Surface {
    pub fn current_ns(&self) -> u64 { self.last.at }
    pub(crate) fn private_transition(&mut self, now_ns: u64) {
        self.private_transition_ns = Some(now_ns);
    }
    pub(super) fn ticker_after_transition(&self, received_ns: u64) -> bool {
        self.private_transition_ns.is_some_and(|at| received_ns > at)
    }
    // A local preparation followed by withdrawal can leave the original
    // external ladder intact. Check identity before pricing it again.
    // This never publishes an origin or clears the private transition.
    pub(super) fn unchanged_external(&self, b: &BookCut) -> bool {
        self.private_transition_ns.is_some() && b.at != 0 && self.last.at == b.at
            && self.last.price == b.price && self.last.depth == b.depth
            && self.last.levels == b.levels
    }
    pub fn current(&self) -> BookCut {
        if self.private_transition_ns.is_some() { BookCut::default() } else { self.last.clone() }
    }
}

#[cfg(test)]
pub(super) fn fixture_law() -> super::model::MarketLaw {
    use super::model::{ConditionalExposureEvidence, MarketFeature, MarketLaw, Watermark};
    let cut = Watermark { sequence:1, chain_sha256:"0".repeat(64) };
    let parameters = crate::joint::response::conditional_flow_tests::parameters();
    let id = crate::joint::controller::fingerprint(&parameters).unwrap();
    MarketLaw {
        time_origin_ns: 1, instrument: "test".into(), parameters,
        conditional_exposure: ConditionalExposureEvidence::empty(id.clone(), cut.clone()),
        parameters_sha256: id,
        features: vec![MarketFeature::Intercept, MarketFeature::DepthImbalance{levels:1}],
        trained_through: cut, qualification: None, memory_initialization: None, prehistory_cut: None,
    }
}

#[cfg(test)]
pub(super) fn opening_fixture(run: impl FnOnce(Query)) {
    let mut row = tests::sample();
    // This fixture needs a queue which can absorb the entire print.
    row.leg[0][0].total.rank_cap = None;
    row.release[1].queue = Some(0);
    row.release[1].late.at = 1.;
    row.release[1].volume = [1.;2];
    let mut next = row.clone();
    next.start.at += row.h + row.release_ns;
    let mut q = tests::query(&row,&next);
    q.service[0][1] = 1.;
    run(q)
}

#[cfg(test)]
pub(super) fn paired_fixture(run: impl FnOnce(Query)) {
    let row = tests::sample();
    let mut next = row.clone();
    next.start.at += row.h + row.release_ns;
    next.last.price = [101,103];
    next.last.levels = next.last.price.map(|p| Arc::new(vec![(p,2)]));
    run(tests::query(&row,&next))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn sample() -> Sample {
        let mut b = BookCut {
            at: 1,
            cancel: Some(2),
            price: [99, 101],
            depth: [2, 2],
            ..Default::default()
        };
        b.levels = [Arc::new(vec![(99,2)]),Arc::new(vec![(101,2)])];
        let mut surface = Surface::default();
        surface.observe(b.clone(), Some((8, 2, 8)), Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        let mut row = surface.active[0].clone();
        row.advance(3, &b);
        row.print(4, 0, 99, 3., b.mid(),true);
        row.advance(17, &b);
        row
    }

    #[test]
    fn private_only_transition_hides_cut_but_preserves_public_history() {
        let mut surface = Surface::default();
        let law = fixture_law();
        let mut b = sample().last;
        b.at = 1;
        surface.observe(b.clone(),Some((8,2,8)),vec![],&law,|_,_|Some(2));
        surface.private_transition(2);
        assert!(!surface.ticker_after_transition(2));
        assert!(surface.ticker_after_transition(3));
        assert_eq!(surface.current().at,0);
        surface.print(4,0,99,3,true);
        b.at = 17;
        surface.observe(b,None,vec![],&law,|_,_|Some(2));
        assert_eq!(surface.current().at,17);
        assert_eq!(surface.samples[0].leg[0][0].total.at,3.);
    }

    #[test]
    fn continuous_book_matures_frozen_paths_during_a_forecast_gap() {
        let mut b = sample().last;
        let mut surface = Surface::default();
        surface.observe(b.clone(), Some((8, 2, 8)), Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        b.at += 3;
        surface.observe(b.clone(), None, Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        surface.print(b.at + 1, 0, 99, 3,true);
        b.at += 13;
        surface.observe(b.clone(), None, Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        assert_eq!(surface.current_ns(), b.at);
        assert_eq!((surface.started, surface.matured, surface.dropped), (1, 1, 0));
        assert_eq!(surface.samples[0].leg[0][0].total.at, 3.);
        assert!(surface.active.is_empty());
    }

    #[test]
    fn fifo_uses_depth_beyond_funded_sweep_without_retroactive_updates() {
        let mut b = sample().last;
        let mut surface = Surface::default();
        surface.observe(b.clone(), Some((8, 2, 8)), Vec::new(), &crate::control::surface::fixture_law(), |_, px| if px == 98 { Some(7) } else { Some(2) });
        b.at += 2;
        surface.observe(b, Some((8, 2, 8)), Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(0));
        let row = &surface.active[0];
        assert_eq!(row.start.px(0, 1), 98);
        assert_eq!(row.leg[0][1].entries[0].queue, Some(7));
        assert_eq!(row.leg[0][1].observed, Some(0));
    }

    #[test]
    fn distinct_arrivals_share_service_but_never_pre_arrival_fills() {
        let mut b = sample().last;
        b.amend = Some(4);
        b.cancel = Some(3);
        let mut surface = Surface::default();
        surface.observe(b.clone(),Some((8,2,8)),Vec::new(), &crate::control::surface::fixture_law(),|_,_| Some(2));
        surface.print(3,0,99,3,true);
        surface.print(4,0,99,1,true);
        surface.print(5,0,99,3,true);
        let row = &surface.active[0];
        let l = row.leg[0][0];
        assert_eq!(l.total.at,7.);
        assert_eq!(l.entries[0].fill(l.total),5.);
        assert_eq!(l.before_cancel.unwrap().at,3.);
        assert_eq!(l.entries[1].fill(l.total),1.);
        b.bind_working(0,99);
        assert_eq!(mismatch(row,&b,8,2,8),None);
        b.cancel = Some(4);
        b.amend = Some(2);
        assert_eq!(mismatch(row,&b,8,2,8),None);
        assert_eq!(row.cancellation(&l,b.cancel).unwrap().at,4.);
        assert_eq!(row.slot(b.amend),0);
        b.cancel = Some(5);
        assert_eq!(mismatch(row,&b,8,2,8),Some(2));
        b.cancel = Some(3);
        b.bind_working(0,80);
        assert_eq!(mismatch(row,&b,8,2,8),Some(4));
    }

    #[test]
    fn sweep_requires_observed_quantity_and_prices_partial_last_level() {
        let mut depth = PathDepth::default();
        for _ in 0..8 { depth.push(0,1,2.); }
        depth.push(0,2,4.);
        assert_eq!(depth.sweep(0,9.),Some(20.));
        assert_eq!(depth.sweep(0,11.),None);
    }

    #[test]
    fn exact_spread_does_not_dilute_kernel_coordinates() {
        let mut row = sample();
        let mut scale = scale::Scale::default();
        row.x = [0.; D];
        scale.learn(&row);
        row.start.at += row.h + row.release_ns;
        row.x[0] = 1.;
        row.x[5] = 1.;
        scale.learn(&row);
        // n=2, scatter=1/2. No other soft coordinate varies.
        assert!((scale.distance(&[0.; D], &row.x) - 4. / 3.).abs() < 1e-12);
    }

    pub(super) fn query<'a>(row: &'a Sample, next: &'a Sample) -> Query {
        let rows = vec![(Arc::new(row.clone()), 0.5), (Arc::new(next.clone()), 0.5)];
        Query {
            protection_ns: None,
            pending_amend_remaining: [0; 2],
            refill: None,
            association: [0.;9],
            incomplete: Default::default(),
            calibration: std::cell::RefCell::new(vec![(0, [(0.,0.);2], 0.); rows.len()]),
            rebuilt:0,duplicate:0,deadline:None,
            service: Default::default(),
            b: row.start.clone(),
            support: PathSupport::measure(&rows).unwrap(),
            rows,
            depth: [row,next].map(|r| {
                let mut depth = PathDepth { fresh_limits: [(1,i64::MAX);2], ..PathDepth::default() };
                for s in 0..2 {
                    for &(px,n) in r.last.levels[s].iter() {
                        depth.push(s,n,(r.last.mid()-px as f64)*sign(s) as f64*E.tick);
                    }
                }
                depth
            }).into_iter().collect(),
            initial: 0.,
            prospects: Vec::new(),
            ledger: Default::default(),
            scored: Default::default(),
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
    };

    #[test]
    fn local_target_uses_conditional_edge_curvature_and_service_support() {
        let profile = |edge| ServiceProfile {
            knots: vec![(8, 1., edge, 25.)], ..Default::default()
        };
        assert_eq!(profile(1.).target(1,E), Some((2.,4)));
        assert_eq!(profile(3.).target(1,E).unwrap().1,8);
        assert_eq!(profile(-1.).target(1,E).unwrap().1,1);
        assert!(ServiceProfile { incomplete:true, ..profile(2.) }.target(1,E).is_none());
        assert_eq!(ServiceProfile { partial:true, initial:0.25, ..Default::default() }
            .target(3,E),Some((0.25,3)));
    }

    #[test]
    fn opposite_fifo_survives_partial_and_full_adds_but_never_overshoots() {
        let row = sample();
        for (opening, reverse, inherited) in [(4,3,true),(2,3,true),(4,5,false)] {
            let actions = [Action { old:Some((Leg{k:0,n:opening},0)), ..Default::default() },
                Action { old:Some((Leg{k:0,n:reverse},1)), ..Default::default() }];
            let e = Economics { inventory:1,..E };
            let pos = FilledPosition::new(row.fills(actions),e);
            let exit = row.exit_order(pos,actions,e,&PathDepth::default()).unwrap();
            assert_eq!(exit.carry.is_some(), inherited);
            if let Some((leg,left,rank)) = exit.carry {
                assert_eq!((leg.n,left,rank),(reverse,reverse as f64,1.));
            }
        }
    }

    #[test]
    fn reservations_include_unfilled_paths_and_inventory_direction() {
        let mut a=sample();
        a.leg[0][0].total=Print::default();
        a.last.levels[0]=Arc::new(vec![(99,6)]);
        let mut b=a.clone();
        b.start.at+=a.h+a.release_ns;
        a.end.price=[97,99];
        b.end.price=[103,105];
        let q=query(&a,&b);
        assert_eq!(q.fair_ticks()[1],101.);
        assert_eq!(q.price_variance()[1],9.);
        let mut work=100;
        let flat=q.reservations(E,[Some(1);2],&mut work).unwrap();
        let long=q.reservations(Economics{inventory:5,..E},[Some(1);2],&mut work).unwrap();
        assert!(flat[0]<101. && flat[1]>101.);
        assert!(long[0]<flat[0] && long[1]<flat[1]);
    }

    #[test]
    fn pressure_uses_service_and_never_drops_an_uncovered_path() {
        let mut a=sample();
        a.last.levels[0]=Arc::new(vec![(99,1),(96,5)]);
        a.release[1].late.at=4.;
        a.release[1].queue=Some(1);
        a.release[1].volume[0]=4.;
        let mut work=100;
        assert_eq!(a.residual_pressures([Some(3),None,None],[0.,0.],&mut work).unwrap()[0],Some(9.));
        assert_eq!(a.residual_pressures([Some(3),None,None],[0.,2.],&mut work).unwrap()[0],Some(5.));
        assert_eq!(a.residual_pressures([Some(3),None,None],[0.,4.],&mut work).unwrap()[0],Some(0.));
        let mut b=a.clone();
        b.start.at+=a.h+a.release_ns;
        b.last.levels[0]=Arc::new(vec![(99,2)]);
        let q=query(&a,&b);
        let r=q.reservations(Economics{inventory:2,..E},[Some(1);2],&mut work).unwrap();
        assert_eq!(r[0],100.);
        assert_eq!(r[1],97.5);
        assert!(q.reservations(E,[Some(1);2],&mut 0).is_err());
    }

    #[test]
    fn joint_shift_changes_dependence_without_filling_empty_classes() {
        let a=sample();
        let mut b=a.clone();
        b.start.at+=a.h+a.release_ns;
        b.leg[1][0].total.at=3.;
        let mut q=query(&a,&b);
        q.association[4]=3_f64.ln();
        let v=q.tilted([Action::post(LEG);2], E,[0.;2],[0.;2],None).unwrap();
        assert_eq!(v.outcomes[0],0.);
        assert_eq!(v.outcomes[2],0.);
        assert!((v.joint-0.75).abs()<1e-12);
    }

    #[test]
    fn tilt_response_is_centered_within_each_fill_class() {
        let mut row = sample();
        row.end.price = [98, 100];
        let mut next = row.clone();
        next.start.at += row.h + row.release_ns;
        let forecast = |other: &Sample| {
            let mut q = query(&row, other);
            q.rows[0].1 = 0.3;
            q.rows[1].1 = 0.7;
            q.tilted([Action::post(LEG), Action::default()], E, [0.; 2], [0.; 2], None).unwrap()
        };
        assert_eq!(forecast(&next).sensitivity, [[0.; 2]; 2]);
        next.end.price = [100, 102];
        let measured = forecast(&next);
        assert!((measured.sensitivity[0][0] - 0.84).abs() < 1e-14);
        next.leg[0][0].total = Print::default();
        assert_eq!(forecast(&next).sensitivity, [[0.; 2]; 2]);
    }

    #[test]
    fn price_tilt_reweights_cash_without_moving_execution_mass() {
        let mut a = sample();
        a.end.price = [98,100];
        let mut b = a.clone();
        b.start.at += a.h + a.release_ns;
        b.end.price = [100,102];
        // A fully liquidated inventory has the same path ordering as its
        // price at H when the remaining terminal move is zero.
        a.last.price = a.end.price;
        b.last.price = b.end.price;
        let mut q = query(&a,&b);
        q.depth.clear();
        for _ in 0..2 {
            let mut depth = PathDepth { fresh_limits: [(1,i64::MAX);2], ..PathDepth::default() };
            depth.push(0, 2, 1.);
            q.depth.push(depth);
        }
        let keep = [KeepValue::new(),KeepValue::new()];
        let price = |x| q.tilted([Action::post(LEG),Action::default()],E,[x,0.],[0.;2],Some(&keep)).unwrap();
        let (lo,hi) = (price(-1.),price(1.));
        assert!((lo.fills[0] - hi.fills[0]).abs() < 1e-14);
        assert!(hi.net_cash > lo.net_cash && hi.gain > lo.gain);
    }

    #[test]
    fn tilt_compensates_subnormal_kernel_mass_before_exponentiation() {
        let row = sample();
        let mut next = row.clone();
        next.start.at += row.h + row.release_ns;
        next.end.price = [100,102];
        let mut q = query(&row, &next);
        let small = f64::from_bits(1);
        q.rows[0].1 = 1.;
        q.rows[1].1 = small;
        // Each path has exactly one filled lot. The second path's
        // log-tilt cancels its kernel mass to within a log odds of 0.4.
        let tilted = q.tilted([Action::post(LEG), Action::default()], E,
            [0.4-small.ln(),0.], [0.;2], None).unwrap();
        assert!((tilted.mark[0] - 1./(1.+(-0.4_f64).exp())).abs() < 1e-13);
    }

    #[test]
    fn equal_total_rates_with_opposite_flow_change_post_utility() {
        use crate::control::condition::{MarkMoments, coordinates};
        let mut law = crate::joint::response::conditional_flow_tests::parameters();
        law.excitation[0][0][0] = 0.25;
        law.excitation[1][1][0] = 0.25;
        let moments = MarkMoments {
            packet: law.packet_mean().unwrap(),
            strength: [law.channels[0].marks.mean_strength(9.).unwrap(); 2],
            lots: [law.channels[0].marks.mean_lots().unwrap(); 2],
        };
        let mut surface = Surface::default();
        let mut cuts = Vec::new();
        for (i, delta) in [(0_u64, 2_i64), (1, -2)] {
            let mut row = sample();
            row.start.at += i * (row.h + row.release_ns);
            let memory = if i == 0 { [vec![32.], vec![0.]] } else { [vec![0.], vec![32.]] };
            let counts = crate::joint::response::conditional_marks(&law, &memory, &[1., 1.],
                [row.lag, row.h, row.release_ns], moments.packet, moments.strength).unwrap();
            row.start.qr = coordinates(counts, row.lag, row.h, moments, [0, 1], 0.).unwrap();
            row.x = Surface::coordinates(&row.start);
            row.last.price = row.last.price.map(|px| px + delta);
            row.last.levels = row.last.price.map(|px| Arc::new(vec![(px, 2)]));
            cuts.push(row.start.clone());
            Arc::make_mut(&mut surface.samples).push(Arc::new(row));
        }
        for (cut, sign) in cuts.into_iter().zip([1., -1.]) {
            let mut q = surface.window(cut, 8, 2, 8, &mut [0; 5]).unwrap();
            for _ in 0..2 {
                let mut depth = PathDepth { fresh_limits: [(1,i64::MAX);2], ..PathDepth::default() };
                depth.push(0, 2, 1.);
                q.depth.push(depth);
            }
            let cache = [KeepValue::new(), KeepValue::new()];
            let score = q.tilted([Action::post(LEG), Action::default()], E,
                [0.; 2], [0.; 2], Some(&cache)).unwrap();
            assert!(sign * score.gain > 0.);
            assert!(sign * score.net_cash > 0.);
        }
    }

    #[test]
    fn command_prefix_support_does_not_select_the_keep_population() {
        let mut a = sample();
        a.start.amend = Some(4);
        let mut b = a.clone();
        b.start.amend = Some(3);
        b.start.at += a.h+a.release_ns;
        let mut cut = a.start.clone();
        cut.resting = [true,false];
        cut.cancel = Some(a.lag);
        let mut surface = Surface::default();
        Arc::make_mut(&mut surface.samples).extend([Arc::new(a),Arc::new(b)]);
        let q = surface.window(cut,8,2,8,&mut [0;5]).unwrap();
        assert_eq!(q.paths(),2);
        assert_eq!(q.b.amend,None);
        assert_eq!(q.b.cancel,Some(2));
        assert!(q.b.resting[0]);
    }

    #[test]
    fn locked_rank_skips_only_constant_fill_vectors() {
        let mut a = sample();
        let mut b = a.clone();
        b.start.at += a.h + a.release_ns;
        let mut work = usize::MAX;
        // These synthetic totals have no intervening prefix observations.
        a.service = None;
        b.service = None;
        for n in [1,2,5,10] {
            for rank_cap in [None,Some(4.)] {
                a.leg[0][0].total = Print { at: 7., through: 1., rank_cap };
                b.leg[0][0].total = Print { at: 6., through: 0., rank_cap: None };
                let q = query(&a,&b);
                let ranks = q.locked_rank_changes(0,0,n,None,0,&mut work).unwrap()
                    .into_iter().flat_map(|(lo,hi)| lo..=hi);
                let vector = |z: i64| [&a,&b].map(|row| row.leg[0][0].total.fill(z as f64).min(n as f64));
                let mut dense = (0..=9).map(vector).collect::<Vec<_>>();
                dense.dedup();
                assert_eq!(ranks.map(vector).collect::<Vec<_>>(),dense);
            }
        }
        a.leg[0][0].total = Print { at: 1e9, ..Default::default() };
        b.leg[0][0].total = Print::default();
        let spans = query(&a,&b).locked_rank_changes(0,0,2,None,0,&mut work).unwrap();
        assert_eq!(spans,[(0,0),(999999999,1000000000)]);
    }

    #[test]
    fn rank_tail_is_equivalent_at_every_service_boundary() {
        let row = sample();
        let mut next = row.clone();
        next.start.at += row.h + row.release_ns;
        let q = query(&row, &next);
        let bound = q.rank_ceiling(0, LEG.k, 0);
        assert_eq!(bound, 2); // origin depth caps the queue before the three-lot print
        for change in [false, true] {
            let action = |rank| Action {
                old: Some((LEG, rank)), change, cancel_ns: row.start.cancel,
                ..Default::default()
            };
            for bin in 0..3 {
                assert_eq!(action(bound).at(&row,0,bin), action(bound+100).at(&row,0,bin));
            }
        }
    }

    #[test]
    fn missing_depth_bounds_value_without_inventing_a_forecast() {
        let mut row = sample();
        let mut next = row.clone();
        next.start.at += row.h + row.release_ns;
        let level = &mut row.leg[0][0];
        level.entries[0].outside = true;
        level.entries[0].queue = None;
        let check = |row: &Sample, unknown: bool| {
            let q = query(row, &next);
            let mut audit = super::super::select::ServiceEvidence::default();
            let profile = q.service_profile(0, LEG, LEG.n, E, q.fair_ticks()[1], &mut audit);
            assert!(profile.is_some());
            if unknown { assert!(profile.unwrap().1.target(LEG.n,E).is_none()); }
            assert_eq!(q.bounded_post([Action::post(LEG),Action::default()]),unknown);
            assert_eq!(audit.unknown_paths, u32::from(unknown));
            assert_eq!(audit.unknown_pico, if unknown { 500_000_000_000 } else { 0 });
            assert_eq!(audit.resolved_paths, u32::from(!unknown));
            assert_eq!(audit.positive_pico, 500_000_000_000);
            let forecast = q.tilted([Action::post(LEG),Action::default()], E, [0.;2], [0.;2], None);
            if unknown {
                assert_eq!(forecast.unwrap_err(), "Unknown: entry queue coverage");
                let actions = [Action::post(LEG),Action::default()];
                let mut work = 100usize;
                let bound = q.opening_interval(actions,E,[0.;2],[0.;2],None,&mut work).unwrap();
                assert!(bound.bounded && bound.unobserved_service == [true;2]);
                for rank in [0, 1, 2, 5] {
                    let mut completed = row.clone();
                    let entry = &mut completed.leg[0][0].entries[0];
                    entry.outside = false;
                    entry.queue = Some(rank);
                    let gain = query(&completed,&next).tilted(actions,E,[0.;2],[0.;2],Some(&[])).unwrap().gain;
                    assert!(bound.arithmetic.unwrap().contains(gain));
                }
            } else {
                assert_eq!(forecast.unwrap().fills[0], 0.5);
            }
        };
        check(&row, true);
        row.leg[0][0].total = Print::default();
        check(&row, false);
        assert!(!row.leg[0][0].entries[0].identified(Print::default(), true));
        row.leg[0][0].total.through = 1.;
        check(&row, true);
    }

    #[test]
    fn unknown_release_can_only_use_proven_service() {
        let mut row = sample();
        row.release[1].gap_at = Some(0.);
        row.release[1].queue = None;
        let mut depth = PathDepth { fresh_limits: [(1,i64::MAX);2], ..PathDepth::default() };
        depth.push(0, 2, 1.5);
        let price = |r: &Sample| r.cash([(1., -1.), (0., 0.)], E, &depth, None);
        assert_eq!(price(&row).unwrap().net, -0.5);
        row.release[1].late.at = 1.;
        assert!(price(&row).is_none());
        row.release[1].queue = Some(0);
        assert_eq!(price(&row).unwrap().net, 2.);
    }

    #[test]
    fn partial_reverse_maker_release_decomposes_residual_stress_once() {
        let mut row = sample();
        row.release[1].queue = Some(0);
        row.release[1].late.at = 1.;
        row.last.price = [98, 100];
        let mut depth = PathDepth { fresh_limits: [(1,i64::MAX);2], ..PathDepth::default() };
        depth.push(0, 2, 1.5);
        let mut score = Score::default();
        let cash = row.cash([(2., -2.), (0., 0.)], E, &depth,
            Some((&mut score,1.))).unwrap();
        assert_eq!(cash.at_hold, 2.);
        assert_eq!(cash.after_maker, 2.);
        assert_eq!(cash.net, 0.5);
        assert_eq!(score.stress, 1.5);
        assert_eq!(score.movement, -1.);
        assert_eq!(score.reverse_maker, 1.);
        assert_eq!([score.exit_needed, score.reverse_fill, score.reverse_complete], [1.,1.,0.]);
        assert_eq!(cash.net, score.entry_spread + score.movement
            + score.reverse_maker - score.stress);
    }

    #[test]
    fn partial_release_rejoins_behind_depth_and_prices_rejection() {
        let mut row = sample();
        row.release[1].queue = Some(0);
        row.release[1].late.at = 1.;
        let price = |queue, accept, min| {
            let mut depth = PathDepth { fresh_limits: [(1,2);2], renewal_limits: [(min,2);2],
                ..PathDepth::default() };
            depth.push(0, 2, 1.5);
            let mut next = Renewal { post_probability: Some(accept), ..Renewal::default() };
            next.entry[1] = queue;
            next.volume[1] = 1.;
            next.expected[1] = 1.;
            next.fresh[1].record_carry(4,1,101,101,1.,true);
            depth.renewal = Some(next);
            let mut score = Score::default();
            let cash = row.cash([(2.,-2.),(0.,0.)],E,&depth,Some((&mut score,1.))).unwrap();
            assert_eq!(score.net_cash,cash.expected_net);
            (cash.expected_net, cash.renewal_gain, score.renewal_lot_seconds)
        };
        let base = price(None,1.,1);
        assert_eq!(price(Some(0),0.,1),base);
        assert_eq!(price(Some(0),1.,2),base);
        assert_eq!(price(Some(1),1.,1).0,base.0);
        let all = price(Some(0),1.,1);
        let half = price(Some(0),0.5,1);
        assert!(all.0 > base.0 && all.1 > 0. && all.2 > 0.);
        assert!((half.0 - (all.0 + base.0)/2.).abs() < 1e-14);
        assert_eq!((half.1,half.2),(all.1/2.,all.2/2.));
    }

    #[test]
    fn cached_keep_prices_actual_rank_and_matches_fresh_comparison() {
        let row = sample();
        let mut next = row.clone();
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
            assert_eq!(warm.keep_cash, fresh.keep_cash);
            // Spread capture cancels the terminal sweep.
            assert_eq!(warm.gain, 0.);
        }
    }

    #[test]
    fn pending_post_envelope_covers_ranked_sibling_and_association() {
        let mut row=sample();
        row.leg[1][0].total.at=4.;
        let mut next=row.clone();
        next.leg[0][0].total=Print::default();
        next.start.at+=row.h+row.release_ns;
        let mut q=query(&row,&next);
        let sibling=Action::post(LEG);
        for z in [-1.,0.,1.] {
            q.association[1]=z;
            let mut work=1000;
            let bound=q.pending_action_bounds(0,LEG,None,sibling,E,[0.;2],0.25,&mut work).unwrap();
            for rank in 0..=5 {
                let pending=Action { old:Some((LEG,rank)),..Action::default() };
                let cache=[KeepValue::new(),KeepValue::new()];
                let exact=q.tilted([pending,sibling],E,[0.;2],[0.,0.25],Some(&cache)).unwrap();
                assert!(bound.contains(exact.gain),"{bound:?} rank {rank}, association {z}, gain {}",exact.gain);
            }
        }
    }

    #[test]
    fn observable_fill_survives_unknown_exit_but_cannot_authorize_risk() {
        let mut row = sample();
        row.last.levels[0] = Arc::default();
        let mut next = row.clone();
        next.start.at += row.h + row.release_ns;
        let mut q = query(&row, &next);
        let a = [Action::post(LEG), Action::default()];
        let cache = [KeepValue::new(), KeepValue::new()];
        assert!(q.tilted(a, E, [0.; 2], [0.; 2], Some(&cache)).is_err());
        q.depth.clear();
        let forecast = q.tilted(a, E, [0.; 2], [0.; 2], None).unwrap();
        assert_eq!(forecast.fills, [1., 0.]);
        assert_eq!(forecast.lots, [1., 0.]);
        assert_eq!(forecast.cumulative[0], [0., 1.]);
    }

    #[test]
    fn absent_amend_clock_does_not_remove_keep_or_allow_amend_service() {
        let mut row = sample();
        row.start.amend = Some(4);
        let mut b = row.start.clone();
        b.resting[0] = true;
        b.amend = None;
        assert_eq!(mismatch(&row, &b, row.h, row.lag, row.release_ns), None);
        let mut later = row.clone();
        later.start.at += row.h + row.release_ns;
        let mut q = query(&row, &later);
        q.b = b;
        assert!(q.service_profile(0, LEG, LEG.n, E, q.fair_ticks()[1], &mut Default::default()).is_none());
    }

    #[test]
    fn dense_matching_cuts_preserve_disjoint_service_and_boundary() {
        let mut surface = Surface::default();
        let mut b = sample().last;
        for at in 1..=33 {
            b.at = at;
            // Every update changes our predictor. Admission must not depend
            // on its future service or feed frequency within the window.
            b.qr[0] = at as f64 / 33.;
            if at == 5 { surface.print(at, 0, 99, 3,true); }
            surface.observe(b.clone(), Some((8, 2, 8)), Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        }
        assert_eq!((surface.started, surface.matured, surface.skipped_spacing), (3, 2, 30));
        assert_eq!(surface.active[0].start.at, 33);
        let q = surface.window(b, 8, 2, 8, &mut [0;5]).unwrap();
        assert_eq!(q.paths(), 2);
        assert_eq!(q.rows[0].0.leg[0][0].total.at, 3.);
        assert_eq!(q.rows[1].0.leg[0][0].total.at, 0.);
    }

    #[test]
    fn different_horizons_share_prints_and_interrupt_once() {
        let mut surface = Surface::default();
        let mut b = sample().last;
        for (at, release) in [(1, 8), (2, 16)] {
            b.at = at;
            surface.observe(b.clone(), Some((8, 2, release)), Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        }
        assert_eq!(surface.active.len(), 2);
        surface.print(5, 0, 99, 3,true);
        for row in surface.active.iter() {
            let l = row.leg[0][0];
            assert_eq!(l.entries[0].fill(l.total),1.);
        }
        b.at = 17;
        surface.observe(b.clone(), Some((8, 2, 8)), Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        assert_eq!(surface.matured, 1);
        let mut excluded = [0; 5];
        let _ = surface.window(b, 9, 2, 8, &mut excluded);
        assert_eq!(excluded, [1, 0, 0, 0, 0]);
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
    fn new_law_reprojects_only_compatible_memory_and_keeps_original_label() {
        let mut law = fixture_law();
        let mut surface = Surface::default();
        surface.bind_market(&law).unwrap();
        let mut b = sample().last;
        b.at = 1;
        surface.observe(b.clone(), Some((8,2,8)), vec![vec![0.];2], &law, |_,_| Some(2));
        surface.print(5,0,99,3,true);
        b.at = 17;
        surface.observe(b.clone(), None, vec![], &law, |_,_| Some(2));
        let frozen = surface.samples[0].clone();
        assert_eq!(frozen.start.qr[0],0.);
        law.parameters.channels[0].cap *= 3.;
        law.parameters_sha256 = crate::joint::controller::fingerprint(&law.parameters).unwrap();
        assert!(!surface.bound_to(&law));
        surface.bind_market(&law).unwrap();
        let after = &surface.samples[0];
        assert!((after.x[0]-0.5).abs() < 1e-12);
        assert_eq!(after.start.qr, frozen.start.qr);
        assert_eq!(after.leg[0][0].total.at,3.);
        let previous = law.clone();
        law.parameters.beta[0] *= 2.;
        law.parameters_sha256 = crate::joint::controller::fingerprint(&law.parameters).unwrap();
        surface.bind_market(&law).unwrap();
        assert_eq!(surface.incompatible(),1);
        assert!(!surface.samples[0].projected);
        surface.bind_market(&previous).unwrap();
        assert_eq!(surface.incompatible(),0);
        assert_eq!(surface.samples[0].leg[0][0].total.at,3.);
    }

    #[test]
    fn two_labels_share_origin_but_not_later_fills_and_terminal_books() {
        let mut surface = Surface::default();
        let law = fixture_law();
        surface.bind_market(&law).unwrap();
        let mut b = sample().last;
        b.at = 1;
        surface.observe(b.clone(), Some((8,2,8)), vec![vec![0.];2], &law, |_,_| Some(2));
        b.at = 17;
        surface.observe(b.clone(), Some((16,2,16)), vec![vec![0.];2], &law, |_,_| Some(2));
        assert_eq!(surface.active.len(),1);
        surface.print(29,0,99,3,true);
        b.at = 33;
        b.price = [98,100];
        surface.observe(b.clone(), None, vec![], &law, |_,_| Some(2));
        b.at = 49;
        surface.observe(b, None, vec![], &law, |_,_| Some(2));
        let long = &surface.samples[1];
        let interval = |work: &mut usize| surface.timeline.interval(long,&long.start,[2,8,8],None,work);
        assert_eq!(interval(&mut 1).err(), Some("Unknown: historical work budget"));
        let short = interval(&mut 100).unwrap().unwrap();
        let hit = interval(&mut 1).unwrap().unwrap();
        assert!(Arc::ptr_eq(&short,&hit));
        assert_eq!((short.start.at,long.start.at),(17,17));
        assert_eq!((short.h,long.h),(8,16));
        assert_eq!((short.leg[0][0].total.at,long.leg[0][0].total.at),(0.,3.));
        assert_eq!((short.last.price,long.last.price),([99,101],[98,100]));
        assert_eq!(surface.started, surface.matured);
    }

    #[test]
    fn same_interval_reuses_prints_but_rebuilds_cancel_prefix_and_working_price() {
        let mut surface = Surface::default();
        let law = fixture_law();
        surface.bind_market(&law).unwrap();
        let mut b = sample().last;
        b.at = 1;
        b.cancel = Some(4);
        surface.observe(b.clone(), Some((16,2,16)), vec![vec![0.];2], &law, |_,_| Some(2));
        surface.print(9,0,99,3,true);
        b.at = 33;
        surface.observe(b, None, vec![], &law, |_,_| Some(2));
        let row = &surface.samples[0];
        let query = |b: &BookCut, h| surface.timeline.interval(row,b,[2,h,16],None,&mut 100)
            .unwrap().unwrap();
        let mut grid = row.start.clone();
        grid.cancel = Some(4);
        let early = query(&grid,16);
        grid.cancel = Some(12);
        grid.working[0] = Some(97);
        let late = query(&grid,16);
        assert_eq!(early.leg[0][0].before_cancel.unwrap().at,0.);
        assert_eq!(late.leg[0][0].before_cancel.unwrap().at,3.);
        assert_eq!(late.leg[0][GRID-1].total.at,0.);
        assert_eq!(late.service.as_ref().unwrap().len(),1);
        assert!(Arc::ptr_eq(early.service.as_ref().unwrap(),late.service.as_ref().unwrap()));
        let shorter = query(&grid,8);
        assert!(shorter.service.as_ref().unwrap().is_empty());
    }

    #[test]
    fn one_path_cannot_certify_a_carried_reversal() {
        let mut r = sample();
        r.leg[1][0].tail.carry.at = 2.;
        let mut depth = PathDepth::default();
        depth.push(0,2,1.);
        let mut actions = [Action::default();2];
        actions[1].old = Some((Leg{k:0,n:1},0));
        let mut score = Score::default();
        r.release[1].volume[1] = 2.;
        let held = Economics { inventory: 1, ..E };
        r.value(Default::default(),actions,held,&depth,[[1.;2];2],0.,1.,None,Some(&mut score)).unwrap();
        assert!((score.reverse_complete - (1.-(-1_f64).exp())).abs()<1e-12);
        assert_eq!(score.carried,1.);
        assert!((score.remaining - (-1_f64).exp()).abs()<1e-12);
    }

    #[test]
    fn a_single_mature_path_is_valued_and_opposite_weights_reverse_the_sign() {
        let mut up = sample();
        up.last.price = [100,102];
        up.last.levels = up.last.price.map(|p| Arc::new(vec![(p,2)]));
        let mut down = up.clone();
        down.start.at += up.h + up.release_ns;
        down.last.price = [98,100];
        down.last.levels = down.last.price.map(|p| Arc::new(vec![(p,2)]));
        let action = [Action::post(Leg { n: 1, ..LEG }),Action::default()];
        let price = |mass: f64| {
            let mut q = query(&up,&down);
            q.rows[0].1 = mass;
            q.rows[1].1 = 1.-mass;
            if mass == 1. {
                q.rows.pop();
                q.depth.pop();
            }
            q.support = PathSupport::measure(&q.rows).unwrap();
            let cache = vec![KeepValue::new();q.paths()];
            q.tilted(action,E,[0.;2],[0.;2],Some(&cache)).unwrap()
        };
        let single = price(1.);
        assert_eq!(single.net_cash, 1.);
        assert_eq!(single.gain, 0.01_f64.ln_1p());
        assert!(single.arithmetic.unwrap().lower > 0.);
        assert!(price(0.9).arithmetic.unwrap().lower > 0.);
        assert!(price(0.1).arithmetic.unwrap().upper < 0.);
    }

    #[test]
    fn overlapping_paths_retain_paired_cash_and_fills() {
        let row = sample();
        let mut next = row.clone();
        next.start.at += 1;
        let q = query(&row, &next);
        assert_eq!(q.effective_paths(), 32. / 31.); // 15 of 16 time units overlap
        assert_eq!(q.max_weight(), 0.5);
        let actions = [Action::post(LEG), Action::default()];
        let cache = [KeepValue::new(), KeepValue::new()];
        let sparse = q.tilted(actions, E, [0.; 2], [0.; 2], Some(&cache)).unwrap();
        assert_eq!(sparse.fills, [1.,0.]);
        let mut later = row.clone();
        later.start.at += row.h + row.release_ns;
        let q = query(&row, &later);
        let score = q.tilted(actions, E, [0.; 2], [0.; 2], Some(&cache)).unwrap();
        assert_eq!(score.fills, [1., 0.]);
        assert_eq!(score.joint, 0.);
        assert_eq!(score.raw_cash - score.release_cost, score.net_cash);
        assert_eq!(score.initial_credit + score.entry_spread + score.movement
            + score.reverse_maker - score.stress, score.net_cash);
    }

    #[test]
    fn equal_lots_do_not_imply_equal_maker_notional() {
        let amended = [(2., -3.), (0., 0.)];
        let ask = [(0., 0.), (2., 2.)];
        assert_eq!(maker_notional(amended, 100., 0.5), (99. + 98.) * 0.5);
        assert_eq!(maker_notional(ask, 100., 0.5), 101.);
    }
}

#[cfg(test)]
pub(super) fn two_sided_fixture(run: impl FnOnce(Query)) {
    let mut row = tests::sample();
    row.leg[1][0].total.at = 3.;
    let mut next = row.clone();
    next.start.at += row.h + row.release_ns;
    run(tests::query(&row,&next))
}
