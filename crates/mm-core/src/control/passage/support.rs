//! Publication-only compression. Charge complete windows, including the
//! longest member of each block, before admitting any representative.
use crate::control::model::{Change, Cut, ResidualLaw};
use std::collections::{BTreeMap, VecDeque};

#[derive(Default)]
struct Group {
    cuts: Vec<Cut>,
    longest: usize,
    work: usize,
}

fn representative(rows: &[Cut]) -> Cut {
    let d = rows
        .iter()
        .map(|c| c.decay)
        .fold(f64::NEG_INFINITY, f64::max);
    let mass = rows.iter().map(|c| (c.decay - d).exp()).sum::<f64>();
    let mut middle = mass / 2.;
    let mut c = *rows
        .iter()
        .find(|c| {
            middle -= (c.decay - d).exp();
            middle <= 0.
        })
        .unwrap_or(rows.last().unwrap());
    // The selector uses log weights, so this single atom carries the
    // entire block's original unnormalised mass.
    c.decay = d + mass.ln();
    c
}

pub(super) fn compact(law: &mut ResidualLaw, end: u64, budget: usize) {
    let mut groups = BTreeMap::<i64, [Group; 4]>::new();
    let mut reach: [VecDeque<(u64, i64)>; 2] = Default::default();
    let mut cursor = 0;
    let mut boundary = None;
    for &c in &law.cuts {
        let Some(w) = law.window(c, end) else {
            continue;
        };
        if boundary != Some(c.until) {
            reach.iter_mut().for_each(VecDeque::clear);
            boundary = Some(c.until);
            cursor = c.from;
        }
        let last = c.from + w.events.len();
        // Native trade sequence is monotone. Maintain the furthest price
        // served by each side in the remaining window with sliding extrema.
        while cursor < last {
            let e = law.events[cursor];
            if let Change::Print { side, price, .. } = e.change {
                let px = if side == 0 { -price } else { price };
                let queue = &mut reach[side];
                while queue.back().is_some_and(|&(_, p)| p <= px) {
                    queue.pop_back();
                }
                queue.push_back((e.sequence, px));
            }
            cursor += 1;
        }
        let mut index = 0;
        for s in 0..2 {
            let queue = &mut reach[s];
            while queue.front().is_some_and(|&(seq, _)| seq <= c.sequence) {
                queue.pop_front();
            }
            let limit = if s == 0 {
                -c.book.best[s]
            } else {
                c.book.best[s]
            };
            if queue.front().is_some_and(|&(_, p)| p >= limit) {
                index |= 1 << s;
            }
        }
        let g = &mut groups.entry(c.book.spread()).or_default()[index];
        let cost = 1 + w.events.len();
        g.longest = g.longest.max(cost);
        g.work = g.work.saturating_add(cost);
        g.cuts.push(c);
    }
    let mut selected = Vec::new();
    for (_, buckets) in groups {
        let total = buckets.iter().map(|b| b.work).sum::<usize>();
        let reserve = buckets.iter().map(|b| b.longest).sum::<usize>();
        if reserve > budget {
            continue;
        } // No class may be selectively omitted.
        for b in buckets.into_iter().filter(|b| !b.cuts.is_empty()) {
            if total <= budget {
                selected.extend(b.cuts);
                continue;
            }
            // Distribute remaining work proportionally, charging the
            // maximum length for every time block within this class.
            let extra = ((budget - reserve) as u128 * b.work as u128 / total as u128) as usize;
            let count = 1 + extra / b.longest;
            for rows in b.cuts.chunks(b.cuts.len().div_ceil(count)) {
                selected.push(representative(rows));
            }
        }
    }
    selected.sort_unstable_by_key(|c| c.sequence);
    law.cuts = selected;
    law.horizon_ns = Some(end);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::model::{Book, ServiceEvent};
    #[test]
    fn compression_preserves_quiet_and_busy_mass_or_refuses_the_spread() {
        let mut law = ResidualLaw::default();
        for j in 0..10 {
            let from = law.events.len();
            if j == 9 {
                law.events.push(ServiceEvent {
                    run: j,
                    ms: 1,
                    sequence: 11,
                    received: 1,
                    decay: 0.,
                    change: Change::Print {
                        side: 0,
                        price: 98,
                        lots: 10,
                    },
                });
            }
            law.cuts.push(Cut {
                spell: Default::default(),
                ms: 0,
                received: 0,
                sequence: j,
                book: Book {
                    best: [99, 101],
                    shown: [1; 2],
                },
                age_ns: 0,
                decay: 0.,
                from,
                until: law.events.len(),
                frontier_ms: 3,
            });
        }
        let mut short = law.clone();
        compact(&mut short, 1_000_000, 2);
        assert!(short.cuts.is_empty());
        compact(&mut law, 1_000_000, 3);
        assert_eq!(law.cuts.len(), 2);
        assert!((law.cuts[0].decay.exp() - 9.).abs() < 1e-12);
        assert_eq!(law.cuts[1].decay, 0.);
        assert!(law.window(law.cuts[0], 500_000).is_none());
    }
}
