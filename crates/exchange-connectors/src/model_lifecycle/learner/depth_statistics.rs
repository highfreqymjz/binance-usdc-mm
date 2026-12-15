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
    lots: Vec<(i64, u64)>,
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
    endpoints: Vec<(u64, (u64, u64))>,
}

impl Window {
    // The last retained key is reserved for the closing time delta.
    fn clip(&mut self, stop: u64) -> bool {
        if self.first >= stop {
            return false;
        }
        if self.last >= stop {
            self.last = stop - 1;
            while self.excluded.last().is_some_and(|&d| d >= stop) {
                self.excluded.pop_last();
            }
            self.endpoints
                .truncate(self.endpoints.partition_point(|&(d, _)| d < stop));
        }
        true
    }

    // Select a boundary from the sorted union, without allocating a
    // second key set or visiting unoccupied ticks. Only needed when the
    // worst-case number of new keys could exceed the remaining space.
    fn overflow_boundary(&self, cells: &BTreeMap<u64, Cell>, limit: usize) -> Option<u64> {
        if self.excluded.len() + self.endpoints.len() + 2 <= limit.saturating_sub(cells.len()) {
            return None;
        }
        let mut existing = cells.keys().copied().peekable();
        let mut endpoints = self.endpoints.iter().map(|&(d, _)| d).peekable();
        let mut excluded = self.excluded.iter().copied().peekable();
        let mut bounds = [self.first, self.last + 1].into_iter().peekable();
        let mut last = 0;
        for _ in 0..limit {
            let next = [
                existing.peek(),
                endpoints.peek(),
                excluded.peek(),
                bounds.peek(),
            ]
            .into_iter()
            .flatten()
            .copied()
            .min()?;
            if existing.peek() == Some(&next) {
                existing.next();
            }
            if endpoints.peek() == Some(&next) {
                endpoints.next();
            }
            if excluded.peek() == Some(&next) {
                excluded.next();
            }
            if bounds.peek() == Some(&next) {
                bounds.next();
            }
            last = next;
        }
        (existing.peek().is_some()
            || endpoints.peek().is_some()
            || excluded.peek().is_some()
            || bounds.peek().is_some())
        .then_some(last)
    }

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
    // Empty scratch vectors rotate with the retained window. Their
    // contents are neither evidence nor part of a checkpoint.
    #[serde(skip)]
    read_buffer: Vec<(i64, u64)>,
    #[serde(skip)]
    endpoint_buffer: Vec<(u64, (u64, u64))>,
}

impl Side {
    fn forget(&mut self) {
        self.read = None;
        self.excluded.clear();
        self.counted = None;
    }

    // Collapse all difference entries at and beyond stop onto one
    // closing key. No exposure crosses into a future, wider cohort.
    fn clip(&mut self, stop: u64) {
        let mut closing = 0i128;
        while self.cells.last_key_value().is_some_and(|(&d, _)| d >= stop) {
            let (_, cell) = self.cells.pop_last().expect("nonempty tail");
            closing += cell.delta_ns;
        }
        if closing != 0 {
            self.cells.insert(
                stop,
                Cell {
                    delta_ns: closing,
                    ..Cell::default()
                },
            );
        }
        if self.counted.as_mut().is_some_and(|w| !w.clip(stop)) {
            self.counted = None;
        }
    }

    // Narrow the open read before the first price we cannot keep.
    // A missing exception must never look like a valid empty tick.
    fn shorten_read(&mut self, side: usize, price: i64) {
        let Some(read) = &mut self.read else { return };
        if side == 0 {
            read.edge = read.edge.max(price + read.tick);
            read.lots
                .truncate(read.lots.partition_point(|&(p, _)| p >= read.edge));
            while self.excluded.first().is_some_and(|&p| p < read.edge) {
                self.excluded.pop_first();
            }
        } else {
            read.edge = read.edge.min(price - read.tick);
            read.lots
                .truncate(read.lots.partition_point(|&(p, _)| p <= read.edge));
            while self.excluded.last().is_some_and(|&p| p > read.edge) {
                self.excluded.pop_last();
            }
        }
    }

    fn exclude(&mut self, side: usize, price: i64, limit: usize) -> bool {
        let Some(r) = &self.read else { return true };
        let inside = if side == 0 {
            r.edge <= price && price < r.best
        } else {
            r.best < price && price <= r.edge
        };
        if !inside || price % r.tick != 0 || self.excluded.contains(&price) {
            return true;
        }
        if self.excluded.len() < limit {
            self.excluded.insert(price);
            return true;
        }
        let stop = if side == 0 {
            price.min(*self.excluded.first().expect("positive limit"))
        } else {
            price.max(*self.excluded.last().expect("positive limit"))
        };
        self.shorten_read(side, stop);
        if price != stop {
            self.excluded.insert(price);
        }
        false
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
        let clipped = self.cells.len() >= limit && !self.cells.contains_key(&d);
        if clipped {
            // The last existing key closes all ranges. With one new
            // key, the larger of d and the penultimate key is the stop.
            let stop = self.cells.keys().rev().nth(1).copied().unwrap_or(d).max(d);
            self.clip(stop);
            if d >= stop {
                return false;
            }
        }
        let Some(w) = &mut self.counted else {
            return false;
        };
        w.excluded.insert(d);
        let cell = self.cells.entry(d).or_default();
        cell.excluded_ns += u128::from(w.ns);
        if let Ok(i) = w.endpoints.binary_search_by_key(&d, |e| e.0) {
            let (a, b) = std::mem::take(&mut w.endpoints[i].1);
            cell.lot_ns -= u128::from(a) * u128::from(w.ns);
            cell.removed -= u128::from(a.saturating_sub(b));
            cell.added -= u128::from(b.saturating_sub(a));
        }
        !clipped
    }

    fn close(&mut self, side: usize, old: &Read, new: &Read, limit: usize) -> bool {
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
            endpoints: std::mem::take(&mut self.endpoint_buffer),
        };
        for &price in &self.excluded {
            if let Some(d) = w.distance(side, price) {
                w.excluded.insert(d);
            }
        }
        // Both reads are best-first, so the union is already in
        // increasing opening-distance order. No per-price tree builds.
        let required = old.lots.len() + new.lots.len();
        if w.endpoints.try_reserve_exact(required).is_err() {
            self.endpoint_buffer = w.endpoints;
            return false;
        }
        let mut left = old.lots.iter().copied().peekable();
        let mut right = new.lots.iter().copied().peekable();
        loop {
            let price = match (left.peek(), right.peek()) {
                (Some(&(a, _)), Some(&(b, _))) => {
                    if side == 0 {
                        a.max(b)
                    } else {
                        a.min(b)
                    }
                }
                (Some(&(p, _)), None) | (None, Some(&(p, _))) => p,
                (None, None) => break,
            };
            let a = left.next_if(|&(p, _)| p == price).map_or(0, |x| x.1);
            let b = right.next_if(|&(p, _)| p == price).map_or(0, |x| x.1);
            if let Some(d) = w.distance(side, price)
                && !w.excluded.contains(&d)
                && (a != 0 || b != 0)
            {
                w.endpoints.push((d, (a, b)));
            }
        }
        let boundary = w.overflow_boundary(&self.cells, limit);
        if let Some(stop) = boundary {
            self.clip(stop);
            if !w.clip(stop) {
                w.endpoints.clear();
                self.endpoint_buffer = w.endpoints;
                return false;
            }
        }
        let cells = &mut self.cells;
        cells.entry(first).or_default().delta_ns += i128::from(ns);
        cells.entry(w.last + 1).or_default().delta_ns -= i128::from(ns);
        for &d in &w.excluded {
            cells.entry(d).or_default().excluded_ns += u128::from(ns);
        }
        for &(d, (a, b)) in &w.endpoints {
            let cell = cells.entry(d).or_default();
            cell.lot_ns += u128::from(a) * u128::from(ns);
            cell.removed += u128::from(a.saturating_sub(b));
            cell.added += u128::from(b.saturating_sub(a));
        }
        if let Some(mut previous) = self.counted.replace(w) {
            previous.endpoints.clear();
            self.endpoint_buffer = previous.endpoints;
        }
        boundary.is_none()
    }

    fn published(&self, distances: &[u64]) -> Vec<DepthLevelEvidence> {
        // Preserve every prefix delta, including distances omitted from
        // the publication. The full statistics remain in the checkpoint.
        let Some(&last) = distances.last() else { return Vec::new() };
        let mut elapsed = 0i128;
        self.cells
            .range(..=last)
            .filter_map(|(&distance, cell)| {
                elapsed += cell.delta_ns;
                if distance == 0 || !distances.contains(&distance) { return None; }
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

    fn budget_change(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.budget_interruptions = self.budget_interruptions.saturating_add(1);
    }

    pub(super) fn validate_checkpoint(&self, state: &State) -> Result<()> {
        let tick = state.config.contract.units().tick;
        let limit = Self::limit(State::MAX_CALIBRATION_INDEX_BYTES as usize);
        for (index, side) in self.sides.iter().enumerate() {
            if tick <= 0
                || side.cells.len() > limit
                || side.excluded.len() > limit
                || (side.read.is_none() && !side.excluded.is_empty())
                || side.read.as_ref().is_some_and(|read| {
                    read.tick != tick
                        || side.excluded.iter().any(|&p| {
                            p <= 0
                                || p % tick != 0
                                || if index == 0 {
                                    p >= read.best || p < read.edge
                                } else {
                                    p <= read.best || p > read.edge
                                }
                        })
                        || read.lots.len() > limit / 4
                        || read.lots.windows(2).any(|pair| {
                            if index == 0 {
                                pair[0].0 <= pair[1].0
                            } else {
                                pair[0].0 >= pair[1].0
                            }
                        })
                        || read.lots.iter().any(|&(p, _)| {
                            p <= 0
                                || p % tick != 0
                                || if index == 0 {
                                    p >= read.best || p < read.edge
                                } else {
                                    p <= read.best || p > read.edge
                                }
                        })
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
                if let Some(w) = &side.counted
                    && (w.first..=w.last).contains(&d)
                {
                    // At an excluded key the following empty ticks are
                    // still retractable. Check the whole range via deltas.
                    if active < i128::from(w.ns)
                        || (!w.excluded.contains(&d)
                            && cell.excluded_ns > (active - i128::from(w.ns)) as u128)
                    {
                        return Err("missing depth correction exposure".into());
                    }
                }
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
                    || w.best % tick != 0
                    || w.last > (i64::MAX / tick) as u64
                    || !side.cells.contains_key(&w.first)
                    || !side.cells.contains_key(&(w.last + 1))
                    || w.excluded.iter().any(|&d| {
                        d < w.first
                            || d > w.last
                            || side
                                .cells
                                .get(&d)
                                .is_none_or(|c| c.excluded_ns < u128::from(w.ns))
                    })
                    || w.excluded.len() > limit
                    || w.endpoints.len() > limit / 2
                    || w.endpoints.windows(2).any(|pair| pair[0].0 >= pair[1].0)
                {
                    return Err("invalid depth correction range".into());
                }
                for &(d, (a, b)) in &w.endpoints {
                    if d < w.first
                        || d > w.last
                        || (w.excluded.contains(&d) && (a != 0 || b != 0))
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
            let s = &mut self.sides[side];
            if limit < 4 {
                if !s.cells.is_empty()
                    || s.read.is_some()
                    || s.counted.is_some()
                    || s.read_buffer.capacity() != 0
                    || s.endpoint_buffer.capacity() != 0
                {
                    *s = Side::default();
                    self.budget_change();
                }
                continue;
            }
            let mut narrowed = false;
            if s.cells.len() > limit {
                let stop = *s.cells.keys().nth(limit - 1).expect("over capacity");
                s.clip(stop);
                narrowed = true;
            }
            if let Some(read) = &s.read
                && read.lots.len() > limit / 4
            {
                let stop = read.lots[limit / 4].0;
                s.shorten_read(side, stop);
                narrowed = true;
            }
            if s.excluded.len() > limit {
                let stop = if side == 0 {
                    s.excluded.iter().rev().nth(limit)
                } else {
                    s.excluded.iter().nth(limit)
                };
                let stop = stop.copied().expect("over capacity");
                s.shorten_read(side, stop);
                narrowed = true;
            }
            if let Some(w) = &s.counted
                && w.endpoints.len() > limit / 2
            {
                let stop = w.endpoints[limit / 2].0;
                s.clip(stop);
                narrowed = true;
            }
            if s.read_buffer.capacity() > limit / 4 {
                s.read_buffer = Vec::new();
            }
            if s.endpoint_buffer.capacity() > limit / 2 {
                s.endpoint_buffer = Vec::new();
            }
            if let Some(r) = &mut s.read
                && r.lots.capacity() > limit / 4
            {
                r.lots.shrink_to_fit();
            }
            if let Some(w) = &mut s.counted
                && w.endpoints.capacity() > limit / 2
            {
                w.endpoints.shrink_to_fit();
            }
            if narrowed {
                self.budget_change();
            }
        }
    }

    pub(super) fn published(&self, spread: Option<i64>) -> [Vec<DepthLevelEvidence>; 2] {
        let Some(spread) = spread.filter(|s| *s > 0) else { return Default::default() };
        let mut distances = mm_core::control::passive_offsets(spread).map(|d| {
            if d < 0 { d.unsigned_abs() } else { 0 }
        });
        distances.sort_unstable();
        self.sides.each_ref().map(|side| side.published(&distances))
    }

    pub(super) fn forget(&mut self) {
        for s in &mut self.sides {
            s.forget();
        }
    }

    fn censor(&mut self, side: usize, price: i64, ms: Option<u64>, limit: usize) {
        let s = &mut self.sides[side];
        let open_ms = s.read.as_ref().map(|r| r.ms);
        if open_ms.is_some_and(|open| ms.is_none_or(|t| t > open)) && !s.exclude(side, price, limit)
        {
            self.budget_interruptions = self.budget_interruptions.saturating_add(1);
        }
        if open_ms.is_none_or(|open| ms.is_none_or(|t| t <= open)) {
            let n = s.counted.as_ref().map(|w| w.excluded.len());
            if !s.retract(side, price, ms, limit) {
                self.budget_change();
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
            // Check both endpoints, even equal-time updates and prices
            // absent from the book but present in the own index.
            let exclude_uncertain = |side_state: &mut Side, interruptions: &mut u64| {
                for &(owner, price) in new.keys() {
                    if owner != sign {
                        continue;
                    }
                    let raw = book.get(&price).copied().unwrap_or(0) / units.lot;
                    if external_lots(after, sign as i8, price, raw).is_none()
                        && !side_state.exclude(side, price, limit)
                    {
                        *interruptions = interruptions.saturating_add(1);
                    }
                }
            };
            exclude_uncertain(s, &mut self.budget_interruptions);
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
                lots: std::mem::take(&mut s.read_buffer),
            };
            let requested = book.len().saturating_sub(1).min(limit / 4);
            if read.lots.try_reserve_exact(requested).is_err() {
                s.read = None;
                s.excluded.clear();
                self.budget_interruptions = self.budget_interruptions.saturating_add(1);
                continue;
            }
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
                    let raw = quantity / units.lot;
                    let lots = if new.contains_key(&(sign, price)) {
                        let Some(external) = external_lots(after, sign as i8, price, raw) else {
                            continue;
                        };
                        external
                    } else {
                        raw
                    };
                    read.lots.push((price, lots as u64));
                }
            };
            if bid {
                scan(&mut book.iter().rev());
            } else {
                scan(&mut book.iter());
            }
            if let Some(mut old) = s.read.take() {
                if !s.close(side, &old, &read, limit) {
                    self.budget_interruptions = self.budget_interruptions.saturating_add(1);
                }
                old.lots.clear();
                s.read_buffer = old.lots;
                self.revision = self.revision.saturating_add(1);
            }
            s.read = Some(read);
            s.excluded.clear();
            exclude_uncertain(s, &mut self.budget_interruptions);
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
