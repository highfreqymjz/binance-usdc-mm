//! Joint action selection (final design §2, §6.1; #407 A3 primitive).
//!
//! B(a) = A(a) − ε_num(a, a₀). Among every evaluated, legal, estimable
//! candidate the one with the largest positive B wins; ties go to the
//! incumbent, then to the stable legal order (the smaller plan). Without a
//! positive B the baseline a₀ stays. A candidate is never rejected because
//! a different candidate's point advantage was higher but unresolved.
//!
//! Search over joint post-decision regions: a region R with a valid upper
//! bound U_B(R) ≥ B(a) for every legal stage in R is pruned once
//! U_B(R) ≤ best; a region without a valid bound is never pruned, only
//! split or evaluated. The search reports whether every region was
//! resolved (discrete coverage proven) and, when it stopped early, the
//! unresolved regions and the largest remaining valid upper gap.

use super::inventory::{SolverWork, solver_resource_exhausted};
use crate::Result;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// One evaluated candidate: its model advantage over the same baseline
/// and the numerical error bound of that difference.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Evaluated {
    pub advantage: f64,
    pub error: f64,
}

impl Evaluated {
    pub(crate) fn score(&self) -> Result<f64> {
        if !(self.advantage.is_finite() && self.error.is_finite() && self.error >= 0.0) {
            return Err("invalid candidate advantage or error".into());
        }
        Ok(self.advantage - self.error)
    }
}

/// The outcome of evaluating one plan.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Candidate {
    Estimable(Evaluated),
    /// A model input or value this plan depends on is missing: only this
    /// plan is unestimable.
    Unknown(String),
    /// The exact authoritative legality check refused it.
    Illegal,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Selection<P> {
    /// None: the baseline a₀ (no positive B).
    pub winner: Option<(P, f64)>,
    pub unknown: usize,
    pub illegal: usize,
}

/// §2 selection over an explicit candidate list.
pub(crate) fn select<P: Clone + Ord>(candidates: &[(P, Candidate)], incumbent: Option<&P>) -> Result<Selection<P>> {
    let mut selection = Selection { winner: None, unknown: 0, illegal: 0 };
    for (plan, candidate) in candidates {
        match candidate {
            Candidate::Estimable(evaluated) => {
                let score = evaluated.score()?;
                offer(&mut selection.winner, plan, score, incumbent);
            }
            Candidate::Unknown(_) => selection.unknown += 1,
            Candidate::Illegal => selection.illegal += 1,
        }
    }
    Ok(selection)
}

/// Replace the winner when `plan` scores strictly positive and better,
/// or equal with the tie rule (incumbent, then smaller plan).
fn offer<P: Clone + Ord>(winner: &mut Option<(P, f64)>, plan: &P, score: f64, incumbent: Option<&P>) {
    if score <= 0.0 {
        return;
    }
    let better = match winner {
        None => true,
        Some((current, best)) => match score.total_cmp(best) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => {
                let plan_incumbent = incumbent == Some(plan);
                let current_incumbent = incumbent == Some(current);
                plan_incumbent && !current_incumbent
                    || (plan_incumbent == current_incumbent && plan < current)
            }
        },
    };
    if better {
        *winner = Some((plan.clone(), score));
    }
}

/// The joint post-decision region structure of one cut.
pub(crate) trait RegionSpace {
    type Region: Clone;
    type Plan: Clone + Ord;

    /// A valid upper bound of B over every legal stage of the region
    /// (sup j + max V over its support less Q(a₀), widened outward for
    /// rounding), or None when no such bound is proven for it.
    fn upper(&self, region: &Self::Region) -> Result<Option<f64>>;
    /// The region is proven to hold no legal plan.
    fn infeasible(&self, region: &Self::Region) -> Result<bool>;
    /// An exact feasible representative plan of the region, if one is
    /// available; it is evaluated through the real stage.
    fn representative(&self, region: &Self::Region) -> Result<Option<Self::Plan>>;
    /// Every plan of the region is that representative with the same
    /// score and legality proof: nothing is left to split.
    fn resolved_by_representative(&self, region: &Self::Region) -> Result<bool>;
    /// Split along legal integer, projection or fee boundaries.
    fn split(&self, region: &Self::Region) -> Result<Vec<Self::Region>>;
    fn evaluate(&self, plan: &Self::Plan) -> Result<Candidate>;
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SearchResult<P> {
    pub selection: Selection<P>,
    /// Every region was pruned by a valid bound, proven infeasible or
    /// resolved: B is optimal within the discrete coverage.
    pub complete: bool,
    pub unresolved_regions: usize,
    /// max over unresolved regions of U_B − best (None: some unresolved
    /// region has no valid bound, or nothing is unresolved).
    pub upper_gap: Option<f64>,
    pub evaluated: usize,
}

struct Queued<R> {
    upper: f64,
    order: u64,
    region: R,
}

impl<R> PartialEq for Queued<R> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl<R> Eq for Queued<R> {}
impl<R> PartialOrd for Queued<R> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<R> Ord for Queued<R> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap on the bound; earlier regions first among equals.
        self.upper.total_cmp(&other.upper).then_with(|| other.order.cmp(&self.order))
    }
}

/// Best-first region search seeded with the already evaluated explicit
/// candidates (Keep/Wait/Cancel and applicable Post/Amend plans).
pub(crate) fn search<S: RegionSpace>(
    space: &S,
    explicit: &[(S::Plan, Candidate)],
    roots: Vec<S::Region>,
    incumbent: Option<&S::Plan>,
    work: &mut dyn SolverWork,
) -> Result<SearchResult<S::Plan>> {
    let mut selection = select(explicit, incumbent)?;
    let mut heap = BinaryHeap::new();
    let mut order = 0u64;
    let mut push = |heap: &mut BinaryHeap<Queued<S::Region>>, region: S::Region| -> Result<()> {
        let upper = match space.upper(&region)? {
            Some(bound) if bound.is_nan() => return Err("invalid region upper bound".into()),
            Some(bound) => bound,
            None => f64::INFINITY,
        };
        heap.push(Queued { upper, order, region });
        order += 1;
        Ok(())
    };
    for region in roots {
        push(&mut heap, region)?;
    }
    let mut evaluated = 0usize;
    while let Some(queued) = heap.pop() {
        let best = selection.winner.as_ref().map_or(0.0, |(_, score)| *score);
        if queued.upper <= best {
            // Every other queued region has a bound no larger.
            heap.clear();
            break;
        }
        match work.charge(1) {
            Ok(()) => {}
            Err(error) if solver_resource_exhausted(&error) => {
                heap.push(queued);
                break;
            }
            Err(error) => return Err(error),
        }
        if space.infeasible(&queued.region)? {
            continue;
        }
        if let Some(plan) = space.representative(&queued.region)? {
            evaluated += 1;
            match space.evaluate(&plan)? {
                Candidate::Estimable(value) => {
                    let score = value.score()?;
                    offer(&mut selection.winner, &plan, score, incumbent);
                }
                Candidate::Unknown(_) => selection.unknown += 1,
                Candidate::Illegal => selection.illegal += 1,
            }
            if space.resolved_by_representative(&queued.region)? {
                continue;
            }
        }
        let children = space.split(&queued.region)?;
        if children.is_empty() {
            return Err("an unresolved region cannot be split".into());
        }
        for child in children {
            push(&mut heap, child)?;
        }
    }
    let best = selection.winner.as_ref().map_or(0.0, |(_, score)| *score);
    let remaining: Vec<f64> = heap.into_iter().map(|queued| queued.upper).filter(|upper| *upper > best).collect();
    let upper_gap = if remaining.is_empty() || remaining.iter().any(|upper| upper.is_infinite()) {
        None
    } else {
        Some(remaining.iter().fold(f64::NEG_INFINITY, |most, upper| most.max(*upper)) - best)
    };
    Ok(SearchResult {
        complete: remaining.is_empty(),
        unresolved_regions: remaining.len(),
        upper_gap,
        selection,
        evaluated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn estimable(advantage: f64, error: f64) -> Candidate {
        Candidate::Estimable(Evaluated { advantage, error })
    }

    /// §8: A = .0030 with ε = .0040 and A = .0020 with ε = .0001: the
    /// second wins; the first's unresolved point advantage rejects nothing.
    #[test]
    fn the_largest_positive_b_wins_not_the_largest_a() {
        let candidates = vec![(1u32, estimable(0.0030, 0.0040)), (2, estimable(0.0020, 0.0001))];
        let selection = select(&candidates, None).unwrap();
        let (plan, score) = selection.winner.unwrap();
        assert_eq!(plan, 2);
        assert!((score - 0.0019).abs() < 1e-15);
        // No positive B: the baseline stays.
        let none = select(&[(1u32, estimable(0.001, 0.002))], None).unwrap();
        assert!(none.winner.is_none());
        // An unknown unrelated candidate does not block the estimable winner.
        let mixed = select(&[(1u32, Candidate::Unknown("Unknown".into())), (2, estimable(0.01, 0.0))], None).unwrap();
        assert_eq!(mixed.winner.unwrap().0, 2);
        assert_eq!(mixed.unknown, 1);
    }

    #[test]
    fn ties_keep_the_incumbent_then_the_legal_order() {
        let candidates = vec![(3u32, estimable(0.01, 0.0)), (2, estimable(0.01, 0.0)), (5, estimable(0.01, 0.0))];
        assert_eq!(select(&candidates, None).unwrap().winner.unwrap().0, 2);
        assert_eq!(select(&candidates, Some(&5)).unwrap().winner.unwrap().0, 5);
    }

    /// A 2-D integer price grid with an advantage field, legality mask and
    /// per-point errors; regions are rectangles with a valid upper bound
    /// sup j + max V − Q(a₀) given by the true maximum of B over the legal
    /// points plus a slack (or none when `bounded` is false).
    struct Grid {
        width: i64,
        advantage: Vec<f64>,
        error: Vec<f64>,
        legal: Vec<bool>,
        slack: f64,
        bounded: bool,
        unbounded_region: Option<(i64, i64, i64, i64)>,
    }

    type Rect = (i64, i64, i64, i64);

    impl Grid {
        fn index(&self, x: i64, y: i64) -> usize {
            (y * self.width + x) as usize
        }
        fn points(&self, (x0, y0, x1, y1): Rect) -> impl Iterator<Item = (i64, i64)> + '_ {
            (y0..y1).flat_map(move |y| (x0..x1).map(move |x| (x, y)))
        }
    }

    impl RegionSpace for Grid {
        type Region = Rect;
        type Plan = (i64, i64);

        fn upper(&self, region: &Rect) -> Result<Option<f64>> {
            if !self.bounded || self.unbounded_region == Some(*region) {
                return Ok(None);
            }
            let best = self.points(*region)
                .filter(|&(x, y)| self.legal[self.index(x, y)])
                .map(|(x, y)| self.advantage[self.index(x, y)] - self.error[self.index(x, y)])
                .fold(f64::NEG_INFINITY, f64::max);
            Ok(Some(best + self.slack))
        }
        fn infeasible(&self, region: &Rect) -> Result<bool> {
            Ok(self.points(*region).all(|(x, y)| !self.legal[self.index(x, y)]))
        }
        fn representative(&self, region: &Rect) -> Result<Option<(i64, i64)>> {
            // The region's first point, legal or not: an illegal peak is
            // refused by the exact check, the region still splits.
            Ok(Some((region.0, region.1)))
        }
        fn resolved_by_representative(&self, region: &Rect) -> Result<bool> {
            Ok(region.2 - region.0 == 1 && region.3 - region.1 == 1)
        }
        fn split(&self, &(x0, y0, x1, y1): &Rect) -> Result<Vec<Rect>> {
            Ok(if x1 - x0 >= y1 - y0 {
                let mid = (x0 + x1) / 2;
                vec![(x0, y0, mid, y1), (mid, y0, x1, y1)]
            } else {
                let mid = (y0 + y1) / 2;
                vec![(x0, y0, x1, mid), (x0, mid, x1, y1)]
            })
        }
        fn evaluate(&self, &(x, y): &(i64, i64)) -> Result<Candidate> {
            let i = self.index(x, y);
            Ok(if self.legal[i] { estimable(self.advantage[i], self.error[i]) } else { Candidate::Illegal })
        }
    }

    fn grid(seed: u64, bounded: bool, slack: f64) -> Grid {
        let width = 9;
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let n = (width * width) as usize;
        let mut advantage = Vec::with_capacity(n);
        let mut error = Vec::with_capacity(n);
        let mut legal = Vec::with_capacity(n);
        for i in 0..n {
            let (x, y) = ((i as i64 % width) as f64, (i as i64 / width) as f64);
            // Non-convex: two bumps and noise.
            let bump = (-((x - 2.0).powi(2) + (y - 6.0).powi(2)) / 3.0).exp() * 0.004
                + (-((x - 7.0).powi(2) + (y - 2.0).powi(2)) / 2.0).exp() * 0.005;
            advantage.push(bump - 0.002 + 0.001 * next());
            error.push(0.0005 * next());
            legal.push(next() > 0.25);
        }
        // An illegal global peak.
        let peak = (2 * width + 7) as usize;
        advantage[peak] = 0.02;
        legal[peak] = false;
        Grid { width, advantage, error, legal, slack, bounded, unbounded_region: None }
    }

    fn brute(grid: &Grid) -> Option<((i64, i64), f64)> {
        let candidates: Vec<_> = grid.points((0, 0, grid.width, grid.width))
            .map(|(x, y)| ((x, y), grid.evaluate(&(x, y)).unwrap()))
            .collect();
        select(&candidates, None).unwrap().winner
    }

    /// The region search equals independent exhaustion on non-convex
    /// fields with illegal regions, an illegal peak, different errors and
    /// regions without a valid bound.
    #[test]
    fn region_search_matches_exhaustion() {
        for seed in 1..40 {
            for (bounded, slack) in [(true, 0.0), (true, 0.001), (false, 0.0)] {
                let mut space = grid(seed, bounded, slack);
                if seed % 3 == 0 {
                    space.unbounded_region = Some((0, 0, 9, 9));
                }
                let result = search(&space, &[], vec![(0, 0, 9, 9)], None, &mut usize::MAX.clone()).unwrap();
                assert!(result.complete);
                assert_eq!(result.selection.winner, brute(&space), "seed {seed} bounded {bounded}");
                if bounded && slack == 0.0 && seed % 3 != 0 {
                    assert!(result.evaluated < 81, "bounds should prune: {}", result.evaluated);
                }
            }
        }
    }

    struct Steps(usize);
    impl SolverWork for Steps {
        fn remaining(&self) -> usize { self.0 }
        fn charge(&mut self, amount: usize) -> Result<()> {
            if amount > self.0 {
                return Err("inventory solver budget exhausted: test".into());
            }
            self.0 -= amount;
            Ok(())
        }
        fn reserve(&mut self, _: usize) -> Result<()> { Ok(()) }
    }

    /// Stopped early: the evaluated positive winner is kept, coverage is
    /// reported incomplete with the valid remaining upper gap.
    #[test]
    fn an_early_stop_reports_coverage_and_gap() {
        let space = grid(7, true, 0.0);
        let full = search(&space, &[], vec![(0, 0, 9, 9)], None, &mut usize::MAX.clone()).unwrap();
        let partial = search(&space, &[], vec![(0, 0, 9, 9)], None, &mut Steps(6)).unwrap();
        assert!(!partial.complete);
        assert!(partial.unresolved_regions > 0);
        let best = partial.selection.winner.as_ref().map_or(0.0, |w| w.1);
        let full_best = full.selection.winner.as_ref().map_or(0.0, |w| w.1);
        if let Some(gap) = partial.upper_gap {
            assert!(best + gap >= full_best - 1e-15);
        }
        assert!(best <= full_best);
    }
}
