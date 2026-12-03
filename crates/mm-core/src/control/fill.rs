//! The joint command and fill law of own order generations at one node of a
//! review (final design §6 K2, §7 K3): how a command stands at the venue at
//! the node's time, and the fill moments that follow from the shared tails
//! of the price row it leaves live. The Live scan (`select.rs`), the
//! reference cycle (`kernel::InventoryReview::reference_cycle`) and the
//! in-flight continuation all read the command node from here, so a command
//! has one law in every valuation.
use super::interval::Interval;
use super::model::{CommandOperation, ConfirmationLatencyLaw, ExecutionLaw};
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

/// The fill moments of own orders over the nodes of one review, from the
/// shared tails of each node's price row (final design §8): with
/// F = min(Q, K) and T_k = P(K ≥ k),
///   P(F > 0) = T_1,  EF = Σ_k T_k,  EF² = Σ_k (2k − 1) T_k,
/// each node weighted by the mass with which its order generation is live.
///
/// One node is one aggregate trade: it has one aggressor and one price, so
/// it reaches the orders of one side only. The bid and ask fills of a node
/// are never both positive, E[F_b F_a] = 0 at every node, and the moments of
/// the two sides add: EY² = EF_b² + EF_a² − 2E[F_b F_a] with a zero cross
/// term. Generations of the same side (the old and the amended generation
/// of one order) are disjoint events of a node: their masses add.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TailMoments {
    fill: f64,
    lots: f64,
    squared: f64,
}

impl TailMoments {
    /// One node of mass `weight`: `tails` gives T_k for k = 1, 2, … up to
    /// the generation's quantity.
    pub(super) fn add(&mut self, weight: f64, tails: impl Iterator<Item = f64>) {
        for (index, tail) in tails.enumerate() {
            if index == 0 {
                self.fill += weight * tail;
            }
            self.lots += weight * tail;
            self.squared += weight * (2 * index + 1) as f64 * tail;
        }
    }

    pub(super) fn finish(self) -> FillMoments {
        FillMoments {
            probability: Interval::point(self.fill.clamp(0.0, 1.0)),
            lots: Interval::point(self.lots),
            lots_squared: Interval::point(self.squared),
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
/// lower end of its time support, seconds. The point law when the
/// matured own Posts give one; otherwise an interval from the row masses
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
/// Omitted row mass contributes in full. The clock reads the lower
/// empirical CDF of definitive answers, or accepted confirmations when
/// only the historical clock is available. A Post already in flight at
/// the cut is not covered: its share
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
        law.post_answered_point(0.0)?;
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
                law.post_answered_point(lower.next_down())?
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
    let before_answer = execution.confirmation_latency.as_ref()
        .filter(|_| qualified.is_some_and(|test| test.refuted.is_none() && test.untested == 0)).and_then(|law| {
        let _ = law;
        structural()
    });
    match before_answer {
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
    use crate::control::model::{ConfirmationLatencyPoint, ExecutionEvidence, Watermark};

    fn cold_start_execution() -> ExecutionLaw {
        ExecutionLaw {
            queue_removal: None,
            confirmation_latency: Some(ConfirmationLatencyLaw {
                operations: [
                    vec![
                        ConfirmationLatencyPoint { seconds: 0.5, point: 0.5 },
                        ConfirmationLatencyPoint { seconds: 1.5, point: 1.0 },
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
    fn cold_start_bounds_correlated_rows() {
        let execution = cold_start_execution();
        // All early rows can have the late answer and all late rows the
        // early answer. The compatible unanswered mass is then 0.5.
        let support = post_rejection_support(
            &execution, [(0.5, 1.0), (0.5, 2.0)], Some(&PostRejectionTest::default()),
        );
        assert_eq!(support.share, Interval { lower: 0.0, upper: 0.5 });
        assert_eq!(support.bound, Some(PostRejectionBound::BookEventBeforeAnswer));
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

    /// Definitive rejection receipts over the same cohort as the outcome.
    /// An untimed refusal still reserves capital; its tail has no finite
    /// bound from the sampled receipt clock.
    pub(super) fn closed_post_refusals(&self) -> Result<&'a [super::model::ConfirmationLatencyPoint]> {
        let share = self.rejection.share;
        if share.lower != share.upper {
            return Err("Unknown: Post rejection is not identified by the decision cohort".into());
        }
        let receipts = self.law()?.post_rejected_answers.as_deref().unwrap_or_default();
        let timed = receipts.last().map_or(0.0, |point| point.point);
        if share.lower != timed {
            return Err("Unknown: the Post rejection receipt law leaves an untimed obligation".into());
        }
        Ok(receipts)
    }

    /// The clock of every definitive Post answer, accepted or rejected
    /// (the own decision cohort's, else the order channel's measured round
    /// trips, the structural proxy before own Posts), with the share of
    /// Posts it leaves without a time. Each retained point is the empirical
    /// CDF at a received time, so the mass between two points lies between
    /// their times (`ConfirmationLatencyLaw`).
    pub(super) fn post_answer_clock(&self) -> Result<(&'a [super::model::ConfirmationLatencyPoint], f64)> {
        let law = self.law()?;
        let points = if law.post_answers.is_empty() { &law.order_channel_answers } else { &law.post_answers };
        let last = points.last().ok_or("Unknown: no clock of Post answers")?.point;
        if !(0.0..=1.0).contains(&last) {
            return Err("Unknown: the Post answer clock is not a share".into());
        }
        Ok((points, 1.0 - last))
    }

    fn law(&self) -> Result<&'a ConfirmationLatencyLaw> {
        self.latency.ok_or_else(|| "Unknown: no point command confirmation law".into())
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
        let at = age + seconds;
        let missing = || -> String { "Unknown: command law lacks a point at this time".into() };
        self.node(
            life, age,
            &|operation| self.law()?.confirmed_point(operation, at).ok_or_else(missing),
            &|| self.law()?.terminated_point(at).ok_or_else(missing),
            &|| Ok(self.law()?.post_rejected_point(at)),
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
            &|| Ok(self.law()?.terminated_point_over(reached)),
            &|| Ok(self.law()?.post_rejected_point_over(reached)),
        )
    }

    /// The node from the answered shares by the node (`answered`, and
    /// `terminated` for the amendments the venue terminated), conditioned on
    /// no answer by `age`. Unknown where the evidence holds no point for a
    /// needed share or where the law says the command was answered by
    /// `age` with certainty.
    fn node(
        &self, life: Life, age: f64, answered: &dyn Fn(CommandOperation) -> Result<f64>, terminated: &dyn Fn() -> Result<f64>,
        rejected: &dyn Fn() -> Result<Option<f64>>,
    ) -> Result<Standing> {
        let missing = || -> String { "Unknown: command law lacks a point at this time".into() };
        let answered_by_age = |operation: CommandOperation| -> Result<f64> {
            if age > 0.0 { self.law()?.confirmed_point(operation, age).ok_or_else(missing) } else { Ok(0.0) }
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
                // This point evaluator requires resolved Post outcomes from
                // the same cohort as the accepted and rejected answer curves.
                let share = self.rejection.share;
                let rejection = (share.lower == share.upper).then_some(share.lower)
                    .ok_or("Unknown: Post rejection is not identified by the decision cohort")?;
                let (accepted, accepted_before) = if rejection == 1.0 {
                    (0.0, 0.0)
                } else {
                    (answered(CommandOperation::Post)?, answered_by_age(CommandOperation::Post)?)
                };
                let refused_before = if age > 0.0 && rejection > 0.0 {
                    self.law()?.post_rejected_point(age).ok_or_else(missing)?.min(rejection)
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
                let effective = answered(CommandOperation::Cancel)?;
                let live = ((1.0 - effective) / open(answered_by_age(CommandOperation::Cancel)?)?).clamp(0.0, 1.0);
                Standing { live, pending: 0.0, gone: 1.0 - live, rejection_pending: 0.0 }
            }
            Life::Amended | Life::AmendInFlight => {
                let applied = answered(CommandOperation::Amend)?;
                let terminated = terminated()?;
                let before = (
                    answered_by_age(CommandOperation::Amend)?,
                    if age > 0.0 { self.law()?.terminated_point(age).ok_or_else(missing)? } else { 0.0 },
                );
                let open = open(before.0 + before.1)?;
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

    /// The Post's own answer delay s_P, over which an accepted Post is not
    /// yet in the book (`reference_cycle` starts its cycle at the Post):
    /// (E[min(s_P, v); accepted], the last retained answer time of an
    /// accepted Post, the accepted share with no answer by then), from the
    /// Post answer law, with `accepted` the share the venue accepts (the
    /// lower end of the rejection support, `post_rejection_support`).
    /// Unknown without it.
    pub(super) fn post_delay(&self, v: f64, accepted: f64) -> Result<(f64, f64, f64)> {
        let law = self.law()?;
        let points = &law.operations[0];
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
        let law = self.law()?;
        let (mut steps, mut answered) = (Vec::new(), 0.0_f64);
        for point in &law.operations[0] {
            let now = point.point.min(accepted);
            if now > answered {
                steps.push((point.seconds, now - answered));
                answered = now;
            }
        }
        Ok((steps, (accepted - answered).max(0.0)))
    }

    /// The published discretization of the Post (0), Cancel (1) and Amend
    /// (2) answer laws and of the terminated amendments (3)
    /// (`ConfirmationLatencyLaw::discretization`).
    pub(super) fn discretization(&self) -> Result<[f64; 4]> {
        Ok(self.law()?.discretization)
    }

    pub(super) fn post_rejected_discretization(&self) -> Result<f64> {
        Ok(self.law()?.post_rejected_answer_discretization)
    }

    /// Retained points of the largest answer law: the work of one
    /// `standing_over`, and the log of which bounds one `standing`.
    pub(super) fn points(&self) -> usize {
        self.latency.map_or(0, ConfirmationLatencyLaw::points)
    }
}
