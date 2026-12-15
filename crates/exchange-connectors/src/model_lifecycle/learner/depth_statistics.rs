//! Queue exposure behind the touch, indexed by observed distances.
//! No loop or allocation is proportional to the price span.
use super::*;
use mm_core::control::model::DepthLevelEvidence;
use mm_core::input::{Fact, PublicStream};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    ms: u64,
    clock_ns: u64,
    best: i64,
    furthest_retreat: i64,
    edge: i64,
    tick: i64,
    // Only occupied prices. Other covered ticks are known empty.
    lots: BTreeMap<i64, u64>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cell {
    // Difference array over distance. Exclusions affect just this point.
    delta_ns: i128,
    excluded_ns: u128,
    removed: u128,
    added: u128,
    lot_ns: u128,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    from: u64,
    to: u64,
    ns: u64,
    tick: i64,
    best: i64,
    first: u64,
    last: u64,
    excluded: BTreeSet<u64>,
    // Opening and closing lots for all nonempty endpoints.
    endpoints: BTreeMap<u64, (u64, u64)>,
}

impl Window {
    fn distance(&self, side: usize, price: i64) -> Option<u64> {
        if self.tick <= 0
            || price <= 0
            || price % self.tick != 0
            || (side == 0 && price >= self.best)
            || (side == 1 && price <= self.best)
        {
            return None;
        }
        let d = self.best.abs_diff(price) / self.tick as u64;
        (self.first..=self.last).contains(&d).then_some(d)
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Side {
    read: Option<Read>,
    excluded: BTreeSet<i64>,
    counted: Option<Window>,
    cells: BTreeMap<u64, Cell>,
}

impl Side {
    fn forget(&mut self) {
        self.read = None;
        self.excluded.clear();
        self.counted = None;
    }

    // A delayed trade or own change retracts its last counted window
    // exactly once, even when both endpoint quantities were zero.
    fn retract(&mut self, side: usize, price: i64, ms: Option<u64>, limit: usize) -> bool {
        let Some(w) = &mut self.counted else {
            return true;
        };
        if ms.is_some_and(|ms| ms <= w.from || ms > w.to) {
            return true;
        }
        let Some(d) = w.distance(side, price) else {
            return true;
        };
        if w.excluded.contains(&d) {
            return true;
        }
        if w.excluded.len() >= limit || (self.cells.len() >= limit && !self.cells.contains_key(&d))
        {
            return false;
        }
        w.excluded.insert(d);
        let cell = self.cells.entry(d).or_default();
        cell.excluded_ns += u128::from(w.ns);
        if let Some((a, b)) = w.endpoints.remove(&d) {
            cell.lot_ns -= u128::from(a) * u128::from(w.ns);
            cell.removed -= u128::from(a.saturating_sub(b));
            cell.added -= u128::from(b.saturating_sub(a));
        }
        true
    }

    fn close(&mut self, side: usize, old: Read, new: &Read, limit: usize) -> bool {
        let ns = new.clock_ns.saturating_sub(old.clock_ns);
        let tick = old.tick as u64;
        let edge = if side == 0 {
            old.edge.max(new.edge)
        } else {
            old.edge.min(new.edge)
        };
        let retreat = if side == 0 {
            old.best.saturating_sub(new.best.min(old.furthest_retreat))
        } else {
            new.best.max(old.furthest_retreat).saturating_sub(old.best)
        };
        let first = 1 + retreat.max(0) as u64 / tick;
        let last = old.best.abs_diff(edge) / tick;
        if ns == 0
            || first > last
            || (side == 0 && edge >= old.best)
            || (side == 1 && edge <= old.best)
        {
            return true;
        }
        let mut w = Window {
            from: old.ms,
            to: new.ms,
            ns,
            tick: old.tick,
            best: old.best,
            first,
            last,
            excluded: BTreeSet::new(),
            endpoints: BTreeMap::new(),
        };
        for &price in &self.excluded {
            if let Some(d) = w.distance(side, price) {
                w.excluded.insert(d);
            }
        }
        for (&price, &a) in &old.lots {
            if let Some(d) = w.distance(side, price)
                && !w.excluded.contains(&d)
            {
                w.endpoints.insert(d, (a, 0));
            }
        }
        for (&price, &b) in &new.lots {
            if let Some(d) = w.distance(side, price)
                && !w.excluded.contains(&d)
            {
                w.endpoints.entry(d).or_default().1 = b;
            }
        }
        // Two range endpoints represent all empty ticks, including
        // those with no prior observations. No reconstruction by span.
        let cells = &mut self.cells;
        // Endpoints and exclusions are disjoint. Count missing keys
        // before changing any total, including the two range boundaries.
        let needed = [first, last + 1]
            .into_iter()
            .chain(
                w.excluded
                    .iter()
                    .chain(w.endpoints.keys())
                    .copied()
                    .filter(|&d| d != first),
            )
            .filter(|d| !cells.contains_key(d))
            .count();
        if needed > limit.saturating_sub(cells.len()) {
            return false;
        }
        cells.entry(first).or_default().delta_ns += i128::from(ns);
        cells.entry(last + 1).or_default().delta_ns -= i128::from(ns);
        for &d in &w.excluded {
            cells.entry(d).or_default().excluded_ns += u128::from(ns);
        }
        for (&d, &(a, b)) in &w.endpoints {
            let cell = cells.entry(d).or_default();
            cell.lot_ns += u128::from(a) * u128::from(ns);
            cell.removed += u128::from(a.saturating_sub(b));
            cell.added += u128::from(b.saturating_sub(a));
        }
        self.counted = Some(w);
        true
    }

    fn published(&self) -> Vec<DepthLevelEvidence> {
        let mut elapsed = 0i128;
        self.cells
            .iter()
            .filter_map(|(&distance, cell)| {
                elapsed += cell.delta_ns;
                let ns = elapsed - cell.excluded_ns as i128;
                (cell.lot_ns != 0 && ns > 0).then(|| DepthLevelEvidence {
                    distance,
                    removed_lots: cell.removed as f64,
                    added_lots: cell.added as f64,
                    lot_seconds: cell.lot_ns as f64 / 1e9,
                    level_seconds: ns as f64 / 1e9,
                })
            })
            .collect()
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DepthLevelStatistics {
    pub(super) revision: u64,
    pub(super) budget_interruptions: u64,
    sides: [Side; 2],
}

impl DepthLevelStatistics {
    // Include simultaneous opening and closing reads, exclusions,
    // correction window, learned totals and the publication copy.
    fn limit(budget: usize) -> usize {
        let row = 2 * size_of::<(i64, u64)>()
            + 2 * size_of::<u64>()
            + size_of::<(u64, (u64, u64))>()
            + size_of::<(u64, Cell)>()
            + size_of::<DepthLevelEvidence>();
        budget / (2 * row)
    }

    fn reset(&mut self, side: usize) {
        self.sides[side] = Side::default();
        self.revision = self.revision.saturating_add(1);
        self.budget_interruptions = self.budget_interruptions.saturating_add(1);
    }

    pub(super) fn validate_checkpoint(&self, state: &State) -> Result<()> {
        let tick = state.config.contract.units().tick;
        let limit = Self::limit(State::MAX_CALIBRATION_INDEX_BYTES as usize);
        for side in &self.sides {
            if tick <= 0
                || side.cells.len() > limit
                || side.excluded.len() > limit
                || side.read.as_ref().is_some_and(|read| {
                    read.tick != tick
                        || read.lots.len() > limit / 4
                        || read.furthest_retreat <= 0
                        || read.furthest_retreat % tick != 0
                        || read.best <= 0
                        || read.edge <= 0
                        || read.best % tick != 0
                        || read.edge % tick != 0
                })
            {
                return Err("invalid covered depth observation".into());
            }
            let mut active = 0i128;
            for (&d, cell) in &side.cells {
                active = active
                    .checked_add(cell.delta_ns)
                    .ok_or("depth exposure overflow")?;
                if d == 0
                    || cell.excluded_ns > i128::MAX as u128
                    || active < cell.excluded_ns as i128
                    || (active == cell.excluded_ns as i128 && cell.lot_ns != 0)
                {
                    return Err("inconsistent depth exposure".into());
                }
            }
            if active != 0 {
                return Err("unclosed depth exposure range".into());
            }
            if let Some(w) = &side.counted {
                if w.first == 0
                    || w.last < w.first
                    || w.ns == 0
                    || w.from >= w.to
                    || w.tick != tick
                    || w.best <= 0
                    || w.excluded.len() > limit
                    || w.endpoints.len() > limit
                {
                    return Err("invalid depth correction range".into());
                }
                for (&d, &(a, b)) in &w.endpoints {
                    if d < w.first
                        || d > w.last
                        || w.excluded.contains(&d)
                        || side.cells.get(&d).is_none_or(|c| {
                            c.lot_ns < u128::from(a) * u128::from(w.ns)
                                || c.added < u128::from(b.saturating_sub(a))
                                || c.removed < u128::from(a.saturating_sub(b))
                        })
                    {
                        return Err("invalid depth correction contribution".into());
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn trim(&mut self, budget: usize) {
        let limit = Self::limit(budget);
        for side in 0..2 {
            let s = &self.sides[side];
            if s.cells.len() > limit
                || s.excluded.len() > limit
                || s.read.as_ref().is_some_and(|r| r.lots.len() > limit / 4)
                || s.counted
                    .as_ref()
                    .is_some_and(|w| w.excluded.len() > limit || w.endpoints.len() > limit)
            {
                self.reset(side);
            }
        }
    }

    pub(super) fn published(&self) -> [Vec<DepthLevelEvidence>; 2] {
        self.sides.each_ref().map(Side::published)
    }

    pub(super) fn forget(&mut self) {
        for s in &mut self.sides {
            s.forget();
        }
    }

    fn censor(&mut self, side: usize, price: i64, ms: Option<u64>, limit: usize) {
        let s = &mut self.sides[side];
        let Some(read) = &s.read else { return };
        if ms.is_none_or(|t| t > read.ms) {
            if s.excluded.len() >= limit && !s.excluded.contains(&price) {
                s.forget();
                self.budget_interruptions = self.budget_interruptions.saturating_add(1);
                return;
            }
            s.excluded.insert(price);
        }
        if ms.is_none_or(|t| t <= read.ms) {
            let n = s.counted.as_ref().map(|w| w.excluded.len());
            if !s.retract(side, price, ms, limit) {
                self.reset(side);
            } else if n != s.counted.as_ref().map(|w| w.excluded.len()) {
                self.revision = self.revision.saturating_add(1);
            }
        }
    }

    pub(super) fn observe(&mut self, before: &State, after: &State, event: &Event) {
        let budget = after.calibration_index_budget_bytes() as usize;
        let limit = Self::limit(budget);
        let units = after.config.contract.units();
        let valid = |s: &State| {
            s.book.invalid.is_none()
                && s.book.coverage.is_some()
                && !s
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap())
        };
        if limit < 4
            || !valid(after)
            || units.tick <= 0
            || units.lot <= 0
            || after.clock_ns < before.clock_ns
            || matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
        {
            self.forget();
            return;
        }
        if !valid(before) || before.book.epoch != after.book.epoch {
            self.forget();
        }
        let (Ok(old), Ok(new), Ok(old_low), Ok(low)) = (
            before.own_displayed_bounds(),
            after.own_displayed_bounds(),
            before.own_displayed_certain(),
            after.own_displayed_certain(),
        ) else {
            self.forget();
            return;
        };
        // Check only prices touched by own obligations, never all ticks
        // behind the touch on every WAL event.
        for key @ &(sign, price) in old.keys().chain(new.keys()) {
            if old.get(key) != new.get(key) || old_low.get(key) != low.get(key) {
                self.censor(usize::from(sign < 0), price, None, limit);
            }
        }
        let facts: &[Fact] = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => &frame.facts,
            _ => &[],
        };
        let frame = facts.iter().find_map(|fact| match fact {
            Fact::PublicObservation(o) => Some((o.stream, o.transaction_ms)),
            _ => None,
        });
        for fact in facts {
            let Fact::PublicTrade(trade) = fact else {
                continue;
            };
            let Some((_, Some(ms))) = frame else {
                self.forget();
                return;
            };
            self.censor(usize::from(trade.side > 0), trade.price, Some(ms), limit);
        }
        let Some((stream @ (PublicStream::DepthDelta | PublicStream::DepthSnapshot), ms)) = frame
        else {
            return;
        };
        let Some(ms) = ms else {
            self.forget();
            return;
        };
        if stream == PublicStream::DepthSnapshot {
            self.forget();
        }
        let Some(coverage) = &after.book.coverage else {
            return;
        };
        for side in 0..2 {
            let bid = side == 0;
            let sign = if bid { 1 } else { -1 };
            let edge = if bid {
                coverage.bid_floor
            } else {
                coverage.ask_ceiling
            };
            let book = if bid {
                &after.book.bids
            } else {
                &after.book.asks
            };
            let Some((&best, _)) = (if bid {
                book.last_key_value()
            } else {
                book.first_key_value()
            }) else {
                self.sides[side].forget();
                continue;
            };
            let s = &mut self.sides[side];
            if let Some(r) = &mut s.read {
                if ms < r.ms {
                    s.forget();
                } else if ms == r.ms {
                    // Equal exchange timestamps give no ordered window.
                    // Retain the furthest touch reached, including skipped
                    // prices even if the next timed update recovers.
                    r.furthest_retreat = if bid {
                        r.furthest_retreat.min(best)
                    } else {
                        r.furthest_retreat.max(best)
                    };
                    continue;
                }
            }
            let mut read = Read {
                ms,
                clock_ns: after.clock_ns,
                best,
                furthest_retreat: best,
                edge,
                tick: units.tick,
                lots: BTreeMap::new(),
            };
            let mut scan = |levels: &mut dyn Iterator<Item = (&i64, &i64)>| {
                for (&price, &quantity) in levels {
                    if price == best {
                        continue;
                    }
                    // Limit by observed rank, never by numerical tick span.
                    if read.lots.len() >= limit / 4 {
                        read.edge = if bid {
                            price + units.tick
                        } else {
                            price - units.tick
                        };
                        break;
                    }
                    let own = new.get(&(sign, price)).copied().unwrap_or(0);
                    let external = (i128::from(quantity) - own).max(0) / i128::from(units.lot);
                    read.lots.insert(price, external as u64);
                }
            };
            if bid {
                scan(&mut book.iter().rev());
            } else {
                scan(&mut book.iter());
            }
            if let Some(old) = s.read.take() {
                if !s.close(side, old, &read, limit) {
                    self.reset(side);
                } else {
                    self.revision = self.revision.saturating_add(1);
                }
            }
            let s = &mut self.sides[side];
            s.read = Some(read);
            s.excluded.clear();
            // Ambiguous displayed quantity is never treated as known external size.
            for key @ &(owner, price) in new.keys() {
                if owner == sign && new.get(key) != low.get(key) {
                    if s.excluded.len() >= limit {
                        s.forget();
                        self.budget_interruptions = self.budget_interruptions.saturating_add(1);
                        break;
                    }
                    s.excluded.insert(price);
                }
            }
        }
    }
}

/// A cached generator cannot represent a new support point, a censored
/// point or an intensity whose zero prediction has been contradicted.
/// For unchanged support, compare only exposure since publication, using
/// the same moment criterion as the touch clocks, separately per side.
pub(super) fn rates_refuted(installed: &ExecutionLaw, current: &ExecutionLaw) -> bool {
    let (a, b) = match (&installed.queue_removal, &current.queue_removal) {
        (None, None) => return false,
        (Some(a), Some(b)) if a.ahead_odds == b.ahead_odds => (&a.evidence, &b.evidence),
        _ => return true,
    };
    for side in 0..2 {
        if a.depth[side].len() != b.depth[side].len() {
            return true;
        }
        let mut statistic = 0.0;
        let mut degrees = 0usize;
        let mut changed = |x: f64, t: f64, y: f64, u: f64| {
            if t <= 0.0 || u < t || y < x || (y == 0.0) != (x == 0.0) {
                return true;
            }
            let expected = (x / t) * (u - t);
            let observed = y - x;
            if expected == 0.0 {
                return observed != 0.0;
            }
            statistic += (observed - expected).powi(2) / expected;
            degrees += 1;
            !statistic.is_finite()
        };
        if changed(
            a.removed_lots[side],
            a.lot_seconds[side],
            b.removed_lots[side],
            b.lot_seconds[side],
        ) || changed(
            a.added_lots[side],
            a.level_seconds[side],
            b.added_lots[side],
            b.level_seconds[side],
        ) {
            return true;
        }
        for (old, new) in a.depth[side].iter().zip(&b.depth[side]) {
            if old.distance != new.distance
                || changed(
                    old.removed_lots,
                    old.lot_seconds,
                    new.removed_lots,
                    new.lot_seconds,
                )
                || changed(
                    old.added_lots,
                    old.level_seconds,
                    new.added_lots,
                    new.level_seconds,
                )
            {
                return true;
            }
        }
        if mm_core::joint::statistics::departure_identified(statistic, degrees) {
            return true;
        }
    }
    false
}
