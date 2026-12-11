//! The one value release (final design §5; #407 A2): the reference π, its
//! ordinary rows from the cut to T, the switch to the authorized disposal
//! at T, the disposal's own value G until settled, and Regular Funding
//! calendar jumps, propagated by the one centered uniformization
//! (`value::evaluate`) into one published table that every decision reads.
//!
//! Chain, built backward in time:
//!
//!   1. ordinary rows under π from the decision exposure (`build_rows`);
//!   2. switch at T: every ordinary row's canonical state takes the
//!      disposal reaction (`release::Switch`), whose states are the
//!      disposal rows' exposure; disposal rows under `DisposalPolicy`;
//!   3. G at T_g: log-wealth closeout certificates (`terminal::covered_closeout`);
//!   4. disposal from T_g back to T with the Funding settlements in
//!      (T, T_g] as calendar jumps;
//!   5. the switch jump at T, then the ordinary rows from T back to the
//!      cut with the settlements in (now, T], on a node grid whose spacing
//!      keeps the interpolation error within its share of the budget.
//!
//! Policy improvement (§5.3) is proved, not assumed: π' takes, at every
//! observation the rows reach, the legal relative plan of largest
//! flux-weighted Q = score(requests) + V(successor) at the decision node;
//! it is accepted only if, at every node of every ordinary piece, the
//! improvement residual ρ = b' − b + (L' − L)V (with the node and
//! interpolation errors) is nonnegative, every Funding jump's reward does
//! not fall, and every switch value r + wᵀG does not fall. Then
//! δV' = L'δV + ρ with δV(0) ≥ 0 gives V^π' ≥ V^π on every row at every
//! time. A proposal whose residual is not nonnegative everywhere is kept
//! only if the full re-evaluation (`full_improvement`) shows, at the
//! band's start, a meaningful improvement and no degradation beyond the
//! numerical error; otherwise π is kept.
//!
//! Seed order (§5.3): observations holding inventory (passive exits,
//! Keep/Cancel/Amend) first, the reference re-evaluated, then flat ones
//! (Post, both sides); an accepted entry restarts the order. When no
//! single proved step is left, the paired proposal — the best exits,
//! re-evaluated, then the best entries under that value — is judged as a
//! whole by the full re-evaluation (a first leg that loses can belong to a
//! complete turnover that gains).

use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items};
use super::kernel::generator::{
    EventLaw, JointMark, JointRows, ModelState, Observable, ReactivePolicy, Representatives,
    RowEconomics, RowStatus, build_rows, mark_successor,
};
use super::kernel::joint_fill::Change;
use super::reference::{DecisionKey, Domain, ReferencePolicy, RelativeCommand, for_each_candidate, materialize};
use super::release::{DisposalPolicy, Switch, funding_jump_for_representatives};
#[cfg(test)]
use super::release::funding_jump;
use super::value::{
    CalendarJump, CenteredValues, NodeValue, Segment, calendar_jump, improvement_residual,
    interpolation_span_error,
};
use crate::Result;
use std::cell::RefCell;
use std::collections::BTreeMap;

const EPS: f64 = f64::EPSILON;

/// A Regular Funding settlement inside the release horizon: the latest
/// Core time of its official window, the window's width, and the rate
/// support it settles at. The jump is applied at the window's end; the
/// settlement may happen anywhere in it, which moves the value by at most
/// P(an event in the window)·span(cash) ≤ Λ·width·2·max|cash|, carried in
/// the enclosure.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FundingSettlement {
    pub at_ns: u64,
    pub window_ns: u64,
    /// The support of the settled rate.
    pub rate: Interval,
    /// Its conditional mean (inside `rate`): the value the model jumps by.
    pub point_rate: f64,
}

pub(crate) struct ReleaseInputs<'a> {
    pub law: &'a dyn EventLaw,
    pub economics: &'a RowEconomics<'a>,
    /// The disposal's economics: the same, with the taker schedule its
    /// reduce-only market reduction pays.
    pub disposal_economics: &'a RowEconomics<'a>,
    pub contract: &'a crate::contracts::Contract,
    /// The decision exposure: the post-submission states of the decisions
    /// this release serves, with their weights.
    pub exposure: &'a [(ModelState, f64)],
    /// The resource that ended the exposure's enumeration before every
    /// legal plan was visited (`decide::Exposure::ended`): the plans not
    /// visited seed no row.
    pub exposure_ended: Option<&'a str>,
    pub now_ns: u64,
    /// T: ordinary operation stops.
    pub operating_end_ns: u64,
    /// T_g: the disposal solve's cutoff (≥ T).
    pub cutoff_ns: u64,
    /// Ascending; those in (now, T_g] are applied.
    pub funding: &'a [FundingSettlement],
    /// Span budget of the published value.
    pub budget: f64,
    /// The legal relative domain of the reference's reactions.
    pub domain: Domain<'a>,
    /// The depth queue law of `law` (`ProductionLaw::queue`): the deep
    /// levels of the reference's reactions on model states
    /// (`Domain::depth_in_model`).
    pub depth_law: Option<&'a super::model::QueueRemovalLaw>,
    /// The reference to start from (the previous release's, or Keep).
    pub reference: ReferencePolicy,
}

/// Values of one row set at one time under the midpoint rewards, the span
/// bound on their numerical error, and the span bound on the difference
/// to any reward inside the model's enclosures (fee rounding, Funding
/// rate support): the model's own width, kept apart from ε_num.
#[derive(Clone, Debug)]
struct Terminal {
    values: Vec<f64>,
    available: Vec<bool>,
    span_error: f64,
    enclosure: f64,
}

impl Terminal {
    fn centered(&self) -> CenteredValues {
        CenteredValues {
            available: self.available.clone(),
            nodes: vec![NodeValue {
                seconds: 0.0, values: self.values.clone(), span_error: self.span_error,
            }],
            reduction: super::value::ReductionOutcome::Refused(super::value::ReductionRefusal::NotApplicable),
            mixing: super::value::Mixing::EXACT,
        }
    }

    fn of_node(values: &CenteredValues, node: usize, enclosure: f64) -> Self {
        let node = &values.nodes[node];
        Self { values: node.values.clone(), available: values.available.clone(), span_error: node.span_error, enclosure }
    }
}

/// The rows with every reward at its midpoint: the model the values solve.
fn midpoint(rows: &JointRows) -> JointRows {
    let mut mid = rows.clone();
    mid.project_final_exit_frontier();
    for reward in &mut mid.reward {
        if reward.lower.is_finite() && reward.upper.is_finite() {
            *reward = Interval::point(reward.midpoint());
        }
    }
    mid
}

/// A jump's midpoint rewards and twice their largest half-width.
fn midpoint_jump(reward: &[Interval]) -> (Vec<Interval>, f64) {
    let mut width = 0.0_f64;
    let mid = reward.iter().map(|reward| {
        if reward.lower.is_finite() && reward.upper.is_finite() {
            width = width.max(reward.width());
            Interval::point(reward.midpoint())
        } else {
            *reward
        }
    }).collect();
    (mid, width)
}

/// One ordinary piece between calendar boundaries: [start, end), its
/// values at remaining seconds 0, h, 2h, …, (end − start) inside the
/// piece, and the interpolation error between neighbouring nodes.
#[derive(Clone, Debug)]
pub(crate) struct PublishedPiece {
    pub start_ns: u64,
    pub end_ns: u64,
    pub values: CenteredValues,
    pub interpolation_error: f64,
    /// Span bound of the reward enclosures' effect anywhere in the piece.
    pub enclosure: f64,
    /// The piece's own reward term of that enclosure.
    pub reward: EnclosureTerm,
    /// Sparse work its value solve took (the cap of its forward dual).
    pub solve_work: usize,
}

/// The published release: the ordinary representation, its rows and
/// reference, and the values every decision reads.
#[derive(Clone, Debug)]
pub(crate) struct PublishedValue {
    pub representatives: Representatives,
    /// Policy bands ascending in time, each with its rows.
    pub bands: Vec<Band>,
    /// Descending in time: the first piece ends at T.
    pub pieces: Vec<PublishedPiece>,
    pub operating_end_ns: u64,
    /// Accepted improvement rounds.
    pub improvements: usize,
    /// The reference proposals' weights on the final evaluation (§5.3),
    /// when they were computed.
    pub proposal_weights: Option<ProposalWeights>,
    /// The disposal's reward term of the enclosure the ordinary terminal
    /// carries from T_g.
    pub disposal_reward: Option<EnclosureTerm>,
    /// `ReleaseInputs::exposure_ended`.
    exposure_ended: Option<String>,
    /// The errors this build reached, by budget source (`refine`).
    pub(crate) errors: ErrorReading,
}

/// How the reference proposals were weighed (§5.3, maintainer 12-09):
/// bands with actual arrival-flux weights, bands that fell back to the
/// conditional point law (the forward law did not complete within its
/// cap), and the largest L1 occupancy error of a weighed band (seconds ×
/// probability; weights rank proposals only and never enter ε_num).
/// Journaled with the release for the live measurement (A4).
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalWeights {
    pub bands: usize,
    pub fallback_bands: usize,
    pub occupancy_error: f64,
}

impl ProposalWeights {
    fn of(weights: &[Option<(Vec<f64>, f64)>]) -> Self {
        let fallback_bands = weights.iter().filter(|band| band.is_none()).count();
        let occupancy_error = weights.iter().flatten().map(|(_, error)| *error).fold(0.0_f64, f64::max);
        Self { bands: weights.len(), fallback_bands, occupancy_error }
    }

    fn validate(&self) -> Result<()> {
        if self.fallback_bands > self.bands || !(self.occupancy_error.is_finite() && self.occupancy_error >= 0.0) {
            return Err("invalid proposal weights record".into());
        }
        Ok(())
    }
}

use super::inventory::{string_heap, vec_heap};

/// One value read: Σ_j w_j V_j and the weights (for the action
/// difference error), with the span bound of the values read.
#[derive(Clone, Debug)]
pub(crate) struct ValueRead {
    pub value: f64,
    pub weights: Vec<(usize, f64)>,
    pub span_error: f64,
    /// Span of the values over the available rows at the nodes read
    /// (USDC). A compressed or unresolved state law moves the read by at
    /// most (L1 probability error)·span/2 (maintainer 12-09): the L1 error
    /// is dimensionless and kept apart from the value's span error; an
    /// unresolved mass e renormalized away is an L1 error of 2e, so e·span.
    /// Counted once in ε_num, by the reader of the plan's law.
    pub span: f64,
}

impl PublishedValue {
    /// The published table: what decisions read and the WAL records.
    pub(crate) fn table(
        &self, tick_atoms: i64,
        condition_partition: &super::condition::ConditionPartition,
        command_phases: [Result<super::kernel::phases::PhaseLaw>; 3],
    ) -> Result<ReleasedTable> {
        let rows: Vec<ModelState> = self.representatives.nodes.iter().map(|node| node.state).collect();
        let mut rows_by_state: Vec<usize> = (0..rows.len()).collect();
        rows_by_state.sort_unstable_by_key(|&row| rows[row]);
        let table = ReleasedTable {
            tick_atoms,
            operating_end_ns: self.operating_end_ns,
            improvements: self.improvements,
            proposal_weights: self.proposal_weights,
            disposal_reward: self.disposal_reward,
            condition_partition: condition_partition.clone(),
            command_phases,
            reference: self.bands.first()
                .map(|band| band.policy.decisions.iter().map(|(key, plan)| (*key, plan.clone())).collect())
                .unwrap_or_default(),
            rows,
            rows_by_state,
            exposure_ended: self.exposure_ended.clone(),
            pieces: self.pieces.iter().map(|piece| ReleasedPiece {
                start_ns: piece.start_ns,
                end_ns: piece.end_ns,
                available: piece.values.available.clone(),
                ruin_at_end: ruin_rows(piece.values.nodes.iter().find(|node| node.seconds == 0.0)),
                ruin_before_end: ruin_rows(piece.values.nodes.iter().find(|node| node.seconds > 0.0)),
                nodes: piece.values.nodes.iter().map(|node| ReleasedNode {
                    seconds: node.seconds,
                    values: node.values.iter().zip(&piece.values.available)
                        .map(|(value, available)| if *available { *value } else { 0.0 }).collect(),
                    span_error: node.span_error,
                }).collect(),
                interpolation_error: piece.interpolation_error,
                enclosure: piece.enclosure,
                reward: piece.reward,
                reduction: piece.values.reduction.clone(),
                solve_work: u64::try_from(piece.solve_work).unwrap_or(u64::MAX),
                mixing: piece.values.mixing,
            }).collect(),
        };
        table.validate()?;
        Ok(table)
    }
}

/// One released row at a time (`ReleasedTable::row_values`): its
/// responsibility class (market condition leaf, inventory in lots, a
/// working order and a command in flight per side), its centered value
/// (dimensionless log-wealth growth) and the span error of the read.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReleasedRowValue {
    pub row: usize,
    pub condition: usize,
    pub inventory: i64,
    pub working: [bool; 2],
    pub in_flight: [bool; 2],
    pub value: f64,
    pub span_error: f64,
}

/// The released value table (§5 "one value release"): the canonical states
/// of its rows, their index by state, and, per ordinary piece, the centered
/// values at its nodes. It is the only value a decision reads, and it is
/// journaled with the control publication.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasedTable {
    pub(crate) tick_atoms: i64,
    pub(crate) operating_end_ns: u64,
    pub(crate) improvements: usize,
    /// How the release's reference proposals were weighed (§5.3).
    pub(crate) proposal_weights: Option<ProposalWeights>,
    /// The disposal's reward term of the enclosure carried from T_g.
    pub(crate) disposal_reward: Option<EnclosureTerm>,
    /// The proved reference policy in force from the release's start (its
    /// first band): where the next release of the same model starts
    /// (`ReleaseInputs::reference`). Decision keys in relative ticks.
    pub(crate) reference: Vec<(super::reference::DecisionKey, Vec<super::reference::RelativeCommand>)>,
    /// The market condition leaves the release valued on (§4 residual
    /// refinement): decision keys and class keys name these leaves, and
    /// every decision reading the table projects onto them.
    pub(crate) condition_partition: super::condition::ConditionPartition,
    pub(crate) command_phases: [Result<super::kernel::phases::PhaseLaw>; 3],
    /// The canonical state of each row (`ModelState::canonical`): a row is
    /// that state, exactly.
    pub(crate) rows: Vec<ModelState>,
    /// The rows ascending by state: a state's row by binary search.
    pub(crate) rows_by_state: Vec<usize>,
    /// The resource that ended the decision exposure's enumeration before
    /// every legal plan was visited: those plans' states have no row, and a
    /// decision reading one omits the plan as Unknown.
    pub(crate) exposure_ended: Option<String>,
    /// Descending in time: the first piece ends at T.
    pub(crate) pieces: Vec<ReleasedPiece>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedPiece {
    pub start_ns: u64,
    pub end_ns: u64,
    pub available: Vec<bool>,
    /// Sorted row identities with certified negative-infinite utility.
    pub ruin_at_end: Vec<usize>,
    pub ruin_before_end: Vec<usize>,
    /// Ascending remaining seconds inside the piece, from 0 to its length.
    pub nodes: Vec<ReleasedNode>,
    pub interpolation_error: f64,
    pub enclosure: f64,
    /// The piece's own reward term of `enclosure` (A5 diagnostic).
    pub reward: EnclosureTerm,
    /// The verified fast–slow reduction of the piece's solve (§5.0): its
    /// fast/slow rows, nonzeros before/after, structural bound and work
    /// estimates, or why it was solved unreduced.
    pub reduction: super::value::ReductionOutcome,
    /// Sparse work the piece's solve actually took (work units charged).
    pub solve_work: u64,
    /// How its uniformization mixed: steps m against Λs (§5.1, #408).
    pub mixing: super::value::Mixing,
}

fn ruin_rows(node: Option<&NodeValue>) -> Vec<usize> {
    node.into_iter().flat_map(|node| node.values.iter().enumerate())
        .filter_map(|(row, &value)| (value == f64::NEG_INFINITY).then_some(row))
        .collect()
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedNode {
    pub seconds: f64,
    pub values: Vec<f64>,
    pub span_error: f64,
}

/// The reduction readings of one release (§5.0; #408 pre-deployment
/// measurement), summed over its ordinary pieces: how many were solved
/// reduced, their rows and nonzeros before/after, the largest structural
/// bound (USDC), the work estimates of the reduced pieces, the sparse work
/// every piece's solve actually took, and why the others were not reduced.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReductionSummary {
    pub pieces: usize,
    pub reduced_pieces: usize,
    pub fast_rows: usize,
    pub slow_rows: usize,
    pub nonzeros_before: usize,
    pub nonzeros_after: usize,
    pub structural_error_max: f64,
    pub unreduced_work_estimate: f64,
    pub reduced_work_estimate: f64,
    /// Work units charged to the release's `SolverWork` by the pieces'
    /// solves (sparse mat-vec entries and rows; not seconds).
    pub actual_solve_work: u64,
    /// Unreduced pieces by refusal (`ReductionRefusal`, its variant name).
    pub refusals: std::collections::BTreeMap<String, usize>,
    /// The largest effective value error of a released time node (§5.1:
    /// its span bound on C V − returned values, tail plus rounding plus
    /// carried input; what ε_num is formed from), and the largest
    /// interpolation error between neighbouring nodes of a piece (USDC).
    /// Read-only (#408 有效尾误差).
    pub node_span_error_max: f64,
    pub interpolation_error_max: f64,
    /// Mixing of the pieces' solves (`Mixing`, #408 慢混合): the most steps
    /// m of one piece, the largest m / m₀ of a piece (one: no early stop),
    /// and the pieces whose propagation alternated or stagnated, that the
    /// lazy kernel solved, and that a deadline left partial.
    pub mixing_steps_max: u64,
    pub mixing_ratio_max: f64,
    pub alternating_pieces: usize,
    pub lazy_pieces: usize,
    pub incomplete_pieces: usize,
}

impl ReleasedTable {
    /// How the release's reference proposals were weighed (§5.3): for the
    /// run log and status (A4). None when they were never computed.
    /// The reward terms of the release's enclosures, for the run log and
    /// status (A5 diagnostic): each piece's own (its row named by its
    /// state's class) and the disposal's. Read-only; the solve is unchanged.
    pub fn enclosure_sources(&self) -> Vec<EnclosureSource> {
        let pieces = self.pieces.iter().map(|piece| EnclosureSource {
            disposal: false,
            piece_start_ns: Some(piece.start_ns),
            piece_end_ns: Some(piece.end_ns),
            class: piece.reward.row.and_then(|row| self.rows.get(usize::try_from(row).ok()?))
                .map(|state| format!("{:?}", super::kernel::generator::ClassKey::of(state))),
            term: piece.reward,
            enclosure: Some(piece.enclosure),
        });
        let disposal = self.disposal_reward.map(|term| EnclosureSource {
            disposal: true, piece_start_ns: None, piece_end_ns: None, class: None, term, enclosure: None,
        });
        pieces.chain(disposal).collect()
    }

    pub fn proposal_weights(&self) -> Option<&ProposalWeights> {
        self.proposal_weights.as_ref()
    }

    /// Why the decision exposure did not cover every legal plan at the
    /// release's cut, when it did not (for the run log and status).
    pub fn exposure_ended(&self) -> Option<&str> {
        self.exposure_ended.as_deref()
    }

    /// The release's reduction readings (`ReductionSummary`): for the run
    /// log and status (A4).
    pub fn reduction_summary(&self) -> ReductionSummary {
        let mut out = ReductionSummary { pieces: self.pieces.len(), ..Default::default() };
        for piece in &self.pieces {
            out.actual_solve_work = out.actual_solve_work.saturating_add(piece.solve_work);
            out.interpolation_error_max = out.interpolation_error_max.max(piece.interpolation_error);
            for node in &piece.nodes {
                out.node_span_error_max = out.node_span_error_max.max(node.span_error);
            }
            let mixing = &piece.mixing;
            out.mixing_steps_max = out.mixing_steps_max.max(mixing.steps);
            out.mixing_ratio_max = out.mixing_ratio_max.max(mixing.ratio().unwrap_or(0.0));
            out.alternating_pieces += usize::from(mixing.alternating);
            out.lazy_pieces += usize::from(mixing.lazy);
            out.incomplete_pieces += usize::from(!mixing.complete);
            match &piece.reduction {
                super::value::ReductionOutcome::Used(report) => {
                    out.reduced_pieces += 1;
                    out.fast_rows += report.fast_rows;
                    out.slow_rows += report.slow_rows;
                    out.nonzeros_before += report.nonzeros_before;
                    out.nonzeros_after += report.nonzeros_after;
                    out.structural_error_max = out.structural_error_max.max(report.structural_error);
                    out.unreduced_work_estimate += report.unreduced_work;
                    out.reduced_work_estimate += report.reduced_work;
                }
                super::value::ReductionOutcome::Refused(refusal) => {
                    *out.refusals.entry(format!("{refusal:?}")).or_insert(0) += 1;
                }
            }
        }
        out
    }

    /// The reference the next release of the same model starts from.
    pub(crate) fn reference_policy(&self) -> super::reference::ReferencePolicy {
        super::reference::ReferencePolicy {
            tick_atoms: self.tick_atoms,
            decisions: self.reference.iter().cloned().collect(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        for law in self.command_phases.iter().flatten() {
            if law.immediate.iter().any(|&mass| !(0.0..=1.0).contains(&mass))
                || law.immediate.iter().sum::<f64>() > 1.0 + 16.0 * f64::EPSILON
                || law.phases.len() > 1 + usize::from(u8::MAX)
                || !(law.phases.len() == law.breakpoints.len() || law.phases.len() == law.breakpoints.len() + 1)
                || law.breakpoints.iter().any(|time| !time.is_finite() || *time <= 0.0)
                || law.breakpoints.windows(2).any(|pair| pair[0] >= pair[1])
                || law.phases.last().is_some_and(|phase| phase.advance != 0.0)
                || law.phases.is_empty() && law.immediate.iter().sum::<f64>() < 1.0 - 16.0 * f64::EPSILON
                || law.phases.iter().any(|phase| phase.answer.iter().chain(std::iter::once(&phase.advance))
                    .any(|rate| !rate.is_finite() || *rate < 0.0))
            {
                return Err("invalid released command phase law".into());
            }
        }
        let channels = self.condition_partition.boxes.first().map_or(0, |leaf| leaf.lower.len());
        self.condition_partition.validate(channels)?;
        let n = self.rows.len();
        if let Some(weights) = &self.proposal_weights {
            weights.validate()?;
        }
        if self.tick_atoms <= 0 || n == 0 || self.pieces.is_empty()
            || self.rows.iter().any(|state| *state != state.canonical())
            || self.pieces.first().map(|piece| piece.end_ns) != Some(self.operating_end_ns)
            || self.pieces.windows(2).any(|pair| pair[1].end_ns != pair[0].start_ns)
        {
            return Err("invalid released value table".into());
        }
        if self.rows_by_state.len() != n || self.rows_by_state.iter().any(|&row| row >= n)
            || self.rows_by_state.windows(2).any(|pair| self.rows[pair[0]] >= self.rows[pair[1]])
        {
            return Err("invalid released row index".into());
        }
        for piece in &self.pieces {
            piece.reduction.validate()?;
            piece.mixing.validate()?;
            let valid_ruin = |ruin: &[usize]| {
                ruin.windows(2).all(|pair| pair[0] < pair[1])
                    && ruin.iter().all(|&row| piece.available.get(row) == Some(&false))
            };
            if piece.start_ns >= piece.end_ns || piece.available.len() != n || piece.nodes.len() < 2
                || !valid_ruin(&piece.ruin_at_end) || !valid_ruin(&piece.ruin_before_end)
                || piece.reward.moment_errors.is_some_and(|errors| !errors.valid())
                || piece.nodes.first().map(|node| node.seconds) != Some(0.0)
                || piece.nodes.windows(2).any(|pair| !(pair[0].seconds < pair[1].seconds))
                || ((piece.nodes.last().map_or(0.0, |node| node.seconds) * 1e9).round() as u64) != piece.end_ns - piece.start_ns
                || !(piece.interpolation_error.is_finite() && piece.interpolation_error >= 0.0)
                || !(piece.enclosure.is_finite() && piece.enclosure >= 0.0)
                || piece.nodes.iter().any(|node| node.values.len() != n || node.values.iter().any(|v| !v.is_finite())
                    || !(node.span_error.is_finite() && node.span_error >= 0.0))
            {
                return Err("invalid released value piece".into());
            }
        }
        Ok(())
    }

    /// The row of a state: the row of its canonical state, by binary search
    /// on the rows' index. None: the state is no row of the table.
    pub(crate) fn project(&self, state: &ModelState) -> Option<usize> {
        let key = state.canonical();
        self.rows_by_state.binary_search_by(|&row| self.rows[row].cmp(&key)).ok().map(|index| self.rows_by_state[index])
    }

    /// Heap bytes of this table (memory accounting, A4 b_state double
    /// buffer): every Vec and String buffer by its capacity, exactly,
    /// nested heaps included (the table holds no B-tree). The struct itself
    /// is not heap and not counted.
    pub fn heap_bytes(&self) -> u64 {
        let mut bytes = vec_heap(&self.reference)
            .saturating_add(vec_heap(&self.condition_partition.boxes)).saturating_add(vec_heap(&self.rows))
            .saturating_add(vec_heap(&self.rows_by_state)).saturating_add(vec_heap(&self.pieces));
        for (_, plan) in &self.reference {
            bytes = bytes.saturating_add(vec_heap(plan));
        }
        for condition in &self.condition_partition.boxes {
            bytes = bytes.saturating_add(vec_heap(&condition.lower)).saturating_add(vec_heap(&condition.upper));
        }
        for law in &self.command_phases {
            bytes = bytes.saturating_add(match law {
                Ok(law) => vec_heap(&law.phases).saturating_add(vec_heap(&law.breakpoints)),
                Err(reason) => string_heap(reason),
            });
        }
        for piece in &self.pieces {
            bytes = bytes.saturating_add(vec_heap(&piece.available)).saturating_add(vec_heap(&piece.nodes));
            bytes = bytes.saturating_add(vec_heap(&piece.ruin_at_end))
                .saturating_add(vec_heap(&piece.ruin_before_end));
            for node in &piece.nodes {
                bytes = bytes.saturating_add(vec_heap(&node.values));
            }
        }
        bytes
    }

    pub(crate) fn covered_rows_at(&self, at_ns: u64) -> usize {
        self.pieces.iter().find(|piece| piece.start_ns <= at_ns && at_ns < piece.end_ns)
            .map_or(0, |piece| piece.available.iter().filter(|available| **available).count())
    }

    /// Every available row of the release at `at_ns` with its class and
    /// value (the piece's node or the linear interpolant between its nodes,
    /// as decisions read it; centered USDC, comparable within one call)
    /// and the span error of the read: for rig assertions and diagnostics
    /// (A0 #406), e.g. that two responsibility classes under one market
    /// condition carry different values and each reads its own row.
    pub fn row_values(&self, at_ns: u64) -> Result<Vec<ReleasedRowValue>> {
        let reader = self.reader(at_ns)?;
        let (left, right) = (reader.left, reader.right);
        let between = !(right.seconds == reader.remaining || left.seconds == right.seconds);
        let fraction = if between { (reader.remaining - left.seconds) / (right.seconds - left.seconds) } else { 1.0 };
        let span_error = if between {
            left.span_error.max(right.span_error) + reader.piece.interpolation_error
        } else {
            right.span_error
        };
        Ok((0..self.rows.len()).filter(|&row| reader.piece.available[row]).map(|row| {
            let class = &super::kernel::generator::ClassKey::of(&self.rows[row]);
            let value = if between {
                left.values[row] + fraction * (right.values[row] - left.values[row])
            } else {
                right.values[row]
            };
            ReleasedRowValue {
                row,
                condition: class.condition,
                inventory: class.inventory,
                working: [class.duties[0].working, class.duties[1].working],
                in_flight: [class.duties[0].in_flight.is_some(), class.duties[1].in_flight.is_some()],
                value,
                span_error,
            }
        }).collect())
    }

    pub(crate) fn reader(&self, at_ns: u64) -> Result<ReleasedReader<'_>> {
        let index = self.pieces.partition_point(|piece| piece.start_ns > at_ns);
        let piece = self.pieces.get(index).filter(|piece| at_ns < piece.end_ns)
            .ok_or("Unknown: the release does not cover this time")?;
        let remaining = (piece.end_ns - at_ns) as f64 / 1e9;
        let upper = piece.nodes.partition_point(|node| node.seconds < remaining);
        let right = piece.nodes.get(upper).ok_or("release node grid does not reach this time")?;
        let left = &piece.nodes[upper.saturating_sub(1)];
        let mut pending_maximum = [None::<f64>; 2];
        let mut extrema = |node: &ReleasedNode| {
            let mut low = f64::INFINITY;
            let mut high = f64::NEG_INFINITY;
            for (row, state) in self.rows.iter().enumerate().filter(|(row, _)| piece.available[*row]) {
                let value = node.values[row];
                low = low.min(value);
                high = high.max(value);
                for (side, maximum) in pending_maximum.iter_mut().enumerate() {
                    if state.core.pending[side].is_some() {
                        *maximum = Some(maximum.map_or(value, |old| old.max(value)));
                    }
                }
            }
            if low <= high { (high - low, high, low.abs().max(high.abs())) } else { (0.0, 0.0, 0.0) }
        };
        let (left_span, left_max, left_abs) = extrema(left);
        let (right_span, right_max, right_abs) = extrema(right);
        Ok(ReleasedReader {
            table: self, piece, left, right, remaining,
            span: left_span.max(right_span), maximum: left_max.max(right_max), magnitude: left_abs.max(right_abs),
            pending_maximum,
        })
    }
}

pub(crate) struct ReleasedReader<'a> {
    table: &'a ReleasedTable,
    piece: &'a ReleasedPiece,
    left: &'a ReleasedNode,
    right: &'a ReleasedNode,
    remaining: f64,
    span: f64,
    maximum: f64,
    magnitude: f64,
    pending_maximum: [Option<f64>; 2],
}

struct WealthProjection {
    rows: [(usize, f64); 2],
    residual: f64,
}

impl ReleasedReader<'_> {
    /// Upper bound for the continuation component of a staged score.
    /// Both wealth and time projections are convex. Allow for the two
    /// probability normalizations, accumulation and time interpolation.
    pub(crate) fn score_upper(&self, support: usize) -> Result<f64> {
        self.score_upper_from(self.maximum, support)
    }

    pub(crate) fn pending_score_upper(&self, side: usize, support: usize) -> Option<f64> {
        self.score_upper_from(self.pending_maximum[side]?, support).ok()
    }

    fn score_upper_from(&self, maximum: f64, support: usize) -> Result<f64> {
        let operations = 16.0 * (support as f64 + 1.0) * EPS;
        if operations >= 0.5 {
            return Ok(f64::INFINITY);
        }
        let rounding = Interval::point(self.magnitude).scale(operations * 2.0)?;
        let numerical = Interval::point(self.left.span_error.max(self.right.span_error))
            .add(Interval::point(self.piece.interpolation_error))?
            .add(Interval::point(self.piece.enclosure))?
            .add(rounding)?;
        Ok(Interval::point(maximum).add(numerical)?.upper)
    }

    pub(crate) fn value_span_upper(&self) -> Result<f64> {
        Interval::point(self.span)
            .add(Interval::point(self.piece.enclosure).scale(2.0)?)?
            .add(Interval::point(self.left.span_error.max(self.right.span_error)).scale(2.0)?)?
            .add(Interval::point(self.piece.interpolation_error).scale(2.0)?)
            .map(|span| span.upper)
    }

    #[cfg(test)]
    pub(crate) fn read(&self, states: &[(ModelState, f64)]) -> Result<ValueRead> {
        self.read_wealth(states, false).map(|(read, _)| read)
    }

    /// Read a value certified on an enclosing wealth interval for the
    /// same physical state and calendar phase. The additional enclosure
    /// is carried independently of differences in projected weights.
    pub(crate) fn read_with_wealth(&self, states: &[(ModelState, f64)]) -> Result<(ValueRead, f64)> {
        self.read_wealth(states, true)
    }

    fn ruin_rows_at_read(&self) -> &[usize] {
        if self.remaining == 0.0 { &self.piece.ruin_at_end } else { &self.piece.ruin_before_end }
    }

    fn project_wealth(&self, state: &ModelState) -> Result<Option<WealthProjection>> {
        let key = state.canonical();
        let Some(wealth) = key.wealth.map(|wealth| wealth.interval()) else { return Ok(None) };
        let physical = |row: usize| (self.table.rows[row].core, self.table.rows[row].phase);
        let wanted = (key.core, key.phase);
        let index = &self.table.rows_by_state;
        let start = index.partition_point(|&row| physical(row) < wanted);
        let domains = index[start..].iter().copied().take_while(|&row| physical(row) == wanted)
            .filter(|&row| self.table.rows[row].funding_cursor == key.funding_cursor)
            .filter_map(|row| Some((row, self.table.rows[row].wealth?.interval())));
        let ruin = self.ruin_rows_at_read();
        if !ruin.is_empty() && domains.clone().any(|(row, domain)| {
            ruin.binary_search(&row).is_ok()
                && domain.lower <= wealth.upper && wealth.lower <= domain.upper
        }) {
            return Err("Unknown: wealth interval intersects a certified ruin domain".into());
        }
        let domains = domains.filter(|(row, _)| self.piece.available[*row]);
        if let Some((row, _)) = domains.clone()
            .filter(|(_, domain)| domain.lower <= wealth.lower && domain.upper >= wealth.upper)
            .min_by(|a, b| a.1.width().total_cmp(&b.1.width()))
        {
            return Ok(Some(WealthProjection { rows: [(row, 1.0), (row, 0.0)], residual: 0.0 }));
        }

        // The serialized state index orders each physical state's wealth
        // intervals by their lower endpoint. An uninterrupted cover can
        // certify a query that spans several cells without extrapolation.
        let mut covered = wealth.lower;
        let mut anchor = None;
        let nodes = [self.left, self.right];
        let mut extrema = [(f64::INFINITY, f64::NEG_INFINITY); 2];
        for (row, domain) in domains {
            if domain.lower > covered {
                break;
            }
            if domain.upper <= covered {
                continue;
            }
            let (first, left_wealth) = *anchor.get_or_insert((row, domain.midpoint()));
            for (node, (low, high)) in nodes.iter().zip(&mut extrema) {
                *low = low.min(node.values[row]);
                *high = high.max(node.values[row]);
            }
            covered = domain.upper;
            if covered >= wealth.upper {
                let right_wealth = domain.midpoint();
                if left_wealth > wealth.lower || right_wealth < wealth.upper {
                    return Ok(None);
                }
                let right = if right_wealth > left_wealth {
                    (wealth.midpoint() - left_wealth) / (right_wealth - left_wealth)
                } else { 0.0 };
                if !(right.is_finite() && (0.0..=1.0).contains(&right)) {
                    return Ok(None);
                }
                let left = 1.0 - right;
                let mut span = 0.0_f64;
                for (node, (low, high)) in nodes.iter().zip(extrema) {
                    let value = Interval::point(node.values[first]).scale(left)?
                        .add(Interval::point(node.values[row]).scale(right)?)?;
                    let difference = Interval::new(low, high)?.sub(value)?;
                    span = span.max(difference.upper.max(-difference.lower));
                }
                let error = Interval::point(self.left.span_error.max(self.right.span_error))
                    .add(Interval::point(self.piece.interpolation_error))?;
                return Ok(Some(WealthProjection {
                    rows: [(first, left), (row, right)],
                    residual: Interval::point(span).add(error)?.upper,
                }));
            }
        }
        Ok(None)
    }

    fn read_wealth(&self, states: &[(ModelState, f64)], allow_enclosure: bool) -> Result<(ValueRead, f64)> {
        let total: f64 = states.iter().map(|(_, mass)| mass).sum();
        if !(total.is_finite() && total > 0.0) || states.iter().any(|(_, mass)| !mass.is_finite() || *mass < 0.0) {
            return Err("value read needs a nonnegative normalized state law".into());
        }
        let mut law: BTreeMap<usize, f64> = BTreeMap::new();
        let mut wealth_span = 0.0_f64;
        // Every positive-mass state is classified before the read decides:
        // finite (its rows available), certified ruin, or Unknown. The
        // expectation is −∞ only when some state is ruined and every other
        // is finite (bounded above); a ruined state beside an Unknown one is
        // Unknown (−∞ + ∞ undefined); otherwise any Unknown withholds it.
        let mut ruined = false;
        let mut unknown: Option<String> = None;
        for (state, mass) in states.iter().filter(|(_, mass)| *mass > 0.0) {
            let exact = self.table.project(state);
            if exact.is_some_and(|row| self.ruin_rows_at_read().binary_search(&row).is_ok()) {
                ruined = true;
                continue;
            }
            let row = match exact {
                Some(row) if self.piece.available[row] => row,
                _ if allow_enclosure => {
                    match self.project_wealth(state) {
                        Ok(Some(projection)) => {
                            wealth_span = wealth_span.max(projection.residual);
                            for (row, weight) in projection.rows.into_iter().filter(|(_, weight)| *weight > 0.0) {
                                *law.entry(row).or_insert(0.0) += (mass / total) * weight;
                            }
                        }
                        Ok(None) => {
                            unknown.get_or_insert_with(|| "Unknown: a decision state lies outside the released wealth domain".into());
                        }
                        Err(reason) if reason.starts_with("Unknown") => { unknown.get_or_insert(reason); }
                        Err(reason) => return Err(reason),
                    }
                    continue;
                }
                Some(row) => row,
                None => {
                    unknown.get_or_insert_with(|| "Unknown: a decision state lies outside the released rows".into());
                    continue;
                }
            };
            if !self.piece.available[row] {
                unknown.get_or_insert_with(|| format!("Unknown: value of row {row} is unavailable"));
                continue;
            }
            *law.entry(row).or_insert(0.0) += mass / total;
        }
        match (ruined, unknown) {
            (_, Some(reason)) if ruined => {
                return Err(format!("Unknown: a branch reaches certified ruin while another is not bounded above ({reason})"));
            }
            (_, Some(reason)) => return Err(reason),
            (true, None) => {
                return Err(format!("{}certified ruin, successor log wealth is negative infinity", super::economic_value::RUIN));
            }
            (false, None) => {}
        }
        let normalized: f64 = law.values().sum();
        let weights: Vec<(usize, f64)> = law.into_iter().map(|(row, w)| (row, w / normalized)).collect();
        let at = |node: &ReleasedNode| weights.iter().map(|&(row, w)| w * node.values[row]).sum::<f64>();
        let rounding = |value: f64| 4.0 * EPS * (weights.len() as f64 + 1.0) * value.abs();
        let (value, span_error) = if self.right.seconds == self.remaining || self.left.seconds == self.right.seconds {
            let value = at(self.right);
            (value, self.right.span_error + rounding(value))
        } else {
            let fraction = (self.remaining - self.left.seconds) / (self.right.seconds - self.left.seconds);
            let (a, b) = (at(self.left), at(self.right));
            let value = a + fraction * (b - a);
            let error = self.left.span_error.max(self.right.span_error) + self.piece.interpolation_error
                + rounding(a) + rounding(b);
            (value, error)
        };
        let enclosure = if allow_enclosure {
            Interval::point(self.piece.enclosure).add(Interval::point(wealth_span))?.upper
        } else { 0.0 };
        let span = Interval::point(self.span).add(Interval::point(enclosure).scale(2.0)?)?.upper;
        Ok((ValueRead { value, weights, span_error, span }, enclosure))
    }
}

/// The largest half-width of the available built rows' reward intervals,
/// and the row that has it (first on ties), in the one pass that finds it.
fn reward_half(rows: &JointRows, available: &[bool]) -> RewardHalf {
    let mut largest = RewardHalf::default();
    for i in (0..rows.len()).filter(|&i| available[i] && rows.status[i] == RowStatus::Built) {
        let half = rows.reward[i].width() / 2.0;
        if half.is_finite() && half > largest.half {
            largest = RewardHalf { half, row: Some(i), lower: rows.reward[i].lower, upper: rows.reward[i].upper };
        }
    }
    largest
}

/// `reward_half`: the half-width and the row (with its reward interval)
/// that bounds a reward enclosure.
#[derive(Clone, Copy, Debug, Default)]
struct RewardHalf {
    half: f64,
    row: Option<usize>,
    lower: f64,
    upper: f64,
}

impl RewardHalf {
    /// The released record of this term: `contribution` = 2 · `multiplier`
    /// · half, `multiplier` the piece's seconds or the disposal's
    /// transience factor over its departure rate.
    fn term(self, multiplier: f64) -> EnclosureTerm {
        EnclosureTerm {
            moment_errors: None,
            row: self.row.map(|row| row as u64),
            reward_lower: self.row.map(|_| self.lower),
            reward_upper: self.row.map(|_| self.upper),
            half_width: self.half,
            multiplier,
            contribution: 2.0 * multiplier * self.half,
        }
    }
}

/// The reward term of an enclosure (A5 diagnostic, read-only): the row
/// whose reward interval has the largest half-width among the rows the
/// term covers, that interval, the half-width, its multiplier and its
/// contribution 2 · multiplier · half-width to the enclosure (USDC).
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnclosureTerm {
    pub moment_errors: Option<MomentErrorTerms>,
    pub row: Option<u64>,
    pub reward_lower: Option<f64>,
    pub reward_upper: Option<f64>,
    pub half_width: f64,
    pub multiplier: f64,
    pub contribution: f64,
}

/// Separate upper bounds, in log-utility span units. They are not
/// additive with the full enclosure, which already contains these terms.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MomentErrorTerms {
    pub poisson: f64,
    pub logarithm: f64,
    pub funding_clock: f64,
}

impl MomentErrorTerms {
    fn valid(self) -> bool {
        [self.poisson, self.logarithm, self.funding_clock]
            .into_iter().all(|span| span.is_finite() && span >= 0.0)
    }

    fn merge(&mut self, other: Self) {
        self.poisson = self.poisson.max(other.poisson);
        self.logarithm = self.logarithm.max(other.logarithm);
        self.funding_clock = self.funding_clock.max(other.funding_clock);
    }
}

/// One enclosure source of a release, for the run log and status
/// (`ReleasedTable::enclosure_sources`): a piece's own reward term (its
/// rows are the released rows, `class` names the row's class) or the
/// disposal's (its rows are the disposal strip's, not released).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EnclosureSource {
    pub disposal: bool,
    pub piece_start_ns: Option<u64>,
    pub piece_end_ns: Option<u64>,
    pub class: Option<String>,
    pub term: EnclosureTerm,
    /// The piece's whole enclosure (the carried terminal part included).
    pub enclosure: Option<f64>,
}

/// The canonical state of every row.
#[cfg(test)]
fn states(representatives: &Representatives) -> Vec<ModelState> {
    representatives.nodes.iter().map(|node| node.state).collect()
}

/// Bound movement of a fixed Funding jump within one homogeneous strip.
fn funding_clock_bound(
    rows: &JointRows, terminal: &Terminal, reward: &[Interval],
    successors: &mut [Vec<(usize, f64)>], window_ns: u64, reverse: &ReverseDependencies,
    work: &mut dyn SolverWork,
) -> Result<f64> {
    let post = reverse.closed(rows, &terminal.available, work)?;
    let pre = reverse.closed(rows, &successors.iter().map(|targets| {
        !targets.is_empty() && targets.iter().all(|&(j, _)| post[j])
    }).collect::<Vec<_>>(), work)?;
    for (targets, covered) in successors.iter_mut().zip(&pre) {
        if !covered {
            targets.clear();
        }
    }
    let range = |mask: &[bool], values: &[Interval]| -> Result<f64> {
        let mut supported = values.iter().zip(mask).filter_map(|(&v, &covered)| covered.then_some(v));
        let Some(first) = supported.next() else { return Ok(0.0) };
        let hull = supported.fold(first, Interval::hull);
        Ok(Interval::point(hull.upper).sub(Interval::point(hull.lower))?.upper)
    };
    let derivative = |mask: &[bool], span: Interval| -> Result<Interval> {
        let mut departure = 0.0_f64;
        let mut cash = 0.0_f64;
        for (i, &covered) in mask.iter().enumerate() {
            if covered {
                departure = departure.max(-rows.diagonal[i]);
                cash = cash.max(rows.reward[i].lower.abs().max(rows.reward[i].upper.abs()));
            }
        }
        Interval::point(departure).mul(span)?.add(Interval::point(cash))
    };
    let values: Vec<_> = terminal.values.iter().copied().map(Interval::point).collect();
    let span = Interval::point(range(&post, &values)?)
        .add(Interval::point(terminal.span_error))?.add(Interval::point(terminal.enclosure))?;
    let pre_span = span.add(Interval::point(range(&pre, reward)?))?;
    // For P_s generated by L, ||P_s v - v||∞ ≤ s ||Lv||∞.
    // Apply it on either side of the jump and contract the shared prefix.
    // Twice the absolute bound controls the span of the resulting error.
    let seconds = Interval::from_integer(i128::from(window_ns)).div_positive(Interval::point(1e9))?;
    Ok(derivative(&post, span)?.add(derivative(&pre, pre_span)?)?
        .mul(seconds)?.scale(2.0)?.upper)
}

/// Propagate a terminal at `end_ns` back to `start_ns` over the Funding
/// settlements in (start, end]. With `grid` (a span budget for the
/// interpolation and one for the tails), every piece is published on a
/// node grid; otherwise only the value at `start_ns` is kept.
#[allow(clippy::too_many_arguments)]
fn propagate(
    rows: &JointRows, representatives: &Representatives, mut terminal: Terminal, start_ns: u64, end_ns: u64,
    funding: &[FundingSettlement], contract: &crate::contracts::Contract,
    tail_budget: f64, interpolation_budget: Option<f64>, work: &mut dyn SolverWork,
) -> Result<(Terminal, Vec<PublishedPiece>)> {
    let mut boundaries: Vec<_> = funding.iter().copied().enumerate()
        .filter(|(_, settlement)| settlement.at_ns > start_ns && settlement.at_ns <= end_ns).collect();
    boundaries.sort_by_key(|(ordinal, settlement)| std::cmp::Reverse((settlement.at_ns, *ordinal)));
    let total_seconds = (end_ns - start_ns) as f64 / 1e9;
    let interval_rows = rows;
    let mid = midpoint(rows);
    let rows = &mid;
    let needs_reverse = interpolation_budget.is_some() || boundaries.iter().any(|(_, event)| {
        event.window_ns != 0 && (event.rate.lower != 0.0 || event.rate.upper != 0.0)
    });
    let reverse = needs_reverse.then(|| ReverseDependencies::new(rows, work)).transpose()?;
    // Every piece of this call solves the same rows (`value::ReductionMemo`).
    let mut memo = super::value::ReductionMemo::default();
    let mut pieces = Vec::new();
    let mut piece_end = end_ns;
    let mut index = 0;
    loop {
        // Settlements at the piece's end apply before (in backward time) it.
        while index < boundaries.len() && boundaries[index].1.at_ns == piece_end {
            let (ordinal, settlement) = boundaries[index];
            if !settlement.rate.contains(settlement.point_rate) {
                return Err("Funding mean rate outside its support".into());
            }
            // Wealth rows carry the full rate support into the successor.
            // An exactly zero rate commutes with every economic event: the
            // boundary changes only the calendar cursor.
            let zero_rate = settlement.rate.lower == 0.0 && settlement.rate.upper == 0.0;
            let moving_wealth = settlement.window_ns != 0 && !zero_rate
                && representatives.nodes.iter().any(|node| {
                    let state = node.state;
                    state.wealth.is_some() && state.funding_cursor == ordinal && state.core.inventory != 0
                });
            let transition_rate = settlement.rate;
            let (support, mut successors) = funding_jump_for_representatives(representatives, contract, transition_rate, ordinal)?;
            let reward = support.clone();
            let wealth_timing = if moving_wealth {
                let earliest = settlement.at_ns.checked_sub(settlement.window_ns)
                    .ok_or("invalid Funding clock window")?;
                if earliest < start_ns || boundaries.get(index + 1).is_some_and(|(_, prior)| prior.at_ns >= earliest) {
                    return Err("Unknown: Funding clock window crosses another policy or calendar boundary".into());
                }
                let graph = reverse.as_ref().ok_or("missing Funding dependency graph")?;
                let bound = funding_clock_bound(interval_rows, &terminal, &reward, &mut successors, settlement.window_ns, graph, work)?;
                if !successors.iter().any(|targets| !targets.is_empty()) {
                    return Err("Unknown: Funding clock window has no closed wealth domain".into());
                }
                bound
            } else {
                0.0
            };
            let reward: Vec<_> = reward.into_iter().zip(&successors).map(|(reward, targets)| {
                if targets.is_empty() { Interval { lower: f64::NEG_INFINITY, upper: f64::INFINITY } } else { reward }
            }).collect();
            let (reward, rounding) = midpoint_jump(&reward);
            let width = reward.iter().zip(&support).filter(|(point, _)| point.lower.is_finite())
                .map(|(point, support)| 2.0 * (support.upper - point.lower).max(point.lower - support.lower))
                .fold(rounding, f64::max);
            let width = width + wealth_timing;
            let after = terminal.centered();
            let jumped = calendar_jump(&after, 0, &CalendarJump { reward: &reward, successors: &successors })?;
            terminal = Terminal {
                values: jumped.values, available: jumped.available, span_error: jumped.span_error,
                enclosure: terminal.enclosure + width,
            };
            index += 1;
        }
        let piece_start = boundaries.get(index).map_or(start_ns, |(_, settlement)| settlement.at_ns.max(start_ns));
        let seconds = (piece_end - piece_start) as f64 / 1e9;
        if seconds > 0.0 {
            let reward = reward_half(interval_rows, &terminal.available).term(seconds);
            let enclosure = terminal.enclosure + reward.contribution;
            let share = tail_budget * seconds / total_seconds;
            let budget = terminal.span_error + share;
            let nodes: Vec<f64> = match interpolation_budget {
                None => vec![seconds],
                Some(interpolation) => {
                    let finite: Vec<f64> = terminal.values.iter().zip(&terminal.available)
                        .map(|(value, available)| if *available { *value } else { 0.0 }).collect();
                    // The bound is h² times its value at h = 1.
                    let graph = reverse.as_ref().ok_or("missing interpolation dependency graph")?;
                    let terminal_or_boundary = terminal.available.iter().zip(&rows.boundary_value)
                        .map(|(&available, boundary)| available || boundary.is_some()).collect::<Vec<_>>();
                    let available = graph.closed(rows, &terminal_or_boundary, work)?;
                    let unit = interpolation_span_error(rows, &finite, 1.0, &available)?;
                    let spacing = if unit > 0.0 { (interpolation / unit).sqrt().min(seconds) } else { seconds };
                    let count = (seconds / spacing).ceil();
                    if !(count.is_finite() && count >= 1.0) {
                        return Err("release node grid is not finite".into());
                    }
                    let count = count as usize;
                    work.charge(count.saturating_mul(rows.len().max(1)))?;
                    let mut nodes: Vec<f64> = (0..count).map(|k| seconds * k as f64 / count as f64).collect();
                    nodes.push(seconds);
                    nodes
                }
            };
            let remaining = work.remaining();
            let mut values = super::value::evaluate_with(&Segment {
                rows, terminal: &terminal.values, terminal_span_error: terminal.span_error,
                terminal_available: Some(&terminal.available), nodes: &nodes, budget,
            }, &mut memo, work)?;
            if terminal.values.contains(&f64::NEG_INFINITY) || rows.status.contains(&RowStatus::Ruin) {
                let owned;
                let graph = if let Some(graph) = &reverse { graph } else {
                    owned = ReverseDependencies::new(rows, work)?;
                    &owned
                };
                let ruin = graph.reaches_ruin(rows, &terminal.values, &values.available, work)?;
                for node in &mut values.nodes {
                    for (i, value) in node.values.iter_mut().enumerate() {
                        if if node.seconds > 0.0 { ruin[i] } else { terminal.values[i] == f64::NEG_INFINITY } {
                            *value = f64::NEG_INFINITY;
                        }
                    }
                }
            }
            let last = values.nodes.len() - 1;
            let next = Terminal::of_node(&values, last, enclosure);
            if let Some(interpolation) = interpolation_budget {
                let finite: Vec<f64> = terminal.values.iter().zip(&values.available)
                    .map(|(value, available)| if *available { *value } else { 0.0 }).collect();
                let spacing = values.nodes.windows(2).map(|pair| pair[1].seconds - pair[0].seconds).fold(0.0, f64::max);
                let error = interpolation_span_error(rows, &finite, spacing, &values.available)?;
                debug_assert!(error <= interpolation * (1.0 + 1e-9) || spacing == seconds);
                let solve_work = remaining.saturating_sub(work.remaining());
                pieces.push(PublishedPiece { start_ns: piece_start, end_ns: piece_end, values, interpolation_error: error, enclosure, reward, solve_work });
            }
            terminal = next;
        }
        if piece_start == start_ns {
            break;
        }
        piece_end = piece_start;
    }
    Ok((terminal, pieces))
}

/// The transpose of the sparse dependency graph. A missing successor
/// invalidates its predecessors once each, even along long inventory chains.
struct ReverseDependencies {
    start: Vec<usize>,
    predecessors: Vec<usize>,
}

impl ReverseDependencies {
    fn new(rows: &JointRows, work: &mut dyn SolverWork) -> Result<Self> {
        let n = rows.len();
        let edges = rows.column.len();
        let cells = n.saturating_mul(2).saturating_add(1).saturating_add(edges);
        work.reserve_memory(cells.saturating_mul(std::mem::size_of::<usize>()))?;

        let mut start = vec![0; n + 1];
        for &j in &rows.column {
            start[j + 1] += 1;
        }
        for i in 0..n {
            let offset = start[i];
            start[i + 1] += offset;
        }
        let mut next = start[..n].to_vec();
        let mut predecessors = vec![0; edges];
        for i in 0..n {
            for &j in &rows.column[rows.row_start[i]..rows.row_start[i + 1]] {
                predecessors[next[j]] = i;
                next[j] += 1;
            }
        }
        Ok(Self { start, predecessors })
    }

    /// Rows whose value over any positive remaining time is −∞: the seeds
    /// (certified-ruin rows, terminal −∞) and every built row with a
    /// positive-rate transition to a ruined row whose other positive-rate
    /// successors all have a finite value (`available`) or are ruined. A
    /// row with a successor of unknown upper bound stays Unknown (−∞ + ∞ is
    /// undefined). In a continuous-time chain a positive-rate path has
    /// positive probability over any positive horizon, so the set holds at
    /// every node of the piece with s > 0; the piece's end (s = 0) keeps
    /// its own terminal, and calendar jumps are classified separately
    /// (`value::calendar_jump`). Worklist over the reverse adjacency: each
    /// source counts its successors that are neither available nor
    /// ruined, counted once on first touch and decremented as they ruin,
    /// so every edge is visited O(1) times: O(N + E), charged to `work`.
    fn reaches_ruin(
        &self, rows: &JointRows, terminal: &[f64], available: &[bool], work: &mut dyn SolverWork,
    ) -> Result<Vec<bool>> {
        let n = rows.len();
        if terminal.len() != n || available.len() != n {
            return Err("ruin closure needs one entry per row".into());
        }
        reserve_solver_items::<(usize, bool, Option<usize>, bool)>(work, n)?;
        let mut ruin: Vec<_> = rows.status.iter().zip(terminal).map(|(status, &value)| {
            *status == RowStatus::Ruin || value == f64::NEG_INFINITY
        }).collect();
        // `order[j]`: when j was marked ruined (seeds 0); `touched[i]`: the
        // count of marks when i's blocked successors were counted. A popped
        // target decrements i only if it was ruined after that count, so
        // each blocked successor is removed exactly once.
        reserve_solver_items::<(u64, u64)>(work, n)?;
        let mut order = vec![0_u64; n];
        let mut touched = vec![0_u64; n];
        let mut marked = 0_u64;
        let mut unresolved: Vec<Option<usize>> = vec![None; n];
        let mut stack: Vec<_> = (0..n).filter(|&row| ruin[row]).collect();
        while let Some(target) = stack.pop() {
            for &source in &self.predecessors[self.start[target]..self.start[target + 1]] {
                work.charge(1)?;
                if ruin[source] || rows.status[source] != RowStatus::Built {
                    continue;
                }
                let (start, end) = (rows.row_start[source], rows.row_start[source + 1]);
                let Ok(at) = rows.column[start..end].binary_search(&target) else { continue };
                if rows.rate[start + at] <= 0.0 {
                    continue;
                }
                let blocked = match unresolved[source] {
                    Some(count) if order[target] > touched[source] && !available[target] => count
                        .checked_sub(1).ok_or("ruin closure counted a successor twice")?,
                    Some(count) => count,
                    None => {
                        work.charge(end - start)?;
                        touched[source] = marked;
                        (start..end).filter(|&entry| rows.rate[entry] > 0.0)
                            .filter(|&entry| { let j = rows.column[entry]; !ruin[j] && !available[j] })
                            .count()
                    }
                };
                unresolved[source] = Some(blocked);
                if blocked == 0 {
                    marked += 1;
                    order[source] = marked;
                    ruin[source] = true;
                    stack.push(source);
                }
            }
        }
        Ok(ruin)
    }

    fn closed(&self, rows: &JointRows, available: &[bool], work: &mut dyn SolverWork) -> Result<Vec<bool>> {
        let n = rows.len();
        if available.len() != n {
            return Err("dependency availability vector does not match generator rows".into());
        }
        work.reserve_memory(n.saturating_mul(std::mem::size_of::<usize>() + std::mem::size_of::<bool>()))?;
        let mut out: Vec<bool> = (0..n).map(|i| {
            available[i] && (rows.status[i] == RowStatus::Built || rows.boundary_value[i].is_some())
        }).collect();
        let mut missing = Vec::with_capacity(n);
        missing.extend((0..n).filter(|&i| !out[i]));
        while let Some(j) = missing.pop() {
            let parents = &self.predecessors[self.start[j]..self.start[j + 1]];
            for &i in parents {
                if out[i] {
                    out[i] = false;
                    missing.push(i);
                }
            }
        }
        Ok(out)
    }
}

/// The disposal after T: its rows, representation and value at T.
#[derive(Clone)]
struct Disposal {
    representatives: Representatives,
    at_operating_end: Terminal,
    /// The physical continuation before conversion to log utility.
    physical: Option<DisposalMomentCut>,
    /// The disposal rows' reward term of its enclosure.
    reward: EnclosureTerm,
}

/// Admit, once, the funded calendar successor of every wealth row whose
/// Funding boundary falls in (start, end]: new wealth rows are then closed
/// under the same joint generator.
fn admit_funding_successors(
    representatives: &mut Representatives, contract: &crate::contracts::Contract,
    funding: &[FundingSettlement], start_ns: u64, end_ns: u64, work: &mut dyn SolverWork,
) -> Result<()> {
    let present = representatives.len();
    for row in 0..present {
        let point = representatives.nodes[row].state;
        if point.wealth.is_none() {
            continue;
        }
        let ordinal = point.funding_cursor;
        let Some(event) = funding.get(ordinal) else { continue };
        if event.at_ns <= start_ns || event.at_ns > end_ns {
            continue;
        }
        work.charge(1)?;
        let next = super::release::funding_cash(&point, contract, event.rate)
            .and_then(|cash| super::release::funded_calendar_successor(point, ordinal, cash));
        let successor = match next {
            Ok(successor) => successor,
            Err(reason) if reason.starts_with("Unknown") => continue,
            Err(reason) => return Err(reason),
        };
        if representatives.funding_index(&successor).is_none() {
            representatives.admit(&successor, work)?;
        }
    }
    Ok(())
}

fn operating_cutoff_switch(
    inputs: &ReleaseInputs<'_>, ordinary: &Representatives, work: &mut dyn SolverWork,
) -> Result<Switch> {
    let funding_cursor = inputs.funding.partition_point(|event| event.at_ns <= inputs.operating_end_ns);
    Switch::new(
        ordinary, &DisposalPolicy { contract: inputs.contract },
        funding_cursor, work,
    )
}

#[derive(Clone)]
struct DisposalMomentCut {
    /// Map each switch destination to its shared physical continuation.
    destination: Vec<usize>,
    support: Vec<Interval>,
    moments: Vec<super::value::reward_moments::RewardMoments>,
    required_wealth: Vec<f64>,
    poisson: super::value::reward_moments::PoissonMomentError,
    timing_path_cash: Interval,
    timing_mean_cash: Interval,
}

impl DisposalMomentCut {
    fn value(&self, row: usize, wealth: Interval) -> Result<Option<(Interval, MomentErrorTerms)>> {
        let normalized = self.support[row].div_positive(wealth)?;
        // Both the reference and all coupled settlement timings must have
        // strictly positive wealth and preserve the funded reactions.
        let wealth_floor = wealth.add(self.support[row])?.sub(self.timing_path_cash)?.lower;
        if normalized.lower <= -1.0 || wealth_floor <= 0.0
            || wealth.sub(self.timing_path_cash)?.lower < self.required_wealth[row]
        {
            return Ok(None);
        }
        let timing = self.timing_mean_cash.div_positive(Interval::point(wealth_floor))?.upper;
        let (value, logarithm) = self.moments[row].log_growth(wealth, normalized)?;
        Ok(Some((value.add(Interval::new(-timing, timing)?)?, MomentErrorTerms {
            poisson: self.poisson.utility_span(wealth)?,
            logarithm,
            funding_clock: Interval::point(timing).scale(2.0)?.upper,
        })))
    }
}

struct DisposalRewardSegment {
    rows: JointRows,
    duration: Interval,
    /// Jump after the segment, indexed by its physical row.
    funding: Vec<(usize, Interval)>,
}

fn disposal_duration(start: u64, end: u64) -> Result<Interval> {
    let ns = end.checked_sub(start).ok_or("disposal calendar regressed")?;
    Ok(Interval::from_integer(i128::from(ns))
        .div_positive(Interval::point(1e9))?.max(Interval::point(0.0)))
}

/// Couple the physical path with settlements at the two clock times.
/// Final cash differs only if a real event occurs between the times.
/// At a prefix one path may already have paid even without an event.
fn moment_funding_timing(
    range: Interval, window_ns: u64, fastest: f64,
) -> Result<(Interval, Interval)> {
    let span = Interval::point(range.upper).sub(Interval::point(range.lower))?;
    let mass = disposal_duration(0, window_ns)?.scale(fastest)?.upper.min(1.0);
    let prefix = range.upper.abs().max(range.lower.abs()).max(span.upper);
    Ok((Interval::point(prefix), span.scale(mass)?))
}

/// Use physical reward moments when the fixed disposal policy has
/// complete terminal coverage and a certified cash domain.
fn moment_disposal(
    inputs: &ReleaseInputs<'_>, switch: &Switch, budget: f64, work: &mut dyn SolverWork,
) -> Result<Option<Disposal>> {
    use super::value::reward_moments::{RewardMoments, cash_support, required_start_wealth, uniformize};
    if !inputs.law.wealth_independent() {
        return Ok(None);
    }
    let boundaries = || inputs.funding.iter().enumerate().filter(|(_, event)| {
        event.at_ns > inputs.operating_end_ns && event.at_ns <= inputs.cutoff_ns
    });

    let mut funded = Representatives::default();
    switch.add_points(&mut funded, None, work)?;
    if funded.nodes.is_empty() {
        return Ok(None);
    }
    let mut physical = Representatives::default();
    let mut minimum_wealth = f64::INFINITY;
    for node in &funded.nodes {
        let mut state = node.state;
        let wealth = state.wealth.take().ok_or("missing disposal seed wealth")?.interval();
        minimum_wealth = minimum_wealth.min(wealth.lower);
        physical.add_exposure(state, 1.0, work)?;
    }
    reserve_solver_items::<(usize, Interval, f64, bool)>(work, funded.len())?;
    let starts: Vec<_> = funded.nodes.iter().map(|node| {
        let mut state = node.state;
        let wealth = state.wealth.take().ok_or("missing disposal seed wealth")?.interval();
        let row = physical.index(&state).ok_or("missing physical disposal seed")?;
        Ok((row, wealth))
    }).collect::<Result<_>>()?;
    let policy = DisposalPolicy { contract: inputs.contract };
    let segment_count = boundaries().count().checked_add(1).ok_or("disposal segment count overflow")?;
    reserve_solver_items::<DisposalRewardSegment>(work, segment_count)?;
    let mut segments = Vec::with_capacity(segment_count);
    let mut piece_start = inputs.operating_end_ns;
    let mut timing_path_cash = Interval::point(0.0);
    let mut timing_mean_cash = Interval::point(0.0);
    for (ordinal, event) in boundaries() {
        let moving_cash = event.window_ns != 0 && event.rate != Interval::point(0.0);
        let earliest = event.at_ns.checked_sub(event.window_ns)
            .ok_or("invalid Funding clock window")?;
        if moving_cash && earliest < piece_start {
            return Ok(None);
        }
        if !event.rate.contains(event.point_rate) {
            return Err("Funding mean rate outside its support".into());
        }
        let rows = super::kernel::generator::build_reward_rows(
            &mut physical, inputs.law, &policy, inputs.disposal_economics, work,
        )?;
        rows.reward_rows()?;
        let mut next = Representatives::default();
        reserve_solver_items::<(usize, Interval)>(work, physical.len())?;
        let mut funding = Vec::with_capacity(physical.len());
        for node in &physical.nodes {
            work.charge(1)?;
            let (successor, cash) = super::release::physical_funding_successor(
                node.state, inputs.contract, event.rate, ordinal,
            )?;
            let row = next.add_exposure(successor, 1.0, work)?;
            funding.push((row, cash));
        }
        if moving_cash {
            let range = funding.iter().map(|&(_, cash)| cash).reduce(Interval::hull)
                .ok_or("missing Funding cash range")?;
            let mut fastest = 0.0_f64;
            for row in rows.reward_rows()? {
                work.charge(row.marks.len().saturating_add(1))?;
                let rate = row.marks.iter().try_fold(Interval::point(0.0), |sum, mark| {
                    sum.add(Interval::point(mark.rate))
                })?;
                fastest = fastest.max(rate.upper);
            }
            let (prefix, mean) = moment_funding_timing(range, event.window_ns, fastest)?;
            timing_path_cash = timing_path_cash.add(prefix)?;
            timing_mean_cash = timing_mean_cash.add(mean)?;
        }
        segments.push(DisposalRewardSegment {
            rows, duration: disposal_duration(piece_start, event.at_ns)?, funding,
        });
        piece_start = event.at_ns;
        physical = next;
    }
    let rows = super::kernel::generator::build_reward_rows(
        &mut physical, inputs.law, &policy, inputs.disposal_economics, work,
    )?;
    rows.reward_rows()?;
    reserve_solver_items::<(Interval, RewardMoments)>(work, physical.len())?;
    let mut support = Vec::with_capacity(physical.len());
    let mut moments = Vec::with_capacity(physical.len());
    let zero = Interval::point(0.0);
    for node in &physical.nodes {
        work.charge(1)?;
        let Some(cash) = super::terminal::covered_closeout_cash(
            &node.state, inputs.contract, inputs.disposal_economics, inputs.cutoff_ns,
            inputs.law.disposal_depth(), work,
        )? else {
            return Ok(None);
        };
        moments.push(RewardMoments::deterministic(cash)?);
        // Include the prefix before closeout in the positivity proof.
        support.push(cash.hull(zero));
    }
    segments.push(DisposalRewardSegment {
        rows, duration: disposal_duration(piece_start, inputs.cutoff_ns)?, funding: Vec::new(),
    });
    let wealth = Interval::point(minimum_wealth);
    let delta = Interval::point(budget).scale(0.25)?
        .div_positive(Interval::from_integer(segment_count as i128))?;
    let tolerance = RewardMoments {
        mean: Interval::point(delta.mul(wealth)?.lower),
        second: Interval::point(delta.mul(wealth)?.mul(wealth)?.lower),
    };
    reserve_solver_items::<f64>(work, physical.len())?;
    let mut required_wealth = vec![0.0; physical.len()];
    let mut poisson = super::value::reward_moments::PoissonMomentError::default();
    for segment in segments.into_iter().rev() {
        if !segment.funding.is_empty() {
            reserve_solver_items::<(Interval, RewardMoments, f64)>(work, segment.funding.len())?;
            let mut jumped_support = Vec::with_capacity(segment.funding.len());
            let mut jumped_moments = Vec::with_capacity(segment.funding.len());
            let mut jumped_wealth = Vec::with_capacity(segment.funding.len());
            let mut cash_hull = zero;
            for (target, cash) in segment.funding {
                work.charge(1)?;
                jumped_support.push(support[target].add(cash)?.hull(zero));
                jumped_moments.push(moments[target].shifted(cash)?);
                cash_hull = cash_hull.hull(cash);
                jumped_wealth.push(Interval::point(required_wealth[target]).sub(cash)?.upper.max(0.0));
            }
            support = jumped_support;
            moments = jumped_moments;
            required_wealth = jumped_wealth;
            poisson = poisson.shifted(cash_hull)?;
        }
        support = cash_support(&segment.rows, &support, segment.duration.upper, work)?;
        required_wealth = required_start_wealth(
            &segment.rows, &required_wealth, segment.duration.upper, work,
        )?;
        (moments, poisson) = uniformize(&segment.rows, &moments, segment.duration, tolerance, poisson, work)?;
    }
    let physical = DisposalMomentCut {
        destination: starts.iter().map(|&(row, _)| row).collect(),
        support, moments, required_wealth, poisson, timing_path_cash, timing_mean_cash,
    };
    let mut values = Vec::with_capacity(funded.len());
    let mut largest = Interval::point(0.0);
    let mut enclosure = 0.0_f64;
    let mut errors = MomentErrorTerms::default();
    for (row, wealth) in starts {
        let Some((log, diagnostics)) = physical.value(row, wealth)? else { return Ok(None) };
        errors.merge(diagnostics);
        let midpoint = log.midpoint();
        let error = log.sub(Interval::point(midpoint))?;
        let span = Interval::point(error.upper.max(-error.lower)).scale(2.0)?.upper;
        if span > enclosure {
            enclosure = span;
            largest = log;
        }
        values.push(midpoint);
    }
    if enclosure > budget {
        return Ok(None);
    }
    let available = vec![true; values.len()];
    Ok(Some(Disposal {
        representatives: funded,
        physical: Some(physical),
        at_operating_end: Terminal { values, available, span_error: 0.0, enclosure },
        reward: EnclosureTerm {
            moment_errors: Some(errors),
            row: None, reward_lower: Some(largest.lower), reward_upper: Some(largest.upper),
            half_width: enclosure / 2.0, multiplier: 1.0, contribution: enclosure,
        },
    }))
}

/// Steps 2–4: the disposal rows from the switched states of `ordinary`,
/// G at T_g, then back to T.
fn disposal(inputs: &ReleaseInputs<'_>, ordinary: &Representatives, budget: f64, work: &mut dyn SolverWork) -> Result<Disposal> {
    let switch = operating_cutoff_switch(inputs, ordinary, work)?;
    let refusals = work.refusals();
    match moment_disposal(inputs, &switch, budget, work) {
        Ok(Some(disposal)) => return Ok(disposal),
        Ok(None) => {}
        Err(_) if work.refused_since(refusals) => work.recovered(),
        Err(reason) if reason.starts_with("Unknown") => {}
        Err(reason) => return Err(reason),
    }
    let mut representatives = Representatives::default();
    representatives.reuse_funding_domains = inputs.law.wealth_independent();
    switch.add_points(&mut representatives, inputs.law.wealth_independent().then_some(budget), work)?;
    let mut rows = loop {
        let rows = build_rows(&mut representatives, inputs.law, &DisposalPolicy { contract: inputs.contract }, inputs.disposal_economics, None, work)?;
        admit_funding_successors(&mut representatives, inputs.contract, inputs.funding, inputs.operating_end_ns, inputs.cutoff_ns, work)?;
        if rows.len() == representatives.len() {
            break rows;
        }
    };
    let funding_cursor = inputs.funding.partition_point(|event| event.at_ns <= inputs.cutoff_ns);
    let mut terminal = Terminal {
        values: vec![0.0; rows.len()],
        available: vec![false; rows.len()],
        span_error: 0.0,
        enclosure: 0.0,
    };
    let mut frontier_terminal = None;
    for (row, node) in representatives.nodes.iter().enumerate() {
        let state = node.state;
        if state.funding_cursor != funding_cursor {
            continue;
        }
        work.charge(1)?;
        let refusals = work.refusals();
        let value = match super::terminal::covered_closeout(
            &state, inputs.contract, inputs.disposal_economics, inputs.cutoff_ns, inputs.law.disposal_depth(), work,
        ) {
            Ok(super::terminal::CloseoutValue::Finite(value)) => value,
            Ok(super::terminal::CloseoutValue::Ruin) => {
                terminal.values[row] = f64::NEG_INFINITY;
                continue;
            }
            Ok(super::terminal::CloseoutValue::Unknown) => continue,
            Err(reason) if reason.starts_with("Unknown") && !work.refused_since(refusals) => continue,
            Err(reason) => return Err(reason),
        };
        terminal.values[row] = value.midpoint();
        terminal.available[row] = true;
        if rows.frontier.as_ref().is_some_and(|(source, _)| *source == row) {
            frontier_terminal = Some(value);
        }
        let distance = value.sub(Interval::point(terminal.values[row]))?;
        terminal.enclosure = terminal.enclosure.max(distance.upper.max(-distance.lower) * 2.0);
    }
    if let Some(closeout) = frontier_terminal
        && !inputs.funding.iter().any(|event| event.at_ns > inputs.operating_end_ns && event.at_ns <= inputs.cutoff_ns)
    {
        let duration = Interval::from_integer(i128::from(inputs.cutoff_ns - inputs.operating_end_ns))
            .div_positive(Interval::point(1e9))?;
        rows.certify_final_exit_frontier(closeout, duration, &DisposalPolicy { contract: inputs.contract }, &representatives)?;
    }
    let reward = reward_half(&rows, &terminal.available).term(0.0);
    let (at_cutoff, reward) = (terminal, reward);
    let (at_operating_end, _) = propagate(
        &rows, &representatives, at_cutoff, inputs.operating_end_ns, inputs.cutoff_ns, inputs.funding,
        inputs.contract, budget / 2.0, None, work,
    )?;
    Ok(Disposal { representatives, at_operating_end, physical: None, reward })
}

/// The switch jump at T from `ordinary` into the disposal values: its
/// reward and successor law per ordinary row, and the terminal it gives.
fn switch_terminal(
    inputs: &ReleaseInputs<'_>, ordinary: &Representatives, disposal: &Disposal, work: &mut dyn SolverWork,
) -> Result<(Terminal, Vec<Interval>, Vec<Vec<(usize, f64)>>)> {
    let switch = operating_cutoff_switch(inputs, ordinary, work)?;
    let successors = switch.successors(&disposal.representatives)?;
    // At T the policy switch carries no cash of its own. Read the same
    // disposal moments at the originating row's actual wealth, including
    // when its destination canonicalizes a finished disposal to unit wealth.
    if let Some(physical) = &disposal.physical {
        reserve_solver_items::<(f64, bool)>(work, ordinary.len())?;
        let mut terminal = Terminal {
            values: vec![0.0; ordinary.len()],
            available: vec![false; ordinary.len()],
            span_error: 0.0,
            enclosure: 0.0,
        };
        for (row, targets) in successors.iter().enumerate() {
            let &[(destination, 1.0)] = targets.as_slice() else { continue };
            let Some(wealth) = ordinary.nodes[row].state.wealth else { continue };
            work.charge(1)?;
            let Some((value, _)) = physical.value(physical.destination[destination], wealth.interval())?
                else { continue };
            let midpoint = value.midpoint();
            let error = value.sub(Interval::point(midpoint))?;
            let width = Interval::point(error.upper.max(-error.lower)).scale(2.0)?.upper;
            terminal.values[row] = midpoint;
            terminal.available[row] = true;
            terminal.enclosure = terminal.enclosure.max(width);
        }
        return Ok((terminal, switch.reward, successors));
    }
    let after = disposal.at_operating_end.centered();
    let jumped = calendar_jump(&after, 0, &switch.jump(&successors))?;
    let enclosure = disposal.at_operating_end.enclosure;
    Ok((Terminal { values: jumped.values, available: jumped.available, span_error: jumped.span_error, enclosure }, switch.reward, successors))
}

/// One policy band of the ordinary horizon: [start, end) under one
/// frozen reference, with its rows (§5.3: a frozen policy segment).
#[derive(Clone, Debug)]
pub(crate) struct Band {
    pub start_ns: u64,
    pub end_ns: u64,
    pub policy: ReferencePolicy,
    pub rows: JointRows,
}

/// The ordinary representation, its bands (ascending in time) and their
/// pieces (descending in time: the first ends at T).
struct Evaluated {
    representatives: Representatives,
    bands: Vec<Band>,
    pieces: Vec<PublishedPiece>,
    /// The proposal weights of every band (`all_occupancy`), on first use.
    weights: std::cell::OnceCell<Vec<Option<(Vec<f64>, f64)>>>,
}

/// Rows of every band on one representation. A band's build may reach
/// canonical states no row had (its reference reacts differently): every
/// band is then rebuilt on the extended representation, until a pass
/// reaches no new state, so all bands read the same rows.
fn band_rows(
    inputs: &ReleaseInputs<'_>, representatives: &mut Representatives, policies: &[&ReferencePolicy],
    work: &mut dyn SolverWork,
) -> Result<Vec<JointRows>> {
    loop {
        let nodes = representatives.len();
        let rows = policies.iter()
            .map(|policy| build_rows(representatives, inputs.law, *policy, inputs.economics, None, work))
            .collect::<Result<Vec<_>>>()?;
        admit_funding_successors(representatives, inputs.contract, inputs.funding, inputs.now_ns, inputs.operating_end_ns, work)?;
        // Stable: no new canonical state reached by a band or a Funding jump.
        if representatives.len() == nodes && rows.iter().all(|rows| rows.len() == nodes) {
            return Ok(rows);
        }
    }
}

struct OrdinaryMomentCut {
    rows: std::collections::BTreeMap<ModelState, usize>,
    physical: DisposalMomentCut,
}

/// Carry cash moments through consecutive ordinary policies. Convert to
/// log only for the published time grid and its current wealth coordinates.
fn ordinary_moment_piece(
    inputs: &ReleaseInputs<'_>, funded: &Representatives, reference: &ReferencePolicy,
    start_ns: u64, end_ns: u64, disposal: &Disposal, later: Option<&OrdinaryMomentCut>, tail_budget: f64,
    interpolation_budget: f64, work: &mut dyn SolverWork,
) -> Result<Option<(PublishedPiece, OrdinaryMomentCut)>> {
    use super::value::reward_moments::{RewardMoments, cash_support, required_start_wealth, uniformize_grid};
    if start_ns >= end_ns {
        return Ok(None);
    }
    let cursor = inputs.funding.partition_point(|event| event.at_ns <= start_ns);
    let end_cursor = inputs.funding.partition_point(|event| event.at_ns <= end_ns);
    let settlements = &inputs.funding[cursor..end_cursor];
    if settlements.iter().any(|event| {
        event.at_ns != end_ns
            || (event.rate != Interval::point(0.0)
                && event.at_ns.checked_sub(event.window_ns).is_none_or(|earliest| earliest < start_ns))
    }) {
        return Ok(None);
    }
    if settlements.iter().any(|event| !event.rate.contains(event.point_rate)) {
        return Err("Funding mean rate outside its support".into());
    }
    let after = match later {
        Some(later) => &later.physical,
        None if end_ns == inputs.operating_end_ns => {
            let Some(cut) = &disposal.physical else { return Ok(None) };
            cut
        }
        None => return Ok(None),
    };
    let before = work.remaining();
    let mut physical = Representatives::default();
    let mut starts = Vec::new();
    reserve_solver_items::<Option<(usize, Interval)>>(work, funded.len())?;
    let mut minimum = f64::INFINITY;
    for node in &funded.nodes {
        let mut state = node.state;
        let entry = if let Some(wealth) = state.wealth.take().filter(|_| state.funding_cursor == cursor) {
            let wealth = wealth.interval();
            minimum = minimum.min(wealth.lower);
            Some((physical.add_exposure(state, 1.0, work)?, wealth))
        } else {
            None
        };
        starts.push(entry);
    }
    if physical.nodes.is_empty() {
        return Ok(None);
    }
    let rows = super::kernel::generator::build_reward_rows(
        &mut physical, inputs.law, reference, inputs.economics, work,
    )?;
    let marked = rows.reward_rows()?;
    let mut disposal_destinations = std::collections::BTreeMap::new();
    if later.is_none() {
        reserve_solver_items::<(ModelState, usize)>(work, disposal.representatives.len())?;
        for (i, node) in disposal.representatives.nodes.iter().enumerate() {
            let mut state = node.state;
            state.wealth = None;
            disposal_destinations.insert(state.canonical(), after.destination[i]);
        }
    }
    let policy = DisposalPolicy { contract: inputs.contract };
    reserve_solver_items::<(Interval, RewardMoments, f64)>(work, physical.len())?;
    let mut terminal_support = Vec::with_capacity(physical.len());
    let mut terminal_moments = Vec::with_capacity(physical.len());
    let mut terminal_capital = Vec::with_capacity(physical.len());
    reserve_solver_items::<Option<Interval>>(work, settlements.len())?;
    let mut settlement_ranges = vec![None::<Interval>; settlements.len()];
    let mut terminal_cash_hull = Interval::point(0.0);
    for node in &physical.nodes {
        work.charge(1)?;
        let mut state = node.state;
        let mut funding_cash = Interval::point(0.0);
        let mut funding_support = funding_cash;
        for (offset, event) in settlements.iter().enumerate() {
            let (next, cash) = super::release::physical_funding_successor(
                state, inputs.contract, event.rate, cursor + offset,
            )?;
            state = next;
            let range = &mut settlement_ranges[offset];
            *range = Some(range.map_or(cash, |prior| prior.hull(cash)));
            funding_cash = funding_cash.add(cash)?;
            funding_support = funding_support.hull(funding_cash);
        }
        let target = if let Some(later) = later {
            later.rows.get(&state.canonical())
        } else {
            for change in policy.react(&Observable::of(&state))? {
                state.core.apply_change([0; 2], change)?;
            }
            let state = policy.continuation_state(state.without_transient()).canonical();
            disposal_destinations.get(&state)
        };
        let Some(&target) = target else { return Ok(None) };
        terminal_support.push(after.support[target].add(funding_cash)?.hull(funding_support));
        terminal_moments.push(after.moments[target].shifted(funding_cash)?);
        terminal_cash_hull = terminal_cash_hull.hull(funding_cash);
        terminal_capital.push(Interval::point(after.required_wealth[target])
            .sub(funding_cash)?.upper.max(0.0));
    }
    let duration = disposal_duration(start_ns, end_ns)?;
    let support = cash_support(&rows, &terminal_support, duration.upper, work)?;
    let capital = required_start_wealth(&rows, &terminal_capital, duration.upper, work)?;
    let mut departure = 0.0_f64;
    let mut flow = 0.0_f64;
    for row in marked {
        work.charge(row.marks.len().saturating_add(1))?;
        let rate = row.marks.iter().try_fold(Interval::point(0.0), |sum, mark| {
            sum.add(Interval::point(mark.rate))
        })?;
        departure = departure.max(rate.upper);
        flow = flow.max(row.flow.lower.abs().max(row.flow.upper.abs()));
    }
    let mut timing_path_cash = after.timing_path_cash;
    let mut timing_mean_cash = after.timing_mean_cash;
    for (event, range) in settlements.iter().zip(settlement_ranges) {
        if event.window_ns != 0 && event.rate != Interval::point(0.0) {
            let range = range.ok_or("missing ordinary Funding cash range")?;
            let (prefix, mean) = moment_funding_timing(range, event.window_ns, departure)?;
            timing_path_cash = timing_path_cash.add(prefix)?;
            timing_mean_cash = timing_mean_cash.add(mean)?;
        }
    }
    let mut slope = 0.0_f64;
    for &(row, wealth) in starts.iter().flatten() {
        let path = support[row].add(Interval::new(-timing_path_cash.upper, timing_path_cash.upper)?)?;
        let floor = wealth.add(path)?.lower;
        if floor <= 0.0 || wealth.sub(timing_path_cash)?.lower < capital[row] {
            return Ok(None);
        }
        // Couple two remaining times by adjoining their difference at
        // the start. On a real mark, use the whole path log range. With
        // no mark, only the continuously accrued cash differs.
        let log = path.div_positive(wealth)?.ln_1p()?;
        let width = Interval::point(log.upper).sub(Interval::point(log.lower))?;
        let cash_slope = Interval::point(flow).div_positive(Interval::point(floor))?;
        slope = slope.max(width.scale(departure)?.add(cash_slope)?.upper);
    }
    let seconds = (end_ns - start_ns) as f64 / 1e9;
    let span_slope = Interval::point(slope).scale(2.0)?.upper;
    let count = (Interval::point(span_slope).mul(duration)?
        .div_positive(Interval::point(interpolation_budget))?.upper.ceil() as usize).max(1);
    let node_count = count.checked_add(1).ok_or("Unknown: ordinary reward grid too large")?;
    work.charge(node_count.saturating_mul(physical.len()))?;
    reserve_solver_items::<NodeValue>(work, node_count)?;
    reserve_solver_items::<f64>(work, node_count.checked_mul(funded.len())
        .ok_or("Unknown: ordinary reward grid too large")?)?;
    let scale = Interval::point(minimum);
    let delta = Interval::point(tail_budget).scale(0.25)?;
    let tolerance = RewardMoments {
        mean: Interval::point(delta.mul(scale)?.lower),
        second: Interval::point(delta.mul(scale)?.mul(scale)?.lower),
    };
    let mut nodes = Vec::with_capacity(node_count);
    let mut enclosure = 0.0_f64;
    let mut time_error = 0.0_f64;
    let mut start_moments = Vec::new();
    let inherited = after.poisson.shifted(terminal_cash_hull)?;
    let mut start_poisson = inherited;
    let mut errors = MomentErrorTerms::default();
    reserve_solver_items::<Interval>(work, node_count)?;
    let times = (0..=count).map(|index| {
        let fraction = Interval::from_integer(index as i128)
            .div_positive(Interval::from_integer(count as i128))?;
        Ok(duration.mul(fraction)?.max(Interval::point(0.0)))
    }).collect::<Result<Vec<_>>>()?;
    let grid = uniformize_grid(&rows, &terminal_moments, &times, tolerance, inherited, work)?;
    for (index, (at, (moments, poisson))) in times.into_iter().zip(grid).enumerate() {
        let mut values = vec![0.0; funded.len()];
        for (value, entry) in values.iter_mut().zip(&starts) {
            let Some((row, wealth)) = *entry else { continue };
            let normalized = support[row].div_positive(wealth)?;
            let floor = wealth.add(support[row])?.sub(timing_path_cash)?.lower;
            let timing = timing_mean_cash.div_positive(Interval::point(floor))?.upper;
            let (log, logarithm) = moments[row].log_growth(wealth, normalized)?;
            let log = log.add(Interval::new(-timing, timing)?)?;
            errors.merge(MomentErrorTerms {
                poisson: poisson.utility_span(wealth)?,
                logarithm,
                funding_clock: Interval::point(timing).scale(2.0)?.upper,
            });
            *value = log.midpoint();
            let offset = log.sub(Interval::point(*value))?;
            enclosure = enclosure.max(Interval::point(offset.upper.max(-offset.lower)).scale(2.0)?.upper);
        }
        if enclosure > tail_budget {
            return Ok(None);
        }
        let elapsed = if index == count { seconds } else { seconds * index as f64 / count as f64 };
        let offset = Interval::point(elapsed).sub(at)?;
        time_error = time_error.max(offset.upper.abs().max(offset.lower.abs()));
        nodes.push(NodeValue { seconds: elapsed, values, span_error: 0.0 });
        if index == count {
            start_moments = moments;
            start_poisson = poisson;
        }
    }
    if nodes.windows(2).any(|pair| pair[1].seconds <= pair[0].seconds) {
        return Ok(None);
    }
    let spacing = nodes.windows(2).map(|pair| pair[1].seconds - pair[0].seconds).fold(0.0, f64::max);
    let interpolation_error = Interval::point(spacing.next_up())
        .add(Interval::point(time_error))?.scale(span_slope)?.upper;
    if interpolation_error > interpolation_budget {
        return Ok(None);
    }
    reserve_solver_items::<(ModelState, usize)>(work, physical.len())?;
    let start = OrdinaryMomentCut {
        rows: physical.nodes.iter().enumerate().map(|(row, node)| (node.state.canonical(), row)).collect(),
        physical: DisposalMomentCut {
            destination: Vec::new(),
            support,
            moments: start_moments,
            required_wealth: capital,
            poisson: start_poisson,
            timing_path_cash,
            timing_mean_cash,
        },
    };
    Ok(Some((PublishedPiece {
        start_ns: start_ns, end_ns: end_ns,
        values: CenteredValues {
            available: starts.iter().map(Option::is_some).collect(),
            nodes, reduction: super::value::ReductionOutcome::Refused(super::value::ReductionRefusal::NotApplicable),
            mixing: super::value::Mixing::EXACT,
        },
        interpolation_error, enclosure,
        reward: EnclosureTerm { moment_errors: Some(errors), row: None, reward_lower: None, reward_upper: None,
            half_width: enclosure / 2.0, multiplier: 1.0, contribution: enclosure },
        solve_work: before.saturating_sub(work.remaining()),
    }, start)))
}

/// One all-or-nothing moment attempt for the band's calendar pieces.
/// A failed piece leaves the original log terminal available for fallback.
fn ordinary_moment_band(
    inputs: &ReleaseInputs<'_>, funded: &Representatives, band: &Band,
    disposal: &Disposal, later: Option<&OrdinaryMomentCut>, tail_budget: f64,
    interpolation_budget: f64, work: &mut dyn SolverWork,
) -> Result<Option<(Vec<PublishedPiece>, OrdinaryMomentCut)>> {
    if later.is_none() && band.end_ns != inputs.operating_end_ns {
        return Ok(None);
    }
    let cursor = inputs.funding.partition_point(|event| event.at_ns <= band.start_ns);
    let end_cursor = inputs.funding.partition_point(|event| event.at_ns < band.end_ns);
    let count = end_cursor.saturating_sub(cursor).saturating_add(1);
    reserve_solver_items::<PublishedPiece>(work, count)?;
    let mut pieces = Vec::with_capacity(count);
    let mut end_ns = band.end_ns;
    let mut next = None;
    let start_times = inputs.funding[cursor.min(end_cursor)..end_cursor].iter().rev()
        .map(|event| event.at_ns).chain(std::iter::once(band.start_ns));
    for start_ns in start_times {
        if start_ns == end_ns {
            continue;
        }
        let Some((piece, cut)) = ordinary_moment_piece(
            inputs, funded, &band.policy, start_ns, end_ns, disposal,
            next.as_ref().or(later), tail_budget, interpolation_budget, work,
        )? else { return Ok(None) };
        end_ns = start_ns;
        pieces.push(piece);
        next = Some(cut);
    }
    Ok(next.map(|cut| (pieces, cut)))
}

fn ordinary_values(
    inputs: &ReleaseInputs<'_>, representatives: Representatives, bands: Vec<Band>, disposal: &Disposal,
    tail_budget: f64, interpolation_budget: f64, work: &mut dyn SolverWork,
) -> Result<Evaluated> {
    let (mut terminal, _, _) = switch_terminal(inputs, &representatives, disposal, work)?;
    let total = (inputs.operating_end_ns - inputs.now_ns) as f64;
    let mut pieces = Vec::new();
    let mut later = None;
    for band in bands.iter().rev() {
        let share = tail_budget * (band.end_ns - band.start_ns) as f64 / total;
        let refused = work.refusals();
        match ordinary_moment_band(inputs, &representatives, band, disposal, later.as_ref(), share, interpolation_budget, work) {
            Ok(Some((moment_pieces, start))) => {
                let piece = moment_pieces.last().ok_or("missing ordinary reward piece")?;
                terminal = Terminal::of_node(&piece.values, piece.values.nodes.len() - 1, piece.enclosure);
                later = Some(start);
                pieces.extend(moment_pieces);
                continue;
            }
            Ok(None) => {}
            Err(_) if work.refused_since(refused) => work.recovered(),
            Err(reason) if reason.starts_with("Unknown") => {}
            Err(reason) => return Err(reason),
        }
        later = None;
        let (next, band_pieces) = propagate(
            &band.rows, &representatives, terminal, band.start_ns, band.end_ns, inputs.funding, inputs.contract,
            share, Some(interpolation_budget), work,
        )?;
        pieces.extend(band_pieces);
        terminal = next;
    }
    Ok(Evaluated { representatives, bands, pieces, weights: std::cell::OnceCell::new() })
}

/// Records the observation a reaction policy is asked about; reacts Keep.
struct Recorder(RefCell<Option<Observable>>);

impl ReactivePolicy for Recorder {
    fn react(&self, observed: &Observable) -> Result<Vec<Change>> {
        *self.0.borrow_mut() = Some(*observed);
        Ok(Vec::new())
    }
}

/// Reacts with fixed changes.
struct Fixed(Vec<Change>);

impl ReactivePolicy for Fixed {
    fn react(&self, _: &Observable) -> Result<Vec<Change>> {
        Ok(self.0.clone())
    }
}

/// The release's values at the cut: the node of the first band's first
/// piece at the cut, its available rows and span error.
/// π' of one band: the legal plan of largest flux-weighted Q per
/// observation, read at the band's start node. A plan is compared only
/// where it is legal and its successor has a value at every occurrence of
/// the observation; the current plan is kept unless another exceeds it by
/// more than the error of the difference. Candidate successors outside the
/// rows are returned (with their flux) for the representation to take in
/// before any comparison: the rows are extended on demand, never valued
/// by a guess.
/// The seed order of §5.3: observations holding inventory (passive exits,
/// Keep/Cancel/Amend) are improved first and the reference re-evaluated;
/// only then the flat observations (Post, both sides) are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Inventory,
    Entry,
}

impl Stage {
    fn holds(self, key: &DecisionKey) -> bool {
        match self {
            Self::Inventory => key.inventory != 0,
            Self::Entry => key.inventory == 0,
        }
    }
}

/// `strict`: a plan replaces the current one only if it beats it by more
/// than the error of the difference (a proposal for the residual proof).
/// Not strict: the best plan of each observation of the stage, even when
/// it does not beat the current one (the exit half of a paired entry/exit
/// proposal, judged only by the full re-evaluation).
///
/// Weights (maintainer 12-09, "实际到达流量权重"): an observation reached
/// from row i's canonical state through mark m weighs O_i·rate·p — O_i the
/// row's expected occupancy in the band under π from the cut's exposure
/// (`all_occupancy`), so rows count by how often π actually arrives there.
/// An observation that no occupied row reaches (π never arrives; it can
/// matter only to a paired proposal) is weighed by its rows' own
/// conditional law (rate·p). Either way the hidden states of one
/// observation are integrated before the plan is chosen (`common_action`).
fn improved(
    inputs: &ReleaseInputs<'_>, band: usize, evaluated: &Evaluated, occupancy: Option<&[f64]>, stage: Stage, strict: bool,
    work: &mut dyn SolverWork,
) -> Result<(ReferencePolicy, Vec<(ModelState, f64)>)> {
    let mut outside = Vec::new();
    let economics = inputs.economics;
    let tick = economics.tick_atoms;
    let current = &evaluated.bands[band].policy;
    let start_ns = evaluated.bands[band].start_ns;
    let piece = evaluated.pieces.iter().find(|piece| piece.start_ns == start_ns).ok_or("band has no piece at its start")?;
    let node = piece.values.nodes.len() - 1;
    let values = &piece.values;
    let span_error = values.nodes[node].span_error;
    // The span of the values read, once per band (ValueRead::span).
    let span = super::value::span_of(&values.nodes[node].values, &values.available);
    // Per observation: per plan (index in first-seen legal order), the
    // integrated scores weighed by occupancy flux and by the fallback
    // point law; the observation's occurrences and occupancy flux.
    let mut scores: BTreeMap<DecisionKey, (BTreeMap<Vec<RelativeCommand>, usize>, Vec<[Integrated; 2]>)> = BTreeMap::new();
    let mut occurrences: BTreeMap<DecisionKey, (usize, f64)> = BTreeMap::new();
    let mut events = Vec::new();
    for (row, entry) in evaluated.representatives.nodes.iter().enumerate() {
        if !values.available[row] {
            continue;
        }
        {
            let state = &entry.state;
            events.clear();
            inputs.law.predict(state, &mut events, work)?;
            for event in &events {
                for mark in event.marks.iter().filter(|mark| mark.observed) {
                    let flux = event.rate * mark.probability;
                    if flux == 0.0 {
                        continue;
                    }
                    let reached = occupancy.map_or(0.0, |occupancy| occupancy[row] * flux);
                    let recorder = Recorder(RefCell::new(None));
                    mark_successor(state, mark, &recorder, economics)?;
                    let Some(observed) = recorder.0.into_inner() else { continue };
                    if observed.economic_bbo_atoms.is_none() {
                        continue;
                    }
                    let key = DecisionKey::of(&observed, tick)?;
                    if !stage.holds(&key) {
                        continue;
                    }
                    let seen = occurrences.entry(key).or_insert((0, 0.0));
                    seen.0 += 1;
                    seen.1 += reached;
                    let (index, entry) = scores.entry(key).or_default();
                    // An observation of the model state carries no displayed
                    // level behind the best but its own order's: a reaction
                    // there quotes every distance the depth law has exposure
                    // at, and its order joins that distance's level law at
                    // its effect (`Domain::depth_in_model`), where the live
                    // decision reads the cut's covered book
                    // (`Domain::depth_at_cut`).
                    let domain = Domain { depth: Domain::depth_in_model(inputs.depth_law), ..inputs.domain };
                    for_each_candidate(&observed, &domain, tick, work, &mut |plan, work| {
                        let Ok(changes) = materialize(&observed, plan, tick) else { return Ok(()) };
                        let value = match score_reaction(state, mark, changes, evaluated, values, node, span_error, span, piece.enclosure, economics)? {
                            Reaction::Value(value) => value,
                            Reaction::Outside(successor) => {
                                outside.push((successor, if occupancy.is_some() { reached } else { flux }));
                                return Ok(());
                            }
                            Reaction::Unavailable => return Ok(()),
                        };
                        // Each new row of the plan's integrated law is admitted
                        // before the two weightings store it.
                        reserve_solver_items::<(usize, f64)>(work, 2 * value.weights.len())?;
                        let position = *index.entry(plan.to_vec()).or_insert_with(|| {
                            entry.push([Integrated::default(), Integrated::default()]);
                            entry.len() - 1
                        });
                        for (slot, weight) in entry[position].iter_mut().zip([reached, flux]) {
                            slot.add(weight, &value);
                        }
                        Ok(())
                    })?;
                }
            }
        }
    }
    let mut next = current.clone();
    next.tick_atoms = tick;
    if !outside.is_empty() {
        return Ok((next, outside));
    }
    for (key, (index, integrated)) in scores {
        let (count, reached) = occurrences[&key];
        let weighing = usize::from(reached <= 0.0);
        let plans: Vec<Integrated> = integrated.iter().map(|pair| pair[weighing].clone()).collect();
        let present = current.decisions.get(&key).cloned().unwrap_or_default();
        let Some(&present_index) = index.get(&present) else { continue };
        let Some(chosen) = common_action(&plans, present_index, count, strict, span_error)? else { continue };
        let Some((plan, _)) = index.iter().find(|(_, position)| **position == chosen) else { continue };
        if plan.is_empty() {
            next.decisions.remove(&key);
        } else {
            next.decisions.insert(key, plan.clone());
        }
    }
    Ok((next, outside))
}

/// Expected occupancy (seconds) of every row during each band under the
/// bands' references, forward from the cut's decision exposure, in one
/// pass: each band (`value::occupancy`, the dual of the value
/// propagation, with its hold/drop tails) and each Funding settlement (its
/// normalized successor law) moves the law. The weights of `improved`,
/// computed once per evaluation. Their work is capped by the sparse work
/// the same pieces' value solves actually took (`PublishedPiece::
/// solve_work`): the dual of a solve is not given more than the solve. A
/// band whose forward law does not complete within it, and every later
/// band, has None: its proposals use the conditional point law instead
/// (weights rank proposals only; acceptance is proved separately).
fn all_occupancy(inputs: &ReleaseInputs<'_>, evaluated: &Evaluated, work: &mut dyn SolverWork) -> Result<Vec<Option<(Vec<f64>, f64)>>> {
    let n = evaluated.representatives.len();
    let mut out = vec![None; evaluated.bands.len()];
    // A time window bounds values but does not identify the forward
    // occupation of the pre- and post-settlement wealth coordinates.
    if inputs.funding.iter().any(|funding| funding.at_ns <= inputs.operating_end_ns && funding.window_ns != 0) {
        return Ok(out);
    }
    let mut law = vec![0.0; n];
    for (state, weight) in inputs.exposure {
        match evaluated.representatives.index(state) {
            Some(row) => law[row] += weight,
            None if *weight > 0.0 => return Ok(out),
            None => {}
        }
    }
    let total: f64 = law.iter().sum();
    if !(total > 0.0) {
        return Ok(out);
    }
    for mass in &mut law {
        *mass /= total;
    }
    let mut cap: usize = evaluated.pieces.iter().map(|piece| piece.solve_work).fold(0usize, usize::saturating_add);
    // The cached occupancy of every band, the law and its jump buffer.
    reserve_solver_items::<f64>(work, evaluated.bands.len().saturating_add(3).saturating_mul(n))?;
    // L1 error of the law carried into the next piece (probability).
    let mut carried = 0.0_f64;
    for (index, range) in evaluated.bands.iter().enumerate() {
        let mut occupied = vec![0.0; n];
        // L1 error of this band's occupancy (seconds × probability).
        let mut error = 0.0_f64;
        let mut at = range.start_ns;
        let mut stops: Vec<_> = inputs.funding.iter().copied().enumerate()
            .filter(|(_, settlement)| settlement.at_ns > range.start_ns && settlement.at_ns <= range.end_ns)
            .map(|(ordinal, settlement)| (settlement.at_ns, Some((ordinal, settlement)))).collect();
        stops.push((range.end_ns, None));
        for (until, settlement) in stops {
            if until > at {
                let forward = super::value::occupancy(&range.rows, &law, (until - at) as f64 / 1e9, cap, work)?;
                cap = cap.saturating_sub(forward.used);
                if !forward.complete {
                    return Ok(out);
                }
                // The law error at the piece's start moves its occupancy by
                // at most that error times the piece's length (P and the
                // jumps are L1 non-expansive); then the piece's own errors.
                error += forward.occupancy_error + carried * (until - at) as f64 / 1e9;
                // Absorbed boundary mass has no identified continuation.
                // Do not distribute it to in-domain proposals or use it to
                // certify an action. Later ranking carries its coverage gap.
                carried += forward.law_error + forward.escaped_mass;
                for (sum, add) in occupied.iter_mut().zip(&forward.occupancy) {
                    *sum += add;
                }
                law = forward.law;
                at = until;
            }
            if let Some((ordinal, settlement)) = settlement {
                let transition_rate = settlement.rate;
                let (_, successors) = funding_jump_for_representatives(&evaluated.representatives, inputs.contract, transition_rate, ordinal)?;
                let mut moved = vec![0.0; n];
                for (row, mass) in law.iter().enumerate() {
                    match successors.get(row).filter(|list| !list.is_empty()) {
                        Some(list) => for &(target, weight) in list {
                            moved[target] += mass * weight;
                        },
                        None if *mass > 0.0 => return Ok(out),
                        None => moved[row] += mass,
                    }
                }
                law = moved;
            }
        }
        out[index] = Some((occupied, error * (1.0 + 4.0 * EPS)));
    }
    Ok(out)
}

/// The cached weights of one evaluation (computed on first use).
fn weights<'a>(inputs: &ReleaseInputs<'_>, evaluated: &'a Evaluated, band: usize, work: &mut dyn SolverWork) -> Result<Option<&'a [f64]>> {
    if evaluated.weights.get().is_none() {
        let computed = all_occupancy(inputs, evaluated, work)?;
        let _ = evaluated.weights.set(computed);
    }
    Ok(evaluated.weights.get().and_then(|all| all.get(band)).and_then(|band| band.as_ref()).map(|(weights, _)| weights.as_slice()))
}

/// One plan's value at one observation, integrated over every hidden
/// state (canonical row and mark) that gives the observation, built
/// from the decision's own per-state `decide::PlanValue`s
/// (`decide::score`): Σ weight·Q, Σ weight·(reward half-width), the
/// weighted successor rows, the weight total and the hidden states it was
/// valued at. The integrated law is the mixture of its successors, so its
/// value weights are the mixture of theirs.
#[derive(Clone, Debug, Default)]
struct Integrated {
    q: f64,
    rounding: f64,
    span_error: f64,
    truncation: f64,
    weights: BTreeMap<usize, f64>,
    total: f64,
    /// Σ weight·|Q|: the magnitude whose summation rounding is an error.
    magnitude: f64,
    seen: usize,
}

impl Integrated {
    fn add(&mut self, weight: f64, value: &super::decide::PlanValue) {
        self.q += weight * value.q;
        self.magnitude += (weight * value.q).abs();
        self.rounding += weight * value.rounding;
        self.span_error += weight * value.span_error;
        self.truncation += weight * value.truncation;
        for &(row, mass) in &value.weights {
            *self.weights.entry(row).or_insert(0.0) += weight * mass;
        }
        self.total += weight;
        self.seen += 1;
    }

    /// The integrated plan as one `decide::PlanValue` read at `span_error`.
    fn value(&self, span_error: f64) -> Option<super::decide::PlanValue> {
        (self.total > 0.0).then(|| super::decide::PlanValue {
            q: self.q / self.total,
            weights: self.weights.iter().map(|(&row, &mass)| (row, mass / self.total)).collect(),
            span_error: span_error + self.span_error / self.total,
            truncation: self.truncation / self.total,
            // The mixture's own rounding: Σ weight·Q over `seen` hidden
            // states and the division by the total.
            rounding: self.rounding / self.total
                + 2.0 * EPS * (self.seen as f64 + 2.0) * self.magnitude / self.total,
        })
    }
}

/// The one common action of an observation history (maintainer 12-09):
/// integrate over the hidden states first, then maximize — max E[Q], never
/// E[max Q] (a maximum per hidden state the Trader cannot see). Only plans
/// valued at every hidden state (`count`) compete. Strict: the decision's
/// own numbers and rule — A and ε_num against the present plan from
/// `decide::advantage`, chosen by `decide::choose_by_advantage` (the one
/// implementation the live decision uses). Not strict: the largest Q, the
/// present plan included, ties first. `plans` is in first-enumerated order.
fn common_action(
    plans: &[Integrated], present: usize, count: usize, strict: bool, span_error: f64,
) -> Result<Option<usize>> {
    let Some(base) = plans.get(present).filter(|base| base.seen == count).and_then(|base| base.value(span_error)) else {
        return Ok(None);
    };
    if strict {
        // The decision's own rule (`decide::choose_by_advantage`, which
        // `decide::choose` calls): (A, ε) against the present plan, in the
        // stable legal order; the first largest B = A − ε > 0.
        let mut indices = Vec::with_capacity(plans.len());
        let mut items = Vec::with_capacity(plans.len());
        for (i, plan) in plans.iter().enumerate() {
            if i == present || plan.seen != count {
                continue;
            }
            let Some(value) = plan.value(span_error) else { continue };
            indices.push(i);
            items.push(super::decide::advantage(&value, &base)?);
        }
        return Ok(super::decide::choose_by_advantage(items).map(|chosen| indices[chosen]));
    }
    // Not strict: the largest integrated Q, the present plan included,
    // ties to the first.
    let mut best: Option<(usize, f64)> = None;
    for (i, plan) in plans.iter().enumerate() {
        if plan.seen != count {
            continue;
        }
        let Some(value) = plan.value(span_error) else { continue };
        if best.is_none_or(|(_, top)| value.q > top) {
            best = Some((i, value.q));
        }
    }
    Ok(best.map(|(i, _)| i))
}

enum Reaction {
    Value(super::decide::PlanValue),
    /// The successor lies in no row yet.
    Outside(ModelState),
    Unavailable,
}

/// score(requests and reaction reward) + V(successor) at `node`, with the
/// error of the read.
#[allow(clippy::too_many_arguments)]
fn score_reaction(
    state: &ModelState, mark: &JointMark, changes: Vec<Change>, evaluated: &Evaluated, values: &CenteredValues,
    node: usize, span_error: f64, span: f64, enclosure: f64, economics: &RowEconomics<'_>,
) -> Result<Reaction> {
    let (successor, reward) = match mark_successor(state, mark, &Fixed(changes), economics) {
        Ok(successor) => successor,
        Err(error) if error.starts_with("Unknown") => return Ok(Reaction::Unavailable),
        Err(error) => return Err(error),
    };
    let Some(row) = evaluated.representatives.index(&successor)
        .or_else(|| evaluated.representatives.enclosing_index(&successor)) else {
        return Ok(Reaction::Outside(successor));
    };
    if !values.available[row] {
        return Ok(Reaction::Unavailable);
    }
    let wealth_residual = match evaluated.representatives.wealth_value_residual(
        &successor, &values.nodes[node].values, &values.available, values.nodes[node].values[row],
    )? {
        Some(residual) => residual,
        None => return Ok(Reaction::Outside(successor)),
    };
    // The decision's own Q(a) = j + wᵀV (`decide::score`) on the reaction's
    // one successor: its reward is the staged immediate reward.
    let staged = super::pipeline::Staged { states: vec![(successor, 1.0)], immediate: reward, error: 0.0 };
    let read = ValueRead {
        value: values.nodes[node].values[row], weights: vec![(row, 1.0)],
        span_error: Interval::point(span_error).add(Interval::point(wealth_residual))?.upper,
        span,
    };
    match super::decide::score(&staged, read) {
        Ok(mut value) => {
            value.rounding = Interval::point(value.rounding).add(Interval::point(enclosure))?.upper;
            Ok(Reaction::Value(value))
        }
        Err(reason) if reason.starts_with("Unknown") => Ok(Reaction::Unavailable),
        Err(reason) => Err(reason),
    }
}

/// The proof of §5.3 for π' against π on one band (module doc): the
/// residual at every node of the band's pieces. The improvement holds on
/// [start, split) for the latest node time `split` before the earliest
/// node that fails (or the band's end when none fails): there
/// δV(split) = 0 (π is kept after it) and ρ ≥ 0 at every node before it.
/// None when no node after the start is proved. On the same rows the
/// calendar jumps and the switch read the same states, so they are equal.
fn improvement_split(
    current: &Evaluated, band: usize, proposed_representatives: &Representatives, proposed_rows: &JointRows,
    funding: &[FundingSettlement], work: &mut dyn SolverWork,
) -> Result<Option<u64>> {
    if proposed_representatives.len() != current.representatives.len() || proposed_rows.len() != current.representatives.len() {
        return Ok(None);
    }
    let range = &current.bands[band];
    let current_rows = midpoint(&range.rows);
    let mut nodes: Vec<(u64, bool)> = Vec::new();
    for piece in current.pieces.iter().filter(|piece| piece.start_ns >= range.start_ns && piece.end_ns <= range.end_ns) {
        let available = &piece.values.available;
        let n = available.len();
        let boundary_matches = |i: usize| {
            current_rows.boundary_value[i] == proposed_rows.boundary_value[i]
                && current_rows.boundary_value[i].is_some()
        };
        let closed_both = (0..n).filter(|&i| available[i]).all(|i| {
            (proposed_rows.status[i] == RowStatus::Built || boundary_matches(i))
                && proposed_rows.column[proposed_rows.row_start[i]..proposed_rows.row_start[i + 1]].iter().all(|&j| available[j])
        });
        for node in &piece.values.nodes {
            let offset = (node.seconds * 1e9).round() as u64;
            let at_ns = piece.end_ns.saturating_sub(offset).max(piece.start_ns);
            let proven = closed_both && {
                work.charge(proposed_rows.column.len() + current_rows.column.len() + n)?;
                improvement_residual(
                    &current_rows, &proposed_rows, &node.values,
                    node.span_error + piece.interpolation_error + piece.enclosure, available,
                )?
            };
            nodes.push((at_ns, proven));
        }
    }
    let first_failure = nodes.iter().filter(|(_, proven)| !proven).map(|(at, _)| *at).min();
    let split = match first_failure {
        None => Some(range.end_ns),
        // A split inside a Funding clock window would cut the window the
        // settlement's timing bound covers.
        Some(failure) => nodes.iter().filter(|(at, proven)| {
            *proven && *at < failure && !funding.iter().any(|event| {
                event.at_ns.saturating_sub(event.window_ns) < *at && *at < event.at_ns
            })
        }).map(|(at, _)| *at).max(),
    };
    Ok(split.filter(|&split| split > range.start_ns))
}

/// A piece's values at `seconds` remaining inside it: its node there, or
/// the linear interpolant between the neighbouring nodes, with the span
/// error of the read.
fn read_piece(piece: &PublishedPiece, seconds: f64) -> (Vec<f64>, f64) {
    let nodes = &piece.values.nodes;
    let upper = nodes.partition_point(|node| node.seconds < seconds).min(nodes.len() - 1);
    let right = &nodes[upper];
    if right.seconds == seconds || upper == 0 {
        return (right.values.clone(), right.span_error);
    }
    let left = &nodes[upper - 1];
    let fraction = (seconds - left.seconds) / (right.seconds - left.seconds);
    let values: Vec<f64> = left.values.iter().zip(&right.values).map(|(a, b)| a + fraction * (b - a)).collect();
    let rounding = 4.0 * EPS * values.iter().fold(0.0_f64, |most, value| most.max(value.abs()));
    (values, left.span_error.max(right.span_error) + piece.interpolation_error + rounding)
}

/// The full re-evaluation of §5.3 on one band: `proposed` differs from
/// `current` only by the band's reference, on the same frozen points,
/// calendar and terminal, so δV = V' − V vanishes at the band's end. The
/// tables are centered; recentered on a common anchor a, Δ = CV' − CV =
/// δV − δV(a)1 is read at every node of either table (both piecewise
/// linear between them), and c = δV(a) solves
///
///   c' = (L'Δ)(a) + ρ(a),   ρ = b' − b + (L' − L)V,
///
/// (L'1 = 0, so only centered values enter), integrated exactly on the
/// affine pieces with the read errors carried: |g − ĝ| ≤ dep'_a(E' + E) +
/// (dep'_a + dep_a)E. A Funding jump is a normalized nonnegative law both
/// tables share with the same reward, so δV(t⁻) lies in the range of
/// δV(t⁺). The comparison is at one time, the band's start where π'
/// takes over (§5.3 "同一时间"; a first leg that costs makes δV < 0 just
/// before any switch, so later times are not the comparison): accepted
/// when no available row can degrade beyond its error
/// (δ̂ + c_lo + E' + E ≥ 0) and some row improves beyond it
/// (δ̂ + c_lo − E' − E > 0). Earlier bands keep their policy and e^{sL} is
/// positive, so the band start's bound carries to them. No coverage may be
/// lost: every row available before stays available.
fn full_improvement(current: &Evaluated, proposed: &Evaluated, band: usize, work: &mut dyn SolverWork) -> Result<bool> {
    let n = current.representatives.len();
    if proposed.representatives.len() != n || proposed.bands.len() != current.bands.len() {
        return Ok(false);
    }
    let range = &current.bands[band];
    let other = &proposed.bands[band];
    if (other.start_ns, other.end_ns) != (range.start_ns, range.end_ns) {
        return Ok(false);
    }
    let (old_rows, new_rows) = (midpoint(&range.rows), midpoint(&other.rows));
    let pieces = |evaluated: &Evaluated| -> Vec<PublishedPiece> {
        evaluated.pieces.iter().filter(|piece| piece.start_ns >= range.start_ns && piece.end_ns <= range.end_ns).cloned().collect()
    };
    let (old_pieces, new_pieces) = (pieces(current), pieces(proposed));
    if old_pieces.len() != new_pieces.len() || old_pieces.is_empty()
        || old_pieces.iter().zip(&new_pieces).any(|(a, b)| (a.start_ns, a.end_ns) != (b.start_ns, b.end_ns))
    {
        return Ok(false);
    }
    let available: Vec<bool> = (0..n).map(|i| old_pieces.iter().all(|piece| piece.values.available[i])).collect();
    let modeled_in_both = |i: usize| {
        (new_rows.status[i] == RowStatus::Built && old_rows.status[i] == RowStatus::Built)
            || (new_rows.boundary_value[i].is_some()
                && new_rows.boundary_value[i] == old_rows.boundary_value[i])
    };
    if (0..n).any(|i| available[i] && new_pieces.iter().any(|piece| !piece.values.available[i]))
        || (0..n).any(|i| available[i] && !modeled_in_both(i))
    {
        return Ok(false);
    }
    // The anchor: an available row closed in both row sets with the least
    // departure, so the read errors widen c's interval the least.
    let closed = |rows: &JointRows, i: usize| rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().all(|&j| available[j]);
    let Some(anchor) = (0..n).filter(|&i| available[i] && closed(&old_rows, i) && closed(&new_rows, i))
        .min_by(|&a, &b| (old_rows.diagonal[b] + new_rows.diagonal[b]).total_cmp(&(old_rows.diagonal[a] + new_rows.diagonal[a])))
    else {
        return Ok(false);
    };
    let departure = |rows: &JointRows| -rows.diagonal[anchor];
    let (old_departure, new_departure) = (departure(&old_rows), departure(&new_rows));
    let flow = |rows: &JointRows, values: &[f64]| -> (f64, f64) {
        let mut sum = 0.0;
        let mut magnitude = 0.0;
        for entry in rows.row_start[anchor]..rows.row_start[anchor + 1] {
            let term = rows.rate[entry] * (values[rows.column[entry]] - values[anchor]);
            sum += term;
            magnitude += term.abs();
        }
        (sum, magnitude)
    };
    let reward_gap = other.rows.reward[anchor].sub(range.rows.reward[anchor])?;
    let reward_gap_mid = reward_gap.midpoint();
    let reward_gap_error = reward_gap.sub(Interval::point(reward_gap_mid))?;
    let reward_gap_error = reward_gap_error.upper.max(-reward_gap_error.lower);
    let (mut c_low, mut c_high) = (0.0_f64, 0.0_f64);
    let mut start: Option<(Vec<f64>, f64)> = None;
    // δV just after the previous piece's start, per row (lower, upper).
    let mut after: Option<(f64, f64)> = None;
    for (old, new) in old_pieces.iter().zip(&new_pieces) {
        if let Some((low, high)) = after.take() {
            // A calendar jump between pieces: δV(t⁻) in the range of δV(t⁺).
            (c_low, c_high) = (low, high);
        }
        let mut grid: Vec<f64> = old.values.nodes.iter().chain(&new.values.nodes).map(|node| node.seconds).collect();
        grid.sort_by(f64::total_cmp);
        grid.dedup();
        work.charge(grid.len().saturating_mul(n + old_rows.column.len() / n.max(1) + 1))?;
        let mut previous: Option<(f64, f64, f64)> = None;
        let mut last = (0.0_f64, 0.0_f64);
        for &seconds in &grid {
            let (old_values, old_error) = read_piece(old, seconds);
            let (new_values, new_error) = read_piece(new, seconds);
            let old_error = old_error + old.enclosure;
            let new_error = new_error + new.enclosure;
            let delta: Vec<f64> = (0..n).map(|j| {
                (new_values[j] - new_values[anchor]) - (old_values[j] - old_values[anchor])
            }).collect();
            let (new_flow, new_magnitude) = flow(&new_rows, &delta);
            let (plus, plus_magnitude) = flow(&new_rows, &old_values);
            let (minus, minus_magnitude) = flow(&old_rows, &old_values);
            let g = new_flow + reward_gap_mid + plus - minus;
            let g_error = reward_gap_error + new_departure * (old_error + new_error) + (new_departure + old_departure) * old_error
                + gamma(old_rows.row_start[anchor + 1] - old_rows.row_start[anchor] + new_rows.row_start[anchor + 1] - new_rows.row_start[anchor] + 4)
                    * (new_magnitude + plus_magnitude + minus_magnitude + reward_gap_mid.abs());
            if let Some((before, before_g, before_error)) = previous {
                let width = seconds - before;
                let integral = width * (before_g + g) / 2.0;
                // Between the grid points the true values leave the linear
                // reads by at most each piece's interpolation error I (a
                // read at a node carries none of it): |g − ĝ| gains
                // dep'_a(I' + I) + (dep'_a + dep_a)·I.
                let interpolation = new_departure * (new.interpolation_error + old.interpolation_error)
                    + (new_departure + old_departure) * old.interpolation_error;
                let slack = width * (before_error.max(g_error) + interpolation)
                    + 4.0 * EPS * (integral.abs() + c_low.abs().max(c_high.abs()));
                c_low += integral - slack;
                c_high += integral + slack;
            }
            previous = Some((seconds, g, g_error));
            let error = old_error + new_error;
            let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
            for j in (0..n).filter(|&j| available[j]) {
                low = low.min(delta[j] + c_low - error);
                high = high.max(delta[j] + c_high + error);
            }
            last = (low, high);
            start = Some((delta, error));
        }
        after = Some(last);
    }
    // The comparison point: the band's start, where π' takes over.
    let Some((delta, error)) = start else { return Ok(false) };
    let mut improved_somewhere = false;
    for j in (0..n).filter(|&j| available[j]) {
        // Conservative: c's whole interval counts against the row.
        if delta[j] + c_low + error < 0.0 {
            return Ok(false);
        }
        improved_somewhere |= delta[j] + c_low - error > 0.0;
    }
    Ok(improved_somewhere)
}

fn gamma(terms: usize) -> f64 {
    let k = terms as f64 * EPS;
    k / (1.0 - k)
}

/// Build the release (module doc).
/// The release at the finest span budget the resources reach (§5:
/// "误差预算按实际动作差分辨率、算术精度和计算资源决定"). The first build
/// uses the action resolution `resolution`: the money of one lot moved by
/// one tick, the smallest price step a decision distinguishes. Each
/// refinement quarters the budget (twice the interpolation nodes) while
/// the wall time left holds at least twice the last build's; a refinement
/// that fails (resources, arithmetic resolution) ends it and the finest
/// completed release stands. The first build's failure is the release's.
pub(crate) fn refine(mut inputs: ReleaseInputs<'_>, resolution: f64, work: &mut dyn SolverWork) -> Result<PublishedValue> {
    if !(resolution.is_finite() && resolution > 0.0) {
        return Err("invalid release action resolution".into());
    }
    inputs.budget = resolution;
    let mut budget = ErrorBudget::even(resolution);
    let mut started = std::time::Instant::now();
    let mut finest = build_with(&inputs, budget, work)?;
    loop {
        let spent = started.elapsed();
        let Some(left) = work.time_left() else { break };
        if left < spent.saturating_mul(2) {
            break;
        }
        // Residual-driven refinement: only the share whose measured error
        // dominates is tightened; the others keep their budget (and their
        // work), so compute is not spent where the error is already small.
        let reading = finest.errors;
        let sources = [(reading.disposal, 0usize), (reading.tail, 1), (reading.interpolation, 2)];
        let Some(&(largest, source)) = sources.iter().filter(|(error, _)| error.is_finite())
            .max_by(|a, b| a.0.total_cmp(&b.0)) else { break };
        if largest <= 0.0 {
            break;
        }
        match source {
            0 => budget.disposal /= 4.0,
            1 => budget.tail /= 4.0,
            _ => budget.interpolation /= 4.0,
        }
        inputs.budget = budget.disposal + budget.tail + budget.interpolation;
        started = std::time::Instant::now();
        match build_with(&inputs, budget, work) {
            Ok(release) => finest = release,
            Err(_) => break,
        }
    }
    Ok(finest)
}

/// The release's numerical error budget by source: the disposal solve,
/// the ordinary Poisson tails, and the time and wealth-domain
/// interpolation. Each is a span bound in log-utility units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ErrorBudget {
    pub(crate) disposal: f64,
    pub(crate) tail: f64,
    pub(crate) interpolation: f64,
}

impl ErrorBudget {
    /// Shares of a first build: disposal ¼, tails ¼, interpolation ½.
    pub(crate) fn even(total: f64) -> Self {
        Self { disposal: total / 4.0, tail: total / 4.0, interpolation: total / 2.0 }
    }
    fn validate(&self) -> Result<()> {
        if [self.disposal, self.tail, self.interpolation].iter().all(|share| share.is_finite() && *share > 0.0) {
            Ok(())
        } else {
            Err("invalid release error budget".into())
        }
    }
}

/// The errors a build actually reached, by `ErrorBudget` source: the
/// disposal's reward enclosure carried into T, the largest node span error
/// (tails, rounding and carried input) and the largest time interpolation
/// error of the published pieces.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ErrorReading {
    pub(crate) disposal: f64,
    pub(crate) tail: f64,
    pub(crate) interpolation: f64,
}

pub(crate) fn build(inputs: &ReleaseInputs<'_>, work: &mut dyn SolverWork) -> Result<PublishedValue> {
    build_with(inputs, ErrorBudget::even(inputs.budget), work)
}

fn build_with(inputs: &ReleaseInputs<'_>, budget: ErrorBudget, work: &mut dyn SolverWork) -> Result<PublishedValue> {
    budget.validate()?;
    if !(inputs.now_ns < inputs.operating_end_ns && inputs.operating_end_ns <= inputs.cutoff_ns)
        || !(inputs.budget.is_finite() && inputs.budget > 0.0) || inputs.exposure.is_empty()
        || inputs.funding.windows(2).any(|pair| pair[0].at_ns > pair[1].at_ns)
    {
        return Err("invalid release inputs".into());
    }
    let tick = inputs.economics.tick_atoms;
    // Budget shares: disposal ¼, ordinary tails ¼, interpolation ½.
    let ErrorBudget { disposal: disposal_budget, tail: tail_budget, interpolation: interpolation_budget } = budget;
    let mut representatives = Representatives::default();
    representatives.reuse_funding_domains = inputs.law.wealth_independent();
    if inputs.law.wealth_independent() {
        representatives.add_wealth_exposure(inputs.exposure, interpolation_budget, work)?;
    } else {
        for (state, weight) in inputs.exposure {
            representatives.add_exposure(*state, *weight, work)?;
        }
    }
    let mut reference = inputs.reference.clone();
    reference.tick_atoms = tick;
    // Bands as (start, end, policy), ascending in time.
    let mut ranges: Vec<(u64, u64, ReferencePolicy)> = vec![(inputs.now_ns, inputs.operating_end_ns, reference)];
    let evaluate_bands = |mut representatives: Representatives, ranges: &[(u64, u64, ReferencePolicy)],
                          disposal_in: Option<&Disposal>, work: &mut dyn SolverWork| -> Result<(Disposal, Evaluated)>
    {
        let policies: Vec<&ReferencePolicy> = ranges.iter().map(|(_, _, policy)| policy).collect();
        let rows = band_rows(inputs, &mut representatives, &policies, work)?;
        let bands: Vec<Band> = ranges.iter().zip(rows)
            .map(|((start_ns, end_ns, policy), rows)| Band { start_ns: *start_ns, end_ns: *end_ns, policy: policy.clone(), rows })
            .collect();
        // The disposal is kept while every switched state has its row:
        // its values are then those the proved bands were compared on.
        // The check is charged to the release's work like any other step.
        let refused = work.refusals();
        let reusable = match disposal_in {
            Some(disposal) => match operating_cutoff_switch(inputs, &representatives, work)
                .and_then(|switch| switch.successors(&disposal.representatives))
            {
                Ok(_) => Some(disposal),
                Err(reason) if work.refused_since(refused) => return Err(reason),
                Err(_) => None,
            },
            None => None,
        };
        let disposal = match reusable {
            Some(disposal) => disposal.clone(),
            None => disposal(inputs, &representatives, disposal_budget, work)?,
        };
        let evaluated = ordinary_values(inputs, representatives, bands, &disposal, tail_budget, interpolation_budget, work)?;
        Ok((disposal, evaluated))
    };
    let (mut disposal, mut evaluated) = evaluate_bands(representatives, &ranges, None, work)?;
    let mut improvements = 0;
    // §5.3 seed order: inventory observations first, then flat ones; an
    // accepted entry reaches new inventory states, so the order restarts.
    let mut stage = Stage::Inventory;
    // Bands not improvable on the current representation in this stage,
    // and bands whose paired entry/exit proposal was already judged.
    let mut settled_bands = vec![false; ranges.len()];
    let mut paired = vec![false; ranges.len()];
    loop {
        let Some(band) = settled_bands.iter().position(|settled| !settled) else {
            if stage == Stage::Inventory {
                stage = Stage::Entry;
                settled_bands = vec![false; ranges.len()];
                continue;
            }
            // No single proved step is left: the paired proposal (§5.3
            // "首腿为负但完整周转可能为正"): the best exits, re-evaluated,
            // then the best entries under that value, judged as a whole
            // by the full re-evaluation against the incumbent.
            let Some(band) = paired.iter().position(|tried| !tried) else { break };
            paired[band] = true;
            let refused = work.refusals();
            let attempt = (|| -> Result<Option<(Disposal, Evaluated, Vec<(u64, u64, ReferencePolicy)>)>> {
                let occupancy = weights(inputs, &evaluated, band, work)?;
                let (exits, outside) = improved(inputs, band, &evaluated, occupancy, Stage::Inventory, false, work)?;
                if !outside.is_empty() || exits == ranges[band].2 {
                    return Ok(None);
                }
                let mut exit_ranges = ranges.clone();
                exit_ranges[band].2 = exits;
                let (_, with_exits) = evaluate_bands(evaluated.representatives.clone(), &exit_ranges, Some(&disposal), work)?;
                if with_exits.representatives.len() != evaluated.representatives.len() {
                    return Ok(None);
                }
                let occupancy = weights(inputs, &with_exits, band, work)?;
                let (pair, outside) = improved(inputs, band, &with_exits, occupancy, Stage::Entry, true, work)?;
                if !outside.is_empty() || pair == exit_ranges[band].2 {
                    return Ok(None);
                }
                let mut pair_ranges = ranges.clone();
                pair_ranges[band].2 = pair;
                let (next_disposal, next) = evaluate_bands(evaluated.representatives.clone(), &pair_ranges, Some(&disposal), work)?;
                Ok(full_improvement(&evaluated, &next, band, work)?.then_some((next_disposal, next, pair_ranges)))
            })();
            match attempt {
                Ok(Some((next_disposal, next, next_ranges))) => {
                    disposal = next_disposal;
                    evaluated = next;
                    ranges = next_ranges;
                    improvements += 1;
                    stage = Stage::Inventory;
                    settled_bands = vec![false; ranges.len()];
                    paired = vec![false; ranges.len()];
                }
                Ok(None) => {}
                Err(error) if work.refused_since(refused) || error.starts_with("Unknown") => { work.recovered(); break },
                Err(error) => return Err(error),
            }
            continue;
        };
        let refused = work.refusals();
        let (proposal, outside) = match weights(inputs, &evaluated, band, work)
            .and_then(|occupancy| improved(inputs, band, &evaluated, occupancy, stage, true, work))
        {
            Ok(proposal) => proposal,
            Err(_) if work.refused_since(refused) => { work.recovered(); break },
            Err(error) => return Err(error),
        };
        if !outside.is_empty() {
            // Take the candidates' successors in as exposure of new rows
            // and evaluate every band on the extended representation.
            let mut extended = evaluated.representatives.clone();
            let refused = work.refusals();
            // The common forward exposure ranks admission. A candidate
            // with zero exposure still needs its independent value check.
            let mut outside = outside;
            outside.sort_by(|(_, a), (_, b)| b.total_cmp(a));
            let admitted = outside.into_iter().try_for_each(|(state, weight)| {
                if weight > 0.0 {
                    extended.add_exposure(state, weight, work)?;
                } else {
                    extended.admit(&state, work)?;
                }
                Ok(())
            });
            match admitted.and_then(|()| evaluate_bands(extended, &ranges, None, work)) {
                Ok(next) => (disposal, evaluated) = next,
                Err(_) if work.refused_since(refused) => { work.recovered(); break },
                Err(error) => return Err(error),
            }
            stage = Stage::Inventory;
            settled_bands = vec![false; ranges.len()];
            paired = vec![false; ranges.len()];
            continue;
        }
        if proposal == ranges[band].2 {
            settled_bands[band] = true;
            continue;
        }
        // π' is compared on the same rows: every canonical state keeps its
        // row, so the rows differ only by the reactions.
        let mut proposed_representatives = evaluated.representatives.clone();
        let refused = work.refusals();
        let step = (|| -> Result<Option<(Disposal, Evaluated, Vec<(u64, u64, ReferencePolicy)>)>> {
            let proposed_rows = build_rows(&mut proposed_representatives, inputs.law, &proposal, inputs.economics, None, work)?;
            let (start, end, policy) = ranges[band].clone();
            let Some(split) = improvement_split(&evaluated, band, &proposed_representatives, &proposed_rows, inputs.funding, work)? else {
                // The residual is not nonnegative on the whole domain: the
                // proposal is kept only if the full re-evaluation of the
                // band shows a meaningful improvement and no degradation
                // beyond the numerical error (§5.3).
                let mut next_ranges = ranges.clone();
                next_ranges[band].2 = proposal.clone();
                let (next_disposal, next) = evaluate_bands(proposed_representatives, &next_ranges, Some(&disposal), work)?;
                return Ok(full_improvement(&evaluated, &next, band, work)?.then_some((next_disposal, next, next_ranges)));
            };
            let mut next_ranges = ranges.clone();
            let mut replacement = vec![(start, split, proposal.clone())];
            if split < end {
                replacement.push((split, end, policy));
            }
            next_ranges.splice(band..=band, replacement);
            let (next_disposal, next) = evaluate_bands(proposed_representatives, &next_ranges, Some(&disposal), work)?;
            Ok(Some((next_disposal, next, next_ranges)))
        })();
        match step {
            Ok(Some((next_disposal, next, next_ranges))) => {
                let split_band = next_ranges.len() > ranges.len();
                disposal = next_disposal;
                evaluated = next;
                ranges = next_ranges;
                improvements += 1;
                paired = vec![false; ranges.len()];
                if stage == Stage::Entry {
                    // An accepted entry reaches new inventory states:
                    // restart the seed order.
                    stage = Stage::Inventory;
                    settled_bands = vec![false; ranges.len()];
                    continue;
                }
                // The improved band is reconsidered; a split adds one more.
                if split_band {
                    settled_bands.insert(band + 1, false);
                }
                settled_bands[band] = false;
            }
            Ok(None) => settled_bands[band] = true,
            Err(_) if work.refused_since(refused) => { work.recovered(); break },
            Err(error) => return Err(error),
        }
    }
    let errors = ErrorReading {
        disposal: disposal.reward.contribution,
        tail: evaluated.pieces.iter().flat_map(|piece| piece.values.nodes.iter().map(|node| node.span_error))
            .filter(|error| error.is_finite()).fold(0.0, f64::max),
        interpolation: evaluated.pieces.iter().map(|piece| piece.interpolation_error)
            .filter(|error| error.is_finite()).fold(0.0, f64::max),
    };
    Ok(PublishedValue {
        errors,
        representatives: evaluated.representatives,
        bands: evaluated.bands,
        pieces: evaluated.pieces,
        operating_end_ns: inputs.operating_end_ns,
        improvements,
        proposal_weights: evaluated.weights.get().map(|weights| ProposalWeights::of(weights)),
        disposal_reward: Some(disposal.reward),
        exposure_ended: inputs.exposure_ended.map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;


    use crate::control::value::evaluate;
    // The one JointRows test constructor (value::tests::chain).
    use crate::control::value::tests::chain;

    /// One band [0, 10 s) on rows (row i holding i lots) with G = 0 at its
    /// end, published on a 1 s node grid.
    fn evaluated(rows: JointRows) -> Evaluated {
        let mut representatives = Representatives::default();
        for inventory in 0..rows.len() {
            let mut state = crate::control::kernel::generator::tests::base();
            state.core.inventory = inventory as i64;
            representatives.add_exposure(state, 1.0, &mut usize::MAX.clone()).unwrap();
        }
        let terminal = vec![0.0; rows.len()];
        let nodes: Vec<f64> = (0..=10).map(f64::from).collect();
        let values = evaluate(&Segment {
            rows: &rows, terminal: &terminal, terminal_span_error: 0.0, terminal_available: None, nodes: &nodes, budget: 1e-9,
        }, &mut usize::MAX.clone()).unwrap();
        let interpolation_error = interpolation_span_error(&rows, &terminal, 1.0, &vec![true; rows.len()]).unwrap();
        let end_ns = 10_000_000_000;
        Evaluated {
            representatives,
            bands: vec![Band { start_ns: 0, end_ns, policy: ReferencePolicy::default(), rows }],
            pieces: vec![PublishedPiece { start_ns: 0, end_ns, values, interpolation_error, enclosure: 0.0, reward: RewardHalf::default().term(0.0), solve_work: 0 }],
            weights: std::cell::OnceCell::new(),
        }
    }

    /// §5.3/§8 "首腿为负、完整配对为正": the incumbent waits flat and exits
    /// inventory at no gain. The pair posts from flat (a first leg costing
    /// 0.1/s) and exits inventory earning 0.5/s. Its residual at the flat
    /// row is ρ = −0.1 + 2(V₁ − V₀) = −0.1 under the incumbent's value, so
    /// the residual proof fails; the full re-evaluation at the band's
    /// start shows the improvement and accepts it. A pair whose complete
    /// turnover loses is refused.
    #[test]
    fn paired_entry_and_exit_is_judged_by_the_full_re_evaluation() {
        let incumbent = evaluated(chain(2, &[(1, 0, 1.0)], &[0.0, 0.0]));
        let pair = evaluated(chain(2, &[(0, 1, 2.0), (1, 0, 1.0)], &[-0.1, 0.5]));
        let residual_proof = improvement_residual(
            &incumbent.bands[0].rows, &pair.bands[0].rows,
            &incumbent.pieces[0].values.nodes[10].values, incumbent.pieces[0].values.nodes[10].span_error, &[true, true],
        ).unwrap();
        assert!(!residual_proof);
        assert!(full_improvement(&incumbent, &pair, 0, &mut usize::MAX.clone()).unwrap());
        let losing = evaluated(chain(2, &[(0, 1, 2.0), (1, 0, 1.0)], &[-1.0, 0.1]));
        assert!(!full_improvement(&incumbent, &losing, 0, &mut usize::MAX.clone()).unwrap());
        // The same policy is no meaningful improvement.
        let same = evaluated(chain(2, &[(1, 0, 1.0)], &[0.0, 0.0]));
        assert!(!full_improvement(&incumbent, &same, 0, &mut usize::MAX.clone()).unwrap());
    }

    /// Maintainer 12-09: one common action per observation history. Two
    /// hidden states of one observation, each with weight 1/2: plan a
    /// earns (2, −2), b (−2, 2), c (0.5, 0.5), Wait (0, 0); each hidden
    /// state's successor is its own row. The maximum per hidden state would
    /// take a in one and b in the other, E[max Q] = 2; the Trader cannot
    /// tell them apart, and max E[Q] = 0.5 is c's, chosen by B = A − ε from
    /// `decide::advantage` (ε = ‖w_a − w_0‖₁E_V/2 + the rest).
    #[test]
    fn integrate_over_hidden_states_before_maximizing() {
        let hidden = [0.5, 0.5];
        let q = [[0.0, 0.0], [2.0, -2.0], [-2.0, 2.0], [0.5, 0.5]];
        let span_error = 1e-6;
        let plan = |plan: usize, values: &[f64; 2], seen: usize| {
            let mut integrated = Integrated::default();
            for (h, value) in values.iter().enumerate().take(seen) {
                let read = crate::control::decide::PlanValue {
                    q: *value, weights: vec![(2 * plan + h, 1.0)], span_error, truncation: 0.0, rounding: 0.0,
                };
                integrated.add(hidden[h], &read);
            }
            integrated
        };
        let plans: Vec<Integrated> = q.iter().enumerate().map(|(i, values)| plan(i, values, 2)).collect();
        let per_state_max: f64 = (0..2).map(|h| q.iter().map(|plan| plan[h]).fold(f64::NEG_INFINITY, f64::max) * hidden[h]).sum();
        assert_eq!(per_state_max, 2.0);
        assert_eq!(common_action(&plans, 0, 2, true, span_error).unwrap(), Some(3));
        assert_eq!(common_action(&plans, 0, 2, false, span_error).unwrap(), Some(3));
        // A plan not valued at every hidden state does not compete.
        let mut partial = plans.clone();
        partial[3] = plan(3, &q[3], 1);
        assert_eq!(common_action(&partial, 0, 2, true, span_error).unwrap(), None);
        // Ties go to the first in the stable legal order.
        let tied: Vec<Integrated> = [[0.0, 0.0], [1.0, 1.0], [1.0, 1.0]].iter().enumerate().map(|(i, v)| plan(i, v, 2)).collect();
        assert_eq!(common_action(&tied, 0, 2, true, span_error).unwrap(), Some(1));
        assert_eq!(common_action(&tied, 0, 2, false, span_error).unwrap(), Some(1));
    }

    /// Maintainer 12-09 policy memory: two hidden queues ahead of the same
    /// shown order with the same observable bound give one DecisionKey (one
    /// common action, integrated over both); another bound is another key
    /// (integrated apart). The latent ahead itself never reaches the key.
    #[test]
    fn ahead_bound_keys_the_integration_and_hidden_ahead_does_not() {
        use crate::control::kernel::generator::Observable;
        use crate::control::kernel::joint_fill::Order;
        let key = crate::joint::control::OrderKey { id: 7, generation: 1 };
        let state = |ahead: u64, bound: u64| {
            let mut state = crate::control::kernel::generator::tests::base();
            state.core.economic_bbo_atoms = Some([100, 104]);
            state.core.orders[0] = Some(Order { key, price_ticks: 100, ahead, remaining: 1 });
            state.core.ahead_bound[0] = Some((key, bound));
            state
        };
        let decision = |state: &ModelState| DecisionKey::of(&Observable::of(state), 1).unwrap();
        // Same bound, different hidden ahead: one key.
        assert_eq!(decision(&state(0, 5)), decision(&state(4, 5)));
        // Different bound: different keys, integrated apart.
        assert_ne!(decision(&state(4, 5)), decision(&state(4, 2)));
        // On one key the hidden states are integrated before choosing: a
        // plan better for one hidden ahead and worse for the other is
        // judged on the mixture (here c, with the larger mixture value).
        let span_error = 1e-6;
        let plan = |plan: usize, values: [f64; 2]| {
            let mut integrated = Integrated::default();
            for (hidden, value) in values.iter().enumerate() {
                let read = crate::control::decide::PlanValue {
                    q: *value, weights: vec![(2 * plan + hidden, 1.0)], span_error, truncation: 0.0, rounding: 0.0,
                };
                integrated.add(0.5, &read);
            }
            integrated
        };
        let plans = vec![plan(0, [0.0, 0.0]), plan(1, [1.0, -1.5]), plan(2, [0.2, 0.2])];
        assert_eq!(common_action(&plans, 0, 2, true, span_error).unwrap(), Some(2));
    }



    /// A Regular Funding settlement exactly at T belongs to the ordinary
    /// piece ending at T (half-open (start, end]) and only to it: the
    /// disposal range (T, T_g] leaves it out, so the chained propagation
    /// charges it once. Row 0 holds one long lot (cash −q·M·f), row 1 none.
    #[test]
    fn a_settlement_at_t_is_charged_once_in_the_ordinary_piece() {
        let contract = crate::control::kernel::joint_fill::tests::test_contract();
        let rows = chain(4, &[(0, 1, 0.5), (1, 0, 0.5)], &[0.0; 4]);
        let mut representatives = Representatives::default();
        let rate = Interval::point(1e-4);
        for inventory in [1, 0] {
            let mut state = crate::control::kernel::generator::tests::base();
            state.core.inventory = inventory;
            state.wealth = Some(crate::control::kernel::generator::WealthKey::UNIT);
            representatives.add_exposure(state, 1.0, &mut usize::MAX.clone()).unwrap();
        }
        for row in 0..2 {
            let state = representatives.nodes[row].state;
            let cash = super::super::release::funding_cash(&state, &contract, rate).unwrap();
            let funded = super::super::release::funded_calendar_successor(state, 0, cash).unwrap();
            representatives.add_exposure(funded, 1.0, &mut usize::MAX.clone()).unwrap();
        }
        let operating_end_ns = 2_000_000_000;
        let cutoff_ns = 3_000_000_000;
        let settlement = FundingSettlement { at_ns: operating_end_ns, window_ns: 0, rate: Interval::point(1e-4), point_rate: 1e-4 };
        let terminal = || Terminal { values: vec![0.0; 4], available: vec![true; 4], span_error: 0.0, enclosure: 0.0 };
        let run = |start: u64, end: u64, from: Terminal, funding: &[FundingSettlement]| {
            propagate(&rows, &representatives, from, start, end, funding, &contract, 1e-9, None, &mut usize::MAX.clone())
                .unwrap().0
        };
        let gap = |terminal: &Terminal| terminal.values[0] - terminal.values[1];
        // The disposal range (T, T_g] does not apply it.
        let disposal_with = run(operating_end_ns, cutoff_ns, terminal(), &[settlement]);
        let disposal_without = run(operating_end_ns, cutoff_ns, terminal(), &[]);
        assert_eq!(disposal_with.values, disposal_without.values);
        // The ordinary piece ending at T applies it, once.
        let ordinary_with = run(0, operating_end_ns, disposal_with.clone(), &[settlement]);
        let ordinary_without = run(0, operating_end_ns, disposal_without, &[]);
        let (cash, _) = funding_jump(&states(&representatives), &contract, settlement.rate, 0).unwrap();
        let charged = gap(&ordinary_with) - gap(&ordinary_without);
        // e^{sL} shrinks a row gap by e^{−s·(0.5+0.5)} over the 2 s piece.
        let expected = cash[0].midpoint() * (-2.0_f64).exp();
        assert!(cash[0].midpoint() != 0.0);
        assert!((charged - expected).abs() <= 1e-9 + 1e-9 * expected.abs(), "{charged} vs {expected}");
    }
}
