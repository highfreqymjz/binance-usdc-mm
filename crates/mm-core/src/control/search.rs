//! Joint action selection (final design §2, §6.1; #407 A3).
//!
//! B(a) = A(a) − ε_num(a, a₀). Among every evaluated, legal, estimable
//! candidate the one with the largest positive B wins; ties go to the
//! incumbent, then to the stable legal order (the smaller plan). Without a
//! positive B the baseline a₀ stays. A candidate is never rejected because
//! a different candidate's point advantage was higher but unresolved.
//!
//! §6.1 default: direct enumeration of every legal joint plan of the actual
//! coverage (incumbent and known opportunities first), each staged and
//! scored; the measured work budget may end the scan, which then reports
//! the plans left unevaluated. Region pruning is not part of this primitive:
//! it may be added to the same enumeration only after A3/A4 measure the
//! scan as the bottleneck with a net gain.
use super::inventory::{SolverWork, solver_resource_exhausted};
use crate::Result;
use std::cmp::Ordering;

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

/// The result of one direct enumeration.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Enumeration<P> {
    pub selection: Selection<P>,
    /// Plans staged and scored (estimable, unknown or illegal).
    pub evaluated: usize,
    /// Plans of the coverage left unevaluated when the measured work ended:
    /// zero means B is the largest positive B over the whole coverage.
    pub unevaluated: usize,
}

/// §6.1 direct enumeration. `plans` is every legal joint plan of the
/// covered domain in evaluation order (incumbent and known opportunities
/// first); `evaluate` stages one through the real stage and scores it.
/// One unit of `work` is charged per plan before it is evaluated; a
/// resource stop keeps the positive winner found so far and counts the
/// rest as unevaluated. Any other error is the caller's.
pub(crate) fn enumerate<P: Clone + Ord>(
    plans: impl ExactSizeIterator<Item = P>,
    mut evaluate: impl FnMut(&P, &mut dyn SolverWork) -> Result<Candidate>,
    incumbent: Option<&P>,
    work: &mut dyn SolverWork,
) -> Result<Enumeration<P>> {
    let total = plans.len();
    let mut selection = Selection { winner: None, unknown: 0, illegal: 0 };
    let mut evaluated = 0usize;
    for plan in plans {
        match work.charge(1) {
            Ok(()) => {}
            Err(error) if solver_resource_exhausted(&error) => break,
            Err(error) => return Err(error),
        }
        let candidate = match evaluate(&plan, work) {
            Ok(candidate) => candidate,
            Err(error) if solver_resource_exhausted(&error) => break,
            Err(error) => return Err(error),
        };
        evaluated += 1;
        match candidate {
            Candidate::Estimable(value) => offer(&mut selection.winner, &plan, value.score()?, incumbent),
            Candidate::Unknown(_) => selection.unknown += 1,
            Candidate::Illegal => selection.illegal += 1,
        }
    }
    Ok(Enumeration { selection, evaluated, unevaluated: total - evaluated })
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

    /// A non-convex legal field with an illegal peak, unknown points and
    /// per-point errors: enumeration equals independent selection over all
    /// of it, evaluates every plan, and an early stop keeps the positive
    /// winner of the evaluated prefix and counts the rest.
    #[test]
    fn enumeration_matches_exhaustion_and_reports_coverage() {
        let field = |x: i64, y: i64| -> Candidate {
            let (fx, fy) = (x as f64, y as f64);
            let bump = (-((fx - 2.0).powi(2) + (fy - 6.0).powi(2)) / 3.0).exp() * 0.004
                + (-((fx - 7.0).powi(2) + (fy - 2.0).powi(2)) / 2.0).exp() * 0.005 - 0.002;
            match (x * 7 + y * 3) % 11 {
                0 => Candidate::Illegal,
                1 => Candidate::Unknown("Unknown: test".into()),
                _ if (x, y) == (7, 3) => Candidate::Illegal,
                k => estimable(bump, 0.0001 * k as f64),
            }
        };
        let plans: Vec<(i64, i64)> = (0..9).flat_map(|y| (0..9).map(move |x| (x, y))).collect();
        let explicit: Vec<_> = plans.iter().map(|&(x, y)| ((x, y), field(x, y))).collect();
        let reference = select(&explicit, None).unwrap();
        let full = enumerate(plans.clone().into_iter(), |&(x, y), _| Ok(field(x, y)), None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(full.selection, reference);
        assert_eq!((full.evaluated, full.unevaluated), (81, 0));
        let partial = enumerate(plans.clone().into_iter(), |&(x, y), _| Ok(field(x, y)), None, &mut Steps(20)).unwrap();
        assert_eq!((partial.evaluated, partial.unevaluated), (20, 61));
        let prefix = select(&explicit[..20], None).unwrap();
        assert_eq!(partial.selection, prefix);
    }
}
