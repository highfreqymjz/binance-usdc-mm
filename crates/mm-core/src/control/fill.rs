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

/// How one order generation stands at a node of the review: three disjoint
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
}

impl Standing {
    /// The node of a Post sent at the cut under rejection share `rejection`,
    /// from its node on the settlement clock with share zero
    /// (`CommandClock::on_post_settlement`): each outcome's incidence is
    /// its share times the settlement clock R (`ConfirmationLatencyLaw`,
    /// F_c = p_c·R), so at age 0 the applied and answered mass is (1 − ρ)·E[R],
    /// the accepted one still to be applied (1 − ρ)·(1 − E[R]), and ρ is
    /// gone. Each end of the support of an unknown share is its own node
    /// (final design §6: no point is made up for it).
    pub(super) fn posted_with_rejection(self, rejection: f64) -> Self {
        let accepted = (1.0 - rejection).clamp(0.0, 1.0);
        let (live, pending) = (accepted * self.live, accepted * self.pending);
        Self { live, pending, gone: (1.0 - live - pending).max(0.0) }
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
    /// Σ_r π_r (1 − F(a_r)), a_r the lower end of row r's time support.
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
/// matured own Posts give one; otherwise [0, Σ_r π_r (1 − F(a_r))] under
/// `BookEventBeforeAnswer` while `test` has not refuted it and the Post
/// answer law has a point at every a_r; otherwise [0, 1].
///
/// Every row counts, the one without an event by the review horizon too
/// (an event may still precede an answer later than the horizon). The
/// row's event lies in its time support [a, b] and 1 − F is
/// nonincreasing, so 1 − F(a) bounds the row from above whatever the law
/// of the time inside it; the point time could understate the bound
/// (1 − F convex). F is the Post's settlement clock whatever the outcome
/// (`ConfirmationLatencyLaw::answered_point`, #409 M4): a Post answered,
/// accepted or rejected, before the row's event is not rejected by that
/// event, and the clock has a point from the channel's base law before
/// the first own Post. A Post already in flight at the cut is not covered:
/// its share is conditioned on its age.
pub fn post_rejection_support(
    execution: &ExecutionLaw, rows: impl IntoIterator<Item = (f64, f64)>, test: &PostRejectionTest,
) -> PostRejectionSupport {
    if let Some(share) = super::kernel::point_post_rejection(execution) {
        return PostRejectionSupport { share: Interval { lower: share, upper: share }, bound: None };
    }
    let before_answer = execution.confirmation_latency.as_ref().filter(|_| test.refuted.is_none()).and_then(|law| {
        rows.into_iter()
            .map(|(probability, lower)| law.answered_point(CommandOperation::Post, lower)
                .map(|answered| probability * (1.0 - answered)))
            .sum::<Option<f64>>()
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
    rejection: Option<f64>,
    /// A Post reads the settlement clock R with share zero
    /// (`on_post_settlement`).
    post_settlement: bool,
}

impl<'a> CommandClock<'a> {
    pub(super) fn of(execution: &'a ExecutionLaw) -> Self {
        Self {
            latency: execution.confirmation_latency.as_ref(),
            rejection: super::kernel::point_post_rejection(execution),
            post_settlement: false,
        }
    }

    /// Before the first answered Post (no point rejection share), the same
    /// command laws with a Post read on its settlement clock R
    /// (`ConfirmationLatencyLaw::answered`, published from the channel's
    /// base law) at share zero: the node every end of the share's support
    /// follows from (`Standing::posted_with_rejection`). With a point share
    /// the clock is unchanged. A Post already in flight keeps needing the
    /// point share and its rejection answers (`node`).
    pub(super) fn on_post_settlement(self) -> Self {
        if self.rejection.is_some() {
            return self;
        }
        Self { rejection: Some(0.0), post_settlement: true, ..self }
    }

    /// The point Post rejection share; None before the first matured own Post.
    pub(super) fn post_rejection(&self) -> Option<f64> {
        self.rejection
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
            &|operation| match operation {
                CommandOperation::Post if self.post_settlement => self.law()?.answered_point(operation, at),
                _ => self.law()?.confirmed_point(operation, at),
            }.ok_or_else(missing),
            &|| self.law()?.terminated_point(at).ok_or_else(missing),
            &|| self.law()?.cancel_gone_point(at).ok_or_else(missing),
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
            &|operation| match operation {
                CommandOperation::Post if self.post_settlement => self.law()?.answered_point_over(operation, reached),
                _ => self.law()?.confirmed_point_over(operation, reached),
            }.ok_or_else(missing),
            &|| self.law()?.terminated_point_over(reached).ok_or_else(missing),
            &|| self.law()?.cancel_gone_point_over(reached).ok_or_else(missing),
        )
    }

    /// The node from the answered shares by the node (`answered`, and
    /// `terminated` for the amendments the venue terminated), conditioned on
    /// no answer by `age`. Unknown where the evidence holds no point for a
    /// needed share and where the law says the command was answered by `age`
    /// with certainty. An aged Post is conditioned on neither its acceptance
    /// nor its rejection having been answered by `age` (#409 M4): with F_app
    /// and F_rej the answer incidences and p the rejection share, it is live
    /// with (F_app(t) − F_app(a))/(1 − F_app(a) − F_rej(a)) and gone with
    /// (p − F_rej(a))/(1 − F_app(a) − F_rej(a)).
    ///
    /// A Cancelling order follows the policy that sends a Cancel again
    /// whenever the venue refuses it (`ConfirmationLatencyLaw::cancel_gone`,
    /// G from the first Cancel's cut): live with
    /// 1 − (G(t) − G(a))/(1 − G(a)), so it leaves the book with certainty but
    /// for the published remainder.
    fn node(
        &self, life: Life, age: f64, answered: &dyn Fn(CommandOperation) -> Result<f64>, terminated: &dyn Fn() -> Result<f64>,
        cancel_gone: &dyn Fn() -> Result<f64>,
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
            Life::Resting => Standing { live: 1.0, pending: 0.0, gone: 0.0 },
            Life::Posted => {
                // The answer clock has the channel's base law (final
                // design §6, `CommandLawBasis`); the rejection share has
                // none, so before the first answered Post it is Unknown.
                let rejection = self.rejection
                    .ok_or("Unknown: no point Post rejection law before the first own attempt")?;
                let accepted = answered(CommandOperation::Post)?;
                let before = answered_by_age(CommandOperation::Post)?;
                let open = open(before + rejected_by_age(CommandOperation::Post)?)?;
                let live = ((accepted - before) / open).clamp(0.0, 1.0);
                let pending = (((1.0 - rejection) - accepted) / open).clamp(0.0, 1.0 - live);
                Standing { live, pending, gone: 1.0 - live - pending }
            }
            Life::Cancelling => {
                // A refused Cancel leaves the order where it was and is
                // sent again: only an applied one ends it.
                let gone = cancel_gone()?;
                let before = if age > 0.0 { self.law()?.cancel_gone_point(age).ok_or_else(missing)? } else { 0.0 };
                let live = (1.0 - (gone - before) / open(before)?).clamp(0.0, 1.0);
                Standing { live, pending: 0.0, gone: 1.0 - live }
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
                    Standing { live: applied, pending: in_flight, gone: terminated }
                } else {
                    Standing { live: in_flight, pending: 0.0, gone: applied + terminated }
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
        let points = if self.rejection.is_some() && !self.post_settlement { &law.operations[0] } else { &law.answered[0] };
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
        let (mut steps, mut answered) = (Vec::new(), 0.0_f64);
        for point in self.post_clock()? {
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

    /// Retained points of the largest answer law: the work of one
    /// `standing_over`, and the log of which bounds one `standing`.
    pub(super) fn points(&self) -> usize {
        self.latency.map_or(0, ConfirmationLatencyLaw::points)
    }
}
