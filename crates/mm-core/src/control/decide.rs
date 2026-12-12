//! The live decision on the one published value (final design §2, §6.1;
//! #407 A3): every legal joint plan at the cut — Keep, and per side Post,
//! Cancel or Amend at every passive price with a law (inside the spread, at
//! the best, behind it within the covered depth) with every legal size
//! (`reference::CandidateDomain`, streamed direct enumeration) — is staged
//! (`pipeline::StageCut::stage`: the post-submission state law S_a and the
//! reward j_a of its requests) and valued on the release table:
//!
//!   Q(a) = j_a + Σ_j w_a(j) V_j(now),   A(a) = Q(a) − Q(a0),
//!   ε(a) = ‖w_a − w_0‖₁ E_V / 2 + (e_a·span_a + e_0·span_0) + r_a + r_0 + 4u(|Q(a)| + |Q(a0)|),
//!   B(a) = A(a) − ε(a),
//!
//! E_V the span error of the values read (tails, interpolation), e the
//! total-variation bound of the staged law's probability compression (the
//! phase posteriors' truncation: a probability, e·span = L1·span/2 in
//! USDC), r the half width of the
//! immediate reward's enclosure, u the unit roundoff. Among every valued
//! plan the one of largest positive B is chosen, ties to the first in the
//! enumeration's stable legal order; with none, a0 (Keep/Wait). ε is
//! numerical only: the reward enclosures of the model are not an
//! approximation of it (`publication::ReleasedPiece::enclosure`).
//!
//! S_a is the weighted joint support `StageCut` builds from the cut's
//! FIFO and command-phase beliefs, shared by every plan; the reader merges
//! equal value rows into one projection weight, so Q integrates the
//! Trader's conditional belief before B is maximized over plans.
//!
//! Quantities: every legal lots of every side is valued (the direct
//! enumeration, §6.1). The released rows are canonical states, so two
//! lots of one plan stage onto different states (the installed order's
//! size is a coordinate of the state) and read different rows: equal
//! classes or feature boxes do not make their values equal, and no lots
//! is passed over without a proof that B is constant, affine or bounded
//! on its interval. No such proof exists for the canonical rows.
//!
//! `score`, `advantage` and `choose` are pure: the reference policy of the
//! release (A2) scores its proposals with the same functions.

use super::interval::Interval;
use super::inventory::SolverWork;
use super::kernel::generator::{ModelState, Observable};
use super::kernel::joint_fill::{Change, CommandKind};
use super::pipeline::{CommandPhases, StageCut, Staged, core_cut_state};
use super::publication::{ReleasedTable, ValueRead};
use super::reference::{CandidateDomain, Domain, RelativeCommand, SizeRule, materialize};
use super::select::{Candidate, CandidateKind, CandidateLabelStyle, ControlInputs, JointLeg};
use super::value::action_difference_error;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};

const EPS: f64 = f64::EPSILON;

/// The laws a decision stages with, shared by the release exposure and
/// the decision itself.
pub(crate) struct DecisionLaw<'a> {
    pub phases: &'a CommandPhases<'a>,
    /// The cut's public condition leaf (`pipeline::cut_condition`).
    pub condition: usize,
    pub domain: Domain<'a>,
}

/// score(plan, cut, release) (§1): Q(a) = j_a + Σ w_a V and what bounds
/// its numerical error.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlanValue {
    pub q: f64,
    /// The projection weights of S_a on the table's rows.
    pub weights: Vec<(usize, f64)>,
    /// Span error of the values read (E_V).
    pub span_error: f64,
    /// The staged law's unresolved mass times the span of the values read.
    pub truncation: f64,
    /// Independent enclosure error of the immediate reward and any
    /// enclosing wealth-domain reads.
    pub rounding: f64,
}

fn immediate_value(staged: &Staged) -> Result<Interval> {
    if staged.states.is_empty() || staged.states.iter().any(|branch| branch.mass > 0.0 && branch.wealth.is_none()) {
        return Err("Unknown: economic plan has no reconciled wealth state".into());
    }
    staged.immediate.profit.validate()?;
    Ok(staged.immediate.profit)
}

/// Q(a) of a staged plan read on the release (pure).
pub(crate) fn score(staged: &Staged, read: ValueRead) -> Result<PlanValue> {
    // Invalid weights are the decision's; a request reward that does not
    // score is this plan's arithmetic.
    let immediate = immediate_value(staged)
        .map_err(|reason| format!("Unknown: numerically unresolved: the plan's request reward: {reason}"))?;
    let q = immediate.midpoint() + read.value;
    let truncation = staged.error * read.span;
    if !(q.is_finite() && truncation.is_finite() && truncation >= 0.0) {
        return Err("Unknown: numerically unresolved: the plan's value is not finite".into());
    }
    Ok(PlanValue { q, weights: read.weights, span_error: read.span_error, truncation, rounding: immediate.width() / 2.0 })
}

fn score_published(staged: &Staged, reader: &super::publication::ReleasedReader<'_>) -> Result<PlanValue> {
    let (read, enclosure) = match reader.read_with_wealth(&staged.states) {
        // −∞ needs every other branch bounded above: mass the staged law
        // left unresolved has no certified upper bound.
        Err(reason) if reason.starts_with(super::economic_value::RUIN) && staged.error > 0.0 => {
            return Err(format!("Unknown: a branch reaches certified ruin beside unresolved mass {}", staged.error));
        }
        read => read?,
    };
    let mut value = score(staged, read)?;
    value.rounding = Interval::point(value.rounding).add(Interval::point(enclosure))?.upper;
    Ok(value)
}

/// A(a) = Q(a) − Q(a0) and ε_num(a, a0) (§2, §5.1: ‖w_a − w_0‖₁ E_V / 2
/// plus every other arithmetic bound of both reads), pure.
pub(crate) fn advantage(plan: &PlanValue, baseline: &PlanValue) -> Result<(f64, f64)> {
    let span_error = plan.span_error.max(baseline.span_error);
    let other = plan.truncation + baseline.truncation + plan.rounding + baseline.rounding
        + 4.0 * EPS * (plan.q.abs() + baseline.q.abs());
    let error = action_difference_error(&plan.weights, &baseline.weights, span_error, other)?;
    Ok((plan.q - baseline.q, error))
}

/// One valued plan.
#[derive(Clone, Debug)]
pub(crate) struct Valued {
    pub candidate: Candidate,
    /// A(a) and ε(a) against a0 (0 and 0 for a0 itself).
    pub advantage: f64,
    pub error: f64,
}

impl Valued {
    /// B(a) = A(a) − ε(a).
    pub(crate) fn bound(&self) -> f64 {
        self.advantage - self.error
    }
}

/// The selection rule of §2, shared by the live decision and the
/// release's reference reactions: given each candidate's (A, ε) against
/// the same baseline, in a stable legal order, the index of the first
/// candidate of the largest positive B = A − ε; None: the baseline stands.
/// Every B is computed before the largest is taken, so a candidate whose
/// error leaves its B nonpositive never blocks another's positive B; a
/// NaN B is never positive. Pure.
///
/// Ties of the largest B go to the earlier candidate in the search order
/// (`reference::CandidateDomain::for_each_from`): after the baseline, the
/// live decision visits the previous winner first where it is still
/// compatible (`previous_plan`), then the reference plan, so a tie keeps
/// the previous winner (§2 "并列按稳定合法顺序/保留现任处理"; R4 A3
/// "仍相容上一赢家与参考计划优先"). The order is a proposal priority,
/// never an economic threshold.
pub(crate) fn choose_by_advantage(items: impl IntoIterator<Item = (f64, f64)>) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (index, (advantage, error)) in items.into_iter().enumerate() {
        let bound = advantage - error;
        if bound > 0.0 && best.is_none_or(|(_, top)| bound > top) {
            best = Some((index, bound));
        }
    }
    best.map(|(index, _)| index)
}

/// a* (§2) over the valued plans of a decision, the baseline at index 0
/// (`choose_by_advantage` over the plans after it).
pub(crate) fn choose(valued: &[Valued]) -> Option<usize> {
    choose_by_advantage(valued.iter().skip(1).map(|plan| (plan.advantage, plan.error))).map(|index| index + 1)
}

/// What became of one side's passive prices in the enumeration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SideCoverage {
    /// Passive prices with a law in the legal domain.
    pub prices: u32,
    /// Prices with no legal size (venue minimum, mandate capacity or
    /// inventory room).
    pub no_legal_quantity: u32,
    /// Prices whose every legal size was valued as a one-sided plan.
    pub valued: u32,
    /// Prices with a legal size the enumeration did not reach.
    pub uncovered: u32,
    /// Prices with a size the quote gate, request quota or reachable
    /// lattice refused at the cut.
    pub refused: u32,
    /// Legal prices inside the covered book without a queue law on the
    /// side: outside the covered domain.
    pub lawless: u32,
    /// Sizes the venue and mandate admit above the inventory room.
    pub sizes_beyond_room: u64,
    /// Ticks behind the best through which the side's depth has a law:
    /// deeper legal prices are outside the covered domain.
    pub covered_depth_ticks: u64,
}

/// Coverage of the direct enumeration (§6.1 "evaluated/eligible/uncovered
/// counts"). Plan counts saturate at u64::MAX.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    /// Plans of the covered legal domain: Keep, one-sided, non-crossing pairs.
    pub plans: u64,
    /// Plans the enumeration reached (valued or omitted with a reason).
    pub visited: u64,
    pub bounded: u64,
    pub valued: u64,
    /// Two-sided plans of the domain, and of them valued.
    pub pairs: u64,
    pub pairs_valued: u64,
    /// Plans the quote gate, request quota, mandate or reachable lattice
    /// refused; of them, those the request windows refused at the cut.
    pub refused: u64,
    pub quota_refused: u64,
    /// Bid (0) and ask (1), as every side index of the decision.
    pub sides: [SideCoverage; 2],
}

/// Candidates not valued, with the reason.
#[derive(Clone, Debug, Default)]
pub(crate) struct Selection {
    /// The baseline first.
    pub valued: Vec<Valued>,
    pub omitted: Vec<(Candidate, String)>,
    /// Index into `valued` of the largest positive B; None: the baseline.
    pub choice: Option<usize>,
    /// The resource that ended the enumeration before every plan was
    /// visited: the plans valued before it keep their B.
    pub search_ended: Option<String>,
    pub coverage: Coverage,
    /// Keep reached certified ruin; `choice` ranks by own lower bounds.
    pub baseline_ruin: bool,
}

/// Heap bytes a retained candidate owns beyond its own size.
fn candidate_heap_bytes(candidate: &Candidate) -> usize {
    let legs = match &candidate.kind {
        CandidateKind::Joint { legs } => legs.capacity() * std::mem::size_of::<JointLeg>(),
        _ => 0,
    };
    legs + candidate.plan.commands.capacity() * std::mem::size_of::<Command>()
}

/// Admit the next growth of a retained search result and the heap it
/// owns (`extra` bytes) before retaining it.
fn reserve_selection_entry<T>(entries: &mut Vec<T>, extra: usize, work: &mut dyn SolverWork) -> Result<()> {
    if entries.len() == entries.capacity() {
        let capacity = entries.capacity().checked_mul(2).unwrap_or(usize::MAX).max(4);
        let additional = capacity.checked_sub(entries.len()).ok_or("selection capacity overflow")?;
        super::inventory::reserve_solver_items::<T>(work, capacity)?;
        entries.try_reserve_exact(additional).map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: retained search results"))?;
    }
    work.reserve(extra)
}

/// Whether `work` has run out: its units or its time.
fn exhausted(work: &dyn SolverWork) -> bool {
    work.remaining() == 0 || work.time_left().is_some_and(|left| left.is_zero())
}

/// The Core plan of a relative plan at the cut: model Send changes mapped
/// to Core commands with fresh Core order and command identities.
fn core_plan(cut: &ControlInputs<'_>, changes: &[Change], work: &mut dyn SolverWork) -> Result<Candidate> {
    super::inventory::reserve_solver_buffers(work, &[
        (changes.len(), std::mem::size_of::<Command>()), (changes.len(), std::mem::size_of::<JointLeg>()),
    ])?;
    let mut commands = Vec::with_capacity(changes.len());
    let mut legs = Vec::with_capacity(changes.len());
    let mut order_id = cut.next_order_id;
    let mut command_id = cut.next_command_id;
    let mut risk_increasing = false;
    for change in changes {
        let Change::Send { side, command } = *change else {
            return Err("a decision plan holds only command sends".into());
        };
        let core_side: i8 = if side == 0 { 1 } else { -1 };
        let (action, leg) = match command.kind {
            CommandKind::Post => {
                let requested = command.replacement.ok_or("a Post without its order")?;
                let lots = i64::try_from(requested.lots).map_err(|_| "Post lots overflow")?;
                let key = OrderKey { id: order_id, generation: 0 };
                order_id = order_id.checked_add(1).ok_or("order identity overflow")?;
                risk_increasing = true;
                (
                    Action::Post { key, side: core_side, price: requested.price_ticks, lots },
                    JointLeg::Post { side: core_side, price_ticks: requested.price_ticks, lots },
                )
            }
            CommandKind::Cancel => (Action::Cancel { key: command.key }, JointLeg::Cancel { order_id: command.key.id }),
            CommandKind::Amend { previous_generation } => {
                let requested = command.replacement.ok_or("an Amend without its order")?;
                let order = working_order(cut, command.key.id, previous_generation)?;
                let remaining = i64::try_from(requested.lots).map_err(|_| "Amend lots overflow")?;
                let total_lots = remaining.checked_add(order.filled_lots).ok_or("Amend total overflow")?;
                risk_increasing = true;
                (
                    Action::Amend {
                        key: OrderKey { id: command.key.id, generation: previous_generation },
                        new_generation: command.key.generation,
                        price: requested.price_ticks,
                        total_lots,
                    },
                    JointLeg::Amend { order_id: command.key.id, price_ticks: requested.price_ticks, total_lots },
                )
            }
            CommandKind::Reduce => return Err("a protective reduction is not an economic decision".into()),
        };
        commands.push(Command { id: command_id, action });
        command_id = command_id.checked_add(1).ok_or("command identity overflow")?;
        legs.push(leg);
    }
    Ok(Candidate {
        label_style: CandidateLabelStyle::Action,
        kind: CandidateKind::Joint { legs },
        plan: Plan { commands },
        risk_increasing,
    })
}

fn working_order<'a>(cut: &'a ControlInputs<'_>, id: u64, generation: u64) -> Result<&'a super::execution::OrderBelief> {
    cut.orders.iter()
        .find(|order| order.order_id == id && order.generation == generation)
        .ok_or_else(|| "an amendment names no Core order generation".into())
}

/// The legal sizes at the cut (§6.1): the venue's least order at the price
/// (tick, lot, minimum quantity and notional, `Contract::minimum_post_lots`;
/// for an Amend the replacement's total, less the lots the order already
/// filled) and the mandate's Post capacity per side (for an Amend, added to
/// the order's remaining lots).
struct CutSizes<'a, 'b> {
    cut: &'a ControlInputs<'b>,
    /// Lots the working order of each side has filled, and its remaining.
    filled: [u64; 2],
    remaining: [u64; 2],
}

impl SizeRule for CutSizes<'_, '_> {
    /// The venue's rule (`release::VenueSizes`, the one the release's
    /// reference reactions use) narrowed by the cut: the mandate's Post
    /// capacity, and for an Amend the order's fills, which count in the
    /// venue's total (least and most both less what it filled).
    fn sizes(&self, side: usize, price_ticks: i64, amend: bool) -> Result<(u64, u64)> {
        let venue = super::release::VenueSizes { contract: self.cut.contract, tick_atoms: self.cut.tick_atoms };
        let (least, most) = venue.sizes(side, price_ticks, amend)?;
        let capacity = if side == 0 { self.cut.bid_lots } else { self.cut.ask_lots };
        let capacity = capacity.map_or(0, |lots| u64::try_from(lots.max(0)).unwrap_or(0));
        if amend {
            // The replacement may add the side's Post capacity to what the
            // order has left.
            let filled = self.filled[side];
            return Ok((
                least.saturating_sub(filled).max(1),
                self.remaining[side].saturating_add(capacity).min(most.saturating_sub(filled)),
            ));
        }
        Ok((least, capacity.min(most)))
    }
}

/// Whether the cut's request windows admit a plan sent now: their
/// remaining admissions per operation (§6.1 request quota;
/// `ControlInputs::admitted`, Unknown when the windows cannot be read).
fn quota_admits(cut: &ControlInputs<'_>, plan: &Plan) -> Result<bool> {
    use super::model::CommandOperation;
    for operation in [CommandOperation::Post, CommandOperation::Cancel, CommandOperation::Amend] {
        let count = plan.commands.iter().filter(|command| matches!(
            (&command.action, operation),
            (Action::Post { .. }, CommandOperation::Post)
                | (Action::Cancel { .. }, CommandOperation::Cancel)
                | (Action::Amend { .. }, CommandOperation::Amend)
        )).count() as u64;
        if count > cut.admitted(operation)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the mandate permits a plan's commands: the Amend and Cancel
/// permissions (no economic Reduce). Sizes and capacities are the
/// enumeration's (`CutSizes`); the engine's quote gate checks the rest
/// through `legal`.
fn mandate_permits(cut: &ControlInputs<'_>, plan: &Plan) -> bool {
    plan.commands.iter().all(|command| match &command.action {
        Action::Post { .. } => true,
        Action::Amend { .. } => cut.amend_allowed,
        Action::Cancel { .. } => cut.cancel_allowed,
        Action::Reduce { .. } => false,
    })
}

/// One plan of the cut's enumeration: staged, or omitted with the reason.
enum StagedPlan {
    /// S_a at each cut of the support.
    Staged(Candidate, Vec<Staged>),
    /// Not legal at the cut: the support, quota, mandate or `legal`.
    Refused(Candidate, String),
    /// Legal, but its staging is Unknown under the law.
    Unvalued(Candidate, String),
}

impl StagedPlan {
    /// The candidate and reason of a plan not staged.
    fn omitted(self) -> std::result::Result<(Candidate, String), (Candidate, Vec<Staged>)> {
        match self {
            Self::Refused(candidate, reason) | Self::Unvalued(candidate, reason) => Ok((candidate, reason)),
            Self::Staged(candidate, staged) => Err((candidate, staged)),
        }
    }
}

/// The observable state and legal domain of a cut under a law (the
/// enumeration's domain, `CandidateDomain::of` with the cut's sizes).
/// Also returns the lots each side's working order has filled.
fn cut_domain(cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, work: &mut dyn SolverWork) -> Result<(Observable, CandidateDomain, [u64; 2])> {
    let (mut core, _) = core_cut_state(cut)?;
    core.market = law.condition;
    let observed = Observable::of(&ModelState::normalized(core, [0; 2], None));
    let working = [1i8, -1].map(|side| cut.orders.iter()
        .find(|order| order.side == side && order.resting && order.remaining_lots > 0));
    let filled = working.map(|order| order.map_or(0, |order| u64::try_from(order.filled_lots.max(0)).unwrap_or(0)));
    let remaining = working.map(|order| order.map_or(0, |order| u64::try_from(order.remaining_lots.max(0)).unwrap_or(0)));
    let domain = CandidateDomain::of(&observed, &law.domain, cut.tick_atoms, &CutSizes { cut, filled, remaining }, work)?;
    Ok((observed, domain, filled))
}

/// Per side, per level of the domain: legal sizes, and the one-sided plans
/// reached, valued and refused.
#[derive(Clone, Copy, Default)]
struct LevelCount {
    sizes: u64,
    reached: u64,
    valued: u64,
    refused: u64,
}

struct LevelTally {
    counts: [Vec<LevelCount>; 2],
}

impl LevelTally {
    fn new(domain: &CandidateDomain, work: &mut dyn SolverWork) -> Result<Self> {
        let mut counts: [Vec<LevelCount>; 2] = Default::default();
        for (side, levels) in counts.iter_mut().enumerate() {
            let source = &domain.sides[side].levels;
            super::inventory::reserve_solver_items::<LevelCount>(work, source.len())?;
            levels.try_reserve_exact(source.len()).map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: coverage"))?;
            levels.extend(source.iter().map(|level| LevelCount { sizes: level.sizes(), ..LevelCount::default() }));
        }
        Ok(Self { counts })
    }

    fn level(&mut self, domain: &CandidateDomain, plan: &[RelativeCommand]) -> Option<&mut LevelCount> {
        let [command] = plan else { return None };
        let (side, improve) = match *command {
            RelativeCommand::Post { side, improve_ticks, .. } | RelativeCommand::Amend { side, improve_ticks, .. } => (side, improve_ticks),
            RelativeCommand::Cancel { .. } => return None,
        };
        let index = domain.sides[side].levels.iter().position(|level| level.improve_ticks == improve)?;
        self.counts[side].get_mut(index)
    }

    fn coverage(&self, domain: &CandidateDomain, coverage: &mut Coverage) {
        for (side, levels) in self.counts.iter().enumerate() {
            let out = &mut coverage.sides[side];
            let source = &domain.sides[side];
            out.lawless = source.lawless_prices;
            out.sizes_beyond_room = source.sizes_beyond_room;
            out.covered_depth_ticks = source.covered_depth_ticks;
            for count in levels {
                out.prices += 1;
                if count.sizes == 0 {
                    out.no_legal_quantity += 1;
                } else if count.valued == count.sizes {
                    out.valued += 1;
                }
                if count.reached < count.sizes {
                    out.uncovered += 1;
                }
                if count.refused > 0 {
                    out.refused += 1;
                }
            }
        }
    }
}

/// The previous decision's winner as a relative plan at this observation
/// (R4 A3 "仍相容上一赢家"): each Post at the same absolute price and
/// lots on its side; each Cancel or Amend of the same Core order, still
/// working here, an Amend at the same absolute price with the
/// replacement's remaining lots (its total less what the order has
/// filled, `filled`). An Amend whose order already rests at its price and
/// total is in effect: that side keeps (no command). None when a leg names
/// no order working here, a price or size does not map, or no command is
/// left; whether the domain holds the plan is `for_each_from`'s.
pub(crate) fn previous_plan(
    observed: &Observable, filled: [u64; 2], winner: &Candidate, tick_atoms: i64,
) -> Option<Vec<RelativeCommand>> {
    let CandidateKind::Joint { legs } = &winner.kind else { return None };
    let best = super::reference::best_ticks(observed, tick_atoms).ok()?;
    let inside = |side: usize, price_ticks: i64| if side == 0 { price_ticks - best[0] } else { best[1] - price_ticks };
    let working = |order_id: u64| (0..2).find(|&side| observed.orders[side].is_some_and(|order| order.key.id == order_id));
    let mut plan = Vec::with_capacity(legs.len());
    for leg in legs {
        match *leg {
            JointLeg::Post { side, price_ticks, lots } => {
                let side = match side { 1 => 0, -1 => 1, _ => return None };
                plan.push(RelativeCommand::Post { side, improve_ticks: inside(side, price_ticks), lots: u64::try_from(lots).ok()? });
            }
            JointLeg::Cancel { order_id } => plan.push(RelativeCommand::Cancel { side: working(order_id)? }),
            JointLeg::Amend { order_id, price_ticks, total_lots } => {
                let side = working(order_id)?;
                let order = observed.orders[side]?;
                let lots = u64::try_from(total_lots).ok()?.checked_sub(filled[side]).filter(|&lots| lots > 0)?;
                if order.price_ticks == price_ticks && order.remaining == lots {
                    continue;
                }
                plan.push(RelativeCommand::Amend { side, improve_ticks: inside(side, price_ticks), lots });
            }
        }
    }
    plan.sort_by_key(|command| command.side());
    (!plan.is_empty()).then_some(plan)
}

/// Every legal joint plan at the cut, staged one at a time at each cut of
/// `cuts` (the inventories of the unbooked support, all else equal) and
/// handed to `visit` in the search priority of
/// `CandidateDomain::for_each_from` (the baseline first, then `previous`,
/// the last decision's winner, where still compatible, and the reference
/// plan of `known` at this observation; a plan whose staging is Unknown
/// at any of them, or that is not legal at every one, is omitted with the
/// reason; the baseline's Unknown is the decision's). `visit` tells
/// whether the plan was valued. Returns the resource that ended the
/// enumeration early, if one did (the plans visited before it stand), and
/// the coverage. The baseline must be visited.
///
/// `send_now`: the plans are commands sent at this cut (the live
/// decision), so the cut's request windows bound them and must be
/// readable (else the decision is Unknown). The release's exposure and
/// its own-cut decision describe states later cuts
/// read, whose windows are not this cut's: R4 §4.1 makes the quota a
/// resource state, a coordinate the state does not carry yet, so they are
/// neither bounded by this instant's quota nor need its windows readable.
fn visit_staged(
    cuts: &[ControlInputs<'_>], law: &DecisionLaw<'_>, known: Option<&ReleasedTable>, previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    send_now: bool, work: &mut dyn SolverWork,
    region_dominated: &std::cell::Cell<bool>,
    pending_dominated: &std::cell::Cell<[bool; 2]>,
    visit: &mut dyn FnMut(StagedPlan, &[StageCut], &mut dyn SolverWork) -> Result<bool>,
) -> Result<(Option<String>, Coverage)> {
    let cut = cuts.first().ok_or("a decision needs a cut")?;
    if send_now && let Err(reason) = &cut.request_windows {
        return Err(format!("Unknown: request windows unavailable at the decision cut: {reason}"));
    }
    let tick = cut.tick_atoms;
    let (observed, domain, filled) = cut_domain(cut, law, work)?;
    // The previous winner still compatible here, then the release's
    // reference plan at this observation: visited right after the
    // baseline (R4 A3, `CandidateDomain::for_each_from`).
    let previous = previous.and_then(|winner| previous_plan(&observed, filled, winner, tick));
    let building_release = known.is_none();
    let known = match known {
        Some(table) => match super::reference::DecisionKey::of(&observed, tick) {
            Ok(key) => table.reference.binary_search_by(|(entry, _)| entry.cmp(&key)).ok()
                .map(|index| table.reference[index].1.as_slice()),
            Err(_) => None,
        },
        None => None,
    }.unwrap_or(&[]);
    // The other inventories of the support: a plan must be legal at each.
    super::inventory::reserve_solver_items::<CandidateDomain>(work, cuts.len() - 1)?;
    let others = cuts[1..].iter()
        .map(|other| cut_domain(other, law, work).map(|(_, domain, _)| domain))
        .collect::<Result<Vec<_>>>()?;
    let mut coverage = Coverage {
        plans: u64::try_from(domain.count()).unwrap_or(u64::MAX),
        pairs: u64::try_from(domain.count() - 1 - domain.sides[0].count() - domain.sides[1].count()).unwrap_or(u64::MAX),
        ..Coverage::default()
    };
    let mut tally = LevelTally::new(&domain, work)?;
    // a0: Keep with an obligation at the cut, Wait without one.
    let baseline_style = if cut.orders.iter().any(|order| order.remaining_lots > 0) || !cut.pending.is_empty() {
        CandidateLabelStyle::Keep
    } else {
        CandidateLabelStyle::Wait
    };
    super::inventory::reserve_solver_items::<StageCut>(work, cuts.len())?;
    let stage_cuts = cuts.iter().map(|cut| StageCut::new(cut, law.condition, law.phases, work)).collect::<Result<Vec<_>>>()?;
    let mut keep_visited = false;
    let mut ended = None;
    let search_refused = work.refusals();
    let prior: [&[RelativeCommand]; 2] = [previous.as_deref().unwrap_or(&[]), known];
    let bounded_plans = std::cell::Cell::new(0_u64);
    let enumeration_started = std::time::Instant::now();
    let enumeration_work = work.remaining();
    let mut exposed_branches = 0usize;
    let fixed_leg_dominated = |command: RelativeCommand| {
        if !pending_dominated.get()[command.side()] { return false; }
        let kind = match command {
            RelativeCommand::Cancel { .. } => CommandKind::Cancel,
            RelativeCommand::Post { .. } => CommandKind::Post,
            RelativeCommand::Amend { .. } => CommandKind::Amend { previous_generation: 0 },
        };
        law.phases.waits_for_answer(kind)
    };
    let result = domain.for_each_from_until(
        &prior, work, &|| region_dominated.get(), &fixed_leg_dominated,
        &|count| bounded_plans.set(bounded_plans.get().saturating_add(u64::try_from(count).unwrap_or(u64::MAX))),
        &mut |plan, work| {
        // Only release construction has no table. Reserve a measured
        // visit per exposed branch for each of the ordinary and disposal
        // graphs, certification, propagation and publication. Re-estimate
        // with actual sparse costs once the generator is available.
        if building_release && keep_visited {
            let visits = coverage.visited.max(1) as u128;
            let future = (exposed_branches as u128).saturating_mul(5).saturating_add(1);
            let spent = enumeration_work.saturating_sub(work.remaining()) as u128;
            if work.remaining() as u128 <= spent.saturating_mul(future).div_ceil(visits)
                || work.time_left().is_some_and(|left| left.as_nanos() <=
                    enumeration_started.elapsed().as_nanos().saturating_mul(future).div_ceil(visits))
            {
                let reason = "Unknown: reserved remaining work for release propagation".to_string();
                ended = Some(reason.clone());
                return Err(reason);
            }
        }
        coverage.visited = coverage.visited.saturating_add(1);
        if let Some(level) = tally.level(&domain, plan) {
            level.reached += 1;
        }
        super::inventory::reserve_solver_items::<Change>(work, plan.len())?;
        let changes = materialize(&observed, plan, tick)?;
        let candidate = if changes.is_empty() {
            Candidate { label_style: baseline_style, kind: CandidateKind::Keep, plan: Plan::default(), risk_increasing: false }
        } else {
            core_plan(cut, &changes, work)?
        };
        let keep = candidate.plan.commands.is_empty();
        let omitted = if keep {
            None
        } else if !others.iter().all(|other| other.admits(plan)) {
            Some("not legal at every inventory of the unbooked support".to_string())
        } else if send_now && !quota_admits(cut, &candidate.plan)? {
            coverage.quota_refused = coverage.quota_refused.saturating_add(1);
            Some("the request windows do not admit the plan now".to_string())
        } else if !mandate_permits(cut, &candidate.plan) {
            Some("the mandate does not permit the plan's commands".to_string())
        } else {
            let refused = work.refusals();
            match legal(&candidate, work) {
                Ok(()) => None,
                // The check ran out of the decision's resources: the search
                // ends here (the plans valued before it stand), it is no
                // refusal of the plan.
                Err(reason) if exhausted(work) || work.refused_since(refused) => {
                    ended = Some(reason.clone());
                    return Err(reason);
                }
                Err(reason) => Some(reason),
            }
        };
        if omitted.is_some() {
            coverage.refused = coverage.refused.saturating_add(1);
            if let Some(level) = tally.level(&domain, plan) {
                level.refused += 1;
            }
        }
        let staged = match omitted {
            Some(reason) => StagedPlan::Refused(candidate, reason),
            None => {
                super::inventory::reserve_solver_items::<Staged>(work, cuts.len())?;
                let mut all = Vec::with_capacity(cuts.len());
                let mut unknown = None;
                for (stage_cut, cut) in stage_cuts.iter().zip(cuts) {
                    let refused = work.refusals();
                    match stage_cut.stage(cut, (!keep).then_some(&candidate.plan), law.phases, work) {
                        Ok(mut staged) => {
                            for branch in &mut staged.states {
                                branch.state = branch.state.without_transient();
                            }
                            all.push(staged);
                        }
                        Err(reason) if !keep && (exhausted(work) || work.refused_since(refused)) => {
                            ended = Some(reason.clone());
                            return Err(reason);
                        }
                        Err(reason) if reason.starts_with("Unknown") && !keep => {
                            unknown = Some(reason);
                            break;
                        }
                        Err(reason) => return Err(reason),
                    }
                }
                match unknown {
                    Some(reason) => StagedPlan::Unvalued(candidate, reason),
                    None => StagedPlan::Staged(candidate, all),
                }
            }
        };
        if let StagedPlan::Staged(_, stages) = &staged {
            for stage in stages {
                exposed_branches = exposed_branches.saturating_add(stage.states.len());
            }
        }
        let was_valued = visit(staged, &stage_cuts, work)?;
        keep_visited |= keep;
        if was_valued {
            coverage.valued = coverage.valued.saturating_add(1);
            if plan.len() == 2 {
                coverage.pairs_valued = coverage.pairs_valued.saturating_add(1);
            }
            if let Some(level) = tally.level(&domain, plan) {
                level.valued += 1;
            }
        }
        Ok(())
    });
    tally.coverage(&domain, &mut coverage);
    coverage.bounded = bounded_plans.get();
    if result.is_ok() && region_dominated.get() {
        coverage.bounded = coverage.bounded.saturating_add(
            coverage.plans.saturating_sub(coverage.visited.saturating_add(coverage.bounded)),
        );
    }
    match result {
        Ok(()) => Ok((None, coverage)),
        Err(reason) if keep_visited && (ended.is_some() || exhausted(work)
            || work.refused_since(search_refused)) => {
            // The search ends on its resources: the plans valued stand.
            work.recovered();
            Ok((Some(ended.unwrap_or(reason)), coverage))
        }
        Err(reason) => Err(reason),
    }
}

/// The decision exposure a release serves (`exposure`): the
/// post-submission states of the legal plans visited, and whether the
/// enumeration covered the whole domain.
#[derive(Clone, Debug, Default)]
pub(crate) struct Exposure {
    /// The visited plans' staged physical states, each plan's law with
    /// weight one.
    pub points: Vec<(ModelState, f64)>,
    /// The hull of the visited branches' reconciled wealth: the wealth the
    /// release states its own row values at (None without any).
    pub wealth: Option<Interval>,
    /// The resource that ended the enumeration before every plan was
    /// visited. The plans not visited seed no row: a live decision reading
    /// one of their states finds it outside the released rows and omits
    /// the plan as Unknown (never valued by a guess).
    pub ended: Option<String>,
}

/// The decision exposure a release serves: the post-submission states of
/// every legal plan at the cut, each plan's law with weight one. An
/// enumeration the resources end keeps the states of the plans it visited
/// and says so (`Exposure::ended`); one that visits no plan with a staged
/// law is the release's error.
#[cfg(test)]
pub(crate) fn exposure(
    cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>, work: &mut dyn SolverWork,
) -> Result<Exposure> {
    Ok(release_exposure(cut, law, legal, false, work)?.0)
}

/// Seed the release and optionally retain the same staged plans for
/// comparing condition partitions after the value table is built.
pub(crate) fn release_exposure(
    cut: &ControlInputs<'_>, law: &DecisionLaw<'_>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    compare: bool, work: &mut dyn SolverWork,
) -> Result<(Exposure, Option<PartitionPlans>)> {
    let mut points = std::collections::BTreeMap::<ModelState, f64>::new();
    let mut wealth: Option<Interval> = None;
    let mut plans = Vec::new();
    let (ended, coverage) = visit_staged(std::slice::from_ref(cut), law, None, None, legal, false, work, &false.into(), &[false; 2].into(), &mut |plan, _, work| {
        let StagedPlan::Staged(candidate, staged) = plan else {
            return Ok(false);
        };
        for stage in &staged {
            let total: f64 = stage.states.iter().map(|branch| branch.mass).sum();
            if !(total.is_finite() && total > 0.0)
                || stage.states.iter().any(|branch| !branch.mass.is_finite() || branch.mass < 0.0)
            {
                return Err("release exposure needs a nonnegative state law".into());
            }
            for &super::pipeline::Branch { state, wealth: held, mass } in &stage.states {
                if mass > 0.0 {
                    if let Some(held) = held {
                        wealth = Some(wealth.map_or(held, |hull| hull.hull(held)));
                    }
                    if !points.contains_key(&state) {
                        super::inventory::reserve_solver_items::<(ModelState, f64)>(work, 1)?;
                    }
                    *points.entry(state).or_insert(0.0) += mass / total;
                }
            }
        }
        if compare {
            // StageCut already admitted the state buffers and candidate
            // construction admitted its command storage.
            reserve_selection_entry(&mut plans, 0, work)?;
            plans.push((candidate, staged));
        }
        Ok(true)
    })?;
    if points.is_empty() {
        return Err(ended.unwrap_or_else(|| "Unknown: no legal plan at the cut has a staged law".into()));
    }
    let retained = compare.then(|| PartitionPlans { plans, ended: ended.clone(), coverage });
    Ok((Exposure { points: points.into_iter().collect(), wealth, ended }, retained))
}

/// Staged laws retained for the action-difference comparison only.
pub(crate) struct PartitionPlans {
    plans: Vec<(Candidate, Vec<Staged>)>,
    ended: Option<String>,
    coverage: Coverage,
}

impl PartitionPlans {
    pub(crate) fn score(
        self, cut: &ControlInputs<'_>, table: &ReleasedTable,
        work: &mut dyn SolverWork,
    ) -> Result<Selection> {
        if cut.tick_atoms != table.tick_atoms {
            return Err("Unknown: the released value table uses another tick".into());
        }
        let reader = table.reader(cut.now_ns)?;
        let mut selector = Selector::new();
        let mut coverage = self.coverage;
        coverage.valued = 0;
        coverage.pairs_valued = 0;
        // Enumeration attests visitation. Per-price complete valuation
        // requires every retained size to read successfully.
        for side in &mut coverage.sides {
            side.valued = 0;
        }
        for (index, (candidate, staged)) in self.plans.into_iter().enumerate() {
            let pair = candidate.plan.commands.len() == 2;
            let refused = work.refusals();
            let scored = (|| {
                work.charge(1)?;
                let values = staged.iter()
                    .map(|stage| score_published(stage, &reader))
                    .collect::<Vec<_>>();
                selector.push(candidate, values, work)
            })();
            match scored {
                Ok(true) => {
                    coverage.valued = coverage.valued.saturating_add(1);
                    if pair {
                        coverage.pairs_valued = coverage.pairs_valued.saturating_add(1);
                    }
                }
                Ok(false) => {}
                Err(reason) if index != 0 && (exhausted(work) || work.refused_since(refused)) => {
                    work.recovered();
                    return Ok(selector.finish(Some(reason), coverage));
                }
                Err(reason) => return Err(reason),
            }
        }
        Ok(selector.finish(self.ended, coverage))
    }
}

/// The least advantage interval over the inventories of an unbooked
/// support: an authoritative interval with no law in the economic model
/// (the possible fills of independent protective reductions), not a
/// conditional belief of the Trader, which `stage` integrates instead.
/// Its lower end is the least B, its upper end the least A + ε, returned
/// as (A, ε) whose B never exceeds the least B. One inventory keeps its
/// own (A, ε).
pub(crate) fn least(bounds: &[(f64, f64)]) -> Result<(f64, f64)> {
    match bounds {
        [] => Err("no valuation of the plan".into()),
        [single] => Ok(*single),
        _ => {
            let lower = bounds.iter().map(|(advantage, error)| advantage - error).fold(f64::INFINITY, f64::min);
            let upper = bounds.iter().map(|(advantage, error)| advantage + error).fold(f64::INFINITY, f64::min);
            let advantage = lower * 0.5 + upper * 0.5;
            let error = (advantage - lower).max(upper - advantage).next_up();
            Ok((advantage, error))
        }
    }
}

/// Streams valued plans into a selection: the baseline first (its
/// Unknown is the decision's), every other plan's Unknown omits only that
/// plan (§2: a missing value marks only the actions that depend on it).
/// Values come one per inventory of the support, each against the
/// baseline at the same inventory.
struct Selector {
    selection: Selection,
    baseline: Vec<PlanValue>,
    incumbent: f64,
    /// The baseline reaches certified ruin (−∞, `economic_value::RUIN`):
    /// every certified finite candidate is strictly better, and the one of
    /// the largest certified lower bound is chosen (`finish`).
    baseline_ruin: bool,
    /// The baseline's value at each cut of the support (None: certified
    /// ruin there); `baseline` holds them only when every cut is finite.
    baseline_cuts: Vec<Option<PlanValue>>,
    baseline_seen: bool,
}

impl Selector {
    fn new() -> Self {
        Self {
            selection: Selection::default(), baseline: Vec::new(), incumbent: 0.0, baseline_ruin: false,
            baseline_cuts: Vec::new(), baseline_seen: false,
        }
    }

    fn dominated(&self, stages: &[Staged], reader: &super::publication::ReleasedReader<'_>) -> bool {
        if self.baseline.is_empty() || stages.len() != self.baseline.len() {
            return false;
        }
        for (stage, baseline) in stages.iter().zip(&self.baseline) {
            let Ok(immediate) = immediate_value(stage) else { continue };
            let Ok(continuation) = reader.score_upper(stage.states.len().saturating_mul(2)) else { continue };
            if !continuation.is_finite() {
                continue;
            }
            let span = reader.value_span_upper().unwrap_or(f64::INFINITY);
            let baseline_error = baseline.span_error + baseline.truncation + baseline.rounding;
            let error = stage.error * span + baseline_error;
            let upper = Interval::point(continuation).add(Interval::point(immediate.upper))
                .and_then(|bound| bound.add(Interval::point(error)))
                .and_then(|bound| bound.sub(Interval::point(baseline.q)));
            if upper.is_ok_and(|upper| upper.upper.next_up() <= self.incumbent) {
                return true;
            }
        }
        false
    }

    /// Region pruning, sound against the selection rule itself: a plan wins
    /// only with the largest positive B = Â − ε (`choose`), where Â = q̂_a −
    /// q̂₀ is the computed advantage and ε ≥ 0. Every computed read is a
    /// convex combination of available released values, so q̂_a ≤
    /// `score_upper` (immediate reward zero on this support), hence B ≤ Â ≤
    /// `score_upper` − q̂₀. The baseline's model error enters ε and only
    /// lowers B; it cannot make a pruned plan's B exceed the incumbent.
    fn entire_region_dominated(&self, cuts: &[StageCut], reader: &super::publication::ReleasedReader<'_>) -> bool {
        !cuts.is_empty() && self.baseline.len() == cuts.len() && self.baseline.iter().zip(cuts).all(|(baseline, cut)| {
            let Some((support, probability_error)) = cut.zero_reward_support() else { return false };
            if probability_error != 0.0 { return false; }
            let Ok(continuation) = reader.score_upper(support.saturating_mul(2)) else { return false };
            Interval::point(continuation).sub(Interval::point(baseline.q))
                .is_ok_and(|bound| bound.upper <= self.incumbent)
        })
    }

    fn pending_region_dominated(&self, side: usize, cuts: &[StageCut], reader: &super::publication::ReleasedReader<'_>) -> bool {
        !cuts.is_empty() && self.baseline.len() == cuts.len() && self.baseline.iter().zip(cuts).all(|(baseline, cut)| {
            let Some((support, probability_error)) = cut.zero_reward_support() else { return false };
            if probability_error != 0.0 { return false; }
            let Some(continuation) = reader.pending_score_upper(side, support.saturating_mul(2)) else { return false };
            Interval::point(continuation).sub(Interval::point(baseline.q))
                .is_ok_and(|bound| bound.upper <= self.incumbent)
        })
    }

    fn omit(&mut self, candidate: Candidate, reason: String, work: &mut dyn SolverWork) -> Result<()> {
        let extra = candidate_heap_bytes(&candidate) + reason.capacity();
        reserve_selection_entry(&mut self.selection.omitted, extra, work)?;
        self.selection.omitted.push((candidate, reason));
        Ok(())
    }

    /// One plan's values or the Unknown that withholds it. Returns whether
    /// the plan was valued.
    /// One plan's values, one per inventory of the support, or the
    /// Unknown that withholds it. Every cut is classified before deciding
    /// (the support has no known distribution, so one cut never stands for
    /// the whole): at a cut where Keep reaches certified ruin (−∞) and the
    /// plan is finite, B there is +∞ and does not bind the least B; where
    /// the plan is ruined and Keep finite, B is −∞ (the plan is excluded);
    /// where both are ruined, A is undefined (Unknown). The plan's B is the
    /// least over the binding cuts (`least`); when Keep is ruined at every
    /// cut the plan ranks by its own certified lower bound (`finish`).
    /// Returns whether the plan was valued.
    fn push(&mut self, candidate: Candidate, values: Vec<Result<PlanValue>>, work: &mut dyn SolverWork) -> Result<bool> {
        let baseline = candidate.plan.commands.is_empty();
        let ruin = super::economic_value::RUIN;
        let mut cuts: Vec<Option<PlanValue>> = Vec::with_capacity(values.len());
        let mut unknown = None;
        for value in values {
            match value {
                Ok(value) => cuts.push(Some(value)),
                Err(reason) if reason.starts_with(ruin) => cuts.push(None),
                Err(reason) if reason.starts_with("Unknown") => {
                    unknown.get_or_insert(reason);
                    cuts.push(None);
                }
                Err(reason) => return Err(reason),
            }
        }
        if baseline {
            if self.baseline_seen {
                return Err("the baseline is valued twice".into());
            }
            if let Some(reason) = unknown {
                // The baseline's Unknown is the decision's.
                return Err(reason);
            }
            if cuts.is_empty() {
                return Err("the first candidate is not the baseline".into());
            }
            let weights = cuts.iter().flatten().map(|value| value.weights.len()).sum();
            super::inventory::reserve_solver_items::<(usize, f64)>(work, weights)?;
            self.baseline_seen = true;
            self.baseline_ruin = cuts.iter().all(Option::is_none);
            if cuts.iter().all(Option::is_some) {
                self.baseline = cuts.iter().flatten().cloned().collect();
            }
            self.baseline_cuts = cuts;
            // Self-comparison is a zero placeholder. Baseline ruin is typed
            // separately and excluded from ranking, never a nonfinite score.
            let error = 0.0;
            reserve_selection_entry(&mut self.selection.valued, candidate_heap_bytes(&candidate), work)?;
            self.selection.valued.push(Valued { candidate, advantage: 0.0, error });
            return Ok(!self.baseline_ruin);
        }
        if !self.baseline_seen {
            return Err("the first candidate is not the baseline".into());
        }
        if let Some(reason) = unknown {
            // An Unknown plan (its staging or read refused or Unknown) is
            // omitted and the search goes on.
            work.recovered();
            self.omit(candidate, reason, work)?;
            return Ok(false);
        }
        if cuts.len() != self.baseline_cuts.len() {
            return Err("a plan is not valued at every inventory of the support".into());
        }
        let mut bounds = Vec::with_capacity(cuts.len());
        let mut own = None::<(f64, f64)>;
        for (plan, keep) in cuts.iter().zip(&self.baseline_cuts) {
            match (plan, keep) {
                (Some(plan), Some(keep)) => match advantage(plan, keep) {
                    Ok(bound) => bounds.push(bound),
                    Err(reason) => {
                        self.omit(candidate, format!("Unknown: numerically unresolved: {reason}"), work)?;
                        return Ok(false);
                    }
                },
                // B = +∞ at this cut: it does not bind; the plan's own
                // certified lower bound ranks it if no cut binds.
                (Some(plan), None) => {
                    let error = plan.span_error + plan.truncation + plan.rounding + 4.0 * EPS * plan.q.abs();
                    if !(plan.q.is_finite() && error.is_finite()) {
                        self.omit(candidate, "Unknown: numerically unresolved against a ruined baseline".into(), work)?;
                        return Ok(false);
                    }
                    if own.is_none_or(|(q, e)| plan.q - error < q - e) {
                        own = Some((plan.q, error));
                    }
                }
                (None, Some(_)) => {
                    work.recovered();
                    self.omit(candidate, format!("{ruin}the plan reaches certified ruin where Keep is finite"), work)?;
                    return Ok(false);
                }
                (None, None) => {
                    work.recovered();
                    self.omit(candidate, "Unknown: plan and Keep both reach certified ruin; their difference is undefined".into(), work)?;
                    return Ok(false);
                }
            }
        }
        let (advantage, error) = if bounds.is_empty() {
            own.ok_or("a plan has no valuation on the support")?
        } else {
            match least(&bounds) {
                Ok(bounds) => bounds,
                Err(reason) => {
                    self.omit(candidate, format!("Unknown: numerically unresolved: {reason}"), work)?;
                    return Ok(false);
                }
            }
        };
        reserve_selection_entry(&mut self.selection.valued, candidate_heap_bytes(&candidate), work)?;
        self.selection.valued.push(Valued { candidate, advantage, error });
        if !self.baseline_ruin {
            self.incumbent = self.incumbent.max(advantage - error);
        }
        Ok(true)
    }

    fn finish(mut self, search_ended: Option<String>, coverage: Coverage) -> Selection {
        self.selection.choice = if self.baseline_ruin {
            // B = +∞ for every certified finite plan: the largest lower bound.
            self.selection.valued.iter().enumerate().skip(1)
                .filter(|(_, valued)| valued.bound().is_finite())
                .fold(None::<(usize, f64)>, |best, (index, valued)| match best {
                    Some((_, bound)) if bound >= valued.bound() => best,
                    _ => Some((index, valued.bound())),
                })
                .map(|(index, _)| index)
        } else {
            choose(&self.selection.valued)
        };
        self.selection.search_ended = search_ended;
        self.selection.baseline_ruin = self.baseline_ruin;
        self.selection.coverage = coverage;
        self.selection
    }
}

/// Value every legal joint plan at the cut and select (module doc).
/// `previous`: the last committed decision's winner (`Decision::chosen`),
/// visited right after the baseline where still compatible
/// (`previous_plan`); the order only, never the domain.
/// `send_now`: the winner is sent at this cut (the live decision), so the
/// cut's request windows must be readable and bound the plans; a decision
/// on a release's own cut (its refinement comparison) sends nothing and
/// is not bounded by that instant's quota (`visit_staged`).
#[cfg(test)]
pub(crate) fn decide(
    cut: &ControlInputs<'_>,
    law: &DecisionLaw<'_>,
    table: &ReleasedTable,
    previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    send_now: bool,
    work: &mut dyn SolverWork,
) -> Result<Selection> {
    decide_over_support(std::slice::from_ref(cut), law, table, previous, legal, send_now, work)
}

/// `decide` at a cut whose inventory is known only within the support
/// the `cuts` enumerate (one cut per inventory, all else equal): each
/// plan is legal and valued at every one, against the baseline at the
/// same inventory, and keeps the least B (`least`). Every legal lots is
/// valued (module doc); a release's own-cut decision's selections are
/// compared plan by plan across condition partitions
/// (`action_difference_change`).
pub(crate) fn decide_over_support(
    cuts: &[ControlInputs<'_>],
    law: &DecisionLaw<'_>,
    table: &ReleasedTable,
    previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    send_now: bool,
    work: &mut dyn SolverWork,
) -> Result<Selection> {
    let cut = cuts.first().ok_or("a decision needs a cut")?;
    if cuts.iter().any(|other| other.tick_atoms != table.tick_atoms) {
        return Err("Unknown: the released value table uses another tick".into());
    }
    if cuts.iter().any(|other| other.now_ns != cut.now_ns) {
        return Err("the inventories of an unbooked support are cuts of different times".into());
    }
    let reader = table.reader(cut.now_ns)?;
    let mut selector = Selector::new();
    let region_dominated = std::cell::Cell::new(false);
    let pending_dominated = std::cell::Cell::new([false; 2]);
    let (ended, coverage) = visit_staged(cuts, law, Some(table), previous, legal, send_now, work, &region_dominated, &pending_dominated, &mut |plan, stage_cuts, work| {
        match plan.omitted() {
            Ok((candidate, reason)) => {
                selector.omit(candidate, reason, work)?;
                Ok(false)
            }
            Err((candidate, staged)) => {
                if send_now && selector.dominated(&staged, &reader) {
                    return Ok(false);
                }
                let values = staged.iter()
                    .map(|staged| score_published(staged, &reader))
                    .collect::<Vec<_>>();
                let valued = selector.push(candidate, values, work)?;
                if send_now && valued {
                    region_dominated.set(selector.entire_region_dominated(stage_cuts, &reader));
                    pending_dominated.set([0, 1].map(|side| selector.pending_region_dominated(side, stage_cuts, &reader)));
                }
                Ok(valued)
            }
        }
    })?;
    Ok(selector.finish(ended, coverage))
}

/// How far two valuations of the same cut on two condition partitions move
/// the action differences (§4 step 3, "同一比较点估计动作差改善"): the
/// largest |A' − A| over plans valued in both, less both numerical errors;
/// 0 when no difference leaves its errors.
pub(crate) fn action_difference_change(before: &Selection, after: &Selection) -> f64 {
    after.valued.iter().filter_map(|refined| {
        let coarse = before.valued.iter().find(|valued| valued.candidate == refined.candidate)?;
        Some((refined.advantage - coarse.advantage).abs() - refined.error - coarse.error)
    }).fold(0.0, f64::max)
}

/// One solve of the release at the cut on a condition partition: the
/// decision on it, its leaves, and what it cost.
pub(crate) type PartitionSolve = (Result<(Selection, crate::control::condition::ConditionLeaves)>, std::time::Duration);

/// §4 step 3, residual refinement of the condition leaves from `coarse`
/// (the decision, leaves and cost of the first solve). Each round solves
/// every observed-quantile split of the current leaves with the same
/// comparison point (the decision accepted so far) and keeps the split
/// whose action differences move most beyond both numerical errors per
/// second of compute (`action_difference_change` / cost); a round where
/// none moves any ends the refinement. A candidate is solved only while
/// both the time left and the work units left cover three times the last
/// candidate's (it, another, and the final solve of the accepted
/// partition); the first candidate is admitted on the coarse solve's time
/// alone. A candidate whose law or value is Unknown informs nothing; a
/// solve the resources stop ends the refinement: the best candidate this
/// round solved before the stop is still accepted (it was solved in full),
/// and no further round starts. Returns the accepted partition.
pub(crate) fn refine_condition_partition(
    parameters: &crate::joint::hawkes::Parameters,
    coarse: (Selection, crate::control::condition::ConditionLeaves, std::time::Duration),
    solve: &mut dyn FnMut(&crate::control::condition::ConditionPartition, &mut dyn SolverWork) -> PartitionSolve,
    work: &mut dyn SolverWork,
) -> Result<crate::control::condition::ConditionPartition> {
    let (mut selection, mut leaves, mut cost) = coarse;
    // Work units of the last candidate (the coarse solve's are not known
    // here: the first candidate is admitted on time alone).
    let mut units = 0usize;
    let mut stopped = false;
    loop {
        let mut best: Option<(f64, Selection, crate::control::condition::ConditionLeaves)> = None;
        let refused = work.refusals();
        let candidates = match leaves.quantile_splits(parameters, work) {
            Ok(candidates) => candidates,
            Err(_) if work.refused_since(refused) => { work.recovered(); break },
            Err(reason) => return Err(reason),
        };
        for (leaf, axis, threshold) in candidates {
            let Some(left) = work.time_left() else { break };
            // The time and the work units left must each cover three times
            // the last candidate's: it, another, and the final solve.
            if left < cost.saturating_mul(3) || work.remaining() < units.saturating_mul(3) {
                break;
            }
            // The solve cuts the stays into the candidate's boxes once.
            let partition = leaves.split_partition(leaf, axis, threshold)?;
            let began = std::time::Instant::now();
            let before = work.remaining();
            let refused = work.refusals();
            let (solved, _) = solve(&partition, work);
            cost = began.elapsed();
            units = before.saturating_sub(work.remaining());
            let (refined, refined_leaves) = match solved {
                Ok(solved) => solved,
                Err(_) if work.refused_since(refused) => {
                    work.recovered();
                    stopped = true;
                    break;
                }
                Err(_) => continue,
            };
            let gain = action_difference_change(&selection, &refined) / cost.as_secs_f64().max(f64::MIN_POSITIVE);
            if gain > 0.0 && best.as_ref().is_none_or(|(best_gain, ..)| gain > *best_gain) {
                best = Some((gain, refined, refined_leaves));
            }
        }
        let Some((_, refined, refined_leaves)) = best else { break };
        selection = refined;
        leaves = refined_leaves;
        if stopped {
            break;
        }
    }
    Ok(leaves.partition())
}

/// The advantage interval of a valued plan as the decision records it.
pub(crate) fn advantage_interval(valued: &Valued) -> Result<Interval> {
    Interval::new(valued.advantage - valued.error, valued.advantage + valued.error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::generator::tests::base;
    use crate::control::kernel::joint_fill;
    use crate::control::reward::{REQUESTS, ValueVector};
    use std::collections::BTreeSet;

    fn joint(legs: Vec<JointLeg>) -> Candidate {
        let commands = legs.iter().enumerate().map(|(index, leg)| Command {
            id: index as u64 + 1,
            action: match *leg {
                JointLeg::Post { side, price_ticks, lots } => {
                    Action::Post { key: OrderKey { id: index as u64 + 1, generation: 0 }, side, price: price_ticks, lots }
                }
                JointLeg::Cancel { order_id } => Action::Cancel { key: OrderKey { id: order_id, generation: 1 } },
                JointLeg::Amend { order_id, price_ticks, total_lots } => Action::Amend {
                    key: OrderKey { id: order_id, generation: 1 }, new_generation: 2, price: price_ticks, total_lots,
                },
            },
        }).collect();
        Candidate { label_style: CandidateLabelStyle::Action, kind: CandidateKind::Joint { legs }, plan: Plan { commands }, risk_increasing: true }
    }

    fn baseline() -> Candidate {
        Candidate { label_style: CandidateLabelStyle::Wait, kind: CandidateKind::Keep, plan: Plan::default(), risk_increasing: false }
    }

    fn bid(price_ticks: i64) -> JointLeg {
        JointLeg::Post { side: 1, price_ticks, lots: 1 }
    }

    fn ask(price_ticks: i64) -> JointLeg {
        JointLeg::Post { side: -1, price_ticks, lots: 1 }
    }

    fn valued(candidate: Candidate, advantage: f64, error: f64) -> Valued {
        Valued { candidate, advantage, error }
    }

    /// S_a with `requests` sent now and its value read on one row.
    fn staged_read(requests: f64, value: f64, row: usize, span_error: f64) -> (Staged, ValueRead) {
        let mut immediate = ValueVector::zero();
        immediate.resources[REQUESTS] = Interval::point(requests);
        let staged = Staged {
            states: vec![crate::control::pipeline::Branch { state: base(), wealth: Some(Interval::point(1.0)), mass: 1.0 }],
            immediate, error: 0.0,
        };
        (staged, ValueRead { value, weights: vec![(row, 1.0)], span_error, span: 0.01 })
    }

    fn select(plans: Vec<(Candidate, Result<(f64, f64)>)>) -> Result<Selection> {
        let mut selector = Selector::new();
        let mut work = usize::MAX;
        for (row, (candidate, read)) in plans.into_iter().enumerate() {
            let requests = candidate.plan.commands.len() as f64;
            let value = read.and_then(|(value, span_error)| {
                let (staged, read) = staged_read(requests, value, row, span_error);
                score(&staged, read).map(|value| vec![value])
            });
            let value = match value {
                Ok(values) => values.into_iter().map(Ok).collect(),
                Err(reason) => vec![Err(reason)],
            };
            selector.push(candidate, value, &mut work)?;
        }
        Ok(selector.finish(None, Coverage::default()))
    }

    /// §8 numerical counterexample: A = .0030 with ε = .0040 and A = .0020
    /// with ε = .0001: B is computed for both first, and the resolved
    /// positive B wins; the unresolved larger A does not block it.
    #[test]
    fn largest_positive_b_not_largest_a() {
        let plans = [
            valued(baseline(), 0.0, 0.0),
            valued(joint(vec![bid(99)]), 0.0030, 0.0040),
            valued(joint(vec![ask(101)]), 0.0020, 0.0001),
        ];
        assert_eq!(choose(&plans), Some(2));
        // Without a positive B the baseline stands.
        assert_eq!(choose(&plans[..2]), None);
    }

    /// Equal B: the first plan in the enumeration's stable legal order.
    #[test]
    fn ties_keep_the_stable_order() {
        let plans = [
            valued(baseline(), 0.0, 0.0),
            valued(joint(vec![bid(99)]), 0.0020, 0.0001),
            valued(joint(vec![ask(101)]), 0.0020, 0.0001),
            valued(joint(vec![bid(98)]), -0.0010, 0.0001),
        ];
        assert_eq!(choose(&plans), Some(1));
        let nan = [valued(baseline(), 0.0, 0.0), valued(joint(vec![bid(99)]), f64::NAN, 0.0)];
        assert_eq!(choose(&nan), None);
        // The rule alone, with no candidates: the reference reactions'.
        assert_eq!(choose_by_advantage([(0.0030, 0.0040), (0.0020, 0.0001)]), Some(1));
        assert_eq!(choose_by_advantage([(0.0020, 0.0001), (0.0020, 0.0001)]), Some(0));
        assert_eq!(choose_by_advantage([(0.0001, 0.0001), (f64::NAN, 0.0), (-0.001, 0.0)]), None);
        assert_eq!(choose_by_advantage(std::iter::empty()), None);
    }

    /// §8 positive opportunity (X = 100, bid 99.99 / ask 100.01): with
    /// Q − Q(Wait) = .00190, .00105, .00395 for Bid, Ask, Both and
    /// ε = .00005: the production score chooses both sides. Request
    /// counts remain diagnostics.
    #[test]
    fn positive_opportunity_posts_both_sides() {
        let selection = select(vec![
            (baseline(), Ok((0.0, 0.00005))),
            (joint(vec![bid(9999)]), Ok((0.00190, 0.00005))),
            (joint(vec![ask(10001)]), Ok((0.00105, 0.00005))),
            (joint(vec![bid(9999), ask(10001)]), Ok((0.00395, 0.00005))),
        ]).unwrap();
        let advantages: Vec<f64> = selection.valued.iter().map(|plan| plan.advantage).collect();
        for (got, want) in advantages.iter().zip([0.0, 0.00190, 0.00105, 0.00395]) {
            assert!((got - want).abs() < 1e-12, "{got} vs {want}");
        }
        // ‖w_a − w_0‖₁ = 2 on distinct rows: ε = E_V plus the roundoff.
        let error = selection.valued[3].error;
        assert!(error >= 0.00005 && error < 0.00005 + 1e-12);
        assert_eq!(selection.choice, Some(3));
    }

    /// A negative opportunity waits: no plan has a positive B.
    #[test]
    fn negative_opportunity_waits() {
        let selection = select(vec![
            (baseline(), Ok((0.0, 0.00005))),
            (joint(vec![bid(9999)]), Ok((-0.0004, 0.00005))),
            (joint(vec![ask(10001)]), Ok((0.00001, 0.00005))),
            (joint(vec![bid(9999), ask(10001)]), Ok((0.00001, 0.00005))),
        ]).unwrap();
        // Every nonnegative point advantage is below its numerical error.
        assert!(selection.valued.iter().skip(1).all(|plan| plan.bound() <= 0.0));
        assert_eq!(selection.choice, None);
    }

    /// §8 Keep versus re-queueing at the same spread: the requeued order's
    /// continuation is .0011 lower (T = .40, C = −.0008 against .55,
    /// −.0012): Keep is .0011 better and stays.
    #[test]
    fn good_queue_keeps() {
        let keep = Candidate { label_style: CandidateLabelStyle::Keep, ..baseline() };
        let selection = select(vec![
            (keep, Ok((0.0030, 0.00001))),
            (joint(vec![JointLeg::Amend { order_id: 7, price_ticks: 9999, total_lots: 1 }]), Ok((0.0019, 0.00001))),
        ]).unwrap();
        assert!((selection.valued[1].advantage + 0.0011).abs() < 1e-12);
        assert_eq!(selection.choice, None);
    }

    /// An Unknown plan omits only itself: the positive winner stands. The
    /// baseline's Unknown is the decision's and is never replaced by a value.
    #[test]
    fn unrelated_unknown_does_not_block_a_positive_winner() {
        let selection = select(vec![
            (baseline(), Ok((0.0, 0.00001))),
            (joint(vec![bid(9998)]), Err("Unknown: a deeper level has no queue law".into())),
            (joint(vec![ask(10001)]), Ok((0.0010, 0.00001))),
        ]).unwrap();
        assert_eq!(selection.omitted.len(), 1);
        assert_eq!(selection.valued.len(), 2);
        assert_eq!(selection.choice, Some(1));
        let missing = select(vec![
            (baseline(), Err("Unknown: no released row for the baseline".into())),
            (joint(vec![ask(10001)]), Ok((0.0010, 0.00001))),
        ]);
        assert!(missing.is_err());
    }

    /// Unbooked fills: a plan is valued at every inventory of the support
    /// against the baseline there and keeps the least B; its upper end is
    /// the least A + ε. One inventory keeps its own (A, ε).
    #[test]
    fn unbooked_support_takes_the_least_b() {
        let (advantage, error) = least(&[(0.0030, 0.0010), (0.0010, 0.0005)]).unwrap();
        assert!(advantage - error <= 0.0005 && advantage - error > 0.0005 - 1e-15);
        assert!(advantage + error >= 0.0015 && advantage + error < 0.0015 + 1e-15);
        assert_eq!(least(&[(0.0030, 0.0010)]).unwrap(), (0.0030, 0.0010));
        assert!(least(&[]).is_err());
        // Through the selector: the plan valued at both inventories against
        // the baseline at each.
        let at = |requests: f64, value: f64, row: usize| {
            let (staged, read) = staged_read(requests, value, row, 0.00001);
            score(&staged, read).unwrap()
        };
        let mut selector = Selector::new();
        let mut work = usize::MAX;
        selector.push(baseline(), vec![Ok(at(0.0, 0.0, 0)), Ok(at(0.0, 0.0010, 1))], &mut work).unwrap();
        selector.push(joint(vec![bid(9999)]), vec![Ok(at(1.0, 0.0031, 2)), Ok(at(1.0, 0.0021, 3))], &mut work).unwrap();
        assert!(selector.push(joint(vec![ask(10001)]), vec![Ok(at(1.0, 0.0031, 2))], &mut work).is_err());
        let selection = selector.finish(None, Coverage::default());
        // A = .0031 at the first inventory and .0011 at the second.
        assert!((selection.valued[1].bound() - (0.0011 - 0.00001)).abs() < 1e-12);
        assert_eq!(selection.choice, Some(1));
    }

    /// Support classified per inventory: Keep ruined at one inventory and
    /// finite at the other; a plan finite at both is bounded only by the
    /// finite inventory; a plan ruined where Keep is finite is excluded;
    /// a plan ruined where Keep is ruined is Unknown.
    #[test]
    fn ruin_is_classified_per_inventory_of_the_support() {
        let at = |requests: f64, value: f64, row: usize| {
            let (staged, read) = staged_read(requests, value, row, 0.00001);
            score(&staged, read).unwrap()
        };
        let ruin = || Err(format!("{}test", crate::control::economic_value::RUIN));
        let mut selector = Selector::new();
        let mut work = usize::MAX;
        selector.push(baseline(), vec![ruin(), Ok(at(0.0, 0.0010, 1))], &mut work).unwrap();
        assert!(!selector.baseline_ruin);
        assert!(selector.push(joint(vec![bid(9999)]), vec![Ok(at(1.0, 0.5, 2)), Ok(at(1.0, 0.0021, 3))], &mut work).unwrap());
        assert!(!selector.push(joint(vec![ask(10001)]), vec![Ok(at(1.0, 0.5, 2)), ruin()], &mut work).unwrap());
        assert!(!selector.push(joint(vec![bid(9998)]), vec![ruin(), Ok(at(1.0, 0.9, 3))], &mut work).unwrap());
        let selection = selector.finish(None, Coverage::default());
        assert_eq!(selection.valued.len(), 2);
        // B from the finite inventory alone: .0021 − .0010 − errors.
        assert!((selection.valued[1].advantage - 0.0011).abs() < 1e-12);
        assert_eq!(selection.choice, Some(1));
        assert!(selection.omitted.iter().any(|(_, reason)| reason.starts_with(crate::control::economic_value::RUIN)));
        assert!(selection.omitted.iter().any(|(_, reason)| reason.contains("both reach certified ruin")));
    }

    /// Keep ruined at every inventory: plans rank by their own certified
    /// lower bound; the baseline itself never wins.
    #[test]
    fn a_ruined_keep_everywhere_takes_the_best_certified_finite_plan() {
        let at = |requests: f64, value: f64, row: usize| {
            let (staged, read) = staged_read(requests, value, row, 0.00001);
            score(&staged, read).unwrap()
        };
        let ruin = || Err(format!("{}test", crate::control::economic_value::RUIN));
        let mut selector = Selector::new();
        let mut work = usize::MAX;
        assert!(!selector.push(baseline(), vec![ruin()], &mut work).unwrap());
        selector.push(joint(vec![bid(9999)]), vec![Ok(at(1.0, -0.2, 2))], &mut work).unwrap();
        selector.push(joint(vec![ask(10001)]), vec![Ok(at(1.0, -0.1, 3))], &mut work).unwrap();
        let selection = selector.finish(None, Coverage::default());
        assert!(selection.baseline_ruin);
        assert_eq!(selection.choice, Some(2));
        for entry in &selection.valued {
            advantage_interval(entry).unwrap();
        }
    }

    /// A test size rule: the venue minimum grows to 2 lots at prices ≥ 102
    /// and the mandate admits 3 Post lots per side.
    struct Sizes;
    impl SizeRule for Sizes {
        fn sizes(&self, _: usize, price_ticks: i64, amend: bool) -> Result<(u64, u64)> {
            let least = if price_ticks >= 102 { 2 } else { 1 };
            Ok((least, if amend { u64::MAX } else { 3 }))
        }
    }

    type Leg = (usize, &'static str, i64, u64);

    fn leg(observed: &Observable, change: &Change) -> Leg {
        let Change::Send { side, command } = change else { panic!("not a send") };
        let order = command.replacement.map_or((0, 0), |order| (order.price_ticks, order.lots));
        let kind = match command.kind {
            joint_fill::CommandKind::Post => "post",
            joint_fill::CommandKind::Cancel => "cancel",
            joint_fill::CommandKind::Amend { .. } => "amend",
            joint_fill::CommandKind::Reduce => "reduce",
        };
        assert!(kind != "cancel" || observed.orders[*side].is_some());
        (*side, kind, order.0, order.1)
    }

    /// The independent exhaustive domain: every price on the grid and
    /// every size, filtered by the definition (passive at or inside the
    /// best, sizes of the venue/mandate rule within the inventory room,
    /// Cancel or Amend of a working order, Post on an empty side, pairs
    /// that do not cross).
    fn exhaustive(observed: &Observable, maximum: i64) -> BTreeSet<Vec<Leg>> {
        let [best_bid, best_ask] = observed.economic_bbo_atoms.unwrap();
        let side_plans = |side: usize| -> Vec<Leg> {
            let mut out = Vec::new();
            let working = observed.orders[side].is_some();
            if working {
                out.push((side, "cancel", 0, 0));
            }
            let room = if side == 0 { maximum - observed.inventory } else { maximum + observed.inventory };
            for price in 1..=200i64 {
                let passive = if side == 0 { (best_bid..best_ask).contains(&price) } else { price > best_bid && price <= best_ask };
                if !passive {
                    continue;
                }
                let (least, most) = Sizes.sizes(side, price, working).unwrap();
                for lots in 1..=50u64 {
                    if lots >= least && lots <= most && lots as i64 <= room {
                        out.push((side, if working { "amend" } else { "post" }, price, lots));
                    }
                }
            }
            out
        };
        let (bids, asks) = (side_plans(0), side_plans(1));
        let mut plans = BTreeSet::new();
        plans.insert(Vec::new());
        for plan in bids.iter().chain(&asks) {
            plans.insert(vec![*plan]);
        }
        for b in &bids {
            for a in &asks {
                if b.1 == "cancel" || a.1 == "cancel" || b.2 < a.2 {
                    plans.insert(vec![*b, *a]);
                }
            }
        }
        plans
    }

    fn enumerated(observed: &Observable, domain: &Domain<'_>) -> (Vec<Vec<Leg>>, u128) {
        let mut work = usize::MAX;
        let candidates = CandidateDomain::of(observed, domain, 1, &Sizes, &mut work).unwrap();
        let mut plans = Vec::new();
        candidates.for_each(&mut work, &mut |plan, _| {
            let changes = materialize(observed, plan, 1)?;
            plans.push(changes.iter().map(|change| leg(observed, change)).collect());
            Ok(())
        }).unwrap();
        (plans, candidates.count())
    }

    /// §8: the direct enumeration equals an independent exhaustive one,
    /// visits each plan once with the baseline first, and its count is
    /// the domain's.
    #[test]
    fn direct_enumeration_matches_exhaustive() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        state.core.inventory = 1;
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None, sizes: &crate::control::reference::LotGrid };
        for working_bid in [false, true] {
            if working_bid {
                state.core.orders[0] = Some(joint_fill::Order {
                    key: OrderKey { id: 9, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 1,
                });
            }
            let observed = Observable::of(&state);
            let (plans, count) = enumerated(&observed, &domain);
            assert_eq!(plans.first(), Some(&Vec::new()));
            let unique: BTreeSet<_> = plans.iter().cloned().collect();
            assert_eq!(unique.len(), plans.len(), "a plan is visited twice");
            assert_eq!(unique, exhaustive(&observed, 3));
            assert_eq!(count, plans.len() as u128);
        }
    }

    /// §6.1 "incumbent/known opportunity first": a known pair is visited
    /// right after the baseline and not again; the domain is unchanged. A
    /// known plan outside the domain changes nothing.
    #[test]
    fn known_opportunity_first() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let observed = Observable::of(&state);
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None, sizes: &crate::control::reference::LotGrid };
        let mut work = usize::MAX;
        let candidates = CandidateDomain::of(&observed, &domain, 1, &Sizes, &mut work).unwrap();
        let visit = |known: &[RelativeCommand]| {
            let mut plans: Vec<Vec<RelativeCommand>> = Vec::new();
            let mut budget = usize::MAX;
            candidates.for_each_from(&[known], &mut budget, &mut |plan, _| {
                plans.push(plan.to_vec());
                Ok(())
            }).unwrap();
            plans
        };
        let plain = visit(&[]);
        let known = [
            RelativeCommand::Post { side: 0, improve_ticks: 1, lots: 1 },
            RelativeCommand::Post { side: 1, improve_ticks: 1, lots: 3 },
        ];
        let first = visit(&known);
        assert_eq!(first[1], known.to_vec());
        assert_eq!(first.len(), plain.len());
        assert_eq!(first.iter().cloned().collect::<BTreeSet<_>>(), plain.iter().cloned().collect::<BTreeSet<_>>());
        // Outside the domain (4 lots exceed the mandate's 3): the plain order.
        let outside = [RelativeCommand::Post { side: 1, improve_ticks: 0, lots: 4 }];
        assert_eq!(visit(&outside), plain);
        // Crossing prices (bid 103, ask 101) are not a plan.
        let crossing = [
            RelativeCommand::Post { side: 0, improve_ticks: 3, lots: 1 },
            RelativeCommand::Post { side: 1, improve_ticks: 3, lots: 1 },
        ];
        assert_eq!(visit(&crossing), plain);
    }

    /// R4 A3 "仍相容上一赢家与参考计划优先": the previous winner, still in
    /// the domain, is visited right after the baseline and before the
    /// reference plan, each once; the domain is unchanged. The Core winner
    /// maps back to its relative plan at this observation; an Amend in
    /// effect keeps, and a leg on an order no longer working drops it.
    #[test]
    fn previous_winner_first() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let observed = Observable::of(&state);
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None, sizes: &crate::control::reference::LotGrid };
        let mut work = usize::MAX;
        let candidates = CandidateDomain::of(&observed, &domain, 1, &Sizes, &mut work).unwrap();
        let visit = |prior: &[&[RelativeCommand]]| {
            let mut plans: Vec<Vec<RelativeCommand>> = Vec::new();
            let mut budget = usize::MAX;
            candidates.for_each_from(prior, &mut budget, &mut |plan, _| {
                plans.push(plan.to_vec());
                Ok(())
            }).unwrap();
            plans
        };
        let plain = visit(&[]);
        // The winner of the last decision: a bid Post at 102 for 2 lots.
        let winner = joint(vec![JointLeg::Post { side: 1, price_ticks: 102, lots: 2 }]);
        let previous = previous_plan(&observed, [0, 0], &winner, 1).unwrap();
        assert_eq!(previous, vec![RelativeCommand::Post { side: 0, improve_ticks: 2, lots: 2 }]);
        let reference = [
            RelativeCommand::Post { side: 0, improve_ticks: 1, lots: 1 },
            RelativeCommand::Post { side: 1, improve_ticks: 1, lots: 3 },
        ];
        let ordered = visit(&[&previous, &reference]);
        assert!(ordered[0].is_empty());
        assert_eq!(ordered[1], previous);
        assert_eq!(ordered[2], reference.to_vec());
        assert_eq!(ordered.len(), plain.len());
        assert_eq!(ordered.iter().cloned().collect::<BTreeSet<_>>(), plain.iter().cloned().collect::<BTreeSet<_>>());
        // A winner the domain no longer holds (1 lot under the 2-lot venue
        // minimum at 102) leaves the reference plan first.
        let stale = [RelativeCommand::Post { side: 0, improve_ticks: 2, lots: 1 }];
        assert_eq!(visit(&[&stale, &reference])[1], reference.to_vec());
        // With a working bid (order 9 at 101, 1 lot left): an Amend already
        // in effect keeps; one to another price maps to the relative Amend;
        // a Cancel of an order not working here maps to nothing.
        state.core.orders[0] = Some(joint_fill::Order {
            key: OrderKey { id: 9, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 1,
        });
        let working = Observable::of(&state);
        let in_effect = joint(vec![JointLeg::Amend { order_id: 9, price_ticks: 101, total_lots: 1 }]);
        assert_eq!(previous_plan(&working, [0, 0], &in_effect, 1), None);
        let moved = joint(vec![JointLeg::Amend { order_id: 9, price_ticks: 102, total_lots: 3 }]);
        assert_eq!(previous_plan(&working, [1, 0], &moved, 1),
            Some(vec![RelativeCommand::Amend { side: 0, improve_ticks: 2, lots: 2 }]));
        let gone = joint(vec![JointLeg::Cancel { order_id: 7 }]);
        assert_eq!(previous_plan(&working, [0, 0], &gone, 1), None);
    }

    /// The priority search, with a previous winner and a reference plan
    /// first, visits exactly the independent brute-force domain
    /// (`exhaustive`: Keep/Wait, every one-sided command of each side, and
    /// every pair of one bid and one ask command whose prices do not
    /// cross), item by item, each plan once, its count the domain's; with
    /// and without a working order, at several inventories.
    #[test]
    fn priority_search_matches_brute_force() {
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None, sizes: &crate::control::reference::LotGrid };
        for inventory in [-2i64, 0, 1] {
            for working_bid in [false, true] {
                let mut state = base();
                state.core.economic_bbo_atoms = Some([100, 104]);
                state.core.inventory = inventory;
                if working_bid {
                    state.core.orders[0] = Some(joint_fill::Order {
                        key: OrderKey { id: 9, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 1,
                    });
                }
                let observed = Observable::of(&state);
                let mut work = usize::MAX;
                let candidates = CandidateDomain::of(&observed, &domain, 1, &Sizes, &mut work).unwrap();
                let (previous, reference) = if working_bid {
                    (vec![RelativeCommand::Amend { side: 0, improve_ticks: 2, lots: 2 }],
                     vec![RelativeCommand::Cancel { side: 0 }, RelativeCommand::Post { side: 1, improve_ticks: 0, lots: 2 }])
                } else {
                    (vec![RelativeCommand::Post { side: 0, improve_ticks: 1, lots: 1 }],
                     vec![RelativeCommand::Post { side: 0, improve_ticks: 0, lots: 1 }, RelativeCommand::Post { side: 1, improve_ticks: 1, lots: 2 }])
                };
                let mut plans: Vec<Vec<Leg>> = Vec::new();
                let mut budget = usize::MAX;
                candidates.for_each_from(&[&previous, &reference], &mut budget, &mut |plan, _| {
                    let changes = materialize(&observed, plan, 1)?;
                    plans.push(changes.iter().map(|change| leg(&observed, change)).collect());
                    Ok(())
                }).unwrap();
                assert_eq!(plans.first(), Some(&Vec::new()));
                let expected = exhaustive(&observed, 3);
                let visited: BTreeSet<_> = plans.iter().cloned().collect();
                assert_eq!(visited.len(), plans.len(), "a plan is visited twice");
                for plan in &expected {
                    assert!(visited.contains(plan), "not visited: {plan:?}");
                }
                for plan in &visited {
                    assert!(expected.contains(plan), "outside the domain: {plan:?}");
                }
                assert_eq!(candidates.count(), plans.len() as u128);
            }
        }
    }

    /// R4 A3 "避免先遍历全单侧数量才开始双侧": a budget for a few plans
    /// reaches one-sided plans of both sides and two-sided plans, the
    /// first shell being the best's least sizes on each side and their
    /// pair; the plans reached before the budget ends are kept.
    #[test]
    fn budget_truncation_reaches_one_and_two_sided_plans() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let observed = Observable::of(&state);
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None, sizes: &crate::control::reference::LotGrid };
        let mut work = usize::MAX;
        let candidates = CandidateDomain::of(&observed, &domain, 1, &Sizes, &mut work).unwrap();
        let mut budget = 8usize;
        let mut plans: Vec<Vec<RelativeCommand>> = Vec::new();
        let ended = candidates.for_each(&mut budget, &mut |plan, _| {
            plans.push(plan.to_vec());
            Ok(())
        });
        assert!(ended.is_err(), "the budget ends the search");
        assert_eq!(plans.len(), 8);
        let post = |side, improve_ticks, lots| RelativeCommand::Post { side, improve_ticks, lots };
        assert_eq!(plans[1], vec![post(0, 0, 1)]);
        assert_eq!(plans[2], vec![post(1, 0, 2)]);
        assert_eq!(plans[3], vec![post(0, 0, 1), post(1, 0, 2)]);
        let one_sided = |side: usize| plans.iter().filter(|plan| plan.len() == 1 && plan[0].side() == side).count();
        let two_sided = plans.iter().filter(|plan| plan.len() == 2).count();
        assert!(one_sided(0) >= 2 && one_sided(1) >= 2);
        assert!(two_sided >= 3, "two-sided plans are reached before every one-sided size");
        // The one-sided plans of the domain outnumber the budget: the old
        // order (all one-sided first) would have reached no pair.
        assert!(candidates.sides[0].count() + candidates.sides[1].count() > 7);
    }

    /// A work budget with a deadline far away and unbounded units; a solve
    /// that runs out of resources records it here (`refuse`).
    struct Timed(super::super::inventory::Refusals);
    impl SolverWork for Timed {
        fn remaining(&self) -> usize { usize::MAX }
        fn charge(&mut self, _: usize) -> Result<()> { Ok(()) }
        fn reserve(&mut self, _: usize) -> Result<()> { Ok(()) }
        fn time_left(&self) -> Option<std::time::Duration> { Some(std::time::Duration::from_secs(3600)) }
        fn refusals(&self) -> super::super::inventory::Refusals { self.0 }
        fn refuse(&mut self, refusal: super::super::inventory::ResourceRefusal) {
            self.0.count += 1;
            self.0.last = Some(refusal);
        }
        fn recovered(&mut self) { self.0.handled = self.0.count; }
    }

    /// A candidate solve the resources stop ends the refinement at once with
    /// the partition accepted so far (no further candidate is solved); an
    /// Unknown candidate only informs nothing and the next is tried.
    #[test]
    fn refinement_stops_when_a_candidate_solve_runs_out_of_resources() {
        use crate::control::condition::{ConditionLeaves, ConditionStay, tests::law};
        let law = law(0.5);
        let stays: Vec<ConditionStay> = [0.1, 0.2, 0.3, 1.2, 1.6].into_iter()
            .map(|h| ConditionStay { memory: vec![vec![h]], features: crate::control::model::MarketFeature::test_values(), seconds: 1e-3, events: Vec::new() })
            .collect();
        let leaves = ConditionLeaves::coarse(&law, stays).unwrap();
        let coarse = leaves.partition();
        for (exhausted, solved_expected) in [(true, 1), (false, 4)] {
            let mut calls = 0;
            let partition = refine_condition_partition(
                &law, (Selection::default(), leaves.clone(), std::time::Duration::ZERO),
                &mut |_, work| {
                    calls += 1;
                    if calls == 1 && exhausted {
                        work.refuse(super::super::inventory::ResourceRefusal::Work);
                    }
                    (Err("Unknown: no law here".to_string()), std::time::Duration::ZERO)
                },
                &mut Timed(Default::default()),
            ).unwrap();
            assert_eq!(partition, coarse);
            assert_eq!(calls, solved_expected, "{exhausted}");
        }
    }

    /// A first candidate that moves the action difference is solved in
    /// full; the second runs out of resources: the refinement accepts the
    /// first and stops, without another round (two solves in all).
    #[test]
    fn refinement_accepts_what_it_solved_then_stops_at_the_resource_limit() {
        use crate::control::condition::{ConditionLeaves, ConditionStay, tests::law};
        let law = law(0.5);
        let stays: Vec<ConditionStay> = [0.1, 0.2, 0.3, 1.2, 1.6].into_iter()
            .map(|h| ConditionStay { memory: vec![vec![h]], features: crate::control::model::MarketFeature::test_values(), seconds: 1e-3, events: Vec::new() })
            .collect();
        let leaves = ConditionLeaves::coarse(&law, stays).unwrap();
        let candidate = Candidate {
            label_style: CandidateLabelStyle::Wait, kind: CandidateKind::Keep, plan: Default::default(), risk_increasing: false,
        };
        let valued = |advantage: f64| Selection {
            valued: vec![Valued { candidate: candidate.clone(), advantage, error: 0.0 }], ..Selection::default()
        };
        let first = leaves.quantile_splits(&law, &mut usize::MAX.clone()).unwrap()[0];
        let accepted = leaves.split_partition(first.0, first.1, first.2).unwrap();
        let mut calls = 0;
        let partition = refine_condition_partition(
            &law, (valued(0.0), leaves.clone(), std::time::Duration::ZERO),
            &mut |partition, work| {
                calls += 1;
                if calls == 1 {
                    let refined = leaves.with_partition(&law, partition, work);
                    (refined.map(|refined| (valued(1.0), refined)), std::time::Duration::ZERO)
                } else {
                    work.refuse(super::super::inventory::ResourceRefusal::Work);
                    (Err("solver resource exhausted: test".to_string()), std::time::Duration::ZERO)
                }
            },
            &mut Timed(Default::default()),
        ).unwrap();
        assert_eq!(calls, 2);
        assert_eq!(partition, accepted);
    }
}
