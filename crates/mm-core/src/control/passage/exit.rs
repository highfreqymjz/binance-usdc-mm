//! One passive generation per uninterrupted own-price stay. Opposite
//! price changes do not consume another command or reset FIFO.
use super::super::model::ServicePath;
use std::sync::{Arc, Weak};
use crate::control::lifecycle::Survival;
mod survival;

// Moments of volume still to be served at each interval, measured back
// from the right endpoint. Joining two blocks only adds nonnegative terms.
#[derive(Default, Clone, Copy)]
struct Block {
    volume: i128,
    cash: i128,
    ms: u64,
    first: f64,
    second: f64,
}
impl Block {
    fn leaf(ms: u64, served: i64, px: i64) -> Self {
        let v = served as f64;
        Self {
            ms,
            volume: served.into(),
            cash: i128::from(px) * i128::from(served),
            first: v * ms as f64,
            second: v * v * ms as f64,
        }
    }
    fn join(self, b: Self) -> Option<Self> {
        let v = b.volume as f64;
        Some(Self {
            volume: self.volume.checked_add(b.volume)?,
            cash: self.cash.checked_add(b.cash)?,
            ms: self.ms.checked_add(b.ms)?,
            first: self.first + b.first + v * self.ms as f64,
            second: self.second + b.second + v * (2. * self.first + v * self.ms as f64),
        })
    }
    fn area(self, q: f64) -> f64 {
        let residual = q - self.volume as f64;
        self.second + residual * (2. * self.first + residual * self.ms as f64)
    }
}

#[derive(Default, Copy, Clone, Debug)]
pub(super) struct Exit {
    pub area: f64,
    pub excess_area: f64,
    pub residual: i64,
    // Cash of serviced lots and the censor mark are kept separate.
    pub proceeds_twice: i128,
    pub marked_twice: i128,
    pub observed_ns: u64,
    pub previous_knot: i64,
}

impl Exit {
    pub(super) fn gain(self)->f64 {
        (self.proceeds_twice + self.marked_twice) as f64 * 0.5
    }
    pub(super) fn net(self, q:i64, rates:[f64;2])->f64 {
        self.gain()-(self.area+self.excess_area)*rates[usize::from(q<0)]*0.5
    }
}

pub(in crate::control) struct Tape<'a> {
    paths: &'a [ServicePath],
    index: Arc<Index>,
    pub(in crate::control) survival: [Option<Survival>; 2],
    support_ns: u64,
}
struct Index {
    curves: [survival::Curve;2],
    offsets: Vec<usize>,
    end: Vec<usize>,
    // Exclusive end and suffix service for a fresh generation entering
    // in the middle of a same-price stay.
    first: Vec<[(usize, i64); 2]>,
    tree: Vec<[Block; 2]>,
    base: usize,
}
struct Cached {
    publication: Weak<[ServicePath]>,
    restart: [Option<u64>; 2],
    cap: i64,
    index: Arc<Index>,
}
thread_local! {static CACHE:std::cell::RefCell<Option<Cached>>=const{std::cell::RefCell::new(None)};}

impl<'a> Tape<'a> {
    pub(in crate::control) fn published(
        paths: &'a Arc<[ServicePath]>,
        restart: [Option<u64>; 2],
        cap: i64,
        support_ns: u64,
    ) -> Option<Self> {
        if support_ns == 0 {
            return None;
        }
        CACHE.with_borrow_mut(|slot| {
            if let Some(hit) = slot
                && hit.cap == cap
                && hit.restart == restart
                && Weak::ptr_eq(&hit.publication, &Arc::downgrade(paths))
            {
                return Some(Self {
                    paths,
                    index: hit.index.clone(),
                    survival: hit.index.curves.each_ref().map(|c| c.beyond(support_ns)),
                    support_ns,
                });
            }
            let tape = Self::new(paths, restart, cap, support_ns)?;
            *slot = Some(Cached {
                publication: Arc::downgrade(paths),
                restart,
                cap,
                index: tape.index.clone(),
            });
            Some(tape)
        })
    }
    pub(super) fn spells(&self) -> impl Iterator<Item = &[ServicePath]> {
        self.index
            .offsets
            .windows(2)
            .map(|w| &self.paths[w[0]..w[1]])
    }
    // Condition only the currently held direction. Do not use old age
    // for a new position on the opposite side of zero. Outside observed
    // support retain the unconditional reference instead of a zero cost.
    pub(in crate::control) fn at_age(mut self, inventory: i64, age: Option<u64>) -> Self {
        if inventory != 0 && let Some(age) = age {
            let s = usize::from(inventory < 0);
            if let Some(t) = self.support_ns.checked_add(age)
                && let Some(conditional) = self.index.curves[s].beyond(t)
            {
                self.survival[s] = Some(conditional);
            }
        }
        self
    }

    fn head(&self, i: usize) -> &ServicePath {
        &self.paths[self.index.offsets[i]]
    }
    pub(super) fn new(
        paths: &'a [ServicePath],
        restart: [Option<u64>; 2],
        cap: i64,
        support_ns: u64,
    ) -> Option<Self> {
        if paths.is_empty() || cap <= 0 || support_ns == 0 {
            return None;
        }
        let spells: Vec<_> = paths.chunk_by(|a, b| a.start_ms == b.start_ms).collect();
        if paths.iter().any(|p|p.side>=2) { return None; }
        let n = spells.len();
        let mut offsets = vec![0];
        for x in &spells {
            offsets.push(offsets.last()? + x.len());
        }
        let mut first = vec![[(0, 0); 2]; n];
        // First lot service can precede the price generation boundary.
        let mut first_ms = vec![[0u64; 2]; n];
        let base = n.checked_next_power_of_two()?;
        let mut tree = Vec::new();
        let len = base.checked_mul(2)?;
        tree.try_reserve_exact(len).ok()?;
        tree.resize(len, [Block::default(); 2]);
        let mut end = vec![n; n + 1];
        for i in (0..n).rev() {
            let p = &spells[i][0];
            if p.shown.is_none() {
                end[i] = i;
                continue;
            }
            end[i] = if i + 1 < n && Self::linked(p, &spells[i + 1][0]) {
                end[i + 1]
            } else {
                i + 1
            };
        }
        let mut row = Vec::<(u64, bool, i64)>::new();
        let mut prints = Vec::<(u64, i128)>::new();
        // Millisecond of a print behind our price and the volume that can
        // have served the queue before it. Nothing is ahead afterwards.
        let mut cleared = Vec::<(u64, i128)>::new();
        let mut sizes = Vec::<(u64, i64)>::new();
        for s in 0..2 {
            let r = 1 - s;
            let mut begin = 0;
            while begin < n {
                if end[begin] == begin {
                    begin += 1;
                    continue;
                }
                let mut stop = begin + 1;
                while stop < end[begin] && spells[stop][0].best[r] == spells[begin][0].best[r] {
                    stop += 1;
                }
                sizes.clear();
                prints.clear();
                cleared.clear();
                let mut volume = 0i128;
                let origin = spells[begin][0].start_ms;
                for j in begin..stop {
                    let p = &spells[j][0];
                    let ms = p.start_ms.checked_sub(origin)?;
                    sizes.push((ms, p.shown?[r]));
                    sizes.extend(p.sizes.iter().map(|(t, d)| (ms + *t, d[r])));
                    tree[base + j][s].ms = p.duration_ms;
                    row.clear();
                    row.extend(spells[j].iter().filter(|x| x.side == r).flat_map(|x| {
                        x.prints.iter().map(|&(t, v)| (t, x.distance > 0, v))
                    }));
                    row.sort_unstable_by_key(|x| x.0);
                    for same in row.chunk_by(|a, b| a.0 == b.0) {
                        let t = same[0].0;
                        // A print tied only to the opposite quote's move
                        // remains at our price. The own boundary is ambiguous.
                        if t == p.duration_ms && j + 1 == stop {
                            continue;
                        }
                        let sum = |behind| {
                            same.iter()
                                .filter(|x| x.1 == behind)
                                .try_fold(0i128, |a, x| a.checked_add(x.2.into()))
                        };
                        let through = sum(true)?;
                        // Their order inside the millisecond is unknown. The
                        // queue takes the prints at our price first.
                        volume = volume.checked_add(sum(false)?)?;
                        if through > 0 {
                            cleared.push((ms + t, volume));
                        }
                        volume = volume.checked_add(through)?;
                        prints.push((ms + t, volume));
                    }
                }
                let (mut u, mut v, mut w) = (0usize, 0usize, 0usize);
                for j in begin..stop {
                    let entry = spells[j][0].start_ms - origin;
                    let served = if let Some(delay) = restart[r] {
                        let t = entry.checked_add(delay / 1_000_000)?;
                        let previous = u;
                        while u + 1 < sizes.len() && sizes[u + 1].0 <= t {
                            u += 1;
                        }
                        while v < prints.len() && prints[v].0 <= t {
                            v += 1;
                        }
                        while w < cleared.len() && cleared[w].0 <= t {
                            w += 1;
                        }
                        let before = if v == 0 { 0 } else { prints[v - 1].1 };
                        let mut ahead = sizes[u].1;
                        // A same-ms quantity update can precede or follow entry.
                        if sizes[u].0 == t {
                            for k in (previous..u).rev() {
                                if sizes[k].0 < entry {
                                    break;
                                }
                                ahead = ahead.max(sizes[k].1);
                                if sizes[k].0 < t {
                                    break;
                                }
                            }
                        }
                        let ahead = cleared
                            .get(w)
                            .map_or(i128::from(ahead), |x| i128::from(ahead).min(x.1 - before));
                        if volume > before + ahead {
                            let k = prints.partition_point(|&(_, cumulative)| cumulative <= before + ahead);
                            first_ms[j][s] = prints.get(k)?.0.checked_sub(entry)?;
                        }
                        (volume - before - ahead).clamp(0, i128::from(cap)) as i64
                    } else {
                        0
                    };
                    first[j][s] = (stop, served);
                }
                let last = stop - 1;
                let px = spells[last][0].best[r];
                tree[base + last][s] = Block::leaf(
                    tree[base + last][s].ms,
                    first[begin][s].1,
                    if s == 0 { px } else { -px },
                );
                begin = stop;
            }
        }
        for i in (1..base).rev() {
            for s in 0..2 {
                tree[i][s] = tree[2 * i][s].join(tree[2 * i + 1][s])?;
            }
        }
        let curve = |s:usize| if restart[1-s].is_some() {
            survival::Curve::build(&spells,&first,&first_ms,&end,s)
        } else {Some(survival::Curve::default())};
        let curves = [curve(0)?,curve(1)?];
        Some(Self {
            paths,
            survival: curves.each_ref().map(|c| c.beyond(support_ns)),
            index: Arc::new(Index {
                curves,
                offsets,
                end,
                tree,
                base,
                first,
            }),
            support_ns,
        })
    }

    fn linked(p: &ServicePath, b: &ServicePath) -> bool {
        p.start_ms.checked_add(p.duration_ms) == Some(b.start_ms)
            && b.duration_ms == p.continuation_ms
            && b.jump_twice == p.continuation_twice
            && (b.best[0] - p.best[0]).checked_add(b.best[1] - p.best[1]) == Some(p.jump_twice)
    }

    // Between service knots the cash is affine and the integrated
    // squared residual is convex. The least net continuation on each
    // interval is therefore attained at an endpoint, including zero.
    pub(super) fn least_net(
        &self,
        i: usize,
        lo: i64,
        hi: i64,
        rates: [f64; 2],
        ends: [Exit; 2],
        cash: impl Fn(i64)->f64,
    ) -> Option<(f64, i64)> {
        let mut at = lo;
        let mut least = cash(lo)+ends[0].net(lo,rates);
        let mut consider = |q, value: f64| {
            if value < least { at = q; }
            least = least.min(value);
        };
        consider(hi, cash(hi)+ends[1].net(hi,rates));
        if lo < 0 && hi > 0 {
            consider(0, cash(0));
        }
        for (s, outer, inner, mut knot) in [
            (0, hi.max(0), lo.max(0), ends[1].previous_knot),
            (
                1,
                lo.min(0).checked_neg()?,
                hi.min(0).checked_neg()?,
                ends[0].previous_knot,
            ),
        ] {
            if outer == inner { continue; }
            let mut last = outer;
            while knot > inner {
                if knot >= last {
                    return None;
                }
                let x = self.exposure(i, if s == 0 { knot } else { -knot })?;
                consider(if s==0 {knot} else {-knot}, cash(if s==0 {knot} else {-knot})+x.net(if s==0 {knot} else {-knot},rates));
                last = knot;
                knot = x.previous_knot;
            }
        }
        Some((least, at))
    }

    // Net continuation at every inventory of the range, in order. Between
    // service knots it is quadratic, so three points fix each segment.
    pub(super) fn nets(
        &self, i: usize, [lo, hi]: [i64; 2], rates: [f64; 2], out: &mut Vec<f64>,
    ) -> Option<()> {
        let n = usize::try_from(hi.checked_sub(lo)?).ok()?.checked_add(1)?;
        out.clear();
        out.try_reserve_exact(n).ok()?;
        out.resize(n, 0.);
        for (sign, outer, inner) in [
            (1, hi.max(0), lo.max(1)),
            (-1, lo.min(0).checked_neg()?, hi.min(-1).checked_neg()?),
        ] {
            let at = |k: i64| {
                let x = self.exposure(i, sign * k)?;
                Some((x.net(sign * k, rates), x.previous_knot))
            };
            let mut k = outer;
            while k >= inner {
                let (f0, knot) = at(k)?;
                if knot >= k { return None; }
                let last = knot.max(inner - 1) + 1;
                let f1 = if k > last { at(k - 1)?.0 } else { f0 };
                let f2 = if k - 1 > last { at(k - 2)?.0 } else { f1 };
                let (slope, bend) = (f0 - f1, f0 - 2. * f1 + f2);
                for q in last..=k {
                    let m = (k - q) as f64;
                    out[(sign * q - lo) as usize] = f0 - m * slope + 0.5 * m * (m - 1.) * bend;
                }
                k = last - 1;
            }
        }
        Some(())
    }

    // First passage over full generations only. A partial terminal spell,
    // missing depth or a broken tape leaves the remaining lots censored.
    pub(super) fn exposure(&self, i: usize, q: i64) -> Option<Exit> {
        if q == 0 {
            return Some(Exit::default());
        }
        let s = usize::from(q < 0);
        let lots = q.checked_abs()?;
        let mut remaining = lots;
        let mut ns = self.support_ns;
        let mut area = 0.;
        let mut cash = 0i128;
        let mut mark = 0i128;
        let mut previous_knot = 0;
        let start = i + 2;
        let origin = self.head(i);
        let mid2 = i128::from(origin.best[0])
            + i128::from(origin.best[1])
            + i128::from(origin.jump_twice)
            + i128::from(origin.continuation_twice);
        let reference = if s == 0 { mid2 } else { -mid2 };
        if self.index.end[i] > start {
            let mut left = self.index.base + start;
            let right = self.index.base + self.index.end[i];
            let (stop, service) = self.index.first[start][s];
            let mut partial = stop > start + 1 || self.index.first[start - 1][s].0 == stop;
            while left < right && ns > 0 && remaining > 0 {
                let mut len = (left & left.wrapping_neg()).min(1usize << (right - left).ilog2());
                if partial {
                    len = stop - start;
                    let ms = self.head(stop - 1).start_ms + self.head(stop - 1).duration_ms
                        - self.head(start).start_ms;
                    if ms > ns / 1_000_000 {
                        // Mark through the last covered segment without using
                        // the full generation's terminal service.
                        let k = self.index.offsets[start..stop].partition_point(|&idx| {
                            let p = &self.paths[idx];
                            p.start_ms + p.duration_ms - self.head(start).start_ms <= ns / 1_000_000
                        });
                        if k > 0 {
                            let p = self.head(start + k - 1);
                            let close = i128::from(p.best[0])
                                + i128::from(p.best[1])
                                + i128::from(p.jump_twice);
                            mark = (if s == 0 { close } else { -close }) - reference;
                            let elapsed=p.start_ms+p.duration_ms-self.head(start).start_ms;
                            area+=(remaining as f64).powi(2)*elapsed as f64;
                            ns-=elapsed*1_000_000;
                        }
                        break;
                    }
                }
                let mut node = left / len;
                while !partial && len > 1 {
                    let b = self.index.tree[node][s];
                    if b.ms <= ns / 1_000_000 && b.volume < i128::from(remaining) {
                        break;
                    }
                    node *= 2;
                    len /= 2;
                }
                let b = if partial {
                    partial = false;
                    let p = self.head(stop - 1);
                    let px = p.best[1 - s];
                    Block::leaf(
                        p.start_ms + p.duration_ms - self.head(start).start_ms,
                        service,
                        if s == 0 { px } else { -px },
                    )
                } else {
                    self.index.tree[node][s]
                };
                if b.ms > ns / 1_000_000 {
                    break;
                }
                let last = self.head(left + len - 1 - self.index.base);
                let close = i128::from(last.best[0])
                    + i128::from(last.best[1])
                    + i128::from(last.jump_twice);
                mark = (if s == 0 { close } else { -close }) - reference;
                let x = remaining as f64;
                if b.volume >= remaining.into() {
                    // A crossing block has been descended to one generation.
                    previous_knot = lots - remaining;
                    let price = b.cash.checked_div(b.volume)?;
                    cash = cash.checked_add(price.checked_mul(i128::from(remaining))?)?;
                    area += x * x * b.ms as f64;
                    remaining = 0;
                } else {
                    cash = cash.checked_add(b.cash)?;
                    area += b.area(x);
                    remaining -= i64::try_from(b.volume).ok()?;
                }
                ns -= b.ms * 1_000_000;
                left += len;
            }
        }
        let total = area * 1e-3 + (remaining as f64).powi(2) * ns as f64 * 1e-9;
        let filled = i128::from(lots - remaining);
        let proceeds = cash
            .checked_mul(2)?
            .checked_sub(reference.checked_mul(filled)?)?;
        let marked=mark.checked_mul(i128::from(remaining))?;
        proceeds.checked_add(marked)?;
        if remaining > 0 {
            previous_knot = lots - remaining;
        }
        // Full residual risk through H is already in total. Beyond H
        // use only observed excess waiting time, never 1/h or a fictitious fill.
        let excess_area = (remaining as f64).powi(2)
            * self.survival[s].map_or(0., |x| x.observed_excess_seconds);
        (total.is_finite() && total >= 0. && excess_area.is_finite()).then_some(Exit {
            excess_area,
            area: total,
            residual: remaining,
            proceeds_twice:proceeds,
            marked_twice:marked,
            observed_ns:self.support_ns-ns,
            previous_knot,
        })
    }
}

#[test]
fn cached_index_separates_publications_commands_and_order_limits() {
    let paths: Arc<[ServicePath]> = vec![ServicePath {
        start_ms: 1,
        best: [7, 8],
        shown: Some([1, 1]),
        sizes: vec![],
        side: 0,
        distance: 0,
        duration_ms: 5,
        continuation_ms: 1,
        prints: vec![(2, 4)],
        jump_twice: 1,
        continuation_twice: -1,
        weight: 1.,
    }]
    .into();
    let clock = [Some(0); 2];
    let first = Tape::published(&paths, clock, 3, 1).unwrap();
    let second = Tape::published(&paths, clock, 3, 2).unwrap();
    assert!(Arc::ptr_eq(&first.index, &second.index));
    assert_eq!(second.support_ns, 2);
    let changed = Tape::published(&paths, clock, 1, 2).unwrap();
    assert_eq!(changed.index.first[0][1].1, 1);
    let late = Tape::published(&paths, [Some(2_000_000); 2], 1, 2).unwrap();
    assert_eq!(late.index.first[0][1].1, 0);
    let copy: Arc<[ServicePath]> = paths.to_vec().into();
    let fresh = Tape::published(&copy, [Some(2_000_000); 2], 1, 2).unwrap();
    assert!(!Arc::ptr_eq(&fresh.index, &late.index));
}

#[test]
fn a_print_behind_the_exit_price_clears_the_queue_for_each_generation() {
    let row = |start_ms, ask, distance, prints| ServicePath {
        start_ms,
        best: [7, ask],
        shown: Some([50, 50]),
        sizes: vec![],
        side: 0,
        distance,
        duration_ms: 10,
        continuation_ms: 10,
        prints,
        jump_twice: 1,
        continuation_twice: 1,
        weight: 1.,
    };
    // One bid stay over two ask moves. Fifty lots are ahead at each entry.
    let paths = [
        row(100, 8, 0, vec![(2, 4)]),
        row(100, 8, 2, vec![(2, 3), (10, 5)]),
        row(110, 9, 0, vec![(4, 6)]),
        row(110, 9, 1, vec![(5, 2), (10, 9)]),
    ];
    let served = |paths: &[ServicePath], delay| {
        let t = Tape::new(paths, [Some(delay); 2], 100, 1).unwrap();
        t.index.first.iter().map(|x| x[1].1).collect::<Vec<_>>()
    };
    // Four same-millisecond lots may precede the first deeper print. The
    // second generation enters behind a new queue, cleared at 115.
    assert_eq!(served(&paths, 0), [16, 2]);
    assert_eq!(served(&paths, 3_000_000), [13, 2]);
    // A deeper print tied to the own boundary certifies nothing.
    assert_eq!(served(&paths, 5_000_000), [13, 0]);
    // Four lots at our own price leave fifty ahead.
    assert_eq!(served(&paths[..1], 0), [0]);
}
