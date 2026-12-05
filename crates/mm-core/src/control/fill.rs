//! The joint command and fill law of own order generations at one node of a
//! review (final design §6 K2, §7 K3): how a command stands at the venue at
//! the node's time, and the fill moments that follow from the shared tails
//! of the price row it leaves live. The Live scan (`select.rs`), the
//! reference cycle (`kernel::InventoryReview::reference_cycle`) and the
//! in-flight continuation all read the command node from here, so a command
//! has one law in every valuation.
use super::interval::Interval;
use super::model::{CommandOperation, ConfirmationLatencyLaw, ConfirmationLatencyPoint, ExecutionLaw};
use crate::Result;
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

/// The command under which an own order generation goes through a review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Life {
    /// Confirmed at the venue with no command of its own in flight.
    Resting,
    /// The order of a Post: absent until the venue accepts it, then resting
    /// from the back of its level; never there when the venue rejects it.
    Posted,
    /// Rests while its Cancel is in flight, until the cancel is effective.
    Cancelling,
    /// The new generation of an Amend: rests from the back of its level
    /// once the venue has applied the amendment.
    Amended,
    /// The old generation while its Amend is in flight or refused.
    AmendInFlight,
}

impl Life {
    /// The command of a generation that came through a node live: one the
    /// venue has accepted or applied has no command left.
    pub(super) fn after(self) -> Self {
        match self {
            Self::Resting | Self::Posted | Self::Amended => Self::Resting,
            other => other,
        }
    }
}

/// How one order generation stands at a node of the review: disjoint
/// outcomes of the same command whose masses sum to one, so the node keeps
/// the command, the generation's fills and the successor order state on one
/// conditional branch each (final design §6: no product of marginals).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Standing {
    /// The generation rests at the venue and the node's trade can fill it.
    pub live: f64,
    /// The generation is not in the book at the node and is still to come:
    /// the venue has not yet applied a command it will accept. It cannot
    /// fill at the node; its obligation stays in the successor.
    pub pending: f64,
    /// The generation is not in the book and never will be: a rejected
    /// Post, an effective Cancel, the old generation of an applied Amend, or
    /// an order the venue terminated instead of amending.
    pub gone: f64,
    /// A Post on the modeled rejection branch without a rejection receipt yet.
    pub rejection_pending: f64,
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
        CalibrationInformation, ConfirmationLatencyPoint, ExecutionEvidence, FillPriceResidualLaw, Watermark,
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
            fee_residual: super::model::FeeResidualLaw::ZERO,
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

/// The point command laws of one execution law (final design §6): the Post
/// rejection share and the time from a command's cut to the venue's answer,
/// for each operation. The answer bounds the effect from above (the venue
/// applies a command before its receipt returns), and nothing observed
/// identifies the one-way effect time, so the answered share by a time is
/// the law of "effective by that time" this evidence gives; a command the
/// law never answers stays in flight.
#[derive(Debug, Clone, Copy)]
pub(super) struct CommandClock<'a> {
    latency: Option<&'a ConfirmationLatencyLaw>,
    rejection: PostRejectionSupport,
}

impl<'a> CommandClock<'a> {
    pub(super) fn of(execution: &'a ExecutionLaw) -> Self {
        Self {
            latency: execution.confirmation_latency.as_ref(),
            rejection: post_rejection_support(execution, [], None),
        }
    }

    pub(super) fn post_rejection(&self) -> PostRejectionSupport {
        self.rejection
    }

    /// Lower bound on P(E=0 | applied) under the released clock. Only an
    /// applied receipt at zero proves this. Divide by an upper bound on the
    /// eventual applied incidence, including its unresolved tail. A marginal
    /// settlement clock alone cannot locate accepted mass at the origin.
    pub(super) fn immediate_entry_mass(&self, op: CommandOperation) -> f64 {
        let Some(law) = self.latency else { return 0.0 };
        let i = match op { CommandOperation::Post => 0, CommandOperation::Amend => 2, _ => return 0.0 };
        if !law.basis[i].outcome_share_known { return 0.0; }
        let Some(atom) = law.operations[i].first().filter(|p| p.seconds == 0.0) else { return 0.0 };
        let bound = || -> Result<f64> {
            let one = Interval::point(1.0);
            let accepted = if i == 0 {
                one.sub(Interval::point(self.rejection.share.lower))?.upper.min(1.0)
            } else {
                1.0
            };
            if accepted <= 0.0 {
                return Ok(0.0);
            }
            let error = Interval::point(law.thinning[i])
                .add(Interval::point(law.resolution[i]))?.upper.min(1.0);
            let applied = Interval::point(atom.point)
                .sub(Interval::point(error))?.lower.max(0.0);
            let lower = Interval::point(applied)
                .div_positive(Interval::point(accepted))?.lower;
            Ok(lower.clamp(0.0, 1.0))
        };
        bound().unwrap_or(0.0)
    }

    /// The rejection receipts of a new Post, F_rej = ρ·R (#409 M4), with
    /// the rejection share ρ a point. R tends to one: the mass past its last
    /// published point, the query rounds not unrolled, is within the
    /// published error (`post_rejected_discretization`) and its receipts
    /// come by `post_answer_tail_seconds` on average.
    pub(super) fn closed_post_refusals(&self) -> Result<&'a [super::model::ConfirmationLatencyPoint]> {
        let share = self.rejection.share;
        if share.lower != share.upper {
            return Err("Unknown: Post rejection is not identified by the matured own Posts".into());
        }
        self.law()?.rejected[0].as_deref()
            .ok_or_else(|| "Unknown: no Post rejection receipt law before the first answered Post".into())
    }

    /// An upper bound on E[receipt time | past the last published point of
    /// the Post settlement clock] (`ConfirmationLatencyLaw::answered_tail_seconds`).
    pub(super) fn post_answer_tail_seconds(&self) -> Result<f64> {
        self.law()?.answered_tail_seconds[0]
            .ok_or_else(|| "Unknown: the Post settlement clock has no bound past its last point".into())
    }

    /// The Post settlement clock R, whatever the outcome (accepted or
    /// rejected), and the bound on E[settlement | past its last point]
    /// (`ConfirmationLatencyLaw::answered`, `answered_tail_seconds`): the
    /// rejections' receipts are a part of it of the rejected mass. Each
    /// retained point is the clock at a received time, so the mass between
    /// two points lies between their times.
    pub(super) fn post_answer_clock(&self) -> Result<(&'a [super::model::ConfirmationLatencyPoint], Option<f64>)> {
        let law = self.law()?;
        let points = &law.answered[0];
        if points.is_empty() {
            return Err("Unknown: no Post settlement clock".into());
        }
        Ok((points, law.answered_tail_seconds[0]))
    }

    fn law(&self) -> Result<&'a ConfirmationLatencyLaw> {
        self.latency.ok_or_else(|| "Unknown: no point command confirmation law".into())
    }

    /// The masses of the law of a resting order leaving the book from its
    /// first Cancel's cut (`ConfirmationLatencyLaw::cancel_gone`, the Cancel
    /// sent again whenever refused), for an expectation over the answer
    /// time of a Cancel sent at the cut: each retained point's mass with
    /// the mean and the variance of the answer time within it
    /// (`ConfirmationLatencyLaw::masses`). The share with no answer by the
    /// last point is one less their sum. Unknown before the first answered
    /// Cancel, as `standing` of a Cancelling order is.
    pub(super) fn cancel_answers(&self) -> Result<Vec<super::model::AnswerMass>> {
        self.law()?.cancel_gone_masses()
            .ok_or_else(|| "Unknown: command law lacks a point at this time".into())
    }

    /// The steps of the Cancel and Amend answer laws: an order whose
    /// command is in flight stays exposed to one of them (#407 K6).
    pub(super) fn in_flight_knots(&self) -> Result<Vec<f64>> {
        Ok(self.law()?.in_flight_knots())
    }

    /// The times at which a command law steps: the nodes of its integral
    /// against a review row's time (final design §6: the nodes of the
    /// actual conditional law, no fixed count).
    pub(super) fn step_seconds(&self) -> Vec<f64> {
        self.latency.map(ConfirmationLatencyLaw::step_seconds).unwrap_or_default()
    }

    /// The node `seconds` after the cut of a generation whose command was
    /// sent `age` seconds before the cut and has no answer at the cut
    /// (`age` = 0: the command the evaluated action sends at the cut). Each
    /// share is a point of the answer law, by binary search: O(log K) for K
    /// retained points.
    pub(super) fn standing(&self, life: Life, age: f64, seconds: f64) -> Result<Standing> {
        if !(age.is_finite() && age >= 0.0 && seconds.is_finite() && seconds >= 0.0) {
            return Err("command node time is not finite".into());
        }
        let larger = age.max(seconds);
        let smaller = age.min(seconds);
        let mut at = larger + smaller;
        if at.is_finite() {
            // FastTwoSum gives the exact rounding residual. An upward
            // round can cross a CDF knot; an exact tie includes the atom.
            let residual = smaller - (at - larger);
            if residual < 0.0 {
                at = at.next_down();
            }
        }
        let missing = || -> String { "Unknown: command law lacks a point at this time".into() };
        self.node(
            life, age,
            &|operation| self.law()?.confirmed_point(operation, at).ok_or_else(missing),
            &|| self.law()?.terminated_point(at).ok_or_else(missing),
            &|| self.law()?.cancel_gone_point(at).ok_or_else(missing),
            &|| Ok(self.law()?.rejected_point(CommandOperation::Post, at)),
        )
    }

    /// The node of a generation over a random node time T: `reached(s)` is
    /// P(age + T ≥ s), read at the steps of the command law (O(K)). Every
    /// share of the node is linear in the answer laws, so the node at a
    /// random time is the answer laws integrated against that time: the
    /// command and the public event that ends the row compete on the row's
    /// own time law, the chain P(event at dτ) · P(command answered by τ),
    /// with the answer time taken independent of the public events given
    /// the cut.
    pub(super) fn standing_over(&self, life: Life, age: f64, reached: &dyn Fn(f64) -> f64) -> Result<Standing> {
        let missing = || -> String { "Unknown: command law lacks a point at this time".into() };
        self.node(
            life, age,
            &|operation| self.law()?.confirmed_point_over(operation, reached).ok_or_else(missing),
            &|| self.law()?.terminated_point_over(reached).ok_or_else(missing),
            &|| self.law()?.cancel_gone_point_over(reached).ok_or_else(missing),
            &|| Ok(self.law()?.rejected_point_over(CommandOperation::Post, reached)),
        )
    }

    /// The node from the answered shares by the node (`answered`, and
    /// `terminated` for the amendments the venue terminated), conditioned on
    /// no answer by `age`. Unknown where the evidence holds no point for a
    /// needed share and where the law says the command was answered by `age`
    /// with certainty. An aged Post is conditioned on neither its acceptance
    /// nor its rejection having been answered by `age` (#409 M4): with F_app
    /// and F_rej the answer incidences and p the rejection share, it is live
    /// with (F_app(t) − F_app(a))/(1 − F_app(a) − F_rej(a)); of its
    /// rejection branch (p − F_rej(a))/(1 − F_app(a) − F_rej(a)), the part
    /// whose rejection has been answered by t is gone and the rest is
    /// `rejection_pending` (its receipt still to come). The rejection share
    /// must be a point (`post_rejection_support`).
    ///
    /// A Cancelling order follows the policy that sends a Cancel again
    /// whenever the venue refuses it (`ConfirmationLatencyLaw::cancel_gone`,
    /// G from the first Cancel's cut): live with
    /// 1 − (G(t) − G(a))/(1 − G(a)), so it leaves the book with certainty but
    /// for the published remainder.
    fn node(
        &self, life: Life, age: f64, answered: &dyn Fn(CommandOperation) -> Result<f64>, terminated: &dyn Fn() -> Result<f64>,
        cancel_gone: &dyn Fn() -> Result<f64>, rejected: &dyn Fn() -> Result<Option<f64>>,
    ) -> Result<Standing> {
        let missing = || -> String { "Unknown: command law lacks a point at this time".into() };
        let answered_by_age = |operation: CommandOperation| -> Result<f64> {
            if age > 0.0 { self.law()?.confirmed_point(operation, age).ok_or_else(missing) } else { Ok(0.0) }
        };
        // A rejection answered by `age` is excluded too: the command is
        // unanswered at the cut (#409 M4).
        let rejected_by_age = |operation: CommandOperation| -> Result<f64> {
            if age > 0.0 {
                self.law()?.rejected_point(operation, age)
                    .ok_or_else(|| -> String { "Unknown: no rejection answer law before the first answer".into() })
            } else {
                Ok(0.0)
            }
        };
        let open = |answered_by_age: f64| -> Result<f64> {
            let open = 1.0 - answered_by_age;
            if open > 0.0 { Ok(open) } else {
                Err("Unknown: the command law leaves no mass to a command still unanswered at this age".into())
            }
        };
        let standing = match life {
            Life::Resting => Standing { live: 1.0, pending: 0.0, gone: 0.0, rejection_pending: 0.0 },
            Life::Posted => {
                // The answer clock has the channel's base law (final
                // design §6, `CommandLawBasis`); the rejection share is a
                // point only from answered own Posts with no unresolved
                // ones (`post_rejection_support`).
                let share = self.rejection.share;
                let rejection = (share.lower == share.upper).then_some(share.lower)
                    .ok_or("Unknown: Post rejection is not identified by the decision cohort")?;
                let (accepted, accepted_before) = if rejection == 1.0 {
                    (0.0, 0.0)
                } else {
                    (answered(CommandOperation::Post)?, answered_by_age(CommandOperation::Post)?)
                };
                let refused_before = if age > 0.0 && rejection > 0.0 {
                    self.law()?.rejected_point(CommandOperation::Post, age).ok_or_else(missing)?.min(rejection)
                } else {
                    0.0
                };
                let open = open(accepted_before + refused_before)?;
                let live = ((accepted - accepted_before) / open).clamp(0.0, 1.0);
                let pending = ((1.0 - rejection - accepted) / open).clamp(0.0, 1.0 - live);
                let refusal = (1.0 - live - pending).max(0.0);
                let gone = ((rejected()?.unwrap_or(0.0).min(rejection) - refused_before) / open).clamp(0.0, refusal);
                Standing { live, pending, gone, rejection_pending: refusal - gone }
            }
            Life::Cancelling => {
                // A refused Cancel leaves the order where it was and is
                // sent again: only an applied one ends it.
                let gone = cancel_gone()?;
                let before = if age > 0.0 { self.law()?.cancel_gone_point(age).ok_or_else(missing)? } else { 0.0 };
                let live = (1.0 - (gone - before) / open(before)?).clamp(0.0, 1.0);
                Standing { live, pending: 0.0, gone: 1.0 - live, rejection_pending: 0.0 }
            }
            Life::Amended | Life::AmendInFlight => {
                let applied = answered(CommandOperation::Amend)?;
                let terminated = terminated()?;
                let before = (
                    answered_by_age(CommandOperation::Amend)?,
                    if age > 0.0 { self.law()?.terminated_point(age).ok_or_else(missing)? } else { 0.0 },
                );
                let open = open(before.0 + before.1 + rejected_by_age(CommandOperation::Amend)?)?;
                // Applied, terminated and still in flight (or refused) are
                // disjoint answers of the same attempts.
                let applied = ((applied - before.0) / open).clamp(0.0, 1.0);
                let terminated = ((terminated - before.1) / open).clamp(0.0, 1.0 - applied);
                let in_flight = 1.0 - applied - terminated;
                if life == Life::Amended {
                    Standing { live: applied, pending: in_flight, gone: terminated, rejection_pending: 0.0 }
                } else {
                    Standing { live: in_flight, pending: 0.0, gone: applied + terminated, rejection_pending: 0.0 }
                }
            }
        };
        Ok(standing)
    }

    /// The Post's accepted clock that `post_delay` and `post_answers` read,
    /// capped at the caller's `accepted`: the published accepted incidence
    /// (1 − ρ)·R when the rejection share ρ is known; before the first
    /// answered Post, the settlement clock R itself
    /// (`ConfirmationLatencyLaw::answered`), which with `accepted` = 1 is the
    /// ρ = 0 end of the support [0, ρ̄] (`post_rejection_support`; the
    /// caller carries the width). Unknown without a base law.
    fn post_clock(&self) -> Result<&'a [ConfirmationLatencyPoint]> {
        let law = self.law()?;
        let points = if law.basis[0].outcome_share_known { &law.operations[0] } else { &law.answered[0] };
        if points.is_empty() {
            return Err("Unknown: no Post settlement clock".into());
        }
        Ok(points)
    }

    /// The Post's own answer delay s_P, over which an accepted Post is not
    /// yet in the book (`reference_cycle` starts its cycle at the Post):
    /// (E[min(s_P, v); accepted], the last retained answer time of an
    /// accepted Post, the accepted share with no answer by then), from the
    /// Post answer law, with `accepted` the share the venue accepts (the
    /// lower end of the rejection support, `post_rejection_support`).
    /// Unknown without it.
    pub(super) fn post_delay(&self, v: f64, accepted: f64) -> Result<(f64, f64, f64)> {
        let points = self.post_clock()?;
        let last = points.last().map_or(0.0, |point| point.seconds);
        let (mut integral, mut from, mut answered) = (0.0, 0.0, 0.0);
        for point in points {
            if point.seconds >= v {
                break;
            }
            integral += (accepted - answered).max(0.0) * (point.seconds - from);
            (from, answered) = (point.seconds, point.point);
        }
        integral += (accepted - answered).max(0.0) * (v - from).max(0.0);
        let unanswered = (accepted - points.last().map_or(0.0, |point| point.point)).max(0.0);
        Ok((integral, last, unanswered))
    }

    /// The accepted Posts' answer law: (time, mass) of each step of the
    /// share answered (over all attempts), and the accepted share never
    /// answered, with `accepted` as in `post_delay`.
    pub(super) fn post_answers(&self, accepted: f64) -> Result<(Vec<(f64, f64)>, f64)> {
        self.post_answers_with(accepted, |now, previous| Ok(now - previous))
    }

    /// Upper bounds on each bucket and the unresolved tail at the stored CDF
    /// and acceptance cap. These masses are for upper bounds, not a point law.
    pub(super) fn post_answer_upper_masses(&self, accepted: f64) -> Result<(Vec<(f64, f64)>, f64)> {
        self.post_answers_with(accepted, |now, previous| {
            Ok(Interval::point(now).sub(Interval::point(previous))?.upper)
        })
    }

    fn post_answers_with(
        &self,
        accepted: f64,
        mass: impl Fn(f64, f64) -> Result<f64>,
    ) -> Result<(Vec<(f64, f64)>, f64)> {
        let (mut steps, mut answered) = (Vec::new(), 0.0_f64);
        for point in self.post_clock()? {
            let now = point.point.min(accepted);
            if now > answered {
                steps.push((point.seconds, mass(now, answered)?));
                answered = now;
            }
        }
        Ok((steps, mass(accepted, answered)?.max(0.0)))
    }

    /// `post_answers` for an expectation over the answer time: per step
    /// (the step's time, the mean answer time of the mass the published
    /// point adds, the part of that mass within `accepted`, whether it is
    /// the whole of it). The mean is that of the whole mass
    /// (`ConfirmationLatencyLaw::masses`): a step the cap cuts has no mean
    /// of its own, only its support, up to the step's time.
    pub(super) fn post_answer_means(&self, accepted: f64) -> Result<Vec<(f64, f64, f64, bool)>> {
        let (mut steps, mut answered) = (Vec::new(), 0.0_f64);
        for point in self.post_clock()? {
            let now = point.point.min(accepted);
            if now > answered {
                steps.push((point.seconds, point.mean_seconds, now - answered, now == point.point));
                answered = now;
            }
        }
        Ok(steps)
    }

    /// The most a share of a generation's node (`node`) is off for the
    /// thinning of the answer laws it is read from (R3 §4/K2 "已在途命令
    /// 的条件时钟与误差"), d the published sup |published − the law of the
    /// full samples| of each law read.
    ///
    /// A command sent at the cut (`age` 0) reads its laws as they are: a
    /// share is off by at most the largest d among them.
    ///
    /// A command still unanswered at `age` a reads the conditional law on
    /// that risk set, every competing answer as its own cumulative
    /// increment over the common survival S(a) = 1 − Σ_c F_c(a):
    /// (F_c(t) − F_c(a))/S(a). With every cause's law within its d, the
    /// numerator and the denominator are each within D = Σ_c d_c, and with
    /// S(a) ≥ s_min = Ŝ(a) − D > 0 the share is within min(1, 2D/s_min).
    /// Without a positive lower bound on the survival no denominator is
    /// made up: the share keeps its whole feasible support, an error of
    /// one.
    ///
    /// Returned as [numerical, statistical] using the separate comparisons
    /// in `conditional_share_parts` (final design §9, §11).
    pub(super) fn share_error(&self, life: Life, age: f64) -> Result<[f64; 2]> {
        let law = self.law()?;
        let missing = || -> String { "Unknown: command law lacks a point at this time".into() };
        // Σ_c F̂_c(a) of the answers that end the command's flight.
        let (answered, answered_upper) = match life {
            Life::Resting => return Ok([0.0; 2]),
            Life::Posted => {
                let rejection = self.rejection.share.upper;
                let accepted = if age > 0.0 && rejection < 1.0 {
                    law.confirmed_point(CommandOperation::Post, age).ok_or_else(missing)?
                } else {
                    0.0
                };
                let refused = if age > 0.0 && rejection > 0.0 {
                    law.rejected_point(CommandOperation::Post, age).ok_or_else(missing)?.min(rejection)
                } else {
                    0.0
                };
                (accepted + refused, Interval::point(accepted).add(Interval::point(refused))?.upper)
            }
            Life::Cancelling => {
                let gone = if age > 0.0 { law.cancel_gone_point(age).ok_or_else(missing)? } else { 0.0 };
                (gone, gone)
            }
            Life::Amended | Life::AmendInFlight => {
                if age > 0.0 {
                    let applied = law.confirmed_point(CommandOperation::Amend, age).ok_or_else(missing)?;
                    let terminated = law.terminated_point(age).ok_or_else(missing)?;
                    let refused = law.rejected_point(CommandOperation::Amend, age)
                        .ok_or_else(|| -> String { "Unknown: no rejection answer law before the first answer".into() })?;
                    let upper = Interval::point(applied).add(Interval::point(terminated))?
                        .add(Interval::point(refused))?.upper;
                    (applied + terminated + refused, upper)
                } else {
                    (0.0, 0.0)
                }
            }
        };
        if age == 0.0 {
            // The largest d of the laws its shares read, part by part.
            return Ok([law.thinning, law.resolution].map(|d| match life {
                Life::Resting => 0.0,
                Life::Posted => d[0],
                Life::Cancelling => d[1],
                Life::Amended | Life::AmendInFlight => d[2].max(d[3]),
            }));
        }
        let survival = 1.0 - answered;
        if !(survival > 0.0 && survival <= 1.0) {
            return Err("Unknown: the published command clock has no conditional law at this age".into());
        }
        let [thinning, resolution] = self.flight_discretization(life)?;
        let survival_floor = Interval::point(1.0).sub(Interval::point(answered_upper))?.lower;
        Ok(conditional_share_parts(survival_floor, thinning, resolution))
    }

    /// D of the answer laws a flight of this life is read from
    /// (`kernel::QueueContinuationLaw::in_flight`'s `alive`, `standing`'s
    /// live share): the sum of the published d of every competing answer
    /// that ends the flight, as in `share_error`, as its two parts: [the
    /// thinning of the published tables, the resolution of the evidence
    /// behind them] (`ConfirmationLatencyLaw::thinning`, `resolution`).
    pub(super) fn flight_discretization(&self, life: Life) -> Result<[f64; 2]> {
        let law = self.law()?;
        let parts = |d: [f64; 4]| -> Result<f64> { Ok(match life {
            Life::Resting => 0.0,
            Life::Posted => if self.rejection.share.upper > 0.0 { 2.0 * d[0] } else { d[0] },
            Life::Cancelling => d[1],
            Life::Amended | Life::AmendInFlight => {
                Interval::point(2.0 * d[2]).add(Interval::point(d[3]))?.upper
            }
        }) };
        Ok([parts(law.thinning)?, parts(law.resolution)?])
    }

    /// The published discretization of the Post (0), Cancel (1) and Amend
    /// (2) answer laws and of the terminated amendments (3)
    /// (`ConfirmationLatencyLaw::discretization`).
    pub(super) fn discretization(&self) -> Result<[f64; 4]> {
        Ok(self.law()?.discretization())
    }

    /// The two parts of `discretization`: the thinning of the published
    /// tables (a numerical error, zero at the retained points of a law
    /// thinned once) and the resolution of the evidence behind them (the
    /// sample sketches' gaps and the rounds not unrolled: a statistical
    /// error of the identified model, final design §4, §11)
    /// (`ConfirmationLatencyLaw::thinning`, `resolution`).
    pub(super) fn thinning(&self) -> Result<[f64; 4]> {
        Ok(self.law()?.thinning)
    }

    pub(super) fn resolution(&self) -> Result<[f64; 4]> {
        Ok(self.law()?.resolution)
    }

    /// sup |published − F_rej| of the Post rejection receipts: F_rej = ρ·R,
    /// so at most R's own published error, its unrolled remainder included.
    pub(super) fn post_rejected_discretization(&self) -> Result<f64> {
        Ok(self.law()?.discretization()[0])
    }

    /// Retained points of the largest answer law: the work of one
    /// `standing_over`, and the log of which bounds one `standing`.
    pub(super) fn points(&self) -> usize {
        self.latency.map_or(0, ConfirmationLatencyLaw::points)
    }
}
