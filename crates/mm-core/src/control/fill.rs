//! Fill moments and conditional Post rejection support.
use super::interval::Interval;
use super::model::{CommandOperation, ExecutionLaw};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillMoments {
    pub probability: Interval,
    pub lots: Interval,
    /// E[F²] in squared unsigned Maker lots, conditional on the same branch.
    pub lots_squared: Interval,
}

impl FillMoments {
    pub fn zero() -> Self {
        Self {
            probability: Interval::point(0.0),
            lots: Interval::point(0.0),
            lots_squared: Interval::point(0.0),
        }
    }
}

/// The bound that sets the upper end of the rejection share of a new Post
/// before the matured own Posts give its point (#407 K7, C8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostRejectionBound {
    /// The venue's rule alone: a share in [0, 1].
    VenueRule,
    /// The venue rejects a post-only order only when the book has come to
    /// cross its price before it arrives. A price that is passive at the
    /// cut is crossed only after a public book event, so the share is at
    /// most the probability that the Post is still unanswered when the
    /// cut's row ends (its first public event, or the review horizon):
    /// Split the rows by their lower time endpoints and bound the mass
    /// that shares the same unanswered tail of the clock.
    /// A structural hypothesis, not an observation of own commands, tested
    /// on every real rejection (`PostRejectionTest`); refuted, it is not
    /// used again.
    BookEventBeforeAnswer,
}

/// The test of `PostRejectionBound::BookEventBeforeAnswer` on the real
/// Post rejections (Core state, replayed from the WAL): each one should
/// have a public book event of the instrument (depth, aggregate trade or
/// book ticker) committed after its decision cut and before the rejection.
/// Local receive order across connections is not venue order (final
/// design §2), so an event received after the answer still counts: a
/// rejection is a counterexample only when no book event at all was
/// committed between its cut and its rejection. One counterexample
/// refutes the hypothesis; the share's support is then [0, 1].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostRejectionTest {
    /// Rejections with a book event between their cut and their answer.
    pub consistent: u64,
    /// Rejections without a decision cut (a protective or recovered
    /// command): not tested.
    pub untested: u64,
    /// The first counterexample: (command id, decision cut, rejection
    /// commit, latest book event receive time), ns.
    pub refuted: Option<[u64; 4]>,
}

/// The rejection share of a Post sent at the cut (#407 K7, C8): the point
/// of the matured own Posts, or the support every valuation takes at both
/// ends when there is none (final design §6: no made-up point). The cycle
/// kernel and the Live scan read it from here, one computation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostRejectionSupport {
    pub share: Interval,
    /// None for the point law; otherwise the bound of the upper end.
    pub bound: Option<PostRejectionBound>,
}

/// The rejection share of a Post sent at the cut (`age` = 0) over the
/// rows of the cut's review, each `(π_r, a_r)`: its probability and the
/// lower end of its time support, seconds. With matured own Posts, the
/// point the Learner published from them
/// (`ConfirmationLatencyLaw::post_rejection_interval`). Without them, an
/// interval from the row masses
/// and the shared answer clock under
/// `BookEventBeforeAnswer` only with an affirmative qualification. The
/// caller must establish that the rejection causes in scope imply the
/// event, accounting for coverage and delay. Historical diagnostics
/// without counterexamples do not qualify this bound.
///
/// Every row counts, the one without an event by the review horizon too
/// (an event may still precede an answer later than the horizon). The
/// row's event cannot occur before its lower time a. Its joint unanswered
/// mass is bounded by both the row mass and the marginal unanswered mass
/// at a. This does not assume independence between the row and the
/// command clock. All rows whose lower endpoint is at least s share the
/// same unanswered mass just before s. Keep equal timestamps in that tail
/// because the clock and review can discretize time.
/// Omitted row mass contributes in full. The clock is the Post's
/// settlement clock whatever the outcome
/// (`ConfirmationLatencyLaw::answered_point`, #409 M4): a Post answered,
/// accepted or rejected, before the row's event is not rejected by that
/// event. A Post already in flight at the cut is not covered: its share
/// is conditioned on its age.
pub fn post_rejection_support(
    execution: &ExecutionLaw, rows: impl IntoIterator<Item = (f64, f64)>, qualified: Option<&PostRejectionTest>,
) -> PostRejectionSupport {
    let rows: Vec<_> = rows.into_iter().collect();
    let structural = || -> Option<f64> {
        let law = execution.confirmation_latency.as_ref()?;
        if !qualified.is_some_and(|test| test.refuted.is_none() && test.untested == 0) {
            return None;
        }
        law.answered_point(CommandOperation::Post, 0.0)?;
        let mut row_mass = 0.0;
        let mut upper = 0.0;
        let mut supported = Vec::new();
        for &(probability, lower) in &rows {
            if !(0.0..=1.0).contains(&probability) || !lower.is_finite() || lower < 0.0 {
                return None;
            }
            let answered = if lower == 0.0 {
                0.0
            } else {
                law.answered_point(CommandOperation::Post, lower.next_down())?
            };
            if !(0.0..=1.0).contains(&answered) {
                return None;
            }
            row_mass += probability;
            upper += probability.min(1.0 - answered);
            supported.push((lower, probability, 1.0 - answered));
        }
        if !(row_mass > 0.0 && row_mass <= 1.0 + supported.len() as f64 * f64::EPSILON) {
            return None;
        }
        supported.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
        let mut earlier = 0.0;
        for (_, probability, unanswered) in supported {
            upper = upper.min(earlier + unanswered);
            earlier += probability;
        }
        Some((upper + (1.0 - row_mass).max(0.0)).clamp(0.0, 1.0))
    };
    if let Some(share) = execution.confirmation_latency.as_ref().and_then(|law| law.post_rejection_interval()) {
        return PostRejectionSupport { share, bound: None };
    }
    match structural() {
        Some(mass) if mass.is_finite() => PostRejectionSupport {
            share: Interval { lower: 0.0, upper: mass.clamp(0.0, 1.0) },
            bound: Some(PostRejectionBound::BookEventBeforeAnswer),
        },
        _ => PostRejectionSupport {
            share: Interval { lower: 0.0, upper: 1.0 },
            bound: Some(PostRejectionBound::VenueRule),
        },
    }
}

#[cfg(test)]
mod rejection_support_tests {
    use super::*;
    use crate::control::model::{
        CalibrationInformation, ConfirmationLatencyLaw, ConfirmationLatencyPoint, ExecutionEvidence,
        FeeResidualLaw, FillPriceResidualLaw, Watermark,
    };

    /// Cold start: no own Post has matured, so the outcome shares are
    /// Unknown and `operations` is empty; only the settlement clock
    /// `answered` (the channel's base law) has points.
    fn cold_start_execution() -> ExecutionLaw {
        let information = CalibrationInformation {
            prior_information: 1.0,
            prior_vector: 0.0,
            information: 0.0,
            vector: 0.0,
            forgetting_per_second: 0.0,
            labels: 0,
        };
        ExecutionLaw {
            queue_removal: None,
            fill_price_residual: FillPriceResidualLaw { ticks: [0.0; 2], information: [information; 2] },
            fee_residual: FeeResidualLaw::ZERO,
            confirmation_latency: Some(ConfirmationLatencyLaw {
                answered: [
                    vec![
                        ConfirmationLatencyPoint::at(0.5, 0.5),
                        ConfirmationLatencyPoint::at(1.5, 1.0),
                    ],
                    Vec::new(),
                    Vec::new(),
                ],
                ..ConfirmationLatencyLaw::default()
            }),
            evidence: ExecutionEvidence {
                attempts: 0,
                fills: 0,
                partial_fills: 0,
                cancels: 0,
                rejections: 0,
                exposure_seconds: 0.0,
                touch_shifts: [0; 2],
                touch_shift_up: [0; 2],
                touch_exposure_seconds: 0.0,
                tracked_orders: 0,
                through: Watermark { sequence: 0, chain_sha256: String::new() },
            },
        }
    }

    #[test]
    fn cold_start_bounds_correlated_rows_on_the_settlement_clock() {
        let execution = cold_start_execution();
        let latency = execution.confirmation_latency.as_ref().unwrap();
        assert!(latency.operations[0].is_empty());
        assert_eq!(latency.confirmed_point(CommandOperation::Post, 1.0), None);
        // The early row (ends no earlier than 1 s) can carry every 1.5 s
        // answer and the late row (2 s) every 0.5 s answer: half the mass is
        // unanswered at its row's end. The product of marginals gives 0.25.
        let support = post_rejection_support(
            &execution, [(0.5, 1.0), (0.5, 2.0)], Some(&PostRejectionTest::default()),
        );
        assert_eq!(support.share, Interval { lower: 0.0, upper: 0.5 });
        assert_eq!(support.bound, Some(PostRejectionBound::BookEventBeforeAnswer));
        // Without an affirmative qualification the venue's rule stands.
        let support = post_rejection_support(&execution, [(0.5, 1.0), (0.5, 2.0)], None);
        assert_eq!(support.share, Interval { lower: 0.0, upper: 1.0 });
    }

    #[test]
    fn cold_start_accounts_for_missing_or_invalid_row_mass() {
        let execution = cold_start_execution();
        let test = PostRejectionTest::default();
        assert_eq!(post_rejection_support(&execution, [(0.5, 2.0)], Some(&test)).share.upper, 0.5);
        for support in [
            post_rejection_support(&execution, [], Some(&test)),
            post_rejection_support(&execution, [(0.7, 2.0), (0.7, 2.0)], Some(&test)),
            post_rejection_support(&execution, [(-0.1, 2.0), (1.0, 2.0)], Some(&test)),
        ] {
            assert_eq!(support.share, Interval { lower: 0.0, upper: 1.0 });
            assert_eq!(support.bound, Some(PostRejectionBound::VenueRule));
        }
    }
}

/// Conditional CDF error for two successive comparisons: the published
/// table against the unthinned model, then that model against its evidence.
/// Each comparison uses its own survival floor. The published conditional
/// law must exist for the caller to use either bound.
pub(super) fn conditional_share_parts(survival: f64, thinning: f64, resolution: f64) -> [f64; 2] {
    fn subtract_lower(left: f64, right: f64) -> f64 {
        Interval::point(left)
            .sub(Interval::point(right))
            .map_or(f64::NEG_INFINITY, |bound| bound.lower)
    }

    fn bound(distance: f64, survival_floor: f64) -> f64 {
        if distance == 0.0 {
            0.0
        } else if distance.is_finite() && distance > 0.0 && survival_floor > 0.0 {
            let twice = 2.0 * distance;
            if twice >= survival_floor {
                1.0
            } else {
                Interval::point(twice)
                    .div_positive(Interval::point(survival_floor))
                    .map_or(1.0, |bound| bound.upper.min(1.0))
            }
        } else {
            1.0
        }
    }

    let model_floor = subtract_lower(survival, thinning);
    [bound(thinning, model_floor), bound(resolution, subtract_lower(model_floor, resolution))]
}
