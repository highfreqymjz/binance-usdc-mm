//! One bounded, process-local event tape for all frozen origins. A cached
//! interval is a prefix reduction, never a rescaled completed observation.
use super::{BookCut, HISTORY_BYTES, Sample};
use super::projection::Projection;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak, atomic::{AtomicUsize, Ordering::Relaxed}},
};

type Depth = BTreeMap<(usize, i64), Option<i64>>;
fn level_quantity(frame:&BookCut,depth:&Depth,s:usize,p:i64) -> Option<i64> {
    if let Some(v) = depth.get(&(s, p)) {
        return *v;
    }
    if p == frame.price[s] {
        return Some(frame.depth[s]);
    }
    let far = frame.levels[s].last()?.0;
    if (p - far) * super::sign(s) < 0 {
        return None;
    }
    // The same best-to-worst ladder used by BookCut::visible_depth.
    // The far bound above distinguishes a covered gap from unknown depth.
    let levels = &frame.levels[s];
    let i = levels.partition_point(|&(px,_)| (px-p)*super::sign(s) > 0);
    Some(levels.get(i).filter(|v| v.0 == p).map_or(0, |v| v.1))
}

#[derive(Debug)]
struct View {
    law: Weak<Projection>,
    boundary: Weak<Event>,
    row: Arc<Sample>,
    allocated: Arc<AtomicUsize>,
    bytes: usize,
}
impl Drop for View {
    fn drop(&mut self) {
        self.allocated.fetch_sub(self.bytes, Relaxed);
    }
}
#[derive(Debug)]
struct RenewalView {
    key: (u64, u64, [i64;2], u64, [i64;2]),
    end: Weak<Event>,
    observed: super::Renewal,
    allocated: Arc<AtomicUsize>,
}
impl Drop for RenewalView {
    fn drop(&mut self) {
        self.allocated.fetch_sub(std::mem::size_of::<Self>(), Relaxed);
    }
}
#[derive(Debug)]
enum Event {
    Frame(BookCut, Depth, Mutex<Vec<View>>, Mutex<Option<Box<RenewalView>>>),
    Trade(u64, usize, i64, i64, bool),
}
impl Event {
    fn time(&self) -> u64 {
        match self {
            Self::Frame(b, ..) => b.at,
            Self::Trade(t, ..) => *t,
        }
    }
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Frame(b, d, ..) => b.level_count() * 16 + d.len() * 64,
                Self::Trade(..) => 0,
            }
    }
}
#[derive(Default, Clone, Debug)]
pub(super) struct Timeline {
    pub(super) law: Option<Arc<Projection>>,
    events: imbl::Vector<Arc<Event>>,
    bytes: usize,
    cached: Arc<AtomicUsize>,
}
impl Timeline {
    pub(super) fn clear(&mut self) {
        self.bytes = 0;
        self.events = Default::default();
    }
    fn push(&mut self, e: Event) {
        if self.events.back().is_some_and(|v| v.time() > e.time()) {
            self.clear();
        }
        self.bytes += e.bytes();
        self.events.push_back(Arc::new(e));
        while self.bytes > HISTORY_BYTES {
            if let Some(old) = self.events.pop_front() {
                self.bytes -= old.bytes();
            } else {
                break;
            }
        }
    }
    pub(super) fn frame(&mut self, b: &BookCut, d: Depth) {
        self.push(Event::Frame(b.clone(), d, Mutex::default(), Mutex::default()));
    }
    pub(super) fn print(&mut self, t: u64, s: usize, p: i64, n: i64, ordered: bool) {
        self.push(Event::Trade(t, s, p, n, ordered));
    }
    pub(super) fn covers(&self, r: &Sample, b: &BookCut, [l, h, x]: [u64; 3]) -> bool {
        l > 0
            && h > l
            && x > l
            && h.checked_add(x)
                .and_then(|span| r.start.at.checked_add(span))
                .is_some_and(|end| self.events.back().is_some_and(|event| event.time() >= end))
            && self.law.is_some()
            && self.events.front().is_some_and(|e| e.time() <= r.start.at)
            && r.start.price[1] - r.start.price[0] == b.price[1] - b.price[0]
    }
    fn index(&self, at: u64) -> usize {
        let (mut lo, mut hi) = (0, self.events.len());
        while lo < hi {
            let m = lo + (hi - lo) / 2;
            if self.events[m].time() < at {
                lo = m + 1
            } else {
                hi = m
            }
        }
        lo
    }
    // The continuation observation starts strictly after the service
    // interval [H,H+R). No event contributes to both service windows.
    pub(super) fn continuation(&self, row: &Sample, deadline: Option<std::time::Instant>,
        work: &mut dyn crate::control::inventory::SolverWork)
        -> crate::Result<Option<super::Renewal>>
    {
        let Some(start) = row.start.at.checked_add(row.h).and_then(|h| h.checked_add(row.release_ns))
            else { return Ok(None) };
        let Some(end) = start.checked_add(row.release_ns) else { return Ok(None) };
        if self.events.front().is_none_or(|e| e.time() > start)
            || self.events.back().is_none_or(|e| e.time() < end) { return Ok(None); }
        let (lo, hi) = (self.index(start), self.index(end));
        let key = (start,end,row.last.price,row.lag,row.last.depth);
        let boundary = Arc::downgrade(&self.events[hi]);
        let mut origin = self.index(row.start.at);
        while matches!(self.events.get(origin).map(AsRef::as_ref),Some(Event::Trade(t,..)) if *t == row.start.at) {
            origin += 1;
        }
        let cache = match self.events.get(origin).map(AsRef::as_ref) {
            Some(Event::Frame(b,_,_,cache)) if b.at == row.start.at => Some(cache),
            _ => None,
        };
        if let Some(slot) = cache.and_then(|c| c.try_lock().ok())
            && let Some(view) = slot.as_ref()
            && view.key == key && view.end.ptr_eq(&boundary)
        {
            work.charge(1)?;
            return Ok(Some(view.observed));
        }
        work.charge(hi-lo+1)?;
        let mut next = super::Renewal::default();
        // A replacement joins behind the displayed quantity at T+L.
        // Never transfer a prior depth minimum or pre-arrival service.
        next.entry = row.last.depth.map(Some);
        for (offset, event) in self.events.focus().narrow(lo..hi).into_iter().enumerate() {
            if offset % 32 == 0 && deadline.is_some_and(|t| std::time::Instant::now() >= t) {
                return Err("Unknown: conditional execution deadline".into());
            }
            match event.as_ref() {
                Event::Trade(t,s,p,n,ordered) => {
                    next.volume[*s] += *n as f64;
                    let age = *t-start;
                    next.tails[*s].record_carry(age,*s,*p,row.last.price[*s],*n as f64,*ordered);
                    if age < row.lag {
                        // Need a new depth observation after intervening service.
                        next.entry[*s] = None;
                    } else {
                        next.fresh[*s].record_carry(age,*s,*p,row.last.price[*s],*n as f64,*ordered);
                    }
                }
                Event::Frame(b,depth,..) => {
                    for side in 0..2 {
                        // Once vanished, later displayed size joins behind the survivor.
                        let tail = &mut next.tails[side];
                        let size = level_quantity(b,depth,side,row.last.price[side]);
                        if b.at-start < row.lag {
                            let passive = (row.last.price[side]-b.price[1-side])*super::sign(side) < 0;
                            next.entry[side] = size.filter(|_| passive);
                        } else {
                            next.fresh[side].pending.observe(size);
                        }
                        match size {
                            Some(q) => tail.pending.observe(Some(q)),
                            None => { tail.carry_gap_at.get_or_insert(tail.carry.at); }
                        }
                        let loss = (b.mid()-row.last.mid()) * super::sign(side) as f64;
                        next.mark_loss[side] = loss;
                    }
                }
            }
        }
        if let Some(mut slot) = cache.and_then(|c| c.try_lock().ok()) {
            *slot = None;
            let bytes = std::mem::size_of::<RenewalView>();
            if self.cached.try_update(Relaxed, Relaxed, |old|
                old.checked_add(bytes).filter(|&n| n <= 3 * HISTORY_BYTES)).is_ok() {
                *slot = Some(Box::new(RenewalView {key,end:boundary,observed:next,
                    allocated: Arc::clone(&self.cached)}));
            }
        }
        Ok(Some(next))
    }
    pub(super) fn interval(
        &self,
        r: &Sample,
        b: &BookCut,
        key: [u64; 3],
        deadline: Option<std::time::Instant>,
        work: &mut dyn crate::control::inventory::SolverWork,
    ) -> Result<Option<Arc<Sample>>, &'static str> {
        // A refused scan must never look like an absent historical origin.
        let mut refused = false;
        let view = self.interval_view(r, b, key, deadline, |units| {
            if work.charge(units).is_err() {
                refused = true;
                return None;
            }
            Some(())
        });
        if refused { Err("Unknown: historical work budget") } else { Ok(view) }
    }

    fn interval_view(
        &self, r: &Sample, b: &BookCut, key: [u64;3],
        deadline: Option<std::time::Instant>, mut charge: impl FnMut(usize) -> Option<()>,
    ) -> Option<Arc<Sample>> {
        charge(1)?;
        if !self.covers(r, b, key) {
            return None;
        }
        let [lag, h, x] = key;
        let end = r.start.at.checked_add(h + x)?;
        let mut lo = self.index(r.start.at);
        let limit = self.index(end);
        let boundary = Arc::downgrade(self.events.get(limit)?);
        while matches!(self.events.get(lo)?.as_ref(),Event::Trade(t,..) if *t==r.start.at) {
            charge(1)?;
            lo += 1
        }
        let Event::Frame(start, _, cache, _) = self.events.get(lo)?.as_ref() else {
            return None;
        };
        if start.at != r.start.at {
            return None;
        }
        // Only map the requested live offsets. A retired historical
        // working price is not a candidate in the current decision.
        let mut working = [None; 2];
        for s in 0..2 {
            if let Some(px) = b.working[s] {
                let mapped = r.start.price[s].checked_add(px.checked_sub(b.price[s])?)?;
                if mapped <= 0 {
                    return None;
                }
                working[s] = Some(mapped);
            }
        }
        let cancel = b.cancel.filter(|&t| t < h);
        let amend = b.amend.filter(|&t| t < h);
        let cached = cache.try_lock().ok().and_then(|slot| {
            let view = slot.iter().filter(|view| view.boundary.ptr_eq(&boundary)
                && Arc::ptr_eq(&view.row.origin_memory, &r.origin_memory)
                && [view.row.lag, view.row.h, view.row.release_ns] == key)
                .max_by_key(|view| {
                    let start = &view.row.start;
                    (start.cancel == cancel && start.amend == amend,
                     start.working == working && start.structure == b.structure
                        && start.fee_distance == b.fee_distance)
                })?;
            Some((view.row.clone(), view.law.clone()))
        });
        // Hawkes coordinates depend on the origin, law and time grid.
        // Only the execution trace depends on command and price slots.
        let law = Arc::downgrade(self.law.as_ref()?);
        let coordinates = cached.as_ref().filter(|(_, prior)| prior.ptr_eq(&law))
            .map(|(public, _)| public.x);
        if let Some((public, _)) = cached.as_ref()
            && public.start.cancel == cancel && public.start.amend == amend
        {
            let current = coordinates.is_some();
            // A richer view also covers a native-touch-only query.
            // Never overwrite the richer observation with duplicate
            // touch columns or a retired working slot.
            let exact = public.start.fee_distance == b.fee_distance
                && (0..2).all(|s| working[s].is_none_or(|p| public.start.working[s] == Some(p))
                    && (super::BASE..super::GRID-1).all(|k| !b.needs_structure(s,k)
                        || b.same_anchor(&public.start,s,k)));
            if exact && current { return Some(public.clone()); }
            // An anchor permutation changes no event or queue evolution.
            // Read all source slots from the immutable view before replacing
            // any destination. A missing price requires the full event tape.
            let mut from = [[0; super::GRID]; 2];
            let covered = exact || (0..2).all(|s| (0..b.anchors(s)).all(|k| {
                let Some(j) = (0..public.start.anchors(s)).find(|&j|
                    public.start.px(s,j) - public.start.price[s] == b.px(s,k) - b.price[s])
                    else { return false };
                from[s][k] = j;
                true
            }));
            if covered {
                let mut projected = if current || (r.projected && [r.lag,r.h,r.release_ns] == key) {
                    let mut copy = public.as_ref().clone();
                    if !current {
                        copy.x = r.x;
                        copy.start.qr.copy_from_slice(&r.x[..5]);
                    }
                    copy
                } else {
                    public.alternate(self.law.as_deref()?,key).ok()?.0
                };
                if !exact {
                    projected.start.structure = b.structure;
                    projected.start.fee_distance = b.fee_distance;
                    projected.start.working = working;
                    for s in 0..2 {
                        for k in 0..b.anchors(s) {
                            projected.leg[s][k] = public.leg[s][from[s][k]];
                        }
                    }
                }
                return self.store_interval(cache,boundary,projected);
            }
        }
        // Only cache misses materialize the tape. Include the end witness.
        charge(limit.checked_sub(lo)?.checked_add(1)?)?;
        // Coordinates depend on origin memory, law and clocks, never
        // on the requested working offset or command prefixes. Projected
        // rows already carry the current law's exact same-clock integral.
        let mut row = if let Some(x) = coordinates.or_else(||
            (r.projected && [r.lag, r.h, r.release_ns] == key).then_some(r.x))
        {
            let mut copy = r.clone();
            copy.lag = lag;
            copy.h = h;
            copy.release_ns = key[2];
            copy.x = x;
            copy.start.qr.copy_from_slice(&copy.x[..5]);
            copy
        } else {
            r.alternate(self.law.as_deref()?, key).ok()?.0
        };
        row.start.structure = b.structure;
        row.start.fee_distance = b.fee_distance;
        row.start.working = working;
        // Relative price offsets are frozen over the entire interval.
        let mut prices = [[0;super::GRID];2];
        for (s,side) in prices.iter_mut().enumerate() {
            for (k,px) in side.iter_mut().enumerate().take(row.start.anchors(s)) {
                *px = row.start.px(s,k);
                if *px <= 0 { return None; }
            }
        }
        let price = |_: &BookCut,s:usize,k:usize| prices[s][k];
        row.start.cancel = cancel;
        row.start.amend = amend;
        row.end = Default::default();
        row.last = Default::default();
        // Public prints, midpoint and age depend only on this event prefix.
        // The cache lookup above matched the origin, boundary and all three
        // clocks. Rebuild price and command columns, but never append the
        // same prints to an already complete trace.
        let trace = cached.as_ref().and_then(|(view, _)| view.service.clone());
        row.service = trace.is_none().then(Default::default);
        row.exits = Default::default();
        row.leg = Default::default();
        row.release = Default::default();
        row.arrival_mid = 0.;
        row.arrival = [false; 2];
        row.midpoint = [false; 2];
        row.exit_arrival = false;
        // Snapshot each command and horizon boundary once, using
        // the last book strictly before it. Most events change none.
        let amend_at = amend.unwrap_or(lag);
        let mut times = [lag, lag+(h-lag)/2, amend_at, amend_at+(h-amend_at)/2,
            cancel.unwrap_or(lag), h, h+lag, h+x];
        times.sort_unstable();
        let mut next = 0;
        // Physical queue service depends on price and prefix clocks,
        // not on a slot number. Replay only uncovered unique prices.
        // Copy complete columns after advance() has frozen all boundaries.
        let source = cached.as_ref().map(|(view,_)| view.as_ref()).filter(|v|
            v.start.cancel == cancel && v.start.amend == amend);
        let mut active = [0u16;2];
        let mut copies = [[None; super::GRID];2];
        for s in 0..2 {
            for k in 0..row.start.anchors(s) {
                let px = prices[s][k];
                if let Some(j) = (0..k).find(|&j| prices[s][j] == px) {
                    copies[s][k] = Some((false,j));
                } else if let Some(v) = source
                    && let Some(j) = (0..v.start.anchors(s)).find(|&j| v.start.px(s,j) == px) {
                    copies[s][k] = Some((true,j));
                } else {
                    active[s] |= 1u16 << k;
                }
            }
        }
        let mut book = start;
        // Sequential leaf traversal avoids re-descending the persistent
        // tree for every event of every overlapping interval.
        for (offset,entry) in self.events.focus().narrow(lo..=limit).into_iter().enumerate() {
            if offset % 32 == 0 && deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return None;
            }
            let t = entry.time();
            let age = t - r.start.at;
            if next < times.len() && age >= times[next] {
                row.advance(t, book);
                while next < times.len() && age >= times[next] { next += 1; }
            }
            if t >= end {
                break;
            }
            match entry.as_ref() {
                Event::Trade(_, s, p, n, ordered) => row.print_at(t, *s, *p, *n as f64, book.mid(),*ordered,price,active),
                Event::Frame(frame, depth, ..) => {
                    row.depth_at(t, |s,_,p| level_quantity(frame,depth,s,p),price,active);
                    book = frame;
                }
            }
        }
        if row.last.at == 0 { return None; }
        if trace.is_some() { row.service = trace; }
        for s in 0..2 {
            for k in 0..row.start.anchors(s) {
                if let Some((cached,j)) = copies[s][k] {
                    row.leg[s][k] = if cached { source?.leg[s][j] } else { row.leg[s][j] };
                }
            }
        }
        // print_at already counted [H,H+R) and [H+lag,H+R) on
        // the same pass as its queue traces, including equal-time prints.
        self.store_interval(cache,boundary,row)
    }

    fn store_interval(&self, cache: &Mutex<Vec<View>>, boundary: Weak<Event>, row: Sample) -> Option<Arc<Sample>> {
        let row = Arc::new(row);
        // Frames and their derived views have independent budgets.
        // Clones held by overlapping readers share the same reservation.
        let bytes = row.bytes() + std::mem::size_of::<View>();
        if let Ok(mut slot) = cache.try_lock() {
            // Alternate clocks must not evict one another on each query.
            // Charge the replacement delta atomically, retaining both old
            // entries on failed admission. Two histories plus active origins
            // and continuation share a single bounded allocation.
            let law = Arc::downgrade(self.law.as_ref()?);
            let replace = slot.iter().position(|v| {
                let p = &v.row;
                [p.lag,p.h,p.release_ns] == [row.lag,row.h,row.release_ns]
                    && p.start.cancel == row.start.cancel && p.start.amend == row.start.amend
                    && p.start.working == row.start.working && p.start.structure == row.start.structure
                    && p.start.fee_distance == row.start.fee_distance
            }).or_else(|| (slot.len() == 2).then_some(0));
            let credit = replace.map_or(0, |i| slot[i].bytes);
            if (replace.is_some() || slot.try_reserve_exact(1).is_ok())
                && self.cached.try_update(Relaxed, Relaxed, |old|
                    old.checked_sub(credit)?.checked_add(bytes).filter(|&n| n <= 3 * HISTORY_BYTES)).is_ok()
            {
                if let Some(i) = replace {
                    slot[i].bytes = 0;
                    slot.remove(i);
                }
                slot.push(View { law, boundary, row: row.clone(),
                    allocated: Arc::clone(&self.cached), bytes });
            }
        }
        Some(row)
    }
}
