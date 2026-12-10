//! The one value release (final design §5; #407 A2): the reference π, its
//! ordinary rows from the cut to T, the switch to the authorized disposal
//! at T, the disposal's own value G until settled, and Regular Funding
//! calendar jumps, propagated by the one centered uniformization
//! (`value::evaluate`) into one published table that every decision reads.
//!
//! Chain, built backward in time:
//!
//!   1. ordinary rows under π from the decision exposure (`build_rows`);
//!   2. switch at T: every ordinary integration point takes the disposal
//!      reaction (`release::Switch`), whose points are the disposal rows'
//!      exposure; disposal rows under `DisposalPolicy`;
//!   3. G at T_g: −L_C G = b_C with settled rows 0 (`settle_until_flat`);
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
    EventLaw, JointMark, JointRows, ModelState, Observable, Projection, ReactivePolicy, Representatives,
    RowEconomics, RowStatus, build_rows, mark_successor,
};
use super::kernel::joint_fill::Change;
use super::reference::{DecisionKey, Domain, ReferencePolicy, RelativeCommand, for_each_candidate, materialize};
use super::release::{AfterCutoff, DisposalPolicy, Switch, funding_jump, settle_until_flat, settled};
use super::reward::OperatingConstraints;
use super::value::{
    action_difference_error,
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
    pub now_ns: u64,
    /// T: ordinary operation stops.
    pub operating_end_ns: u64,
    /// T_g: the disposal solve's cutoff (≥ T).
    pub cutoff_ns: u64,
    /// Ascending; those in (now, T_g] are applied.
    pub funding: &'a [FundingSettlement],
    pub after_cutoff: Option<AfterCutoff>,
    /// Span budget of the published value.
    pub budget: f64,
    /// The legal relative domain of the reference's reactions.
    pub domain: Domain<'a>,
    /// The reference to start from (the previous release's, or Keep).
    pub reference: ReferencePolicy,
    /// The decision's comparison points at the cut (`decide::comparisons`):
    /// each legal plan's post-decision law against the baseline's. They
    /// place the residual refinement (`kernel::refine::propose`).
    pub comparisons: &'a [super::kernel::refine::Comparison],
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
    /// The ordinary terminal G at T (§6.2 refresh defect base).
    switched: Terminal,
    /// The calendar and prices the release solved with: the Funding
    /// settlements through T_g and the scored constraints. A refresh on any
    /// other calendar is not bounded here (§6.2: calendar changes trigger
    /// on their own).
    funding: Vec<FundingSettlement>,
    constraints: OperatingConstraints,
    /// The contract's fingerprint (not a resident copy of it).
    contract_sha256: String,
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

use super::inventory::{btree_heap, string_heap, vec_heap};

fn rows_heap(rows: &JointRows) -> u64 {
    let mut bytes = vec_heap(&rows.row_start).saturating_add(vec_heap(&rows.column)).saturating_add(vec_heap(&rows.rate))
        .saturating_add(vec_heap(&rows.diagonal)).saturating_add(vec_heap(&rows.reward)).saturating_add(vec_heap(&rows.components))
        .saturating_add(vec_heap(&rows.status)).saturating_add(vec_heap(&rows.stopped));
    if let Some(coupling) = &rows.price_increment {
        bytes = bytes.saturating_add(vec_heap(&coupling.row_start)).saturating_add(vec_heap(&coupling.column))
            .saturating_add(vec_heap(&coupling.value)).saturating_add(vec_heap(&coupling.diagonal));
    }
    for status in &rows.status {
        if let RowStatus::Missing(reason) = status {
            bytes = bytes.saturating_add(string_heap(reason));
        }
    }
    bytes
}

fn policy_heap(policy: &ReferencePolicy) -> u64 {
    policy.decisions.values().fold(btree_heap(&policy.decisions), |bytes, plan| bytes.saturating_add(vec_heap(plan)))
}

impl PublishedValue {
    /// Heap bytes of this resident release (A0 keeps one for the §6.2
    /// refresh; A4's memory budget and b_state double buffer count it):
    /// every Vec and String buffer by its capacity, exactly; B-tree maps by
    /// their node bound (`inventory::btree_heap`; a B-tree's allocation is
    /// not observable exactly); nested heaps included. The struct itself is
    /// not heap and not counted.
    pub(crate) fn heap_bytes(&self) -> u64 {
        let mut bytes = self.representatives.heap_bytes().saturating_add(vec_heap(&self.bands)).saturating_add(vec_heap(&self.pieces));
        for band in &self.bands {
            bytes = bytes.saturating_add(rows_heap(&band.rows)).saturating_add(policy_heap(&band.policy));
        }
        for piece in &self.pieces {
            bytes = bytes.saturating_add(vec_heap(&piece.values.available)).saturating_add(vec_heap(&piece.values.nodes));
            for node in &piece.values.nodes {
                bytes = bytes.saturating_add(vec_heap(&node.values));
            }
        }
        bytes.saturating_add(vec_heap(&self.switched.values)).saturating_add(vec_heap(&self.switched.available))
            .saturating_add(vec_heap(&self.funding)).saturating_add(vec_heap(&self.constraints.resources))
            .saturating_add(string_heap(&self.contract_sha256))
    }
}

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
        &self, tick_atoms: i64, constraints: &super::reward::OperatingConstraints,
        condition_partition: &super::condition::ConditionPartition,
        command_phases: [Result<super::kernel::phases::PhaseLaw>; 3],
    ) -> Result<ReleasedTable> {
        let bound = |value: f64| value.is_finite().then_some(value);
        let mut rows_by_class: Vec<_> = (0..self.representatives.leaves.len()).collect();
        rows_by_class.sort_unstable_by_key(|&row| (self.representatives.leaves[row].class, row));
        let table = ReleasedTable {
            tick_atoms,
            constraints: constraints.clone(),
            operating_end_ns: self.operating_end_ns,
            improvements: self.improvements,
            proposal_weights: self.proposal_weights,
            condition_partition: condition_partition.clone(),
            command_phases,
            reference: self.bands.first()
                .map(|band| band.policy.decisions.iter().map(|(key, plan)| (*key, plan.clone())).collect())
                .unwrap_or_default(),
            leaves: self.representatives.leaves.iter().map(|leaf| ReleasedLeaf {
                class: leaf.class,
                lower: leaf.lower.iter().map(|value| bound(*value)).collect(),
                upper: leaf.upper.iter().map(|value| bound(*value)).collect(),
            }).collect(),
            rows_by_class,
            pieces: self.pieces.iter().map(|piece| ReleasedPiece {
                start_ns: piece.start_ns,
                end_ns: piece.end_ns,
                available: piece.values.available.clone(),
                nodes: piece.values.nodes.iter().map(|node| ReleasedNode {
                    seconds: node.seconds,
                    values: node.values.iter().zip(&piece.values.available)
                        .map(|(value, available)| if *available { *value } else { 0.0 }).collect(),
                    span_error: node.span_error,
                }).collect(),
                interpolation_error: piece.interpolation_error,
                enclosure: piece.enclosure,
                reduction: piece.values.reduction.clone(),
                solve_work: u64::try_from(piece.solve_work).unwrap_or(u64::MAX),
            }).collect(),
        };
        table.validate()?;
        Ok(table)
    }
}

/// One released row at a time (`ReleasedTable::row_values`): its
/// responsibility class (market condition leaf, inventory in lots, a
/// working order and a command in flight per side), its centered value
/// (USDC) and the span error of the read.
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

/// The released value table (§5 "one value release"): the leaves a state
/// projects on (class and feature box; ±∞ bounds as None) and, per
/// ordinary piece, the centered values at its nodes. It is the only value
/// a decision reads, and it is journaled with the control publication.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasedTable {
    pub(crate) tick_atoms: i64,
    /// The constraint prices its rewards were scored with.
    pub(crate) constraints: super::reward::OperatingConstraints,
    pub(crate) operating_end_ns: u64,
    pub(crate) improvements: usize,
    /// How the release's reference proposals were weighed (§5.3).
    pub(crate) proposal_weights: Option<ProposalWeights>,
    /// The proved reference policy in force from the release's start (its
    /// first band): where the next release of the same model starts
    /// (`ReleaseInputs::reference`). Decision keys in relative ticks.
    pub(crate) reference: Vec<(super::reference::DecisionKey, Vec<super::reference::RelativeCommand>)>,
    /// The market condition leaves the release valued on (§4 residual
    /// refinement): decision keys and class keys name these leaves, and
    /// every decision reading the table projects onto them.
    pub(crate) condition_partition: super::condition::ConditionPartition,
    pub(crate) command_phases: [Result<super::kernel::phases::PhaseLaw>; 3],
    pub(crate) leaves: Vec<ReleasedLeaf>,
    pub(crate) rows_by_class: Vec<usize>,
    /// Descending in time: the first piece ends at T.
    pub(crate) pieces: Vec<ReleasedPiece>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedLeaf {
    pub class: super::kernel::generator::ClassKey,
    pub lower: Vec<Option<f64>>,
    pub upper: Vec<Option<f64>>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedPiece {
    pub start_ns: u64,
    pub end_ns: u64,
    pub available: Vec<bool>,
    /// Ascending remaining seconds inside the piece, from 0 to its length.
    pub nodes: Vec<ReleasedNode>,
    pub interpolation_error: f64,
    pub enclosure: f64,
    /// The verified fast–slow reduction of the piece's solve (§5.0): its
    /// fast/slow rows, nonzeros before/after, structural bound and work
    /// estimates, or why it was solved unreduced.
    pub reduction: super::value::ReductionOutcome,
    /// Sparse work the piece's solve actually took (work units charged).
    pub solve_work: u64,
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
}

impl ReleasedTable {
    /// How the release's reference proposals were weighed (§5.3): for the
    /// run log and status (A4). None when they were never computed.
    pub fn proposal_weights(&self) -> Option<&ProposalWeights> {
        self.proposal_weights.as_ref()
    }

    /// The release's reduction readings (`ReductionSummary`): for the run
    /// log and status (A4).
    pub fn reduction_summary(&self) -> ReductionSummary {
        let mut out = ReductionSummary { pieces: self.pieces.len(), ..Default::default() };
        for piece in &self.pieces {
            out.actual_solve_work = out.actual_solve_work.saturating_add(piece.solve_work);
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
        use super::kernel::generator::FEATURES;
        let n = self.leaves.len();
        self.constraints.validate()?;
        if let Some(weights) = &self.proposal_weights {
            weights.validate()?;
        }
        if self.tick_atoms <= 0 || n == 0 || self.pieces.is_empty()
            || self.leaves.iter().any(|leaf| leaf.lower.len() != FEATURES || leaf.upper.len() != FEATURES
                || leaf.lower.iter().chain(&leaf.upper).flatten().any(|bound| !bound.is_finite()))
            || self.pieces.first().map(|piece| piece.end_ns) != Some(self.operating_end_ns)
            || self.pieces.windows(2).any(|pair| pair[1].end_ns != pair[0].start_ns)
        {
            return Err("invalid released value table".into());
        }
        if self.rows_by_class.len() != n || self.rows_by_class.iter().any(|&row| row >= n)
            || self.rows_by_class.windows(2).any(|pair| {
                (self.leaves[pair[0]].class, pair[0]) >= (self.leaves[pair[1]].class, pair[1])
            })
        {
            return Err("invalid released row index".into());
        }
        for piece in &self.pieces {
            piece.reduction.validate()?;
            if piece.start_ns >= piece.end_ns || piece.available.len() != n || piece.nodes.len() < 2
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

    /// The leaf a state projects on: its class and the leaf box holding its
    /// features. None: no leaf of the table holds it.
    fn project(&self, state: &ModelState) -> Result<Option<usize>> {
        let class = super::kernel::generator::ClassKey::of(state);
        let point = super::kernel::generator::features(state, self.tick_atoms)?;
        let first = self.rows_by_class.partition_point(|&row| self.leaves[row].class < class);
        let last = self.rows_by_class.partition_point(|&row| self.leaves[row].class <= class);
        let mut found = self.rows_by_class[first..last].iter().copied().filter(|&row| {
            let leaf = &self.leaves[row];
            (0..point.len()).all(|axis| {
                leaf.lower[axis].is_none_or(|lower| lower <= point[axis])
                    && leaf.upper[axis].is_none_or(|upper| point[axis] < upper)
            })
        });
        let leaf = found.next();
        if found.next().is_some() {
            return Err("released leaves overlap".into());
        }
        Ok(leaf)
    }

    /// Heap bytes of this table (memory accounting, A4 b_state double
    /// buffer): every Vec and String buffer by its capacity, exactly,
    /// nested heaps included (the table holds no B-tree). The struct itself
    /// is not heap and not counted.
    pub fn heap_bytes(&self) -> u64 {
        let mut bytes = vec_heap(&self.constraints.resources).saturating_add(vec_heap(&self.reference))
            .saturating_add(vec_heap(&self.condition_partition.boxes)).saturating_add(vec_heap(&self.leaves))
            .saturating_add(vec_heap(&self.rows_by_class)).saturating_add(vec_heap(&self.pieces));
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
        for leaf in &self.leaves {
            bytes = bytes.saturating_add(vec_heap(&leaf.lower)).saturating_add(vec_heap(&leaf.upper));
        }
        for piece in &self.pieces {
            bytes = bytes.saturating_add(vec_heap(&piece.available)).saturating_add(vec_heap(&piece.nodes));
            for node in &piece.nodes {
                bytes = bytes.saturating_add(vec_heap(&node.values));
            }
        }
        bytes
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
        Ok((0..self.leaves.len()).filter(|&row| reader.piece.available[row]).map(|row| {
            let class = &self.leaves[row].class;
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
        let span = |node: &ReleasedNode| {
            let (low, high) = node.values.iter().zip(&piece.available).filter(|(_, available)| **available)
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), (value, _)| (low.min(*value), high.max(*value)));
            if low <= high { high - low } else { 0.0 }
        };
        Ok(ReleasedReader { table: self, piece, left, right, remaining, span: span(left).max(span(right)) })
    }
}

pub(crate) struct ReleasedReader<'a> {
    table: &'a ReleasedTable,
    piece: &'a ReleasedPiece,
    left: &'a ReleasedNode,
    right: &'a ReleasedNode,
    remaining: f64,
    span: f64,
}

impl ReleasedReader<'_> {
    pub(crate) fn read(&self, states: &[(ModelState, f64)]) -> Result<ValueRead> {
        let total: f64 = states.iter().map(|(_, mass)| mass).sum();
        if !(total.is_finite() && total > 0.0) || states.iter().any(|(_, mass)| !mass.is_finite() || *mass < 0.0) {
            return Err("value read needs a nonnegative normalized state law".into());
        }
        let mut law: BTreeMap<usize, f64> = BTreeMap::new();
        for (state, mass) in states {
            let row = self.table.project(state)?.ok_or("Unknown: a decision state lies outside the released rows")?;
            if !self.piece.available[row] {
                return Err(format!("Unknown: value of row {row} is unavailable"));
            }
            *law.entry(row).or_insert(0.0) += mass / total;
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
        Ok(ValueRead { value, weights, span_error, span: self.span })
    }
}

fn reward_half(rows: &JointRows, available: &[bool]) -> f64 {
    (0..rows.len()).filter(|&i| available[i] && rows.status[i] == RowStatus::Built)
        .map(|i| rows.reward[i].width() / 2.0).filter(|w| w.is_finite()).fold(0.0, f64::max)
}

fn points(representatives: &Representatives) -> Vec<Vec<(ModelState, f64)>> {
    representatives.leaves.iter().map(|leaf| leaf.points()).collect()
}

/// A Funding settlement on the value just after it (backward time): the
/// model jumps by the cash at the conditional mean rate; the cash over the
/// rate support is the enclosure (twice the largest distance of a support
/// end from the point), plus the settlement window's timing term. `rows`
/// are the midpoint rows of the piece before it (their departure rates).
fn settle(
    terminal: Terminal, settlement: &FundingSettlement, rows_points: &[Vec<(ModelState, f64)>],
    contract: &crate::contracts::Contract, constraints: &OperatingConstraints, rows: &JointRows,
) -> Result<Terminal> {
    if !settlement.rate.contains(settlement.point_rate) {
        return Err("Funding mean rate outside its support".into());
    }
    let (reward, successors) = funding_jump(rows_points, contract, Interval::point(settlement.point_rate), constraints)?;
    let (support, _) = funding_jump(rows_points, contract, settlement.rate, constraints)?;
    let (reward, rounding) = midpoint_jump(&reward);
    let width = reward.iter().zip(&support).filter(|(point, _)| point.lower.is_finite())
        .map(|(point, support)| 2.0 * (support.upper - point.lower).max(point.lower - support.lower))
        .fold(rounding, f64::max);
    let departure = (0..rows.len()).filter(|&i| terminal.available[i])
        .map(|i| -rows.diagonal[i]).fold(0.0_f64, f64::max);
    let largest = support.iter().filter(|cash| cash.lower.is_finite())
        .map(|cash| cash.lower.abs().max(cash.upper.abs())).fold(0.0_f64, f64::max);
    let timing = departure * settlement.window_ns as f64 / 1e9 * 2.0 * largest;
    let jumped = calendar_jump(&terminal.centered(), 0, &CalendarJump { reward: &reward, successors: &successors })?;
    Ok(Terminal {
        values: jumped.values, available: jumped.available, span_error: jumped.span_error,
        enclosure: terminal.enclosure + width + timing,
    })
}

/// Propagate a terminal at `end_ns` back to `start_ns` over the Funding
/// settlements in (start, end]. With `grid` (a span budget for the
/// interpolation and one for the tails), every piece is published on a
/// node grid; otherwise only the value at `start_ns` is kept.
#[allow(clippy::too_many_arguments)]
fn propagate(
    rows: &JointRows, representatives: &Representatives, mut terminal: Terminal, start_ns: u64, end_ns: u64,
    funding: &[FundingSettlement], contract: &crate::contracts::Contract, constraints: &OperatingConstraints,
    tail_budget: f64, interpolation_budget: Option<f64>, work: &mut dyn SolverWork,
) -> Result<(Terminal, Vec<PublishedPiece>)> {
    let mut boundaries: Vec<FundingSettlement> =
        funding.iter().copied().filter(|settlement| settlement.at_ns > start_ns && settlement.at_ns <= end_ns).collect();
    boundaries.sort_by_key(|settlement| std::cmp::Reverse(settlement.at_ns));
    let total_seconds = (end_ns - start_ns) as f64 / 1e9;
    let rows_points = points(representatives);
    let interval_rows = rows;
    let mid = midpoint(rows);
    let rows = &mid;
    // Every piece of this call solves the same rows (`value::ReductionMemo`).
    let mut memo = super::value::ReductionMemo::default();
    let mut pieces = Vec::new();
    let mut piece_end = end_ns;
    let mut index = 0;
    loop {
        // Settlements at the piece's end apply before (in backward time) it.
        while index < boundaries.len() && boundaries[index].at_ns == piece_end {
            terminal = settle(terminal, &boundaries[index], &rows_points, contract, constraints, rows)?;
            index += 1;
        }
        let piece_start = boundaries.get(index).map_or(start_ns, |settlement| settlement.at_ns.max(start_ns));
        let seconds = (piece_end - piece_start) as f64 / 1e9;
        if seconds > 0.0 {
            let enclosure = terminal.enclosure + 2.0 * seconds * reward_half(interval_rows, &terminal.available);
            let share = tail_budget * seconds / total_seconds;
            let budget = terminal.span_error + share;
            let nodes: Vec<f64> = match interpolation_budget {
                None => vec![seconds],
                Some(interpolation) => {
                    let finite: Vec<f64> = terminal.values.iter().zip(&terminal.available)
                        .map(|(value, available)| if *available { *value } else { 0.0 }).collect();
                    // The bound is h² times its value at h = 1.
                    let unit = interpolation_span_error(rows, &finite, 1.0, &closed(rows, &terminal.available))?;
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
            let values = super::value::evaluate_with(&Segment {
                rows, terminal: &terminal.values, terminal_span_error: terminal.span_error,
                terminal_available: Some(&terminal.available), nodes: &nodes, budget,
            }, &mut memo, work)?;
            let last = values.nodes.len() - 1;
            let next = Terminal::of_node(&values, last, enclosure);
            if let Some(interpolation) = interpolation_budget {
                let finite: Vec<f64> = terminal.values.iter().zip(&values.available)
                    .map(|(value, available)| if *available { *value } else { 0.0 }).collect();
                let spacing = values.nodes.windows(2).map(|pair| pair[1].seconds - pair[0].seconds).fold(0.0, f64::max);
                let error = interpolation_span_error(rows, &finite, spacing, &values.available)?;
                debug_assert!(error <= interpolation * (1.0 + 1e-9) || spacing == seconds);
                let solve_work = remaining.saturating_sub(work.remaining());
                pieces.push(PublishedPiece { start_ns: piece_start, end_ns: piece_end, values, interpolation_error: error, enclosure, solve_work });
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

/// The available rows closed under the rows' successors.
fn closed(rows: &JointRows, available: &[bool]) -> Vec<bool> {
    let mut out: Vec<bool> = (0..rows.len()).map(|i| available[i] && rows.status[i] == RowStatus::Built).collect();
    loop {
        let mut changed = false;
        for i in 0..rows.len() {
            if out[i] && rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().any(|&j| !out[j]) {
                out[i] = false;
                changed = true;
            }
        }
        if !changed {
            return out;
        }
    }
}

/// The disposal after T: its rows, representation and value at T.
#[derive(Clone)]
struct Disposal {
    representatives: Representatives,
    at_operating_end: Terminal,
}

/// The remaining seconds of a strip (start, end], positive and finite, or
/// None for an empty strip (the long-run stay weights).
fn strip_seconds(start_ns: u64, end_ns: u64) -> Option<f64> {
    let seconds = end_ns.saturating_sub(start_ns) as f64 / 1e9;
    (seconds.is_finite() && seconds > 0.0).then_some(seconds)
}

/// Steps 2–4: the disposal rows from the switched points of `ordinary`,
/// G at T_g, then back to T.
fn disposal(inputs: &ReleaseInputs<'_>, ordinary: &Representatives, budget: f64, work: &mut dyn SolverWork) -> Result<Disposal> {
    let constraints = inputs.economics.constraints;
    let tick = inputs.economics.tick_atoms;
    let switch = Switch::new(ordinary, &DisposalPolicy { contract: inputs.contract }, constraints, work)?;
    // The disposal rows serve the strip (T, T_g]: their reached points'
    // stay weights are taken over it.
    let mut representatives = Representatives::default();
    representatives.horizon_seconds = strip_seconds(inputs.operating_end_ns, inputs.cutoff_ns);
    switch.add_points(&mut representatives, tick)?;
    let rows = build_rows(&mut representatives, inputs.law, &DisposalPolicy { contract: inputs.contract }, inputs.disposal_economics, None, work)?;
    let settled_rows: Vec<bool> = representatives.leaves.iter().map(|leaf| settled(&leaf.class)).collect();
    let g = settle_until_flat(&midpoint(&rows), &settled_rows, budget / 2.0, inputs.after_cutoff, work)?;
    // The enclosure carried by the same transience factor N/(1 − ρ).
    let factor = if g.block == 0 { 0.0 } else { g.block as f64 / (1.0 - g.contraction) };
    let departure = (0..rows.len()).filter(|&i| g.available[i] && !settled_rows[i])
        .map(|i| -rows.diagonal[i]).fold(0.0_f64, f64::max);
    let half = reward_half(&rows, &g.available);
    let enclosure = if departure > 0.0 { 2.0 * half / departure * factor } else { 0.0 };
    let at_cutoff = Terminal { values: g.values, available: g.available, span_error: g.span_error, enclosure };
    let (at_operating_end, _) = propagate(
        &rows, &representatives, at_cutoff, inputs.operating_end_ns, inputs.cutoff_ns, inputs.funding,
        inputs.contract, constraints, budget / 2.0, None, work,
    )?;
    Ok(Disposal { representatives, at_operating_end })
}

/// The switch jump at T from `ordinary` into the disposal values: its
/// reward and successor law per ordinary row, and the terminal it gives.
fn switch_terminal(
    inputs: &ReleaseInputs<'_>, ordinary: &Representatives, disposal: &Disposal, work: &mut dyn SolverWork,
) -> Result<(Terminal, Vec<Interval>, Vec<Vec<(usize, f64)>>)> {
    let switch = Switch::new(ordinary, &DisposalPolicy { contract: inputs.contract }, inputs.economics.constraints, work)?;
    let successors = switch.successors(&disposal.representatives, inputs.economics.tick_atoms)?;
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
    /// The value at T after the switch into the disposal (the ordinary
    /// terminal G): the base of the §6.2 refresh defect.
    switched: Terminal,
}

/// Rows of every band on one representation. Each band's build may reach
/// new leaves and give arrival points; the points are then frozen as
/// exposure and every band rebuilt, until a pass reaches no new leaf, so
/// all bands read the same integration points.
fn band_rows(
    inputs: &ReleaseInputs<'_>, representatives: &mut Representatives, policies: &[&ReferencePolicy],
    work: &mut dyn SolverWork,
) -> Result<Vec<JointRows>> {
    loop {
        let leaves = representatives.leaves.len();
        let rows = policies.iter()
            .map(|policy| build_rows(representatives, inputs.law, *policy, inputs.economics, None, work))
            .collect::<Result<Vec<_>>>()?;
        // Stable: no new leaf and no arrival (every point is a frozen one).
        if representatives.leaves.len() == leaves && rows.iter().all(|rows| rows.len() == leaves)
            && representatives.leaves.iter().all(|leaf| leaf.arrivals.is_empty())
        {
            return Ok(rows);
        }
        *representatives = frozen(representatives);
    }
}

fn ordinary_values(
    inputs: &ReleaseInputs<'_>, representatives: Representatives, bands: Vec<Band>, disposal: &Disposal,
    tail_budget: f64, interpolation_budget: f64, work: &mut dyn SolverWork,
) -> Result<Evaluated> {
    let (mut terminal, _, _) = switch_terminal(inputs, &representatives, disposal, work)?;
    let switched = terminal.clone();
    let total = (inputs.operating_end_ns - inputs.now_ns) as f64;
    let mut pieces = Vec::new();
    for band in bands.iter().rev() {
        let share = tail_budget * (band.end_ns - band.start_ns) as f64 / total;
        let (next, band_pieces) = propagate(
            &band.rows, &representatives, terminal, band.start_ns, band.end_ns, inputs.funding, inputs.contract,
            inputs.economics.constraints, share, Some(interpolation_budget), work,
        )?;
        pieces.extend(band_pieces);
        terminal = next;
    }
    Ok(Evaluated { representatives, bands, pieces, switched, weights: std::cell::OnceCell::new() })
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
fn at_cut(evaluated: &Evaluated) -> Result<(&NodeValue, &[bool])> {
    let start = evaluated.bands.first().ok_or("release has no band")?.start_ns;
    let piece = evaluated.pieces.iter().find(|piece| piece.start_ns == start).ok_or("release has no piece at the cut")?;
    let node = piece.values.nodes.last().ok_or("release piece has no node")?;
    Ok((node, &piece.values.available))
}

/// Each comparison point's action difference at the cut on one evaluation,
/// A_c = w_aᵀV − w_0ᵀV with its numerical error ‖w_a − w_0‖₁E_V/2 (§5.1),
/// or None where a staged state has no available row there.
fn comparison_differences(
    inputs: &ReleaseInputs<'_>, evaluated: &Evaluated, work: &mut dyn SolverWork,
) -> Result<Vec<Option<(f64, f64)>>> {
    let tick = inputs.economics.tick_atoms;
    let (node, available) = at_cut(evaluated)?;
    let weights = |law: &[(ModelState, f64)]| -> Result<Option<Vec<(usize, f64)>>> {
        let total: f64 = law.iter().map(|(_, mass)| mass).sum();
        if !(total > 0.0) {
            return Ok(None);
        }
        let mut out: BTreeMap<usize, f64> = BTreeMap::new();
        for (state, mass) in law {
            match evaluated.representatives.project(state, tick)? {
                Projection::Leaf(row) if available[row] => *out.entry(row).or_insert(0.0) += mass / total,
                _ => return Ok(None),
            }
        }
        Ok(Some(out.into_iter().collect()))
    };
    let mut out = Vec::with_capacity(inputs.comparisons.len());
    for comparison in inputs.comparisons {
        work.charge(comparison.action.len() + comparison.baseline.len() + 1)?;
        let (Some(action), Some(baseline)) = (weights(&comparison.action)?, weights(&comparison.baseline)?) else {
            out.push(None);
            continue;
        };
        let read = |weights: &[(usize, f64)]| weights.iter().map(|&(row, weight)| weight * node.values[row]).sum::<f64>();
        let difference = read(&action) - read(&baseline);
        let rounding = 4.0 * EPS * (action.len() + baseline.len() + 1) as f64 * node.values.iter().fold(0.0_f64, |most, v| most.max(v.abs()));
        out.push(Some((difference, action_difference_error(&action, &baseline, node.span_error, rounding)?)));
    }
    Ok(out)
}

/// Whether a refinement's rebuilt solve confirms it at the same comparison
/// points (`kernel::refine` module doc): a split must move some action
/// difference beyond both numerical errors (it resolves what the coarse
/// leaf hid); a merge must move none beyond them (it is harmless). Neither
/// may lose a comparison that was read. The caller compares a merge with
/// the values after the last accepted split (or the first solve), so a
/// chain of merges cannot accumulate moves that each stay within errors.
fn confirmed(split: bool, before: &[Option<(f64, f64)>], after: &[Option<(f64, f64)>]) -> bool {
    if before.len() != after.len()
        // A comparison read before and lost after is a change, whatever the
        // refinement: never accepted on the others' movement.
        || before.iter().zip(after).any(|(b, a)| b.is_some() && a.is_none())
    {
        return false;
    }
    let moved = |b: &Option<(f64, f64)>, a: &Option<(f64, f64)>| match (b, a) {
        (Some((old, old_error)), Some((new, new_error))) => Some((new - old).abs() > old_error + new_error),
        _ => None,
    };
    if split {
        before.iter().zip(after).any(|(b, a)| moved(b, a) == Some(true))
    } else {
        before.iter().zip(after).all(|(b, a)| b.is_none() || moved(b, a) == Some(false))
    }
}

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
/// from row i's integration point z through mark m weighs
/// O_i·(ω_z/W_i)·rate·p — O_i the row's expected occupancy in the band
/// under π from the cut's exposure (`band_occupancy`), so rows count by
/// how often π actually arrives there. An observation that no occupied row
/// reaches (π never arrives; it can matter only to a paired proposal) is
/// weighed by its rows' own conditional point law. Either way the hidden
/// states of one observation are integrated before the plan is chosen
/// (`common_action`).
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
    for (row, leaf) in evaluated.representatives.leaves.iter().enumerate() {
        if !values.available[row] {
            continue;
        }
        let leaf_points = leaf.points();
        let total: f64 = leaf_points.iter().map(|(_, weight)| weight).sum();
        for (state, weight) in &leaf_points {
            let share = weight / total;
            events.clear();
            inputs.law.predict(state, &mut events, work)?;
            for event in &events {
                for mark in event.marks.iter().filter(|mark| mark.observed) {
                    let flux = share * event.rate * mark.probability;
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
                    // there has no depth law (`Domain::depth_at_cut`).
                    let domain = Domain { depth: None, ..inputs.domain };
                    for_each_candidate(&observed, &domain, tick, work, &mut |plan, work| {
                        let Ok(changes) = materialize(&observed, plan, tick) else { return Ok(()) };
                        let value = match score_reaction(state, mark, changes, evaluated, values, node, span_error, span, economics)? {
                            Reaction::Value(value) => value,
                            Reaction::Outside(successor) => {
                                outside.push((successor, flux));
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
    let tick = inputs.economics.tick_atoms;
    let n = evaluated.representatives.leaves.len();
    let mut out = vec![None; evaluated.bands.len()];
    let mut law = vec![0.0; n];
    for (state, weight) in inputs.exposure {
        if let Projection::Leaf(row) = evaluated.representatives.project(state, tick)? {
            law[row] += weight;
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
    let rows_points = points(&evaluated.representatives);
    // L1 error of the law carried into the next piece (probability).
    let mut carried = 0.0_f64;
    for (index, range) in evaluated.bands.iter().enumerate() {
        let mut occupied = vec![0.0; n];
        // L1 error of this band's occupancy (seconds × probability).
        let mut error = 0.0_f64;
        let mut at = range.start_ns;
        let mut stops: Vec<(u64, Option<FundingSettlement>)> = inputs.funding.iter()
            .filter(|settlement| settlement.at_ns > range.start_ns && settlement.at_ns <= range.end_ns)
            .map(|settlement| (settlement.at_ns, Some(*settlement))).collect();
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
                carried += forward.law_error;
                for (sum, add) in occupied.iter_mut().zip(&forward.occupancy) {
                    *sum += add;
                }
                law = forward.law;
                at = until;
            }
            if let Some(settlement) = settlement {
                let (_, successors) = funding_jump(&rows_points, inputs.contract, Interval::point(settlement.point_rate), inputs.economics.constraints)?;
                let mut moved = vec![0.0; n];
                for (row, mass) in law.iter().enumerate() {
                    match successors.get(row).filter(|list| !list.is_empty()) {
                        Some(list) => for &(target, weight) in list {
                            moved[target] += mass * weight;
                        },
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
/// state (integration point and mark) that gives the observation, built
/// from the decision's own per-state `decide::PlanValue`s
/// (`decide::score`): Σ weight·Q, Σ weight·(reward half-width), the
/// weighted successor rows, the weight total and the hidden states it was
/// valued at. The integrated law is the mixture of its successors, so its
/// value weights are the mixture of theirs.
#[derive(Clone, Debug, Default)]
struct Integrated {
    q: f64,
    rounding: f64,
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
            span_error,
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
    node: usize, span_error: f64, span: f64, economics: &RowEconomics<'_>,
) -> Result<Reaction> {
    let (successor, reward) = match mark_successor(state, mark, &Fixed(changes), economics) {
        Ok(successor) => successor,
        Err(error) if error.starts_with("Unknown") => return Ok(Reaction::Unavailable),
        Err(error) => return Err(error),
    };
    let Projection::Leaf(row) = evaluated.representatives.project(&successor, economics.tick_atoms)? else {
        return Ok(Reaction::Outside(successor));
    };
    if !values.available[row] {
        // A row π never reaches has no integration point yet: it takes
        // the candidate's successor in, as a new row does.
        if evaluated.representatives.leaves[row].points().is_empty() {
            return Ok(Reaction::Outside(successor));
        }
        return Ok(Reaction::Unavailable);
    }
    // The decision's own Q(a) = j + wᵀV (`decide::score`) on the reaction's
    // one successor: its reward is the staged immediate reward.
    let staged = super::pipeline::Staged { states: vec![(successor, 1.0)], immediate: reward, error: 0.0 };
    let read = ValueRead {
        value: values.nodes[node].values[row], weights: vec![(row, 1.0)], span_error,
        span,
    };
    match super::decide::score(economics.constraints, &staged, read) {
        Ok(value) => Ok(Reaction::Value(value)),
        Err(reason) if reason.starts_with("Unknown") => Ok(Reaction::Unavailable),
        Err(reason) => Err(reason),
    }
}

/// The representation with each leaf's current integration points as its
/// exposure: a fixed aggregation, rebuilt rows read the same points.
fn frozen(representatives: &Representatives) -> Representatives {
    let mut out = representatives.clone();
    for leaf in &mut out.leaves {
        let points = leaf.points();
        leaf.exposure = points;
        leaf.arrivals.clear();
    }
    out
}

/// The proof of §5.3 for π' against π on one band (module doc): the
/// residual at every node of the band's pieces. The improvement holds on
/// [start, split) for the latest node time `split` before the earliest
/// node that fails (or the band's end when none fails): there
/// δV(split) = 0 (π is kept after it) and ρ ≥ 0 at every node before it.
/// None when no node after the start is proved. On the frozen points the
/// calendar jumps and the switch read the same points, so they are equal.
fn improvement_split(
    current: &Evaluated, band: usize, proposed_representatives: &Representatives, proposed_rows: &JointRows,
    work: &mut dyn SolverWork,
) -> Result<Option<u64>> {
    if proposed_representatives.leaves.len() != current.representatives.leaves.len() {
        return Ok(None);
    }
    let range = &current.bands[band];
    // The same midpoint model the values solve.
    let (current_rows, proposed_rows) = (midpoint(&range.rows), midpoint(proposed_rows));
    let mut nodes: Vec<(u64, bool)> = Vec::new();
    for piece in current.pieces.iter().filter(|piece| piece.start_ns >= range.start_ns && piece.end_ns <= range.end_ns) {
        let available = &piece.values.available;
        let n = available.len();
        let closed_both = (0..n).filter(|&i| available[i]).all(|i| {
            proposed_rows.status[i] == RowStatus::Built
                && proposed_rows.column[proposed_rows.row_start[i]..proposed_rows.row_start[i + 1]].iter().all(|&j| available[j])
        });
        for node in &piece.values.nodes {
            let offset = (node.seconds * 1e9).round() as u64;
            let at_ns = piece.end_ns.saturating_sub(offset).max(piece.start_ns);
            let proven = closed_both && {
                work.charge(proposed_rows.column.len() + current_rows.column.len() + n)?;
                improvement_residual(
                    &current_rows, &proposed_rows, &node.values, node.span_error + piece.interpolation_error, available,
                )?
            };
            nodes.push((at_ns, proven));
        }
    }
    let first_failure = nodes.iter().filter(|(_, proven)| !proven).map(|(at, _)| *at).min();
    let split = match first_failure {
        None => Some(range.end_ns),
        Some(failure) => nodes.iter().filter(|(at, proven)| *proven && *at < failure).map(|(at, _)| *at).max(),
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
    let n = current.representatives.leaves.len();
    if proposed.representatives.leaves.len() != n || proposed.bands.len() != current.bands.len() {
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
    if (0..n).any(|i| available[i] && new_pieces.iter().any(|piece| !piece.values.available[i]))
        || (0..n).any(|i| available[i] && (new_rows.status[i] != RowStatus::Built || old_rows.status[i] != RowStatus::Built))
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
    let reward_gap = new_rows.reward[anchor].midpoint() - old_rows.reward[anchor].midpoint();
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
            let delta: Vec<f64> = (0..n).map(|j| {
                (new_values[j] - new_values[anchor]) - (old_values[j] - old_values[anchor])
            }).collect();
            let (new_flow, new_magnitude) = flow(&new_rows, &delta);
            let (plus, plus_magnitude) = flow(&new_rows, &old_values);
            let (minus, minus_magnitude) = flow(&old_rows, &old_values);
            let g = new_flow + reward_gap + plus - minus;
            let g_error = new_departure * (old_error + new_error) + (new_departure + old_departure) * old_error
                + gamma(old_rows.row_start[anchor + 1] - old_rows.row_start[anchor] + new_rows.row_start[anchor + 1] - new_rows.row_start[anchor] + 4)
                    * (new_magnitude + plus_magnitude + minus_magnitude + reward_gap.abs());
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

/// Evidence for a background refresh (§6.2): a bound on how far the value
/// a decision reads at `at_ns` moves when the frozen model is replaced.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RefreshEvidence {
    pub at_ns: u64,
    /// Span bound of V_new − V̂_old at `at_ns` over the published rows.
    pub value_change: f64,
}

/// One evaluated legal candidate as the refresh judges it. With the
/// differences against the baseline (subscript a − 0), the new action
/// difference minus the published one is
///   ΔA = Δj + w'ᵀV' − wᵀV = Δj + w'ᵀ(V' − V) + (w' − w)ᵀV,
/// so `weight_distance` is the NEW stage's ‖w'_a − w'_0‖₁ (it carries the
/// value change: |w'ᵀΔV| ≤ ‖w'_a − w'_0‖₁·change/2, the difference of two
/// laws summing to zero) and `other_change` bounds
/// |Δj_a − Δj_0| + |((w'_a − w'_0) − (w_a − w_0))ᵀ V| on the published V
/// (immediate reward and projection; USDC), both computed by the decision
/// side (A3) from the new and old stage of the same plan (§6.2 "实际
/// Δj,Δw 也进入 ΔA"). `b` is the published B = A − ε; B also moves with
/// ε: `error_change` bounds |ε'_a − ε_a|, ε' the numerical error of the
/// new stage's action difference read on the published table (its weights,
/// rounding and truncation; `decide::advantage`), computed by A3 likewise.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RefreshCandidate {
    pub b: f64,
    pub weight_distance: f64,
    pub other_change: f64,
    pub error_change: f64,
}

impl RefreshEvidence {
    /// Whether the change can alter a decision: a candidate whose action
    /// difference may move across zero, or two whose order may swap. B
    /// moves by at most ‖w'_a − w'_0‖₁·change/2 + other_change (A) plus
    /// error_change (ε).
    pub(crate) fn may_change(&self, candidates: &[RefreshCandidate]) -> bool {
        let shift = |candidate: &RefreshCandidate| {
            (candidate.weight_distance * self.value_change / 2.0 + candidate.other_change + candidate.error_change)
                * (1.0 + 4.0 * EPS)
        };
        candidates.iter().any(|candidate| candidate.b.abs() <= shift(candidate))
            || candidates.iter().enumerate().any(|(i, first)| {
                candidates[i + 1..].iter().any(|second| (first.b - second.b).abs() <= shift(first) + shift(second))
            })
    }
}

impl PublishedValue {
    /// The refresh defect of §6.2 on the same states, references and
    /// calendar: the old values put into the new frozen equation,
    /// R_new = Δb + ΔL V_old, on every ordinary band from T back to
    /// `at_ns`, and the terminal change ΔG at T from the new disposal on
    /// the same switched points. span(δV) ≤ span(ΔG) + ∫ span(R_new): e^{sL}
    /// and the normalized calendar jumps are span non-expansive. R_new is
    /// affine between nodes of the published (piecewise linear) values, so
    /// the span at the endpoints bounds it, plus (dep_new + dep_old) times
    /// the read error (the old numerical defect). The read error at
    /// `at_ns` is added once. None: the new law reaches a state the old
    /// rows do not have, or the change is not boundable on them — the
    /// release must be recomputed (§6.2 "不可界定...明确失效/重算").
    pub(crate) fn refresh_evidence(
        &self, inputs: &ReleaseInputs<'_>, at_ns: u64, work: &mut dyn SolverWork,
    ) -> Result<Option<RefreshEvidence>> {
        if !(inputs.now_ns <= at_ns && at_ns < self.operating_end_ns) || inputs.operating_end_ns != self.operating_end_ns {
            return Ok(None);
        }
        // Another settlement set or window, other constraint prices or
        // another contract: not bounded here (the calendar or authorization
        // change triggers the recompute on its own). A settlement of the same
        // set at another forecast rate changes its jump reward:
        // δV(t⁻) = J δV(t⁺) + Δr, the successor law J unchanged (checked),
        // so it adds span(Δr) (J is span non-expansive).
        let calendar: Vec<FundingSettlement> = inputs.funding.iter().copied()
            .filter(|settlement| settlement.at_ns > at_ns && settlement.at_ns <= inputs.cutoff_ns).collect();
        let published: Vec<FundingSettlement> = self.funding.iter().copied().filter(|settlement| settlement.at_ns > at_ns).collect();
        if calendar.len() != published.len()
            || calendar.iter().zip(&published).any(|(new, old)| (new.at_ns, new.window_ns) != (old.at_ns, old.window_ns))
            || *inputs.economics.constraints != self.constraints
            || crate::joint::controller::fingerprint(inputs.contract)? != self.contract_sha256
        {
            return Ok(None);
        }
        let representatives = frozen(&self.representatives);
        let n = representatives.leaves.len();
        let mut jump_change = 0.0_f64;
        let rows_points = points(&representatives);
        for (new, old) in calendar.iter().zip(&published) {
            if new.point_rate == old.point_rate {
                continue;
            }
            let jump = |rate: f64| funding_jump(&rows_points, inputs.contract, Interval::point(rate), inputs.economics.constraints);
            let ((new_reward, new_successors), (old_reward, old_successors)) = (jump(new.point_rate)?, jump(old.point_rate)?);
            if new_successors != old_successors {
                return Ok(None);
            }
            // The rows that have a value just before this settlement: those
            // of the piece ending at it (the ordinary terminal's at T or later).
            let available = self.pieces.iter().find(|piece| piece.end_ns == new.at_ns)
                .map_or(&self.switched.available, |piece| &piece.values.available);
            let (mut low, mut high, mut magnitude) = (f64::INFINITY, f64::NEG_INFINITY, 0.0_f64);
            for ((a, b), _) in new_reward.iter().zip(&old_reward).zip(available).filter(|(_, available)| **available) {
                if !(a.lower.is_finite() && a.upper.is_finite() && b.lower.is_finite() && b.upper.is_finite()) {
                    // An available row's jump reward without a value: not
                    // bounded here. Unavailable rows have no value to move.
                    return Ok(None);
                }
                let gap = a.midpoint() - b.midpoint();
                low = low.min(gap);
                high = high.max(gap);
                magnitude = magnitude.max(a.midpoint().abs()).max(b.midpoint().abs());
            }
            if low <= high {
                jump_change += (high - low) + 4.0 * EPS * magnitude;
            }
        }
        let new_disposal = disposal(inputs, &representatives, inputs.budget / 4.0, work)?;
        let (switched, _, _) = switch_terminal(inputs, &representatives, &new_disposal, work)?;
        let old = &self.switched;
        if switched.values.len() != n || (0..n).any(|i| old.available[i] && !switched.available[i]) {
            return Ok(None);
        }
        let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
        for i in (0..n).filter(|&i| old.available[i]) {
            let gap = switched.values[i] - old.values[i];
            low = low.min(gap);
            high = high.max(gap);
        }
        let mut change = if low <= high { high - low } else { 0.0 }
            + switched.span_error + old.span_error + switched.enclosure + old.enclosure + jump_change;
        let mut read_error = None;
        for band in &self.bands {
            if band.end_ns <= at_ns {
                continue;
            }
            let mut scratch = representatives.clone();
            let new_rows = build_rows(&mut scratch, inputs.law, &band.policy, inputs.economics, None, work)?;
            if scratch.leaves.len() != n || new_rows.len() != n {
                return Ok(None);
            }
            let (old_rows, new_rows) = (midpoint(&band.rows), midpoint(&new_rows));
            for piece in self.pieces.iter().filter(|piece| piece.start_ns >= band.start_ns && piece.end_ns <= band.end_ns && piece.end_ns > at_ns) {
                let available = &piece.values.available;
                if (0..n).any(|i| available[i] && (new_rows.status[i] != RowStatus::Built
                    || new_rows.column[new_rows.row_start[i]..new_rows.row_start[i + 1]].iter().any(|&j| !available[j])))
                {
                    return Ok(None);
                }
                let departure = |rows: &JointRows| (0..n).filter(|&i| available[i]).map(|i| -rows.diagonal[i]).fold(0.0_f64, f64::max);
                let rates = departure(&new_rows) + departure(&old_rows);
                // Remaining seconds inside the piece at `at_ns`.
                let reach = (piece.end_ns - at_ns.max(piece.start_ns)) as f64 / 1e9;
                let mut grid: Vec<f64> = piece.values.nodes.iter().map(|node| node.seconds).filter(|&s| s < reach).collect();
                grid.push(reach);
                work.charge(grid.len().saturating_mul(new_rows.column.len() + old_rows.column.len() + n))?;
                let mut previous: Option<(f64, f64)> = None;
                for &seconds in &grid {
                    let (values, error) = read_piece(piece, seconds);
                    let (mut r_low, mut r_high, mut magnitude) = (f64::INFINITY, f64::NEG_INFINITY, 0.0_f64);
                    for i in (0..n).filter(|&i| available[i]) {
                        let mut residual = new_rows.reward[i].midpoint() - old_rows.reward[i].midpoint();
                        for (rows, sign) in [(&new_rows, 1.0), (&old_rows, -1.0)] {
                            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                                let term = sign * rows.rate[entry] * (values[rows.column[entry]] - values[i]);
                                residual += term;
                                magnitude = magnitude.max(term.abs());
                            }
                        }
                        r_low = r_low.min(residual);
                        r_high = r_high.max(residual);
                    }
                    // Between nodes the true V_old leaves the linear read by
                    // the piece's interpolation error (none in a node read).
                    let span = if r_low <= r_high { r_high - r_low } else { 0.0 }
                        + 2.0 * rates * (error + piece.interpolation_error) + gamma(new_rows.column.len() + old_rows.column.len() + 4) * 2.0 * magnitude * n as f64;
                    if let Some((before, before_span)) = previous {
                        change += (seconds - before) * before_span.max(span);
                    }
                    previous = Some((seconds, span));
                    if piece.start_ns <= at_ns && seconds == reach {
                        read_error = Some(error);
                    }
                }
            }
        }
        let Some(read_error) = read_error else { return Ok(None) };
        Ok(Some(RefreshEvidence { at_ns, value_change: (change + read_error) * (1.0 + 8.0 * EPS) }))
    }
}

/// Whether a release's Funding calendar still holds: the same settlement
/// set with the same windows (rates may differ: their cash enters the
/// jump; a different set or window changes the calendar mapping).
fn same_calendar(published: &[FundingSettlement], calendar: &[FundingSettlement]) -> bool {
    published.len() == calendar.len()
        && published.iter().zip(calendar).all(|(old, new)| (old.at_ns, old.window_ns) == (new.at_ns, new.window_ns))
}

/// The new model's defect of the published strip Ṽ on one interval
/// [s_k, s_k + w] (remaining seconds): Ṽ is linear there with slope m, so
/// R(τ) = b + L Ṽ(τ) − m is affine, from R⁺ = b + L Ṽ_k − m to
/// R⁻ = b + L Ṽ_{k+1} − m (rows outside `available` are 0), and the
/// largest rounding of a computed entry (γ_{nnz+4} times its ℓ¹ terms).
struct Defect {
    start: Vec<f64>,
    end: Vec<f64>,
    rounding: f64,
}

fn defect(rows: &JointRows, from: &[f64], to: &[f64], width: f64, available: &[bool]) -> Defect {
    let n = rows.len();
    let mut rounding = 0.0_f64;
    let mut at = |values: &[f64], i: usize| -> f64 {
        let slope = (to[i] - from[i]) / width;
        let mut sum = rows.reward[i].midpoint() - slope;
        let mut magnitude = rows.reward[i].midpoint().abs() + slope.abs();
        for entry in rows.row_start[i]..rows.row_start[i + 1] {
            let term = rows.rate[entry] * (values[rows.column[entry]] - values[i]);
            sum += term;
            magnitude += term.abs();
        }
        rounding = rounding.max(gamma(rows.row_start[i + 1] - rows.row_start[i] + 4) * magnitude);
        sum
    };
    let start = (0..n).map(|i| if available[i] { at(from, i) } else { 0.0 }).collect();
    let end = (0..n).map(|i| if available[i] { at(to, i) } else { 0.0 }).collect();
    Defect { start, end, rounding }
}

/// span over `available` of a − b.
fn span_gap(a: &[f64], b: &[f64], available: &[bool]) -> f64 {
    let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
    for i in (0..a.len()).filter(|&i| available[i]) {
        let gap = a[i] - b[i];
        low = low.min(gap);
        high = high.max(gap);
    }
    if low <= high { high - low } else { 0.0 }
}

/// The incremental strip (final design "R4 最终收尾 / A2 参考策略与增量
/// 发布"), on the published bands and pieces Ṽ and the new model: the
/// new terminal at T (`switched`), each band's new rows (`new_rows`, the
/// bands' order) and the new settlements (`settle`, on V_new). Backward
/// from T, piece by piece: δ = V_new − Ṽ obeys, exactly,
///
///   δ' = L_new δ + R(τ),  R = b_new + L_new Ṽ − ∂Ṽ (affine per interval),
///   δ(0) = V_new − Ṽ at the piece's start (the terminal or the jump),
///
/// so the increment corrects the published approximation. Consecutive
/// intervals form a stretch while the forcing's variation fits its share
/// of the budget; each stretch is one multi-node propagation of δ with R
/// held at the stretch's first value R̄, and the truth's gap obeys
/// e' = L e + (R − R̄): with e^{uL} span non-expansive and R − R̄ affine on
/// each interval, span(e) grows by at most Σ w·max(span(R⁺ − R̄),
/// span(R⁻ − R̄)). The node certificate is the propagation's own error
/// (from the carried one) plus that integral: the same node error a full
/// release reports, its interpolation error computed the same way. Rows
/// are those available in both Ṽ and V_new, closed under the new rows.
/// Enclosures are the full release's: the new terminal's, each
/// settlement's support and timing (`settle`), 2·s·half-width of the new
/// interval rewards. Each node is re-centered at the first available row.
/// None when a node's certificate exceeds `budget`, a stretch's solve does
/// not keep the rows, or the work spent since `started` reaches
/// `full_work` (checked after every stretch).
#[allow(clippy::too_many_arguments)]
fn increment(
    bands: &[Band], pieces: &[PublishedPiece], switched: Terminal, new_rows: &[JointRows],
    calendar: &[FundingSettlement], budget: f64,
    settle: &mut dyn FnMut(Terminal, &FundingSettlement, &JointRows) -> Result<Terminal>,
    started: usize, full_work: usize, work: &mut dyn SolverWork,
) -> Result<Option<(Vec<Band>, Vec<PublishedPiece>)>> {
    let over = |work: &dyn SolverWork| started.saturating_sub(work.remaining()) >= full_work;
    let (Some(first), Some(last)) = (bands.first(), bands.last()) else { return Ok(None) };
    if new_rows.len() != bands.len() {
        return Ok(None);
    }
    let n = switched.values.len();
    // The forcing's variation rate: half the budget spread over the strip,
    // as the full release spreads its tail budget.
    let total_seconds = (last.end_ns - first.start_ns) as f64 / 1e9;
    let rate = budget / 2.0 / total_seconds;
    let mut after = switched;
    let mut out_bands = Vec::with_capacity(bands.len());
    let mut out_pieces = Vec::with_capacity(pieces.len());
    for (band, rows) in bands.iter().zip(new_rows).rev() {
        if rows.len() != n {
            return Ok(None);
        }
        let mid = midpoint(rows);
        let mut memo = super::value::ReductionMemo::default();
        for piece in pieces.iter().filter(|piece| piece.start_ns >= band.start_ns && piece.end_ns <= band.end_ns) {
            let before = work.remaining();
            for settlement in calendar.iter().filter(|settlement| {
                settlement.at_ns == piece.end_ns && settlement.at_ns > band.start_ns && settlement.at_ns <= band.end_ns
            }) {
                after = settle(after, settlement, &mid)?;
            }
            let old = &piece.values.nodes;
            if old.len() < 2 || piece.values.available.len() != n {
                return Ok(None);
            }
            let both: Vec<bool> = (0..n).map(|i| piece.values.available[i] && after.available[i]).collect();
            let available = closed(&mid, &both);
            let Some(anchor) = available.iter().position(|a| *a) else { return Ok(None) };
            let mut delta: Vec<f64> = (0..n).map(|i| if available[i] { after.values[i] - old[0].values[i] } else { 0.0 }).collect();
            let mut certificate = after.span_error;
            let mut nodes = vec![NodeValue {
                seconds: 0.0, values: old[0].values.iter().zip(&delta).map(|(a, b)| a + b).collect(), span_error: certificate,
            }];
            let defects: Vec<Defect> = old.windows(2)
                .map(|pair| defect(&mid, &pair[0].values, &pair[1].values, pair[1].seconds - pair[0].seconds, &available))
                .collect();
            let mut k = 0;
            while k < defects.len() {
                // The stretch [k, end): R held at R⁺_k while the variation
                // fits rate × its length (at least one interval).
                let held = &defects[k].start;
                let mut variation = vec![0.0];
                let mut end = k;
                while end < defects.len() {
                    let width = old[end + 1].seconds - old[end].seconds;
                    let here = &defects[end];
                    // Each computed entry is within its rounding of R's.
                    let rounding = 2.0 * (defects[k].rounding + here.rounding);
                    let step = width * (span_gap(&here.start, held, &available).max(span_gap(&here.end, held, &available)) + rounding);
                    let total = variation.last().copied().unwrap_or(0.0) + step;
                    if end > k && total > rate * (old[end + 1].seconds - old[k].seconds) {
                        break;
                    }
                    variation.push(total);
                    end += 1;
                }
                let offsets: Vec<f64> = old[k..=end].iter().map(|node| node.seconds - old[k].seconds).collect();
                let mut forced = mid.clone();
                forced.reward = held.iter().map(|&value| Interval::point(value)).collect();
                let stretch_budget = certificate + rate * offsets[offsets.len() - 1];
                let solved = super::value::evaluate_with(&Segment {
                    rows: &forced, terminal: &delta, terminal_span_error: certificate,
                    terminal_available: Some(&available), nodes: &offsets, budget: stretch_budget,
                }, &mut memo, work)?;
                if solved.available != available || solved.nodes.len() != offsets.len() {
                    return Ok(None);
                }
                for (j, node) in solved.nodes.iter().enumerate().skip(1) {
                    let error = (node.span_error + variation[j]) * (1.0 + 4.0 * EPS);
                    if !(error <= budget) {
                        return Ok(None);
                    }
                    nodes.push(NodeValue {
                        seconds: old[k + j].seconds,
                        values: old[k + j].values.iter().zip(&node.values).map(|(a, b)| a + b).collect(),
                        span_error: error,
                    });
                }
                let last = solved.nodes.last().ok_or("missing increment node")?;
                delta = last.values.clone();
                certificate = nodes.last().ok_or("missing increment node")?.span_error;
                k = end;
                if over(work) {
                    return Ok(None);
                }
            }
            // One common anchor for the sum of two separately centered strips.
            for node in &mut nodes {
                let base = node.values[anchor];
                for (value, available) in node.values.iter_mut().zip(&available) {
                    *value = if *available { *value - base } else { 0.0 };
                }
            }
            let seconds = (piece.end_ns - piece.start_ns) as f64 / 1e9;
            let enclosure = after.enclosure + 2.0 * seconds * reward_half(rows, &available);
            let values = CenteredValues {
                available, nodes,
                reduction: super::value::ReductionOutcome::Refused(super::value::ReductionRefusal::NotApplicable),
            };
            let finite: Vec<f64> = after.values.iter().zip(&values.available)
                .map(|(value, available)| if *available { *value } else { 0.0 }).collect();
            let spacing = values.nodes.windows(2).map(|pair| pair[1].seconds - pair[0].seconds).fold(0.0, f64::max);
            let interpolation_error = interpolation_span_error(&mid, &finite, spacing, &values.available)?;
            after = Terminal::of_node(&values, values.nodes.len() - 1, enclosure);
            out_pieces.push(PublishedPiece {
                start_ns: piece.start_ns, end_ns: piece.end_ns, values, interpolation_error, enclosure,
                solve_work: before.saturating_sub(work.remaining()),
            });
        }
        out_bands.push(Band { rows: rows.clone(), ..band.clone() });
    }
    out_bands.reverse();
    Ok(Some((out_bands, out_pieces)))
}

impl PublishedValue {
    /// The compatible incremental release (`increment`): on the same
    /// frozen states, band references, units and calendar mapping (a
    /// release that fails these checks is not extended: None, the full
    /// release). The new disposal and switch give the terminal at T on the
    /// same points, each band's rows are rebuilt under its published
    /// reference, and settlements jump V_new by the full release's rule.
    /// Used only when every node's certificate meets the budget and the
    /// work spent (checked as it goes) stays below what the old pieces'
    /// solves measured. References are kept (improvement waits for a full
    /// release).
    pub(crate) fn incremental(&self, inputs: &ReleaseInputs<'_>, work: &mut dyn SolverWork) -> Result<Option<PublishedValue>> {
        let Some(first) = self.bands.first() else { return Ok(None) };
        if inputs.operating_end_ns != self.operating_end_ns || inputs.now_ns < first.start_ns {
            return Ok(None);
        }
        let calendar: Vec<FundingSettlement> = inputs.funding.iter().copied()
            .filter(|settlement| settlement.at_ns > first.start_ns && settlement.at_ns <= inputs.cutoff_ns).collect();
        let published: Vec<FundingSettlement> = self.funding.iter().copied().filter(|settlement| settlement.at_ns > first.start_ns).collect();
        if !same_calendar(&published, &calendar)
            || *inputs.economics.constraints != self.constraints
            || crate::joint::controller::fingerprint(inputs.contract)? != self.contract_sha256
        {
            return Ok(None);
        }
        let started = work.remaining();
        let full_work: usize = self.pieces.iter().map(|piece| piece.solve_work).fold(0, usize::saturating_add);
        let over = |work: &dyn SolverWork| started.saturating_sub(work.remaining()) >= full_work;
        let representatives = frozen(&self.representatives);
        let n = representatives.leaves.len();
        let new_disposal = disposal(inputs, &representatives, inputs.budget / 4.0, work)?;
        let (switched, _, _) = switch_terminal(inputs, &representatives, &new_disposal, work)?;
        if switched.values.len() != n || over(work) {
            return Ok(None);
        }
        let mut new_rows = Vec::with_capacity(self.bands.len());
        for band in &self.bands {
            let mut scratch = representatives.clone();
            let rows = build_rows(&mut scratch, inputs.law, &band.policy, inputs.economics, None, work)?;
            if scratch.leaves.len() != n || rows.len() != n || over(work) {
                return Ok(None);
            }
            new_rows.push(rows);
        }
        let rows_points = points(&representatives);
        let (contract, constraints) = (inputs.contract, inputs.economics.constraints);
        let mut jump = |terminal: Terminal, settlement: &FundingSettlement, rows: &JointRows| {
            settle(terminal, settlement, &rows_points, contract, constraints, rows)
        };
        let Some((bands, pieces)) = increment(
            &self.bands, &self.pieces, switched.clone(), &new_rows, &calendar, inputs.budget, &mut jump, started, full_work, work,
        )? else {
            return Ok(None);
        };
        Ok(Some(PublishedValue {
            representatives: self.representatives.clone(), bands, pieces, operating_end_ns: self.operating_end_ns,
            improvements: self.improvements, proposal_weights: self.proposal_weights,
            switched, funding: inputs.funding.iter().copied()
                .filter(|settlement| settlement.at_ns > inputs.now_ns && settlement.at_ns <= inputs.cutoff_ns).collect(),
            constraints: inputs.economics.constraints.clone(), contract_sha256: self.contract_sha256.clone(),
        }))
    }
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
    let mut started = std::time::Instant::now();
    let mut finest = build(&inputs, work)?;
    loop {
        let spent = started.elapsed();
        let Some(left) = work.time_left() else { break };
        if left < spent.saturating_mul(2) {
            break;
        }
        inputs.budget /= 4.0;
        started = std::time::Instant::now();
        match build(&inputs, work) {
            Ok(release) => finest = release,
            Err(_) => break,
        }
    }
    Ok(finest)
}

pub(crate) fn build(inputs: &ReleaseInputs<'_>, work: &mut dyn SolverWork) -> Result<PublishedValue> {
    if !(inputs.now_ns < inputs.operating_end_ns && inputs.operating_end_ns <= inputs.cutoff_ns)
        || !(inputs.budget.is_finite() && inputs.budget > 0.0) || inputs.exposure.is_empty()
        || inputs.funding.windows(2).any(|pair| pair[0].at_ns > pair[1].at_ns)
    {
        return Err("invalid release inputs".into());
    }
    let tick = inputs.economics.tick_atoms;
    // Budget shares: disposal ¼, ordinary tails ¼, interpolation ½.
    let (disposal_budget, tail_budget, interpolation_budget) = (inputs.budget / 4.0, inputs.budget / 4.0, inputs.budget / 2.0);
    // The ordinary rows serve the strip from the cut to T: the reached
    // points' stay weights are taken over it (A1 #743).
    let mut representatives = Representatives::default();
    representatives.horizon_seconds = strip_seconds(inputs.now_ns, inputs.operating_end_ns);
    for (state, weight) in inputs.exposure {
        representatives.add_exposure(*state, *weight, tick)?;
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
        // The disposal is kept while every switched point has its row:
        // its values are then those the proved bands were compared on.
        // The check is charged to the release's work like any other step.
        let reusable = match disposal_in {
            Some(disposal) => match Switch::new(&representatives, &DisposalPolicy { contract: inputs.contract }, inputs.economics.constraints, work)
                .and_then(|switch| switch.successors(&disposal.representatives, tick))
            {
                Ok(_) => Some(disposal),
                Err(reason) if super::inventory::solver_resource_exhausted(&reason) => return Err(reason),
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
    // Reassess economic residuals after policy changes as well as at the
    // initial evaluation. Retain the last complete release if a proposed
    // split cannot be evaluated within the available resources.
    // §4.2 step 3 residual refinement (`kernel::refine::propose`) at the
    // decision's comparison points: one split or merge at a time, the rows
    // rebuilt and solved again, kept only if the same comparison points
    // confirm it (`confirmed`); the first unconfirmed proposal list ends it.
    // Without comparison points nothing is proposed.
    let refine_economics = |disposal: &mut Disposal, evaluated: &mut Evaluated,
                            ranges: &[(u64, u64, ReferencePolicy)], work: &mut dyn SolverWork| -> Result<bool> {
        let mut changed = false;
        let seconds = (inputs.operating_end_ns - inputs.now_ns) as f64 / 1e9;
        if inputs.comparisons.is_empty() {
            return Ok(false);
        }
        // Merges are judged against the values after the last accepted
        // split (the first solve until one is): no drift by small steps.
        let mut anchor = match comparison_differences(inputs, evaluated, work) {
            Ok(anchor) => anchor,
            Err(reason) if super::inventory::solver_resource_exhausted(&reason) => return Ok(false),
            Err(reason) => return Err(reason),
        };
        // Rejected proposals may spend at most one complete solve, as
        // measured (the pieces' solve work), before the refinement ends.
        let rejected_cap: usize = evaluated.pieces.iter().map(|piece| piece.solve_work).fold(0, usize::saturating_add);
        let mut rejected_spent = 0usize;
        loop {
            let report = {
                let (node, available) = at_cut(evaluated)?;
                let band = &evaluated.bands[0];
                // An occupation error δ (s·probability) moves a predicted
                // action difference by about δ·span(V)/s: δ = s·budget/span(V)
                // keeps it at the action resolution.
                let value_span = super::value::span_of(&node.values, available);
                let occupation_budget = seconds * inputs.budget / value_span.max(inputs.budget);
                let mut representatives = frozen(&evaluated.representatives);
                let residual = super::kernel::refine::ResidualInputs {
                    law: inputs.law, policy: &band.policy, economics: inputs.economics, rows: &band.rows,
                    values: &node.values, available, value_span_error: node.span_error, seconds,
                    comparisons: inputs.comparisons, occupation_budget,
                };
                match super::kernel::refine::propose(&mut representatives, &residual, work) {
                    Ok(report) => report,
                    Err(reason) if reason.starts_with("Unknown") || super::inventory::solver_resource_exhausted(&reason) => break,
                    Err(reason) => return Err(reason),
                }
            };
            let before = match comparison_differences(inputs, evaluated, work) {
                Ok(before) => before,
                Err(reason) if super::inventory::solver_resource_exhausted(&reason) => break,
                Err(reason) => return Err(reason),
            };
            let mut accepted = false;
            for proposal in report.splits.iter().chain(&report.merges) {
                if rejected_spent >= rejected_cap {
                    return Ok(changed);
                }
                let remaining = work.remaining();
                let mut refined = frozen(&evaluated.representatives);
                let (applied, split) = match proposal.refinement {
                    super::kernel::refine::Refinement::Split { leaf, axis, boundary } => (refined.split(leaf, axis, boundary, tick), true),
                    super::kernel::refine::Refinement::Merge { kept, absorbed } => (refined.merge(kept, absorbed), false),
                };
                if applied.is_err() {
                    continue;
                }
                // The disposal is reused while every switched point keeps
                // its row (`evaluate_bands`): only the ordinary rows change.
                let (next_disposal, next) = match evaluate_bands(refined, ranges, Some(&*disposal), work) {
                    Ok(next) => next,
                    Err(reason) if super::inventory::solver_resource_exhausted(&reason) => return Ok(changed),
                    Err(reason) if reason.starts_with("Unknown") => {
                        // This proposal's rows have an unknown; others may not.
                        rejected_spent = rejected_spent.saturating_add(remaining.saturating_sub(work.remaining()));
                        continue;
                    }
                    Err(reason) => return Err(reason),
                };
                let after = match comparison_differences(inputs, &next, work) {
                    Ok(after) => after,
                    Err(reason) if super::inventory::solver_resource_exhausted(&reason) => return Ok(changed),
                    Err(reason) => return Err(reason),
                };
                let reference = if split { &before } else { &anchor };
                if confirmed(split, reference, &after) {
                    if split {
                        anchor = after;
                    }
                    *disposal = next_disposal;
                    *evaluated = next;
                    changed = true;
                    accepted = true;
                    break;
                }
                rejected_spent = rejected_spent.saturating_add(remaining.saturating_sub(work.remaining()));
            }
            if !accepted {
                break;
            }
        }
        Ok(changed)
    };
    refine_economics(&mut disposal, &mut evaluated, &ranges, work)?;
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
            let attempt = (|| -> Result<Option<(Disposal, Evaluated, Vec<(u64, u64, ReferencePolicy)>)>> {
                let occupancy = weights(inputs, &evaluated, band, work)?;
                let (exits, outside) = improved(inputs, band, &evaluated, occupancy, Stage::Inventory, false, work)?;
                if !outside.is_empty() || exits == ranges[band].2 {
                    return Ok(None);
                }
                let mut exit_ranges = ranges.clone();
                exit_ranges[band].2 = exits;
                let (_, with_exits) = evaluate_bands(frozen(&evaluated.representatives), &exit_ranges, Some(&disposal), work)?;
                if with_exits.representatives.leaves.len() != evaluated.representatives.leaves.len() {
                    return Ok(None);
                }
                let occupancy = weights(inputs, &with_exits, band, work)?;
                let (pair, outside) = improved(inputs, band, &with_exits, occupancy, Stage::Entry, true, work)?;
                if !outside.is_empty() || pair == exit_ranges[band].2 {
                    return Ok(None);
                }
                let mut pair_ranges = ranges.clone();
                pair_ranges[band].2 = pair;
                let (next_disposal, next) = evaluate_bands(frozen(&evaluated.representatives), &pair_ranges, Some(&disposal), work)?;
                Ok(full_improvement(&evaluated, &next, band, work)?.then_some((next_disposal, next, pair_ranges)))
            })();
            match attempt {
                Ok(Some((next_disposal, next, next_ranges))) => {
                    disposal = next_disposal;
                    evaluated = next;
                    ranges = next_ranges;
                    improvements += 1;
                    refine_economics(&mut disposal, &mut evaluated, &ranges, work)?;
                    stage = Stage::Inventory;
                    settled_bands = vec![false; ranges.len()];
                    paired = vec![false; ranges.len()];
                }
                Ok(None) => {}
                Err(error) if super::inventory::solver_resource_exhausted(&error) || error.starts_with("Unknown") => break,
                Err(error) => return Err(error),
            }
            continue;
        };
        let (proposal, outside) = match weights(inputs, &evaluated, band, work)
            .and_then(|occupancy| improved(inputs, band, &evaluated, occupancy, stage, true, work))
        {
            Ok(proposal) => proposal,
            Err(error) if super::inventory::solver_resource_exhausted(&error) => break,
            Err(error) => return Err(error),
        };
        if !outside.is_empty() {
            // Take the candidates' successors in as exposure of new rows
            // and evaluate every band on the extended representation.
            let mut extended = evaluated.representatives.clone();
            for (state, flux) in outside {
                let unreached = match extended.project(&state, tick)? {
                    Projection::NewClass => true,
                    Projection::Leaf(leaf) => extended.leaves[leaf].exposure.is_empty()
                        && extended.leaves[leaf].arrivals.is_empty(),
                };
                if unreached {
                    extended.add_exposure(state, flux, tick)?;
                }
            }
            match evaluate_bands(extended, &ranges, None, work) {
                Ok(next) => (disposal, evaluated) = next,
                Err(error) if super::inventory::solver_resource_exhausted(&error) => break,
                Err(error) => return Err(error),
            }
            refine_economics(&mut disposal, &mut evaluated, &ranges, work)?;
            stage = Stage::Inventory;
            settled_bands = vec![false; ranges.len()];
            paired = vec![false; ranges.len()];
            continue;
        }
        if proposal == ranges[band].2 {
            settled_bands[band] = true;
            continue;
        }
        // π' is compared on the same integration points: every leaf keeps
        // the points π gave it, so the rows differ only by the reactions.
        let mut proposed_representatives = frozen(&evaluated.representatives);
        let step = (|| -> Result<Option<(Disposal, Evaluated, Vec<(u64, u64, ReferencePolicy)>)>> {
            let proposed_rows = build_rows(&mut proposed_representatives, inputs.law, &proposal, inputs.economics, None, work)?;
            let (start, end, policy) = ranges[band].clone();
            let Some(split) = improvement_split(&evaluated, band, &proposed_representatives, &proposed_rows, work)? else {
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
                if refine_economics(&mut disposal, &mut evaluated, &ranges, work)? || stage == Stage::Entry {
                    // A refined representation, or an accepted entry that
                    // reaches new inventory states: restart the seed order.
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
            Err(error) if super::inventory::solver_resource_exhausted(&error) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(PublishedValue {
        representatives: evaluated.representatives,
        bands: evaluated.bands,
        pieces: evaluated.pieces,
        operating_end_ns: inputs.operating_end_ns,
        improvements,
        proposal_weights: evaluated.weights.get().map(|weights| ProposalWeights::of(weights)),
        switched: evaluated.switched,
        funding: inputs.funding.iter().copied().filter(|settlement| settlement.at_ns > inputs.now_ns && settlement.at_ns <= inputs.cutoff_ns).collect(),
        constraints: inputs.economics.constraints.clone(),
        contract_sha256: crate::joint::controller::fingerprint(inputs.contract)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::generator::{ClassKey, Leaf};
    use crate::control::value::evaluate;
    // The one JointRows test constructor (value::tests::chain).
    use crate::control::value::tests::chain;

    /// A published strip for the incremental tests: one band [0, 10 s) on
    /// `rows`, a settlement at 5 s paying `cash` (identity successors), so
    /// two pieces (descending: (5, 10] then (0, 5]) on a 0.25 s grid; G
    /// at T is `terminal`, `available` its mask.
    fn strip(rows: &JointRows, terminal: &[f64], available: &[bool], cash: &[f64]) -> (Vec<Band>, Vec<PublishedPiece>) {
        let n = rows.len();
        let grid: Vec<f64> = (0..=20).map(|k| f64::from(k) * 0.25).collect();
        let solve = |terminal: &[f64], span_error: f64| evaluate(&Segment {
            rows, terminal, terminal_span_error: span_error, terminal_available: Some(available), nodes: &grid, budget: 1e-10,
        }, &mut usize::MAX.clone()).unwrap();
        let late = solve(terminal, 0.0);
        let end = late.nodes.last().unwrap();
        let reward: Vec<Interval> = cash.iter().map(|&c| Interval::point(c)).collect();
        let successors: Vec<Vec<(usize, f64)>> = (0..n).map(|i| vec![(i, 1.0)]).collect();
        let jumped = calendar_jump(&CenteredValues {
            available: late.available.clone(), nodes: vec![end.clone()],
            reduction: crate::control::value::ReductionOutcome::Refused(crate::control::value::ReductionRefusal::NotApplicable),
        }, 0, &CalendarJump { reward: &reward, successors: &successors }).unwrap();
        let early = solve(&jumped.values, jumped.span_error);
        let piece = |start_ns: u64, end_ns: u64, values: CenteredValues| PublishedPiece {
            start_ns, end_ns, values, interpolation_error: 0.0, enclosure: 0.0, solve_work: usize::MAX / 4,
        };
        (
            vec![Band { start_ns: 0, end_ns: 10_000_000_000, policy: ReferencePolicy::default(), rows: rows.clone() }],
            vec![piece(5_000_000_000, 10_000_000_000, late), piece(0, 5_000_000_000, early)],
        )
    }

    fn cash_jump(cash: Vec<f64>) -> impl FnMut(Terminal, &FundingSettlement, &JointRows) -> Result<Terminal> {
        move |terminal: Terminal, _: &FundingSettlement, _: &JointRows| {
            let reward: Vec<Interval> = cash.iter().map(|&c| Interval::point(c)).collect();
            let successors: Vec<Vec<(usize, f64)>> = (0..cash.len()).map(|i| vec![(i, 1.0)]).collect();
            let jumped = calendar_jump(&terminal.centered(), 0, &CalendarJump { reward: &reward, successors: &successors })?;
            Ok(Terminal { values: jumped.values, available: jumped.available, span_error: jumped.span_error, enclosure: terminal.enclosure })
        }
    }

    const MID: FundingSettlement = FundingSettlement {
        at_ns: 5_000_000_000, window_ns: 0, rate: Interval { lower: 0.0, upper: 0.0 }, point_rate: 0.0,
    };

    /// `increment` on a published strip and a new model (rates and rewards
    /// moved, a new settlement cash at 5 s): it returns the new strip, and
    /// at every node its value agrees with a full solve of the new model
    /// (the same jump) within its certificate plus the full solve's own
    /// error; the enclosure carries the new interval rewards' half-width.
    #[test]
    fn the_increment_matches_the_full_new_solve_within_its_certificate() {
        let old = chain(3, &[(0, 1, 1.0), (1, 2, 0.5), (2, 0, 2.0), (0, 2, 0.3)], &[0.2, 1.0, -0.4]);
        let mut new = chain(3, &[(0, 1, 1.1), (1, 2, 0.5), (2, 0, 1.9), (0, 2, 0.3)], &[0.21, 1.0, -0.38]);
        new.reward[1] = Interval { lower: 0.99, upper: 1.01 };
        let terminal = [0.0, 1.0, 0.0];
        let all = [true; 3];
        let (bands, pieces) = strip(&old, &terminal, &all, &[0.0, 0.1, -0.1]);
        let (_, truth) = strip(&midpoint(&new), &terminal, &all, &[0.0, 0.12, -0.1]);
        let switched = Terminal { values: terminal.to_vec(), available: all.to_vec(), span_error: 0.0, enclosure: 0.0 };
        let mut work = usize::MAX;
        let started = work.remaining();
        let (new_bands, new_pieces) = increment(
            &bands, &pieces, switched, std::slice::from_ref(&new), &[MID], 1.0,
            &mut cash_jump(vec![0.0, 0.12, -0.1]), started, usize::MAX, &mut work,
        ).unwrap().expect("a compatible increment within budget");
        assert_eq!(new_bands[0].rows.reward[1], new.reward[1]);
        for (piece, truth) in new_pieces.iter().zip(&truth) {
            assert_eq!(piece.values.available, all.to_vec());
            assert!(piece.enclosure >= 2.0 * 5.0 * 0.01 * (1.0 - 1e-12));
            for (node, exact) in piece.values.nodes.iter().zip(&truth.values.nodes) {
                assert_eq!(node.values[0], 0.0);
                for i in 0..3 {
                    let gap = (node.values[i] - node.values[0]) - (exact.values[i] - exact.values[0]);
                    assert!(gap.abs() <= node.span_error + exact.span_error, "s={} row {i}: {gap} > {}", node.seconds, node.span_error);
                }
            }
        }
    }

    /// The rows come from the new model: a transition the old rows lacked,
    /// into a row the published strip has no value for, takes its source
    /// row out (closed under the new rows), never publishes it with δ = 0.
    #[test]
    fn the_increment_closes_the_rows_under_the_new_transitions() {
        let old = chain(4, &[(0, 1, 1.0), (1, 2, 0.5), (2, 0, 2.0), (3, 0, 1.0)], &[0.2, 1.0, -0.4, 0.0]);
        let new = chain(4, &[(0, 1, 1.0), (1, 2, 0.5), (2, 0, 2.0), (2, 3, 0.2), (3, 0, 1.0)], &[0.2, 1.0, -0.4, 0.0]);
        let terminal = [0.0, 1.0, 0.0, 0.0];
        let (bands, pieces) = strip(&old, &terminal, &[true, true, true, false], &[0.0; 4]);
        assert_eq!(pieces[0].values.available, vec![true, true, true, false]);
        let switched = Terminal { values: terminal.to_vec(), available: vec![true; 4], span_error: 0.0, enclosure: 0.0 };
        let mut work = usize::MAX;
        let started = work.remaining();
        let (_, new_pieces) = increment(
            &bands, &pieces, switched, std::slice::from_ref(&new), &[MID], 1.0,
            &mut cash_jump(vec![0.0; 4]), started, usize::MAX, &mut work,
        ).unwrap().expect("the closed rows remain");
        for piece in &new_pieces {
            assert_eq!(piece.values.available, vec![true, true, false, false]);
        }
    }

    /// The increment stops as soon as its work reaches what the old solves
    /// measured, and when a node's certificate exceeds the budget: None,
    /// the full release runs.
    #[test]
    fn the_increment_stops_on_work_and_on_budget() {
        let old = chain(3, &[(0, 1, 1.0), (1, 2, 0.5), (2, 0, 2.0)], &[0.2, 1.0, -0.4]);
        let new = chain(3, &[(0, 1, 1.5), (1, 2, 0.5), (2, 0, 1.5)], &[0.3, 1.0, -0.4]);
        let terminal = [0.0, 1.0, 0.0];
        let (bands, pieces) = strip(&old, &terminal, &[true; 3], &[0.0; 3]);
        let switched = || Terminal { values: terminal.to_vec(), available: vec![true; 3], span_error: 0.0, enclosure: 0.0 };
        let mut work = usize::MAX;
        let started = work.remaining();
        let stopped = increment(
            &bands, &pieces, switched(), std::slice::from_ref(&new), &[MID], 1.0,
            &mut cash_jump(vec![0.0; 3]), started, 1, &mut work,
        ).unwrap();
        assert!(stopped.is_none());
        // Stopped after its first stretch, not at the end.
        assert!(started - work.remaining() < pieces.iter().map(|piece| piece.values.nodes.len()).sum::<usize>() * 1_000_000);
        let mut work = usize::MAX;
        let started = work.remaining();
        let refused = increment(
            &bands, &pieces, switched(), std::slice::from_ref(&new), &[MID], 1e-15,
            &mut cash_jump(vec![0.0; 3]), started, usize::MAX, &mut work,
        ).unwrap();
        assert!(refused.is_none());
    }

    /// A calendar that no longer maps onto the release (a settlement added
    /// or dropped, a window moved) is not extended: the incremental path
    /// refuses and the full release runs. A different forecast rate alone
    /// keeps the mapping (its cash enters the jump).
    #[test]
    fn an_incremental_release_refuses_a_changed_calendar() {
        let settlement = |at_ns: u64, window_ns: u64, rate: f64| FundingSettlement {
            at_ns, window_ns, rate: Interval::point(rate), point_rate: rate,
        };
        let published = [settlement(8, 8, 1e-4), settlement(16, 8, 1e-4)];
        assert!(same_calendar(&published, &[settlement(8, 8, 2e-4), settlement(16, 8, -1e-4)]));
        assert!(!same_calendar(&published, &[settlement(8, 8, 1e-4)]));
        assert!(!same_calendar(&published, &[settlement(8, 8, 1e-4), settlement(16, 4, 1e-4)]));
        assert!(!same_calendar(&published, &[settlement(8, 8, 1e-4), settlement(12, 8, 1e-4)]));
        assert!(!same_calendar(&published, &[settlement(8, 8, 1e-4), settlement(16, 8, 1e-4), settlement(24, 8, 1e-4)]));
    }

    /// One band [0, 10 s) on two rows (0 flat, 1 holding inventory) with
    /// G = 0 at its end, published on a 1 s node grid.
    fn evaluated(rows: JointRows) -> Evaluated {
        let mut representatives = Representatives::default();
        let class = ClassKey::of(&crate::control::kernel::generator::tests::base());
        for _ in 0..rows.len() {
            representatives.leaves.push(Leaf::whole(class));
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
            pieces: vec![PublishedPiece { start_ns: 0, end_ns, values, interpolation_error, enclosure: 0.0, solve_work: 0 }],
            weights: std::cell::OnceCell::new(),
            switched: Terminal { values: terminal.clone(), available: vec![true; terminal.len()], span_error: 0.0, enclosure: 0.0 },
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

    /// §4.2 step 3: a split is kept only when the rebuilt solve moves some
    /// comparison's action difference beyond both numerical errors; a
    /// merge only when it moves none beyond them and loses none.
    #[test]
    fn refinements_are_confirmed_at_the_same_comparison_points() {
        let before = [Some((0.010, 0.001)), Some((-0.002, 0.001)), None];
        let moved = [Some((0.013, 0.001)), Some((-0.002, 0.001)), None];
        let still = [Some((0.0105, 0.001)), Some((-0.0021, 0.001)), None];
        assert!(confirmed(true, &before, &moved));
        assert!(!confirmed(true, &before, &still));
        assert!(confirmed(false, &before, &still));
        assert!(!confirmed(false, &before, &moved));
        // A merge that leaves a comparison unread is not harmless, and a
        // split may not lose one either, whatever the others moved.
        let lost = [None, Some((-0.002, 0.001)), None];
        assert!(!confirmed(false, &before, &lost));
        let lost_moved = [None, Some((0.004, 0.001)), None];
        assert!(!confirmed(true, &before, &lost_moved));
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

    /// §6.2: a refresh matters only where the bounded value change can
    /// move a candidate's B across zero or swap two candidates.
    #[test]
    fn refresh_evidence_flags_only_decisions_it_can_change() {
        let evidence = RefreshEvidence { at_ns: 0, value_change: 0.002 };
        let candidate = |b: f64, weight_distance: f64, other_change: f64| RefreshCandidate { b, weight_distance, other_change, error_change: 0.0 };
        assert!(evidence.may_change(&[candidate(0.0005, 2.0, 0.0)]));
        assert!(!evidence.may_change(&[candidate(0.01, 2.0, 0.0), candidate(0.003, 1.0, 0.0)]));
        assert!(evidence.may_change(&[candidate(0.01, 2.0, 0.0), candidate(0.0085, 1.0, 0.0)]));
        // A change of the immediate reward alone (Δj) can flip B.
        assert!(evidence.may_change(&[candidate(0.01, 0.0, 0.011)]));
        // Review counterexample: the new stage's ‖w'_a − w'_0‖₁ = 1.5 (not
        // the published 0.5) carries the cross term: change 0.004 moves A by
        // up to 0.003 + other 0.001 ≥ B = 0.0025.
        let refresh = RefreshEvidence { at_ns: 0, value_change: 0.004 };
        assert!(refresh.may_change(&[candidate(0.0025, 1.5, 0.001)]));
        assert!(!refresh.may_change(&[candidate(0.0025, 0.5, 0.0)]));
        // Review counterexample F-a: B = 0.003 (A 0.004, ε 0.001) with
        // shift 0.002 in A stays positive, but ε' up to 0.004 (|Δε| 0.003)
        // can make B' negative: the ε change counts.
        let with_error = RefreshCandidate { b: 0.003, weight_distance: 1.0, other_change: 0.0, error_change: 0.003 };
        assert!(refresh.may_change(&[with_error]));
        assert!(!refresh.may_change(&[RefreshCandidate { error_change: 0.0, ..with_error }]));
    }

    /// A Regular Funding settlement exactly at T belongs to the ordinary
    /// piece ending at T (half-open (start, end]) and only to it: the
    /// disposal range (T, T_g] leaves it out, so the chained propagation
    /// charges it once. Row 0 holds one long lot (cash −q·M·f), row 1 none.
    #[test]
    fn a_settlement_at_t_is_charged_once_in_the_ordinary_piece() {
        let contract = crate::control::kernel::joint_fill::tests::test_contract();
        let constraints = OperatingConstraints { running_risk: 0.5, resources: vec![0.25, 0.0] };
        let rows = chain(2, &[(0, 1, 0.5), (1, 0, 0.5)], &[0.0, 0.0]);
        let mut representatives = Representatives::default();
        for inventory in [1, 0] {
            let mut state = crate::control::kernel::generator::tests::base();
            state.core.inventory = inventory;
            let mut leaf = Leaf::whole(ClassKey::of(&state));
            leaf.exposure = vec![(state, 1.0)];
            representatives.leaves.push(leaf);
        }
        let operating_end_ns = 2_000_000_000;
        let cutoff_ns = 3_000_000_000;
        let settlement = FundingSettlement { at_ns: operating_end_ns, window_ns: 0, rate: Interval::point(1e-4), point_rate: 1e-4 };
        let terminal = || Terminal { values: vec![0.0, 0.0], available: vec![true, true], span_error: 0.0, enclosure: 0.0 };
        let run = |start: u64, end: u64, from: Terminal, funding: &[FundingSettlement]| {
            propagate(&rows, &representatives, from, start, end, funding, &contract, &constraints, 1e-9, None, &mut usize::MAX.clone())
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
        let (cash, _) = funding_jump(&[vec![(representatives.leaves[0].exposure[0].0, 1.0)]], &contract, settlement.rate, &constraints).unwrap();
        let charged = gap(&ordinary_with) - gap(&ordinary_without);
        // e^{sL} shrinks a row gap by e^{−s·(0.5+0.5)} over the 2 s piece.
        let expected = cash[0].midpoint() * (-2.0_f64).exp();
        assert!(cash[0].midpoint() != 0.0);
        assert!((charged - expected).abs() <= 1e-9 + 1e-9 * expected.abs(), "{charged} vs {expected}");
    }
}
