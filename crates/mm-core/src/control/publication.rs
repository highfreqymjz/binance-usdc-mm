//! One value release. A rolling cut propagates inventory and cash on the
//! ordinary operator up to T, with explicit first-exit and T_g envelopes.
//! Only the ordinary observation segment up to H carries turnover.
//! Calendar settlement jumps and the authorized disposal have separate
//! operators. Live rankings and permissions are recomputed at each cut.

mod residual;
mod rolling;
pub(crate) use rolling::Carry;
use std::sync::Arc;
use super::interval::Interval;
use super::inventory::{SolverWork, drop_buffer, grow_buffer, reserve_solver_items};
use super::kernel::generator::{
    JointRows, ModelState, Observable, Representatives,
    RowEconomics,
};

use super::reference::ReferencePolicy;
use super::release::DisposalPolicy;
use super::pipeline::{Branch, Staged};

use crate::Result;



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

pub(crate) fn calendar(
    funding: &super::snapshot::HorizonFundingEvidence, now_ns: u64,
    rolling: bool, work: &mut dyn SolverWork,
) -> Result<Vec<FundingSettlement>> {
    // Cursor zero is the committed cut. Its release calendar starts
    // after that cut and contains only boundaries through T_g.
    // Both schedules are latest first. Preserve the certified order
    // and reject invalid input before pricing rather than sorting it.
    let count = funding.settlements.len().checked_add(funding.disposal.len())
        .ok_or("Funding calendar size overflow")?;
    if rolling && count != 0 {
        return Err("a rolling release has a Funding settlement before its disposal cutoff".into());
    }
    if count != 0 {
        reserve_solver_items::<FundingSettlement>(work, count)?;
    }
    let mut settlements = Vec::with_capacity(count);
    let mut previous = now_ns;
    for settlement in funding.settlements.iter().rev().chain(funding.disposal.iter().rev()) {
        work.charge(1)?;
        if settlement.earliest_ns <= previous || settlement.latest_ns < settlement.earliest_ns
            || settlement.latest_ns > funding.disposal_cutoff_ns
        {
            return Err("Unknown: unordered or uncovered Funding window in the release".into());
        }
        settlements.push(FundingSettlement {
            at_ns: settlement.latest_ns,
            window_ns: settlement.latest_ns - settlement.earliest_ns,
            rate: settlement.rate,
            point_rate: settlement.point_rate,
        });
        previous = settlement.latest_ns;
    }
    Ok(settlements)
}

pub(crate) struct ReleaseInputs<'a> {
    pub first_frontier: bool,
    pub protective: bool,
    pub widened: bool,
    pub reprice: bool,
    pub prior_values: Option<&'a Arc<super::kernel::generator::PriorRows>>,
    pub prior_rows: Option<&'a Arc<super::kernel::generator::PriorRows>>,
    pub market_clock_ns: Option<u64>,
    pub track_volume: bool,
    pub law: &'a super::kernel::market_events::ProductionLaw<'a>,
    pub economics: &'a RowEconomics<'a>,
    /// The disposal's economics: the same, with the taker schedule its
    /// reduce-only market reduction pays.
    pub disposal_economics: &'a RowEconomics<'a>,
    pub contract: &'a crate::contracts::Contract,
    /// The decision exposure: the post-submission states of the decisions
    /// this release serves, with their weights.
    pub baseline: &'a [Staged],
    pub candidates: &'a [Vec<Staged>],
    pub publication_reserve_ns: u64,
    pub refine_ranking: bool,
    pub incumbent: Option<&'a ReleasedTable>,
    pub same_bookings: bool,
    /// The hull of the exposure's reconciled wealth (`decide::Exposure::wealth`).
    pub wealth: Interval,
    /// The resource that ended the exposure's enumeration before every
    /// legal plan was visited (`decide::Exposure::ended`): the plans not
    /// visited seed no row.
    pub exposure_ended: Option<&'a str>,
    pub now_ns: u64,
    /// Inventory continuation cut T, never an emergency trigger.
    pub operating_end_ns: u64,
    /// H ends turnover observation, not the cash path.
    pub bridge_ns: u64,
    /// T_g: residual cash certificate cutoff (≥ T).
    pub cutoff_ns: u64,
    /// Ascending; those in (now, T_g] are applied.
    pub funding: &'a [FundingSettlement],
    /// Span budget of the published value.
    pub budget: f64,
    /// No Funding settlement or other calendar boundary lies in
    /// (now, T_g]: the rows, rewards and terminal are time-homogeneous, so
    /// the values depend only on the remaining economic time and the
    /// release serves every later cut with the same look-ahead
    /// (`ReleasedTable::rolling`). Computation time is then not part of
    /// H: the solve propagates over remaining economic time only.
    pub rolling: bool,
    pub reference: &'a ReferencePolicy,
}

/// One ordinary piece between calendar boundaries: [start, end), its
/// values at remaining seconds 0, h, 2h, …, (end − start) inside the
/// piece, and the interpolation error between neighbouring nodes.
#[derive(Clone, Debug)]
pub(crate) struct PublishedPiece {
    /// Only the initial cut uses these indices, before table compaction.
    refused_dependencies: Vec<usize>,
    /// Reachable ordinary exits, indexed by the compact moment row.
    boundary_dependencies: Vec<BoundaryReach>,
    pub(crate) carry: Option<Carry>,
    pub start_ns: u64,
    pub end_ns: u64,
    /// The physical cumulative cash moments the values came from, read at
    /// any wealth (`ReleasedMoments`).
    pub moments: ReleasedMoments,
    pub reference_wealth: Interval,
    pub interpolation_error: f64,
    /// Span bound of the reward enclosures' effect anywhere in the piece.
    pub enclosure: f64,
    /// The piece's own reward term of that enclosure.
    pub reward: EnclosureTerm,
    /// Sparse work its value solve took (the cap of its forward dual).
    pub solve_work: usize,
}

/// Selected moments and the physical coordinates required for delivery.
/// Generator storage belongs to the solve, not to the delivered value.
#[derive(Debug)]
pub(crate) struct PublishedValue {
    merged_memory_mass: Option<f64>,
    pub generator: Arc<JointRows>,
    pub representatives: Arc<Representatives>,
    pub generator_bytes: u64,
    /// Descending in time: the first piece ends at the bridge.
    pub pieces: Vec<PublishedPiece>,
    pub operating_end_ns: u64,
    /// `ReleaseInputs::bridge_ns`.
    pub bridge_ns: u64,
    /// `ReleaseInputs::rolling`.
    pub rolling: bool,
    /// The disposal's reward term of the enclosure the ordinary terminal
    /// carries from T_g.
    pub disposal_reward: Option<EnclosureTerm>,
    /// `ReleaseInputs::exposure_ended`.
    exposure_ended: Option<String>,
    /// Measured duration of each stage of this release's solve.
    pub stages: ReleaseStages,
    pub coverage: (bool, usize),
}

/// First failed read at the selected horizon, before delivery compacts
/// unsupported rows. An index refers to the original generator.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum CoverageFailure {
    Calendar,
    Baseline,
    Deadline,
    Staging,
    OutsideGraph,
    Missing(usize),
    Unbuilt(usize),
    StoppedPrint(usize),
    MissingTerminal(usize),
    NoMoments(usize),
    Valuation,
    Advantage,
    Ranking,
}

/// Wall time of each stage of one release solve, nanoseconds: what a
/// first release that fails to arrive spent where. `ordinary_rows_ns` is
/// the shared ordinary generator; `disposal_ns` and `propagation_ns` sum
/// over every candidate H tried (`horizons`), the selected one included.
/// The event law, its condition chain, exposure and table encoding are
/// measured by the caller.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseStages {
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub absorption: Option<super::absorption::Absorption>,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub disposal_absorption: Option<super::absorption::Absorption>,
    #[serde(skip_serializing_if="Option::is_none")]
    pub release_window: Option<super::absorption::Window>,
    #[serde(skip_serializing_if="Option::is_none")]
    pub disposal_window: Option<super::absorption::Window>,
    /// Calendar-wide release at the same nominal Funding epochs used by cash.
    #[serde(skip_serializing_if="Option::is_none")]
    pub calendar_release: Option<super::absorption::Calendar>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub expansion_stop: Option<super::kernel::generator::ExpansionStop>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub first_coverage_failure: Option<CoverageFailure>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub first_unvalued_candidate: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub first_unvalued_root: Option<usize>,
    /// A later interruption still requires another pass if an earlier
    /// candidate was unavailable for a different reason.
    pub coverage_interrupted: bool,
    /// These candidates require a different ordinary graph. Changing H
    /// cannot add a missing physical root or supply its event law.
    pub graph_blocked_candidates: usize,
    /// Direct roots must be expanded before a candidate can be read,
    /// even when a first-exit bound certifies them as continuation leaves.
    pub unbuilt_candidate_roots: usize,
    pub leading_candidate: Option<usize>,
    /// Shell, next single, next ask partner, next bid partner.
    pub next_search: Option<[u64; 4]>,
    /// Original position of a challenger moved up by incremental Maker volume.
    pub volume_promotion: Option<usize>,
    pub market_clock_ns: Option<u64>,
    pub residual_rows: usize,
    /// Dynamic rows checked for residual reuse against a previous solve.
    pub compared_rows: usize,
    /// Reused rows whose component has a nonzero certified perturbation.
    pub changed_rows: usize,
    #[serde(skip)]
    pub(crate) reserved_for_change: bool,
    pub reused_exit_proofs: usize,
    pub event_law_ns: u64,
    /// The condition chain the event law read: exposure stays, their
    /// segments in the leaves, leaves, and trade and decay transitions.
    pub condition_stays: usize,
    pub condition_segments: usize,
    pub condition_leaves: usize,
    pub condition_trade_transitions: usize,
    pub deterministic_crossings: usize,
    pub condition_cells_merged: usize,
    /// Current cut, before any new packet or covariate change.
    #[serde(deserialize_with = "Option::deserialize")]
    pub first_packet_survival_gap: Option<f64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub first_packet_horizon_ns: Option<u64>,
    /// Previously built event templates with identical support and marks.
    pub template_hits: usize,
    pub retained_predictions: usize,
    pub exposure_ns: u64,
    pub ordinary_rows_ns: u64,
    pub reused_generator_rows: usize,
    pub ordinary_states: usize,
    pub ordinary_built_rows: usize,
    pub ordinary_missing_rows: usize,
    /// First packet exits, counted separately from decision roots.
    pub stopped_print_rows: usize,
    /// Right-limit first event boundaries and the subset with actual model
    /// executions. These are graph rows, never account fills.
    #[serde(default, skip_serializing_if = "no_rows")]
    pub marked_cash_exits: usize,
    #[serde(default, skip_serializing_if = "no_rows")]
    pub marked_fill_exits: usize,
    /// Paired own fills behind the report clock at this cut.
    pub fill_report_samples: u64,
    /// Aggregate and private ping counts, only for a transport prediction.
    #[serde(deserialize_with = "Option::deserialize")]
    pub report_stream_probes: Option<[u64; 2]>,
    pub relative_structures: usize,
    /// Positive off-diagonal entries of L. Cash-bearing self marks
    /// contribute to the moment equations, never to L's departure rate.
    pub ordinary_edges: usize,
    pub ordinary_diagonal_nonzeros: usize,
    pub ordinary_self_marks: usize,
    pub maximum_exit_per_second: f64,
    /// Totals over all admitted propagations, before/after lumping.
    pub certified_rows: usize,
    pub quotient_rows: usize,
    pub affine_aliases: usize,
    pub propagation_rate: f64,
    pub poisson_steps: u64,
    pub reused_continuations: usize,
    pub certified_switch_boundaries: usize,
    pub disposal_seeds: usize,
    /// Ordinary operator reused for the inventory segment after H.
    pub shared_inventory_rows: usize,
    pub disposal_states: usize,
    pub disposal_edges: usize,
    pub time_nodes: usize,
    pub positive_candidates: usize,
    /// Lower bound exactly zero. This supplementary count overlaps the
    /// unresolved count when the upper bound is positive.
    pub zero_lower_candidates: usize,
    /// Strict improvement remains possible (lower <= 0 < upper).
    pub unresolved_candidates: usize,
    /// Unresolved plans with a stopped print reachable from this plan.
    pub stopped_unresolved_candidates: usize,
    /// Negative lower bound with nonpositive upper bound.
    pub nonpositive_candidates: usize,
    pub best_lower_bound: Option<f64>,
    pub coverage_ns: u64,
    pub disposal_ns: u64,
    pub propagation_ns: u64,
    pub horizons: u32,
    pub table_ns: u64,
}

fn no_rows(x: &usize) -> bool { *x == 0 }

fn elapsed_ns(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

use super::inventory::{string_heap, vec_heap};

/// A normalized conditional payoff. Physical keys are scoped to one
/// reader (same policy, time, and model). Equal moments are not a key.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Payoff {
    /// The pre-sort position and inverse permutation share the existing
    /// buffer. The latter indexes the atom at this *slot's* input ordinal.
    pub origin: usize,
    pub by_origin: usize,
    pub row: usize,
    pub wealth: Interval,
    pub cash: Interval,
    pub second: Interval,
    pub mass: Interval,
    pub utility: Interval,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CommonRead {
    pub scope: Arc<()>,
    pub atoms: Vec<Payoff>,
}

/// Expected dimensionless utility and the conditional atoms used for
/// coupling reads of the same physical state.
#[derive(Clone, Debug)]
pub(crate) struct ValueRead {
    pub common: CommonRead,
    pub value: Interval,
    /// Oscillation of utility for a staged total-variation error.
    pub span: f64,
}

impl PublishedValue {
    /// The graph, disposal strip and restricted operator belong to the
    /// shared solve. Return only the rejected horizon's private buffers.
    fn discard(mut self, work: &mut dyn SolverWork) {
        let mut bytes = vec_heap(&self.pieces);
        for piece in &mut self.pieces {
            if let Some(carry) = piece.carry.take() {
                bytes = bytes.saturating_add(carry.extra_bytes(&piece.moments.nodes));
            }
            let shared = piece.moments.nodes.iter()
                .filter(|node| Arc::strong_count(&node.moments) > 1)
                .map(|node| vec_heap(&node.moments)).fold(0u64, u64::saturating_add);
            bytes = bytes.saturating_add(piece.moments.heap_bytes().saturating_sub(shared))
                .saturating_add(vec_heap(&piece.refused_dependencies))
                .saturating_add(vec_heap(&piece.boundary_dependencies));
        }
        drop(self);
        work.release_scratch(bytes);
    }

    /// Widen the delivered moments before any coverage or advantage read.
    /// Keep the sparse operator and its residual carry purely projected.
    fn enclose_merge(
        &mut self, inputs: &ReleaseInputs<'_>, law: &super::kernel::market_events::ProductionLaw<'_>,
        counts: super::condition::projection::Projection, work: &mut dyn SolverWork,
    ) -> Result<()> {
        use super::value::reward_moments::RewardMoments;
        let hull = |a: RewardMoments, b: RewardMoments| RewardMoments {
            mean: a.mean.hull(b.mean), second: a.second.hull(b.second),
        };
        for piece in &mut self.pieces {
            let window = boundary_window(inputs, piece.start_ns)?;
            let m = &mut piece.moments;
            let n = m.mean_ceiling.len();
            reserve_solver_items::<Option<RewardMoments>>(work, n)?;
            let mut bounds = vec![None; n];
            work.charge(m.rows.len())?;
            // Multiple physical states can share a moment column. Include
            // them all, removing only the physical rows without a proof.
            for (slot, node) in m.rows.iter_mut().zip(&self.representatives.nodes) {
                let Some(index) = *slot else { continue };
                let before = work.refusals();
                match law.merged_root(&node.state(), window, inputs, counts, work) {
                    Ok(Some(bound)) => {
                        bounds[index] = Some(bounds[index].map_or(bound, |old| hull(old, bound)));
                    }
                    Ok(None) => *slot = None,
                    Err(reason) if reason.starts_with("Unknown:") && !work.refused_since(before) => *slot = None,
                    Err(reason) => return Err(reason),
                }
            }
            for node in &mut m.nodes {
                work.charge(n)?;
                if Arc::get_mut(&mut node.moments).is_none() {
                    reserve_solver_items::<Option<RewardMoments>>(work, n)?;
                }
                for (value, bound) in Arc::make_mut(&mut node.moments).iter_mut().zip(&bounds) {
                    if let (Some(v), Some(b)) = (value, bound) { *v = hull(*v, *b); }
                }
            }
            // A time-uniform enclosure survives intersection of adjacent
            // node cones. Rebuild every pruning summary from widened nodes.
            work.charge(n.saturating_mul(m.nodes.len()))?;
            m.hull = ReleasedMoments::fill_bounds(&m.rows, m.moment_slopes, &m.nodes, &mut m.mean_ceiling)?;
            // Keep the H-selection diagnostic consistent with the node
            // reads. The residual solver still compares projected laws.
            for node in &m.nodes {
                for (moment, bound) in node.moments.iter().zip(&bounds) {
                    let (Some(value), Some(_)) = (moment, bound) else { continue };
                    let (utility, terms) = moment_value(*value, piece.reference_wealth,
                        node.poisson, m.timing_path_cash, m.timing_mean_cash)?;
                    if let Some(errors) = &mut piece.reward.moment_errors { errors.merge(terms); }
                    piece.enclosure = piece.enclosure.max(utility.width());
                }
            }
            piece.reward.contribution = piece.enclosure;
            piece.reward.half_width = piece.enclosure / 2.;
            drop_buffer(work, bounds);
            drop_buffer(work, std::mem::take(&mut m.maker_floor));
            drop_buffer(work, std::mem::take(&mut m.maker_ceiling));
            m.unresolved.fill(Some(Interval::new(0., 1.)?));
        }
        self.merged_memory_mass = Some(counts.memory_mass);
        Ok(())
    }

    /// Transfer the selected solution to the table the WAL and live
    /// decisions consume.
    pub(crate) fn take_table(
        &mut self, tick_atoms: i64, valuation_touch: &super::market::Touch,
        condition_partition: &super::condition::ConditionPartition,
        command_phases: [Result<super::kernel::phases::PhaseLaw>; 3],
        work: &mut dyn SolverWork,
    ) -> Result<ReleasedTable> {
        // Do not re-materialize every absolute frontier key at delivery.
        // Keep the union of readable rows across all calendar pieces.
        let n = self.representatives.len();
        reserve_solver_items::<bool>(work, n)?;
        let mut readable = vec![false; n];
        for piece in &self.pieces {
            work.charge(n)?;
            if piece.moments.rows.len() != n { return Err("inconsistent release projection".into()); }
            for (live, row) in readable.iter_mut().zip(&piece.moments.rows) {
                *live |= row.is_some();
            }
        }
        // Rolling delivery has no future calendar cuts. Continuation-only
        // rows belong to the solver cache, not the live reader or WAL.
        // Preserve calendar pieces with their distinct funding cursors.
        if self.rolling {
            for (live, node) in readable.iter_mut().zip(&self.representatives.nodes) {
                *live &= node.exposure > 0.;
            }
        }
        let count = readable.iter().filter(|&&live| live).count();
        reserve_solver_items::<(ModelState, usize)>(work, count)?;
        reserve_solver_items::<ReleasedPiece>(work, self.pieces.len())?;
        let mut rows = Vec::with_capacity(count);
        for (node, &live) in self.representatives.nodes.iter().zip(&readable) {
            if live { rows.push(node.state()); }
        }
        for piece in &mut self.pieces {
            let mut mask = readable.iter();
            piece.moments.rows.retain(|_| mask.next().copied().unwrap_or(false));
            if self.rolling {
                piece.moments.compact(work)?;
            }
        }
        drop_buffer(work, readable);
        let mut rows_by_state: Vec<usize> = (0..rows.len()).collect();
        rows_by_state.sort_unstable_by_key(|&row| rows[row]);
        if self.rolling {
            // Index storage stays live with the release. Sort in place,
            // without a temporary tree or a second copy at publication.
            work.charge(count)?;
            let slots = rows.iter().filter_map(ReleasedTable::pending_pair).count();
            reserve_solver_items::<PostPair>(work, slots)?;
            reserve_solver_items::<(PostIndex, [usize; 2])>(work, 1)?;
            work.charge(count.saturating_mul(2).saturating_add(slots.saturating_mul(slots.max(1).ilog2() as usize + 2)))?;
        }
        let table = ReleasedTable {
            size_hints: Default::default(),
            valuation_touch: valuation_touch.clone(),
            expansion_pending: false,
            merged_memory_mass: self.merged_memory_mass,
            pending_posts: Default::default(),
            proposal: Vec::new(),
            search_start: None,
            tick_atoms,
            operating_end_ns: self.operating_end_ns,
            bridge_ns: self.bridge_ns,
            rolling: self.rolling,
            disposal_reward: self.disposal_reward,
            condition_partition: condition_partition.clone(),
            command_phases,
            rows_by_state,
            exposure_ended: self.exposure_ended.take(),
            pieces: std::mem::take(&mut self.pieces).into_iter().map(|piece| {
                ReleasedPiece {
                    start_ns: piece.start_ns,
                    end_ns: piece.end_ns,
                    reference_wealth: piece.reference_wealth,
                    pending_upper: piece.moments.pending_bounds(&rows),
                    moments: piece.moments,
                    interpolation_error: piece.interpolation_error,
                    enclosure: piece.enclosure,
                    reward: piece.reward,
                    solve_work: u64::try_from(piece.solve_work).unwrap_or(u64::MAX),
                }
            }).collect(),
            rows,
        };
        // Validation reconstructs pruning ceilings one piece at a time.
        let width = table.pieces.iter().map(|piece| piece.moments.mean_ceiling.len()).max().unwrap_or(0);
        super::inventory::with_workspace(work, |_| 0, |work| {
            reserve_solver_items::<Option<f64>>(work, width)?;
            table.validate()
        })?;
        Ok(table)
    }
}

/// The released value table (§5 "one value release"): the canonical states
/// of its rows, their index by state, and, per ordinary piece, the centered
/// values at its nodes. It is the only value a decision reads, and it is
/// journaled with the control publication.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasedTable {
    pub(crate) size_hints: super::sizing::Hints,
    /// Diagnostic provenance only. Individual states still have to project.
    pub(crate) valuation_touch: super::market::Touch,
    /// Request another exposure pass after truncation or once new
    /// evidence can repair an entirely graph-blocked set of alternatives.
    pub(crate) expansion_pending: bool,
    /// Maximum integrated excitation certified at a merged root.
    /// Explicit null is reserved for an unmerged partition.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) merged_memory_mass: Option<f64>,
    // Runtime index, reconstructed from validated rows on replay.
    #[serde(skip)]
    pub(crate) pending_posts: PendingPosts,
    /// Start the reader at the same proposal window that this table priced.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) search_start: Option<[u64; 4]>,
    /// The strongest positive proposal in the priced prefix. Never a policy or an order.
    pub(crate) proposal: Vec<super::reference::RelativeCommand>,
    pub(crate) tick_atoms: i64,
    pub(crate) operating_end_ns: u64,
    /// The end of the ordinary observation window (≤ T). The first
    /// piece ends here (`ReleaseInputs::bridge_ns`).
    pub(crate) bridge_ns: u64,
    /// Time-homogeneous release (`ReleaseInputs::rolling`): its absolute
    /// times are those of the evidence cut it was solved at, and every
    /// later cut reads it at that cut's table time, the full remaining
    /// economic time of its single piece. Where a later cut may read it
    /// is the continuation's applicability (`LocalContinuation`), never H.
    pub(crate) rolling: bool,
    /// The disposal's reward term of the enclosure carried from T_g.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) disposal_reward: Option<EnclosureTerm>,
    /// The market condition leaves the release valued on (§4 residual
    /// refinement): state keys name these leaves, and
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
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) exposure_ended: Option<String>,
    /// Descending in time: the first piece ends at the bridge.
    pub(crate) pieces: Vec<ReleasedPiece>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedPiece {
    pub start_ns: u64,
    pub end_ns: u64,
    pub reference_wealth: Interval,
    pub pending_upper: [Option<f64>; 2],
    pub moments: ReleasedMoments,
    pub interpolation_error: f64,
    pub enclosure: f64,
    /// The piece's own reward term of `enclosure` (diagnostic).
    pub reward: EnclosureTerm,
    /// Sparse work the piece's solve actually took (work units charged).
    pub solve_work: u64,
}

/// Physical cumulative cash moments of one published piece (§ reward
/// moments): the state space carries no wealth coordinate; a read at
/// wealth W converts them to the finite utility E u(C/W)
/// (`RewardMoments::utility`) and interpolates in time with the slope
/// bound of the moments.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedMoments {
    /// The moment row of each released row (None: not certified).
    pub rows: Vec<Option<usize>>,
    /// Per moment row, an upper bound of E C at every remaining time of
    /// the piece up to its last node (None: not certified).
    pub mean_ceiling: Vec<Option<f64>>,
    /// The hull of every published row's moments over the same times: the
    /// span bound of any read.
    pub hull: super::value::reward_moments::RewardMoments,
    /// Funding settlement-clock coupling: path prefix and mean cash
    /// (`RewardMoments::perturbed`).
    pub timing_path_cash: Interval,
    pub timing_mean_cash: Interval,
    /// Absolute time derivatives of the first and second cash moments.
    pub moment_slopes: [f64; 2],
    /// Ascending remaining seconds, as `ReleasedPiece::nodes`.
    pub nodes: Vec<MomentNode>,
    /// Per moment row: r_H, the probability that an order or command
    /// responsibility is still unresolved at the piece's end (final plan
    /// §4.4), None where the row is not certified.
    pub unresolved: Vec<Option<Interval>>,
    /// Minimum maker notional through this piece, stopping at first exit.
    /// Scheduling only.
    pub maker_floor: Vec<f64>,
    /// None for a path that can leave the ordinary projection. A floor
    /// alone must never win a comparison against a complete plan.
    pub maker_ceiling: Vec<Option<f64>>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MomentNode {
    pub seconds: f64,
    /// The exact remaining time the moments were computed at.
    pub at: Interval,
    /// Per moment row (None: the row reaches an uncertified row).
    pub moments: Arc<Vec<Option<super::value::reward_moments::RewardMoments>>>,
    pub poisson: super::value::reward_moments::PoissonMomentError,
}

/// One state's moment read: a certified utility interval or Unknown.
enum MomentRead {
    Value(Interval, super::local::Cash),
    Unknown(String),
}

// All rows read at a cut share the same two neighbouring time nodes
// and outward-rounded radii. Reuse only the last unshifted moment pair
// in this reader. Branch cash, wealth and mass remain independent.
struct TimeWindow {
    remaining: f64,
    cones: [Option<(usize, [Interval; 2])>; 2],
    last: std::cell::Cell<Option<(usize, [Interval; 2])>>,
}

impl ReleasedMoments {
    // Preserve aliases and the original span for unresolved mass. The
    // carry can still own the full columns and must never be mutated.
    fn compact(&mut self, work: &mut dyn SolverWork) -> Result<()> {
        let n = self.mean_ceiling.len();
        let count = self.rows.len();
        // Multiple physical rows may alias one column. Even count >= n
        // does not prove all columns are referenced after filtering.
        work.charge(count.saturating_mul(count.max(1).ilog2() as usize + 2)
            .saturating_add(count.saturating_mul(self.nodes.len() + 5)))?;
        reserve_solver_items::<usize>(work, count)?;
        let mut keep = Vec::with_capacity(count);
        keep.extend(self.rows.iter().flatten().copied());
        keep.sort_unstable();
        keep.dedup();
        if keep.last().is_some_and(|&i| i >= n) { return Err("invalid release index".into()); }
        for i in self.rows.iter_mut().flatten() {
            *i = keep.binary_search(i).map_err(|_| "missing delivery column")?;
        }
        self.rows.shrink_to_fit();
        // Sorted distinct indices guarantee source >= destination.
        // Gather private columns in place. A residual carry can still
        // own a full moment column, so detach only shared columns.
        fn gather<T: Copy>(column: &mut Vec<T>, keep: &[usize], work: &mut dyn SolverWork) -> Result<()> {
            let before = vec_heap(column);
            for (dst, &src) in keep.iter().enumerate() {
                let value = *column.get(src).ok_or("short delivery column")?;
                column[dst] = value;
            }
            column.truncate(keep.len());
            column.shrink_to_fit();
            work.release_scratch(before.saturating_sub(vec_heap(column)));
            Ok(())
        }
        if keep.len() < n {
            gather(&mut self.mean_ceiling, &keep, work)?;
            gather(&mut self.unresolved, &keep, work)?;
            if !self.maker_floor.is_empty() { gather(&mut self.maker_floor, &keep, work)?; }
            if !self.maker_ceiling.is_empty() { gather(&mut self.maker_ceiling, &keep, work)?; }
            for node in &mut self.nodes {
                if let Some(column) = Arc::get_mut(&mut node.moments) {
                    gather(column, &keep, work)?;
                } else {
                    reserve_solver_items::<Option<super::value::reward_moments::RewardMoments>>(work, keep.len())?;
                    let mut selected = Vec::with_capacity(keep.len());
                    for &src in &keep {
                        selected.push(*node.moments.get(src).ok_or("short delivery column")?);
                    }
                    node.moments = Arc::new(selected);
                }
            }
        }
        drop_buffer(work, keep);
        Ok(())
    }

    /// Assemble a piece's moments with the row ceilings and the hull its
    /// reads bound spans by: each node's value widened by the moment
    /// slopes over the largest gap between consecutive node times (a read
    /// between nodes is within that distance of one); a read past the last
    /// node is widened at the read (`beyond`).
    pub(crate) fn new(rows: Vec<Option<usize>>, timing_path_cash: Interval, timing_mean_cash: Interval,
        moment_slopes: [f64; 2], nodes: Vec<MomentNode>, unresolved: Vec<Option<Interval>>,
    ) -> Result<Self> {
        let (mean_ceiling, hull) = Self::bounds(&rows, moment_slopes, &nodes)?;
        let released = Self {
            rows, mean_ceiling, hull, maker_floor: Vec::new(), maker_ceiling: Vec::new(),
            timing_path_cash, timing_mean_cash, moment_slopes, nodes, unresolved,
        };
        released.validate(released.rows.len())?;
        Ok(released)
    }

    fn bounds(rows: &[Option<usize>], moment_slopes: [f64; 2], nodes: &[MomentNode])
        -> Result<(Vec<Option<f64>>, super::value::reward_moments::RewardMoments)>
    {
        let mut ceilings = vec![None; nodes.first().map_or(0, |node| node.moments.len())];
        let hull = Self::fill_bounds(rows, moment_slopes, nodes, &mut ceilings)?;
        Ok((ceilings, hull))
    }

    fn fill_bounds(rows: &[Option<usize>], moment_slopes: [f64; 2], nodes: &[MomentNode],
        mean_ceiling: &mut [Option<f64>],
    ) -> Result<super::value::reward_moments::RewardMoments> {
        use super::value::reward_moments::RewardMoments;
        let count = mean_ceiling.len();
        mean_ceiling.fill(None);
        let mut gap = 0.0_f64;
        let mut previous = 0.0;
        for node in nodes {
            if node.moments.len() != count { return Err("inconsistent moment dimensions".into()); }
            // Partitioning uses seconds, but propagation used the exact
            // time in at. Enclose the distance to the right-hand node.
            let distance = node.at.sub(Interval::new(previous, node.seconds)?)?;
            gap = gap.max(distance.upper).max(-distance.lower);
            previous = node.seconds;
        }
        let reach = |k: usize| Interval::point(gap.next_up()).scale(moment_slopes[k]).map(|reach| reach.upper);
        let (reach_mean, reach_second) = (reach(0)?, reach(1)?);
        let mut hull: Option<RewardMoments> = None;
        for &row in rows.iter().flatten() {
            if row >= count { return Err("invalid released moments".into()); }
            if mean_ceiling[row].is_some() { continue; }
            let mut ceiling = f64::NEG_INFINITY;
            for node in nodes {
                let moments = node.moments[row].ok_or("published row without moments")?;
                moments.validate()?;
                let widened = RewardMoments {
                    mean: moments.mean.add(Interval::new(-reach_mean, reach_mean)?)?,
                    second: moments.second.add(Interval::new(-reach_second, reach_second)?)?.max(Interval::point(0.0)),
                };
                ceiling = ceiling.max(widened.mean.upper);
                hull = Some(hull.map_or(widened, |held| RewardMoments {
                    mean: held.mean.hull(widened.mean), second: held.second.hull(widened.second),
                }));
            }
            mean_ceiling[row] = Some(ceiling);
        }
        let zero = Interval::point(0.0);
        Ok(hull.unwrap_or(RewardMoments { mean: zero, second: zero }))
    }

    /// The slope reach of a read at `remaining` past the last node.
    fn beyond(&self, remaining: f64, k: usize) -> Result<f64> {
        let last = self.nodes.last().map_or(0.0, |node| node.at.lower);
        let past = Interval::point(remaining).sub(Interval::point(last))?.upper.max(0.0);
        Ok(Interval::point(past).scale(self.moment_slopes[k])?.upper)
    }

    /// Per side, an upper bound of E C over the rows with a command in
    /// flight on that side (`ReleasedReader::score_upper`).
    pub(crate) fn pending_bounds(&self, states: &[ModelState]) -> [Option<f64>; 2] {
        std::array::from_fn(|side| {
            let mut upper: Option<f64> = None;
            for (state, row) in states.iter().zip(&self.rows) {
                if state.core.pending[side].is_none() { continue; }
                let Some(index) = *row else { continue };
                let gain = self.mean_ceiling[index]?;
                upper = Some(upper.map_or(gain, |old| old.max(gain)));
            }
            upper
        })
    }

    /// A read on physical cash moments: each positive-mass state is read
    /// at the decision's wealth (`ReleasedMoments::read_shifted`); any
    /// Unknown branch leaves the read Unknown. The interval is independent
    /// per read: its half-width is returned as the read's enclosure
    /// (charged to the plan before pairing identical branches); `span` bounds every row at the wealths read, for the
    /// staged law's unresolved mass.
    fn read_law(&self, scope: &Arc<()>, states: &[Branch], needs_span: bool, window: &TimeWindow,
        project: impl Fn(&ModelState) -> Option<usize>) -> Result<ValueRead> {
        let mut total = Interval::point(0.0);
        let mut value = Interval::point(0.0);
        let mut wealths: Option<Interval> = None;
        let mut cash_range = Interval::point(0.0);
        let mut atoms = Vec::with_capacity(states.len());
        for Branch { state, wealth, cash, mass } in states {
            if !mass.is_finite() || *mass < 0. { return Err("invalid staged probability".into()); }
            if *mass == 0. { continue; }
            let Some(wealth) = *wealth else {
                return Err("Unknown: a decision state has no reconciled wealth".into());
            };
            wealths = Some(wealths.map_or(wealth, |held| held.hull(wealth)));
            let Some(row) = project(state) else {
                return Err("Unknown: a decision state lies outside the released rows".into());
            };
            let Some(moment_row) = self.rows[row] else {
                return Err(format!("Unknown: value of row {row} is unavailable"));
            };
            cash_range = cash_range.hull(*cash);
            match self.read_window(moment_row, wealth, window, *cash)? {
                MomentRead::Value(read, moments) => {
                    total = total.add(Interval::point(*mass))?;
                    value = value.add(read.scale(*mass)?)?;
                    atoms.push(Payoff { origin: atoms.len(), by_origin: 0, row, wealth, cash: *cash, second: moments.second,
                        mass: Interval::point(*mass), utility: read });
                }
                MomentRead::Unknown(reason) => return Err(reason),
            }
        }
        let value = value.div_positive(total)?;
        atoms.sort_unstable_by(|a,b| a.row.cmp(&b.row)
            .then(a.wealth.lower.total_cmp(&b.wealth.lower))
            .then(a.cash.lower.total_cmp(&b.cash.lower)));
        for atom in &mut atoms { atom.mass = atom.mass.div_positive(total)?.probability()?; }
        for i in 0..atoms.len() {
            let origin = atoms[i].origin;
            atoms[origin].by_origin = i;
        }
        let common = CommonRead { scope: scope.clone(), atoms };
        // Only a positive unresolved probability needs a cross-row span.
        // An exact staged law depends on its own support alone. Keep an
        // uncomputed bound infinite so it cannot justify any later truncation.
        let span = if needs_span {
            self.shifted_span(wealths.ok_or("value read needs a state")?, cash_range, window.remaining)?
        } else {
            f64::INFINITY
        };
        Ok(ValueRead { common, value, span })
    }

    fn validate(&self, rows: usize) -> Result<()> {
        let n = self.mean_ceiling.len();
        if self.rows.len() != rows || self.unresolved.len() != n
            || (!self.maker_floor.is_empty() && self.maker_floor.len() != n)
            || (!self.maker_ceiling.is_empty() && (self.maker_ceiling.len() != self.maker_floor.len()
                || self.maker_ceiling.iter().zip(&self.maker_floor).any(|(u,l)| u.is_some_and(|u| !u.is_finite() || u < *l))))
            || self.maker_floor.iter().any(|v| !v.is_finite() || *v < 0.0)
            || self.rows.iter().flatten().any(|&row| row >= n)
            || self.nodes.is_empty()
            || self.nodes.iter().any(|node| node.moments.len() != n || !node.seconds.is_finite()
                || node.at.validate().is_err() || node.at.lower < 0.0
                || node.moments.iter().flatten().any(|m| m.mean.validate().is_err() || m.second.validate().is_err()))
            || self.nodes.windows(2).any(|pair| pair[0].seconds >= pair[1].seconds)
            || self.moment_slopes.iter().any(|x| !x.is_finite() || *x < 0.0)
            || self.mean_ceiling.iter().flatten().any(|ceiling| !ceiling.is_finite())
            || self.rows.iter().flatten().any(|&row| {
                self.mean_ceiling[row].is_none() || self.nodes.iter().any(|node| node.moments[row].is_none())
            })
        {
            return Err("invalid released moments".into());
        }
        self.hull.validate()?;
        self.timing_path_cash.validate()?;
        self.timing_mean_cash.validate()
    }

    fn heap_bytes(&self) -> u64 {
        self.nodes.iter().fold(
            vec_heap(&self.rows).saturating_add(vec_heap(&self.unresolved)).saturating_add(vec_heap(&self.maker_floor)).saturating_add(vec_heap(&self.maker_ceiling))
                .saturating_add(vec_heap(&self.mean_ceiling)).saturating_add(vec_heap(&self.nodes)),
            |bytes, node| bytes.saturating_add(vec_heap(&node.moments)),
        )
    }

    fn window(&self, remaining: f64) -> Result<TimeWindow> {
        let upper = self.nodes.partition_point(|node| node.seconds < remaining);
        let mut cones = [None; 2];
        for (slot, index) in cones.iter_mut().zip([upper.checked_sub(1), Some(upper)]) {
            let Some(i) = index.filter(|&i| i < self.nodes.len()) else { continue };
            let distance = Interval::point(remaining).sub(self.nodes[i].at)?;
            let far = Interval::point(distance.upper.abs().max(distance.lower.abs()));
            let radius = |k: usize| -> Result<Interval> {
                let reach = far.scale(self.moment_slopes[k])?.upper;
                Interval::new(-reach, reach)
            };
            *slot = Some((i, [radius(0)?, radius(1)?]));
        }
        Ok(TimeWindow { remaining, cones, last: std::cell::Cell::new(None) })
    }

    fn read_window(&self, row: usize, wealth: Interval, window: &TimeWindow, cash: Interval) -> Result<MomentRead> {
        let [mean, second] = if let Some((previous, pair)) = window.last.get() && previous == row {
            pair
        } else {
            let mut bounds: Option<[Interval; 2]> = None;
            for (index, reach) in window.cones.iter().flatten() {
                let Some(moment) = self.nodes[*index].moments[row] else {
                    return Ok(MomentRead::Unknown("Unknown: missing cash moments".into()));
                };
                let mut next = [moment.mean, moment.second];
                for (k, value) in next.iter_mut().enumerate() {
                    *value = value.add(reach[k])?;
                    if let Some(prior) = bounds {
                        *value = Interval::new(value.lower.max(prior[k].lower), value.upper.min(prior[k].upper))
                            .map_err(|_| "Unknown: disjoint time bounds on cash moments".to_string())?;
                    }
                }
                bounds = Some(next);
            }
            let Some([mean, second]) = bounds else {
                return Ok(MomentRead::Unknown("Unknown: no moment node at this time".into()));
            };
            window.last.set(Some((row, [mean, second])));
            [mean, second]
        };
        // Shift before mixing: retain 2 * cash * conditional mean; then the
        // Funding settlement-clock coupling.
        let moments = super::value::reward_moments::RewardMoments { mean, second }.shifted(cash)?
            .perturbed(self.timing_path_cash.upper, self.timing_mean_cash.upper)?;
        Ok(match moments.utility(wealth) {
            Ok(value) => MomentRead::Value(value, moments),
            Err(reason) if reason.starts_with("Unknown") => MomentRead::Unknown(reason),
            Err(reason) => return Err(reason),
        })
    }

    fn shifted_span(&self, wealth: Interval, cash: Interval, remaining: f64) -> Result<f64> {
        use super::value::reward_moments::RewardMoments;
        let (mean_reach, second_reach) = (self.beyond(remaining, 0)?, self.beyond(remaining, 1)?);
        let hull = RewardMoments {
            mean: self.hull.mean.add(Interval::new(-mean_reach, mean_reach)?)?,
            second: self.hull.second.add(Interval::new(-second_reach, second_reach)?)?.max(Interval::point(0.0)),
        };
        // The cross term 2·cash·E C is taken over the whole hull.
        let range = hull.shifted(cash)?
            .perturbed(self.timing_path_cash.upper, self.timing_mean_cash.upper)?
            .utility(wealth)?;
        Ok(Interval::point(range.upper).sub(Interval::point(range.lower))?.upper)
    }
}

/// The solve readings of one release, summed over its ordinary pieces:
/// how many pieces, the sparse work the pieces' cash moment propagation
/// actually took, the largest value error of a released time node and the
/// largest interpolation error between neighbouring nodes (utility units).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolveSummary {
    pub pieces: usize,
    /// Work units charged to the release's `SolverWork` by the pieces'
    /// solves (sparse mat-vec entries and rows; not seconds).
    pub actual_solve_work: u64,
    pub node_span_error_max: f64,
    pub interpolation_error_max: f64,
}

type PostRanges = [(i64, i64, u64, u64); 2];

#[derive(Clone, Default, Debug)]
pub(crate) struct PendingPosts(std::sync::OnceLock<Arc<PostIndex>>);

pub(crate) type PostPair = [Option<(i64, u64)>; 2];

#[derive(Debug)]
struct PostIndex {
    ranges: PostRanges,
    pairs: Vec<PostPair>,
}

// Derived cache state must not affect publication identity or WAL equality.
impl PartialEq for PendingPosts {
    fn eq(&self, _: &Self) -> bool { true }
}

impl ReleasedTable {
    /// The builder either keeps the exact fitted boxes or collapses
    /// them to the single unbounded box with a cash certificate.
    pub(crate) fn validate_partition_binding(&self, model: &super::model::Model) -> Result<()> {
        let fitted = model.market.conditional_exposure.partition.as_ref();
        let channels = model.market.parameters.channels.len();
        let unbounded = || matches!(self.condition_partition.boxes.as_slice(), [cell]
            if cell.lower.len() == channels && cell.upper.len() == channels
            && cell.lower.iter().chain(&cell.upper).all(Option::is_none));
        let valid = match (fitted, self.merged_memory_mass) {
            (Some(original), None) => original == &self.condition_partition,
            (None, None) => unbounded(),
            (Some(original), Some(mass)) => original.boxes.len() > 1
                && mass.is_finite() && mass >= 0. && unbounded(),
            (None, Some(_)) => false,
        };
        if !valid { return Err("Hawkes partition or merge certificate differs from model".into()); }
        Ok(())
    }

    /// A necessary condition for delayed post support, never proof of
    /// coverage. Prices and lots still have to project together in read_law.
    pub(crate) fn post_ranges(&self) -> Result<PostRanges> { Ok(self.post_index()?.ranges) }

    pub(crate) fn post_pairs(&self) -> Result<&[PostPair]> { Ok(&self.post_index()?.pairs) }

    // One immutable index per release, shared on clone. Only whole tuples
    // are inverted. Never synthesize a two-leg action from separate rows.
    fn pending_pair(row: &ModelState) -> Option<PostPair> {
        if row.print_exit { return None; }
        let pair = row.core.pending.map(|slot| {
            let command = slot?;
            if command.kind != super::kernel::joint_fill::CommandKind::Post { return None; }
            let order = command.replacement?;
            Some((order.price_ticks, order.lots))
        });
        (pair != [None, None]).then_some(pair)
    }

    fn post_index(&self) -> Result<&PostIndex> {
        if self.pending_posts.0.get().is_none() {
            let mut ranges = [(i64::MAX, i64::MIN, u64::MAX, 0u64); 2];
            let slots = self.rows.iter().filter_map(Self::pending_pair).count();
            let mut pairs = Vec::new();
            pairs.try_reserve_exact(slots).map_err(|_| "Unknown: pending Post index allocation refused")?;
            pairs.extend(self.rows.iter().filter_map(Self::pending_pair));
            pairs.sort_unstable();
            pairs.dedup();
            for pair in &pairs {
                for (range, entry) in ranges.iter_mut().zip(*pair) {
                    if let Some((price, lots)) = entry {
                        range.0 = range.0.min(price);
                        range.1 = range.1.max(price);
                        range.2 = range.2.min(lots);
                        range.3 = range.3.max(lots);
                    }
                }
            }
            self.pending_posts.0.get_or_init(|| Arc::new(PostIndex { ranges, pairs }));
        }
        self.pending_posts.0.get().map(Arc::as_ref).ok_or_else(|| "missing Post index".into())
    }

    /// How the release's reference proposals were weighed (§5.3): for the
    /// run log and status. None when they were never computed.
    /// The reward terms of the release's enclosures, for the run log and
    /// status (diagnostic): each piece's own (its row named by its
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

    /// Why the decision exposure did not cover every legal plan at the
    /// release's cut, when it did not (for the run log and status).
    pub fn exposure_ended(&self) -> Option<&str> {
        self.exposure_ended.as_deref()
    }

    /// A flat, isolated Keep row cannot price any distinct opening
    /// state. It is still a valid Keep, but cannot pin a market epoch
    /// against a ready replacement with its own observed stays.
    pub fn flat_keep_only(&self) -> bool {
        let [row] = self.rows.as_slice() else { return false };
        self.proposal.is_empty() && row.core.inventory == 0
            && row.core.pending.iter().all(Option::is_none)
            && row.core.orders.iter().all(Option::is_none)
            && row.core.unreported.iter().all(Option::is_none)
    }

    pub fn needs_expansion(&self) -> bool {
        self.expansion_pending
    }

    /// The release's solve readings (`SolveSummary`): for the run log and
    /// status.
    pub fn solve_summary(&self) -> SolveSummary {
        let mut out = SolveSummary { pieces: self.pieces.len(), ..Default::default() };
        for piece in &self.pieces {
            out.actual_solve_work = out.actual_solve_work.saturating_add(piece.solve_work);
            out.interpolation_error_max = out.interpolation_error_max.max(piece.interpolation_error);
            out.node_span_error_max = out.node_span_error_max.max(piece.enclosure);
        }
        out
    }

    pub fn validate(&self) -> Result<()> {
        if self.proposal.len() > 2 || self.proposal.iter().any(|c| c.side() >= 2)
            || self.proposal.windows(2).any(|pair| pair[0].side() >= pair[1].side()) {
            return Err("invalid joint proposal".into());
        }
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
        if self.merged_memory_mass.is_some_and(|m| !m.is_finite() || m < 0.
            || self.condition_partition.boxes.len() != 1)
        {
            return Err("invalid merged Hawkes memory certificate".into());
        }
        let n = self.rows.len();
        if self.tick_atoms <= 0 || n == 0 || self.pieces.is_empty()
            || self.rows.iter().any(|state| *state != state.canonical())
            || self.bridge_ns > self.operating_end_ns
            || self.pieces.first().map(|piece| piece.end_ns) != Some(self.bridge_ns)
            || self.pieces.windows(2).any(|pair| pair[1].end_ns != pair[0].start_ns)
            // A calendar boundary splits pieces: such a table is not
            // time-homogeneous and is read only at absolute times.
            || (self.rolling && self.pieces.len() != 1)
        {
            return Err("invalid released value table".into());
        }
        if self.rows_by_state.len() != n || self.rows_by_state.iter().any(|&row| row >= n)
            || self.rows_by_state.windows(2).any(|pair| self.rows[pair[0]] >= self.rows[pair[1]])
        {
            return Err("invalid released row index".into());
        }
        if self.rolling { self.post_ranges()?; }
        for piece in &self.pieces {
            let nodes = &piece.moments.nodes;
            // These serialized values can prune a complete joint region.
            // Check them against the actual moment nodes before use.
            let (ceilings, hull) = ReleasedMoments::bounds(&piece.moments.rows, piece.moments.moment_slopes, nodes)?;
            // The original full-law hull may be wider after projection.
            // Never accept a narrower span, even on replay.
            let span = piece.moments.hull;
            if ceilings != piece.moments.mean_ceiling
                || span.mean.hull(hull.mean) != span.mean || span.second.hull(hull.second) != span.second
                || piece.start_ns >= piece.end_ns || nodes.len() < 2
                || piece.moments.validate(n).is_err()
                || piece.reference_wealth.validate().is_err() || piece.reference_wealth.lower <= 0.0
                || piece.pending_upper != piece.moments.pending_bounds(&self.rows)
                || piece.reward.moment_errors.is_some_and(|errors| !errors.valid())
                || nodes.first().map(|node| node.seconds) != Some(0.0)
                || nodes.last().map(|node| node.seconds) != Some((piece.end_ns - piece.start_ns) as f64 / 1e9)
                || !(piece.interpolation_error.is_finite() && piece.interpolation_error >= 0.0)
                || !(piece.enclosure.is_finite() && piece.enclosure >= 0.0)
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

    /// Heap bytes of this table (memory accounting, the execution b_state double
    /// buffer): every Vec and String buffer by its capacity, exactly,
    /// nested heaps included (the table holds no B-tree). The struct itself
    /// is not heap and not counted.
    pub fn heap_bytes(&self) -> u64 {
        let mut bytes = vec_heap(&self.proposal)
            .saturating_add(vec_heap(&self.condition_partition.boxes)).saturating_add(vec_heap(&self.rows))
            .saturating_add(vec_heap(&self.rows_by_state)).saturating_add(vec_heap(&self.pieces));
        if let Some(index) = self.pending_posts.0.get() {
            bytes = bytes.saturating_add(vec_heap(&index.pairs))
                .saturating_add(std::mem::size_of::<(PostIndex, [usize; 2])>() as u64);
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
            bytes = bytes.saturating_add(piece.moments.heap_bytes());
        }
        bytes
    }

    /// The table time a cut at `at_ns` reads: itself, or for a rolling
    /// table its solve cut, where its single piece holds the full
    /// remaining economic time (`rolling`).
    pub(crate) fn table_ns(&self, at_ns: u64) -> u64 {
        match self.pieces.last() {
            Some(piece) if self.rolling => piece.start_ns,
            _ => at_ns,
        }
    }

    pub(crate) fn covered_rows_at(&self, at_ns: u64) -> usize {
        let at_ns = self.table_ns(at_ns);
        self.pieces.iter().find(|piece| piece.start_ns <= at_ns && at_ns < piece.end_ns)
            .map_or(0, |piece| piece.moments.rows.iter().flatten().count())
    }

    pub(crate) fn reader(&self, at_ns: u64) -> Result<ReleasedReader<'_>> {
        let at_ns = self.table_ns(at_ns);
        let index = self.pieces.partition_point(|piece| piece.start_ns > at_ns);
        let piece = self.pieces.get(index).filter(|piece| at_ns < piece.end_ns)
            .ok_or("Unknown: the release does not cover this time")?;
        Ok(ReleasedReader { scope: Arc::new(()), table: self, piece, window: piece.moments.window((piece.end_ns - at_ns) as f64 / 1e9)? })
    }
}

pub(crate) struct ReleasedReader<'a> {
    scope: Arc<()>,
    table: &'a ReleasedTable,
    piece: &'a ReleasedPiece,
    window: TimeWindow,
}

impl ReleasedReader<'_> {
    /// An upper bound of any continuation read of this piece (of the rows
    /// with a command in flight on `side`, or of every row): Jensen,
    /// E u(C/W) ≤ u(E C / W), at the largest mean, its settlement-clock
    /// coupling and the slope reach past the last node.
    pub(crate) fn score_upper(&self, side: Option<usize>, wealth: Interval) -> Option<f64> {
        let moments = &self.piece.moments;
        let gain = match side {
            Some(side) => self.piece.pending_upper[side]?,
            None => moments.hull.mean.upper,
        };
        let reach = moments.beyond(self.window.remaining, 0).ok()?;
        let mean = Interval::point(gain).add(Interval::point(reach)).ok()?
            .add(Interval::point(moments.timing_mean_cash.upper)).ok()?;
        let ratio = Interval::point(mean.upper).div_positive(wealth).ok()?;
        Some(super::value::reward_moments::finite_utility(ratio).ok()?.upper)
    }

    /// Same full observation window for every plan and inventory cut.
    /// Only closed paths supply an upper bound, never a censored first exit.
    pub(crate) fn maker(&self, stage: &Staged) -> Option<Interval> {
        let m = &self.piece.moments;
        if !self.table.rolling || stage.error != 0.0 || m.maker_ceiling.is_empty() { return None; }
        let mut total = Interval::point(0.);
        let mut volume = total;
        for b in &stage.states {
            if b.mass == 0. { continue; }
            let row = m.rows[self.table.project(&b.state)?]?;
            let range = Interval::new(m.maker_floor[row], m.maker_ceiling[row]?).ok()?;
            volume = volume.add(range.scale(b.mass).ok()?).ok()?;
            total = total.add(Interval::point(b.mass)).ok()?;
        }
        volume.div_positive(total).ok()
    }

    pub(crate) fn volume_target(&self, rate: f64) -> f64 { rate * self.window.remaining }

    pub(crate) fn read_with_wealth(&self, states: &[Branch], needs_span: bool) -> Result<ValueRead> {
        self.piece.moments.read_law(&self.scope, states, needs_span, &self.window, |state| self.table.project(state))
    }
}

/// The reward term of an enclosure (diagnostic, read-only): the row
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

/// Separate upper bounds, in utility span units. They are not additive
/// with the full enclosure, which already contains these terms: the
/// Poisson truncation, the two-moment utility gap u(m₁/W) − (m₁/W −
/// m₂/(2W²)) (`RewardMoments::utility`) and the settlement-clock coupling.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MomentErrorTerms {
    pub poisson: f64,
    pub utility: f64,
    pub funding_clock: f64,
}

impl MomentErrorTerms {
    fn valid(self) -> bool {
        [self.poisson, self.utility, self.funding_clock]
            .into_iter().all(|span| span.is_finite() && span >= 0.0)
    }

    fn merge(&mut self, other: Self) {
        self.poisson = self.poisson.max(other.poisson);
        self.utility = self.utility.max(other.utility);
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

/// The cancel-and-reduce continuation after the bridge (`ReleaseInputs::
/// bridge_ns`): its rows, representation and value at the bridge.
#[derive(Clone)]
struct Disposal {
    // Ordinary row after any settlement at H -> physical continuation index.
    destinations: Arc<Vec<Option<usize>>>,
    physical: DisposalMomentCut,
    /// The disposal rows' reward term of its enclosure.
    reward: Option<EnclosureTerm>,
}

/// Admit, once, the Funding successor (the next cursor) of every row
/// whose Funding boundary falls in (start, end]: the rows are then closed
/// under the ordinary events and the settlements of the horizon.
fn admit_funding_successors(
    representatives: &mut Representatives, funding: &[FundingSettlement], start_ns: u64, end_ns: u64,
    contract: &crate::contracts::Contract, first: usize,
    work: &mut dyn SolverWork,
) -> Result<usize> {
    let present = representatives.len();
    for row in first..present {
        let point = representatives.nodes[row].state();
        let ordinal = point.funding_cursor;
        let Some(event) = funding.get(ordinal) else { continue };
        if event.at_ns <= start_ns || event.at_ns > end_ns {
            continue;
        }
        work.charge(1)?;
        let (successor, _) = super::release::physical_funding_successor(point, contract, event.rate, ordinal)?;
        representatives.admit(&successor, work)?;
    }
    Ok(present)
}

/// React once per eligible ordinary state at H.
fn switch_policy<'a>(inputs: &'a ReleaseInputs<'a>) -> Box<dyn super::kernel::generator::ReactivePolicy + 'a> {
    if !inputs.protective {
        Box::new(super::release::AbsorbingContinuation {
            contract: inputs.contract, tick_atoms: inputs.economics.tick_atoms,
        })
    } else {
        Box::new(DisposalPolicy { contract: inputs.contract })
    }
}

/// The low-dimensional absorbing continuation runs on [H, T) when the
/// ordinary band ends before T and there is a residual certification window after T.
fn absorbs(inputs: &ReleaseInputs<'_>) -> bool {
    inputs.bridge_ns < inputs.operating_end_ns && inputs.operating_end_ns < inputs.cutoff_ns
}

#[derive(Clone)]
struct DisposalMomentCut {
    /// Per physical row; None: not certified (the row reaches a Missing
    /// row or an uncertified boundary).
    moments: Arc<Vec<Option<super::value::reward_moments::RewardMoments>>>,
    poisson: super::value::reward_moments::PoissonMomentError,
    timing_path_cash: Interval,
    timing_mean_cash: Interval,
}

impl DisposalMomentCut {
    fn value(&self, row: usize, wealth: Interval) -> Result<Option<(Interval, MomentErrorTerms)>> {
        let Some(moments) = self.moments[row] else { return Ok(None) };
        moment_value(moments, wealth, self.poisson, self.timing_path_cash, self.timing_mean_cash).map(Some)
    }
}

/// The utility of a row's moments at `wealth` with its settlement-clock
/// coupling, and the diagnostic error terms of the read.
fn moment_value(
    moments: super::value::reward_moments::RewardMoments, wealth: Interval,
    poisson: super::value::reward_moments::PoissonMomentError, path: Interval, mean: Interval,
) -> Result<(Interval, MomentErrorTerms)> {
    let plain = moments.utility(wealth)?;
    let value = moments.perturbed(path.upper, mean.upper)?.utility(wealth)?;
    Ok((value, MomentErrorTerms {
        poisson: poisson.utility_span(wealth)?,
        utility: plain.width(),
        funding_clock: Interval::point(value.width()).sub(Interval::point(plain.width()))?.upper.max(0.0),
    }))
}

struct DisposalRewardSegment {
    rows: JointRows,
    duration: Interval,
    /// Jump after the segment, indexed by its physical row.
    funding: Vec<Option<(usize, Interval)>>,
    /// The ETFSP boundary certificate of each unbuilt row, and whether each
    /// row reaches only Built rows and certified boundaries.
    boundary: Vec<Option<super::value::reward_moments::BoundaryCertificate>>,
    certified: Vec<bool>,
}

/// The boundary certificate of every unbuilt row of `rows`, over every
/// remaining time from `start_ns` to the valuation's end (an envelope of
/// the boundary moments at any first exit time in the segment). Built and
/// Missing rows have none.
fn boundary_certificates(
    inputs: &ReleaseInputs<'_>, rows: &JointRows, physical: &Representatives, start_ns: u64,
    work: &mut dyn SolverWork,
) -> Result<Vec<Option<super::value::reward_moments::BoundaryCertificate>>> {
    use super::kernel::generator::RowStatus;
    if rows.status.len() < physical.len() {
        return Err("boundary rows do not cover the representation".into());
    }
    let horizon = boundary_window(inputs, start_ns)?;
    reserve_solver_items::<Option<super::value::reward_moments::BoundaryCertificate>>(work, rows.len())?;
    let mut out = Vec::with_capacity(rows.len());
    for (index, status) in rows.status.iter().enumerate() {
        work.charge(1)?;
        let refused = work.refusals();
        let certificate = match (status, physical.nodes.get(index)) {
            (RowStatus::Unbuilt | RowStatus::StoppedPrint, Some(node)) => match inputs.law.boundary_certificate(&node.state(), horizon, inputs, work) {
                Err(reason) if reason.starts_with("Unknown:") && !work.refused_since(refused) => None,
                other => other?,
            },
            _ => None,
        };
        if let Some(certificate) = &certificate {
            certificate.validate()?;
        }
        // No arrival or no execution is possible. An envelope that
        // excludes either zero moment is not evidence for an opening.
        out.push(certificate.filter(|c| !matches!(status, RowStatus::StoppedPrint)
            || (c.moments.mean.contains(0.0) && c.moments.second.contains(0.0))));
    }
    Ok(out)
}

fn certified_rows(
    rows: &JointRows,
    boundary: &[Option<super::value::reward_moments::BoundaryCertificate>],
    retain_dependencies: bool,
    work: &mut dyn SolverWork,
) -> Result<(Vec<bool>, Vec<usize>)> {
    super::inventory::with_workspace(work, |(mask, dependencies): &(Vec<bool>, Vec<usize>)| {
        vec_heap(mask).saturating_add(vec_heap(dependencies))
    }, |work| {
        reserve_solver_items::<bool>(work, boundary.len())?;
        let mask: Vec<bool> = boundary.iter().map(Option::is_some).collect();
        let (certified, dependencies) = rows.certified(&mask, work)?;
        Ok((certified, if retain_dependencies { dependencies } else { Vec::new() }))
    })
}

/// The largest total event rate over certified rows (the Funding clock
/// coupling's event mass), or None if a certified boundary row is present:
/// its law's rate is not read inside the projection, so the coupling
/// takes its whole mass.
fn certified_departure(
    rows: &JointRows,
    boundary: &[Option<super::value::reward_moments::BoundaryCertificate>],
    certified: &[bool],
    work: &mut dyn SolverWork,
) -> Result<Option<f64>> {
    let mut fastest = 0.0_f64;
    for (index, row) in rows.reward_rows()?.iter().enumerate() {
        work.charge(row.marks.len().saturating_add(1))?;
        if !certified[index] {
            continue;
        }
        if boundary[index].is_some() {
            return Ok(None);
        }
        let rate = row.marks.iter().try_fold(Interval::point(0.0), |sum, mark| {
            sum.add(mark.rate_bounds)
        })?;
        fastest = fastest.max(rate.upper);
    }
    Ok(Some(fastest))
}

/// Set each certified boundary row's terminal from its certificate (held
/// through the segment: absorbing inside the projection only) and clear
/// every uncertified row's terminal.
fn apply_boundary(
    boundary: &[Option<super::value::reward_moments::BoundaryCertificate>],
    certified: &[bool],
    moments: &mut [Option<super::value::reward_moments::RewardMoments>],
    work: &mut dyn SolverWork,
) -> Result<()> {
    let n = boundary.len();
    if certified.len() != n || moments.len() != n {
        return Err("boundary terminals do not match the rows".into());
    }
    work.charge(n)?;
    for index in 0..n {
        if !certified[index] {
            moments[index] = None;
        } else if let Some(certificate) = boundary[index] {
            moments[index] = Some(certificate.moments);
        }
    }
    Ok(())
}

/// The duration alone cannot distinguish a projection exit before
/// the last ordinary Post from an exit in the cancellation-only phase.
#[derive(Clone, Copy)]
pub(crate) struct BoundaryWindow {
    pub duration: Interval,
    pub disposal: bool,
    pub passive: bool,
    pub single_switch: bool,
}

fn boundary_window(inputs: &ReleaseInputs<'_>, start: u64) -> Result<BoundaryWindow> {
    let passive = continuous_reference(inputs) && start <= inputs.operating_end_ns;
    let disposal = inputs.protective && start >= inputs.bridge_ns;
    Ok(BoundaryWindow {
        duration: disposal_duration(start, inputs.cutoff_ns)?,
        disposal, passive,
        single_switch: disposal || passive,
    })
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
    range: Interval, window_ns: u64, fastest: Option<f64>,
) -> Result<(Interval, Interval)> {
    let span = Interval::point(range.upper).sub(Interval::point(range.lower))?;
    // No rate read (a certified boundary is reachable): the whole mass.
    let mass = match fastest {
        Some(fastest) => disposal_duration(0, window_ns)?.scale(fastest)?.upper.min(1.0),
        None => 1.0,
    };
    let prefix = range.upper.abs().max(range.lower.abs()).max(span.upper);
    Ok((Interval::point(prefix), span.scale(mass)?))
}

/// Within one SharedOrdinary build, moving H inside a calendar strip
/// changes only the duration of the first continuation segment. Cache
/// the *right* endpoint after its jump, never values at a previous H.
struct ContinuationStrip {
    cursor: usize,
    absorbing: bool,
    end_ns: u64,
    seeds: usize,
    destinations: Arc<Vec<Option<usize>>>,
    rows: JointRows,
    end: DisposalMomentCut,
    end_calendar: Option<super::absorption::Calendar>,
    tolerance: super::value::reward_moments::RewardMoments,
}

/// Only built paths from staged support can enter H. A boundary already
/// owns the whole continuation from its random first hit. No event can
/// occur between simultaneous settlements or after settlement exactly at H.
fn switch_support(
    inputs: &ReleaseInputs<'_>, ordinary: &Representatives, rows: &JointRows,
    cursor: usize, work: &mut dyn SolverWork,
) -> Result<Vec<(usize, f64)>> {
    use super::kernel::generator::RowStatus;
    reserve_solver_items::<(usize, f64, Option<f64>)>(work, ordinary.len())?;
    let mut mass = vec![None; ordinary.len()];
    let mut queue = Vec::with_capacity(ordinary.len());
    for (i, node) in ordinary.nodes.iter().enumerate() {
        if node.exposure > 0.0 && node.funding_cursor == 0 {
            mass[i] = Some(node.exposure);
            queue.push((i, node.exposure));
        }
    }
    let mut head = 0;
    while head < queue.len() {
        work.charge(1)?;
        let i = queue[head].0;
        let weight = mass[i].ok_or("missing switch entry")?;
        head += 1;
        let state = ordinary.nodes[i].state();
        let k = state.funding_cursor;
        let start = if k == 0 { inputs.now_ns } else { inputs.funding[k - 1].at_ns };
        let end = if k == cursor { inputs.bridge_ns } else { inputs.funding[k].at_ns };
        // h is a scheduling estimate, never a bound on probability.
        // Reachability is Option membership even if h underflows.
        let mut visit = |j: usize, h: f64| {
            if let Some(old) = mass[j] {
                mass[j] = Some(old.max(h));
            } else {
                mass[j] = Some(h);
                queue.push((j, h));
            }
        };
        if start < end {
            if rows.status[i] != RowStatus::Built { continue; }
            let edges = rows.row_start[i]..rows.row_start[i + 1];
            work.charge(edges.len())?;
            let rate = -rows.diagonal[i];
            let arrival = -(-rate * ((end - start) as f64 / 1e9)).exp_m1();
            for e in edges {
                if rows.rate[e] > 0.0 {
                    visit(rows.column[e], weight * arrival * (rows.rate[e] / rate));
                }
            }
        }
        if k < cursor {
            let (next, _) = super::release::physical_funding_successor(state, inputs.contract, inputs.funding[k].rate, k)?;
            if let Some(j) = ordinary.index(&next) { visit(j, weight); }
        }
    }
    queue.retain_mut(|(i, h)| {
        *h = mass[*i].unwrap_or(*h);
        ordinary.nodes[*i].funding_cursor == cursor &&
            (rows.status[*i] == RowStatus::Built ||
                (cursor > 0 && inputs.funding[cursor - 1].at_ns == inputs.bridge_ns))
    });
    queue.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(queue)
}

/// For the default rolling reference H is an observation boundary,
/// not an instruction to throw away queue priority. The same marked
/// generator, including passive inventory replenishment, runs up to T.
/// Calendar jumps still need the explicit switch.
fn continuous_reference(inputs: &ReleaseInputs<'_>) -> bool {
    !inputs.protective && inputs.rolling && inputs.funding.is_empty() && absorbs(inputs)
}

/// Terminal envelopes at T. Do not turn a still-live order into cash or
/// assume its cancellation succeeds. A killed row is handled separately
/// by the earliest-exit certificate of the ordinary projection.
fn inventory_end(
    inputs: &ReleaseInputs<'_>, ordinary: &Representatives, rows: &JointRows,
    work: &mut dyn SolverWork, stages: &mut ReleaseStages,
) -> Result<Option<Disposal>> {
    use super::kernel::generator::RowStatus;
    use super::value::reward_moments::RewardMoments;
    let n = ordinary.len();
    reserve_solver_items::<(Option<RewardMoments>, Option<usize>)>(work, n)?;
    let mut destinations = vec![None; n];
    let mut moments = Vec::with_capacity(n);
    let left = boundary_window(inputs, inputs.operating_end_ns)?;
    for (i, node) in ordinary.nodes.iter().enumerate() {
        if rows.status[i] != RowStatus::Built { continue; }
        work.charge(1)?;
        let before = work.refusals();
        let cert = match inputs.law.boundary_certificate(&node.state(), left, inputs, work) {
            Err(reason) if reason.starts_with("Unknown:") && !work.refused_since(before) => continue,
            other => other?,
        };
        if let Some(c) = cert {
            c.validate()?;
            destinations[i] = Some(moments.len());
            moments.push(Some(c.moments));
        }
    }
    let seeds = moments.len();
    stages.disposal_seeds += seeds;
    stages.certified_switch_boundaries += seeds;
    let physical = DisposalMomentCut {
        moments: Arc::new(moments), poisson: Default::default(),
        timing_path_cash: Interval::point(0.0), timing_mean_cash: Interval::point(0.0),
    };
    disposal_read(physical, Arc::new(destinations), seeds, reference_wealth(inputs)?, work)
}

/// Use physical reward moments when the fixed disposal policy has
/// complete terminal coverage and a certified cash domain.
fn moment_disposal(
    inputs: &ReleaseInputs<'_>, ordinary: &Representatives, ordinary_rows: &JointRows, budget: f64,
    strip: &mut Option<ContinuationStrip>,
    work: &mut dyn SolverWork, stages: &mut ReleaseStages,
) -> Result<Option<Disposal>> {
    use super::value::reward_moments::{RewardMoments, uniformize};
    if continuous_reference(inputs) {
        return inventory_end(inputs, ordinary, ordinary_rows, work, stages);
    }
    let cursor = inputs.funding.partition_point(|event| event.at_ns <= inputs.bridge_ns);
    let at_settlement = cursor > 0 && inputs.funding[cursor - 1].at_ns == inputs.bridge_ns;
    let reference = reference_wealth(inputs)?;
    if let Some(saved) = strip.as_ref()
        && !at_settlement && saved.cursor == cursor && saved.absorbing == absorbs(inputs)
        && inputs.bridge_ns <= saved.end_ns
    {
        stages.reused_continuations = stages.reused_continuations.saturating_add(1);
        let (moments, poisson) = uniformize(&saved.rows, &saved.end.moments,
            disposal_duration(inputs.bridge_ns, saved.end_ns)?, saved.tolerance, saved.end.poisson, stages, work)?;
        stages.calendar_release = super::absorption::calendar(saved.end_calendar,
            saved.rows.reward_rows()?, |_| false, disposal_duration(inputs.bridge_ns,saved.end_ns)?,
            false, inputs.contract, work);
        let physical = DisposalMomentCut {
            moments: Arc::new(moments), poisson, timing_path_cash: saved.end.timing_path_cash, timing_mean_cash: saved.end.timing_mean_cash,
        };
        return disposal_read(physical, Arc::clone(&saved.destinations), saved.seeds, reference, work);
    }
    *strip = None;
    let support = switch_support(inputs, ordinary, ordinary_rows, cursor, work)?;
    let switch = switch_policy(inputs);
    let mut physical = Representatives::priced(inputs.economics, None)?;
    reserve_solver_items::<Option<usize>>(work, ordinary.len())?;
    let mut destinations = vec![None; ordinary.len()];
    let mut deferred = Vec::new();
    let remaining = boundary_window(inputs, inputs.bridge_ns)?;
    let built = ordinary_rows.status.iter().filter(|s| **s == super::kernel::generator::RowStatus::Built).count().max(1);
    let per_row_ns = u128::from(stages.ordinary_rows_ns).div_ceil(built as u128);
    let per_row_work = ordinary_rows.column.len().div_ceil(built).saturating_add(1);
    let start_bytes = work.held_bytes();
    for (i, priority) in support {
        work.charge(1)?;
        let mut state = ordinary.nodes[i].state();
        // A settlement at H can itself trigger liquidation. No new
        // ordinary or disposal request precedes that first exit.
        let switched = (|| -> Result<()> {
            if !state.core.liquidation(inputs.contract)? {
                for change in switch.react(&Observable::of(&state))? {
                    state.core.apply_change([0; 2], change)?;
                }
            }
            Ok(())
        })();
        match switched {
            Ok(()) => {}
            Err(reason) if reason.starts_with("Unknown:") => continue,
            Err(reason) => return Err(reason),
        }
        let next = switch.continuation_state(state.without_transient());
        if let Some(row) = physical.index(&next) {
            physical.nodes[row].exposure = physical.nodes[row].exposure.max(priority);
            destinations[i] = Some(row);
            continue;
        }
        // Stop adding full seed rows when their projected work already
        // consumes the remaining budget. This estimate only schedules
        // expansion. Only a complete conditional certificate can replace it.
        let size = physical.len().saturating_add(1);
        let pressure = work.remaining() <= size.saturating_mul(per_row_work)
            || work.time_left().is_some_and(|left| left.as_nanos() <= per_row_ns.saturating_mul(size as u128))
            || work.memory_left().is_some_and(|left| left <= work.held_bytes().saturating_sub(start_bytes));
        // Condition on the actual absorbing-policy events between H and T.
        // Without that segment, or outside observed depth, certify at H.
        let outstanding = next.core.pending.iter().any(Option::is_some)
            || next.core.orders.iter().any(Option::is_some);
        if ((pressure && !physical.nodes.is_empty()) || (inputs.rolling && outstanding
            && (!absorbs(inputs) || !inputs.funding.is_empty() || inputs.law.beyond_depth_support(&next))))
            && !switch.wealth_is_final(&next.core) {
            let refused = work.refusals();
            match inputs.law.boundary_certificate(&next, remaining, inputs, work) {
                Ok(Some(cert)) => {
                    cert.validate()?;
                    super::inventory::reserve_push(work, &mut deferred, "switch boundary allocation failed")?;
                    deferred.push((i, cert.moments));
                    continue;
                }
                Ok(None) => {}
                Err(reason) if reason.starts_with("Unknown:") && !work.refused_since(refused) => {}
                Err(reason) => return Err(reason),
            }
        }
        let row = physical.admit(&next, work)?;
        physical.nodes[row].exposure = priority;
        destinations[i] = Some(row);
    }
    let mut seeds = physical.len();
    if seeds == 0 && deferred.is_empty() { return Ok(None); }
    stages.disposal_seeds = stages.disposal_seeds.max(seeds);
    let mut destinations = Arc::new(destinations);
    let minimum_wealth = reference.lower;
    // Split only for time propagation and Funding. Never turn a
    // numerical cut into a cancellation or a protective reduction.
    let last = inputs.funding.partition_point(|e| e.at_ns <= inputs.cutoff_ns);
    let events = inputs.funding.get(cursor..last).ok_or("reversed disposal calendar")?;
    let at = inputs.operating_end_ns;
    let split = events.partition_point(|e| e.at_ns < at);
    let insert = !inputs.protective && inputs.bridge_ns < at && at < inputs.cutoff_ns
        && events.get(split).is_none_or(|event| event.at_ns != at);
    let timed = |index: usize| (events[index].at_ns, Some((cursor + index, &events[index])));
    let cuts = (0..split).map(timed)
        .chain(insert.then_some((at, None)))
        .chain((split..events.len()).map(timed));
    let first_end = cuts.clone().next().map_or(inputs.cutoff_ns, |cut| cut.0);
    // A moving settlement window can cross a different H. Never reuse
    // its timing certificate without repeating that overlap check.
    let reusable = deferred.is_empty() && !at_settlement && events.iter().all(|event| event.window_ns == 0);
    let segment_count = events.len().checked_add(1 + usize::from(insert)).ok_or("disposal segment count overflow")?;
    let mut segments = Vec::<DisposalRewardSegment>::new();
    grow_buffer(work, &mut segments, segment_count, "disposal calendar allocation failed")?;
    let mut piece_start = inputs.bridge_ns;
    let mut timing_path_cash = Interval::point(0.0);
    let mut timing_mean_cash = Interval::point(0.0);
    for (at_ns, settlement) in cuts {
        if physical.nodes.is_empty() { break; }
        let economics = if inputs.protective { inputs.disposal_economics } else { inputs.economics };
        let moving_cash = settlement.is_some_and(|(_, event)| event.window_ns != 0 && event.rate != Interval::point(0.0));
        if let Some((_, event)) = settlement {
            let earliest = event.at_ns.checked_sub(event.window_ns)
                .ok_or("invalid Funding clock window")?;
            if moving_cash && earliest < piece_start {
                return Ok(None);
            }
            if !event.rate.contains(event.point_rate) {
                return Err("Funding mean rate outside its support".into());
            }
        }
        let rows = super::kernel::generator::build_reward_rows(
            &mut physical, inputs.law, switch.as_ref(), economics, at_ns - piece_start,
            local_floor(inputs), &mut boundary_width(inputs, boundary_window(inputs, piece_start)?), work,
        )?;
        // Per row: a row reaching a Missing row or an unbuilt row without
        // a boundary certificate stays Unknown; no other row is rejected.
        let boundary = boundary_certificates(inputs, &rows, &physical, piece_start, work)?;
        let (certified, _) = certified_rows(&rows, &boundary, false, work)?;
        let mut next = Representatives::priced(inputs.economics, None)?;
        let mut funding = Vec::new();
        grow_buffer(work, &mut funding, physical.len(), "Funding jump allocation failed")?;
        let mut timing_range: Option<Interval> = None;
        for (index, node) in physical.nodes.iter().enumerate() {
            work.charge(1)?;
            if moving_cash && certified[index] && let Some((_, event)) = settlement {
                // An earlier settlement can precede the first exit. Keep
                // its cash in the timing range even on a killed row.
                let cash = super::release::funding_cash(&node.state(), inputs.contract, event.rate)?;
                timing_range = Some(timing_range.map_or(cash, |v| v.hull(cash)));
            }
            // Never reseed a killed path. Its boundary already includes
            // every remaining settlement and liquidation responsibility.
            if !certified[index] || boundary[index].is_some() {
                funding.push(None);
                continue;
            }
            let (successor, cash) = match settlement {
                Some((ordinal, event)) => super::release::physical_funding_successor(
                    node.state(), inputs.contract, event.rate, ordinal,
                )?,
                None => (node.state(), Interval::point(0.0)),
            };
            let row = next.add_exposure(successor, 1.0, work)?;
            funding.push(Some((row, cash)));
        }
        if moving_cash && !next.nodes.is_empty() && let Some((_, event)) = settlement {
            let range = timing_range.ok_or("missing Funding cash range")?;
            let fastest = certified_departure(&rows, &boundary, &certified, work)?;
            let (prefix, mean) = moment_funding_timing(range, event.window_ns, fastest)?;
            timing_path_cash = timing_path_cash.add(prefix)?;
            timing_mean_cash = timing_mean_cash.add(mean)?;
        }
        segments.push(DisposalRewardSegment {
            rows, duration: disposal_duration(piece_start, at_ns)?, funding, boundary, certified,
        });
        piece_start = at_ns;
        physical = next;
        if physical.nodes.is_empty() { break; }
    }
    let zero = Interval::point(0.0);
    let mut moments = Vec::new();
    let mut final_settlement = None;
    if !inputs.protective {
        // After the final jump, keep the Maker obligations. A deadline
        // with no time left cannot certify an outstanding generation.
        let left = boundary_window(inputs, piece_start)?;
        grow_buffer(work, &mut moments, physical.len(), "terminal moment allocation failed")?;
        for node in &physical.nodes {
            let state = node.state();
            let before = work.refusals();
            let value = if piece_start == inputs.cutoff_ns && !switch.wealth_is_final(&state.core) {
                None
            } else {
                match inputs.law.boundary_certificate(&state, left, inputs, work) {
                    Ok(Some(cert)) => { cert.validate()?; Some(cert.moments) }
                    Ok(None) => None,
                    Err(reason) if reason.starts_with("Unknown:") && !work.refused_since(before) => None,
                    Err(reason) => return Err(reason),
                }
            };
            stages.certified_switch_boundaries += usize::from(value.is_some());
            moments.push(value);
        }
    } else if !physical.nodes.is_empty() {
        let rows = super::kernel::generator::build_reward_rows(
            &mut physical, inputs.law, switch.as_ref(), inputs.disposal_economics, inputs.cutoff_ns - piece_start,
            local_floor(inputs), &mut boundary_width(inputs, boundary_window(inputs, piece_start)?), work,
        )?;
        let boundary = boundary_certificates(inputs, &rows, &physical, piece_start, work)?;
        let (certified, _) = certified_rows(&rows, &boundary, false, work)?;
        grow_buffer(work, &mut moments, physical.len(), "terminal moment allocation failed")?;
        for (index, node) in physical.nodes.iter().enumerate() {
            work.charge(1)?;
            // A boundary row's terminal is set from its certificate below.
            let built = rows.status[index] == super::kernel::generator::RowStatus::Built;
            let cash = if built && certified[index] {
                super::terminal::covered_closeout_cash(
                    &node.state(), inputs.contract, inputs.disposal_economics, inputs.cutoff_ns,
                    inputs.law.disposal, work,
                )?
            } else {
                None
            };
            moments.push(cash.map(RewardMoments::deterministic).transpose()?);
        }
        // An unresolved row may stop this homogeneous piece only with
        // its own continuation certificate. apply_boundary installs it
        // before finite_tail reads the terminal moments.
        if physical.len() > 1 && rows.len() == physical.len()
            && moments.iter().enumerate().all(|(i, m)|
                certified[i] && (m.is_some() || boundary[i].is_some()))
        {
            reserve_solver_items::<bool>(work, physical.len())?;
            final_settlement = Some(rows.reward_rows()?.iter()
                .enumerate().map(|(i, row)| boundary[i].is_some() || row.settled).collect::<Vec<_>>());
        }
        segments.push(DisposalRewardSegment {
            rows, duration: disposal_duration(piece_start, inputs.cutoff_ns)?, funding: Vec::new(),
            boundary, certified,
        });
    }
    let end_ns = if inputs.protective && !physical.nodes.is_empty() { inputs.cutoff_ns } else { piece_start };
    stages.calendar_release = Some(super::absorption::Calendar::end(end_ns));
    for segment in &segments {
        stages.disposal_states = stages.disposal_states.saturating_add(segment.rows.status.len());
        stages.disposal_edges = stages.disposal_edges.saturating_add(segment.rows.column.len());
        stages.maximum_exit_per_second = stages.maximum_exit_per_second.max(
            -segment.rows.diagonal.iter().copied().fold(0.0, f64::min));
    }
    let wealth = Interval::point(minimum_wealth);
    let delta = Interval::point(budget).scale(0.25)?
        .div_positive(Interval::from_integer(segment_count as i128))?;
    let tolerance = RewardMoments {
        mean: Interval::point(delta.mul(wealth)?.lower),
        second: Interval::point(delta.mul(wealth)?.mul(wealth)?.lower),
    };
    let mut poisson = super::value::reward_moments::PoissonMomentError::default();
    let calendar_storage = vec_heap(&segments);
    for (index, segment) in segments.into_iter().enumerate().rev() {
        if !segment.funding.is_empty() {
            let mut jumped_moments = Vec::new();
            grow_buffer(work, &mut jumped_moments, segment.funding.len(), "Funding moments allocation failed")?;
            let mut cash_hull = zero;
            for &transition in &segment.funding {
                work.charge(1)?;
                let Some((target, cash)) = transition else {
                    jumped_moments.push(None);
                    continue;
                };
                jumped_moments.push(moments[target].map(|after: RewardMoments| after.shifted(cash)).transpose()?);
                cash_hull = cash_hull.hull(cash);
            }
            drop_buffer(work, moments);
            moments = jumped_moments;
            poisson = poisson.shifted(cash_hull)?;
        }
        drop_buffer(work, segment.funding);
        apply_boundary(&segment.boundary, &segment.certified, &mut moments, work)?;
        let fixed = final_settlement.take();
        let accelerated = if let Some(settled) = fixed.as_ref() {
            super::local::finite_tail(segment.rows.reward_rows()?, settled, segment.duration, &moments, tolerance, inputs.contract, &segment.boundary, &mut stages.disposal_absorption, work)?
        } else { None };
        let propagated = match accelerated {
            Some(values) => (values, poisson),
            None => uniformize(&segment.rows, &moments, segment.duration, tolerance, poisson, stages, work)?,
        };
        if let Some(settled) = fixed {
            if stages.disposal_absorption.is_none() {
                stages.disposal_window = super::absorption::window(segment.rows.reward_rows()?,
                    &settled, segment.duration, inputs.contract, &segment.boundary, work);
            }
            drop_buffer(work, settled);
        }
        let end_calendar = stages.calendar_release;
        stages.calendar_release = super::absorption::calendar(end_calendar, segment.rows.reward_rows()?,
            |i| segment.boundary[i].is_some() || !segment.certified[i],
            segment.duration, false, inputs.contract, work);
        drop_buffer(work, segment.boundary);
        drop_buffer(work, segment.certified);
        if index == 0 && reusable && segment.rows.status.iter().all(|status|
            *status == super::kernel::generator::RowStatus::Built)
        {
            *strip = Some(ContinuationStrip {
                cursor, absorbing: absorbs(inputs), end_ns: first_end, seeds, end_calendar,
                destinations: Arc::clone(&destinations), rows: segment.rows, tolerance,
                end: DisposalMomentCut { moments: Arc::new(moments), poisson, timing_path_cash, timing_mean_cash },
            });
        } else {
            drop_buffer(work, moments);
        }
        (moments, poisson) = propagated;
    }
    work.release_scratch(calendar_storage);
    if !deferred.is_empty() {
        if let Some(clock) = &mut stages.calendar_release { clock.defer(deferred.len()); }
        stages.certified_switch_boundaries = stages.certified_switch_boundaries.saturating_add(deferred.len());
        if seeds == 0 { seeds = deferred.len(); }
        let map = Arc::get_mut(&mut destinations).ok_or("shared deferred switch destinations")?;
        let total = moments.len().checked_add(deferred.len()).ok_or("switch moment size overflow")?;
        grow_buffer(work, &mut moments, total, "switch moment allocation failed")?;
        let storage = vec_heap(&deferred);
        for (i, value) in deferred {
            map[i] = Some(moments.len());
            moments.push(Some(value));
        }
        work.release_scratch(storage);
    }
    let physical = DisposalMomentCut { moments: Arc::new(moments), poisson, timing_path_cash, timing_mean_cash };
    disposal_read(physical, destinations, seeds, reference, work)
}

fn disposal_read(physical: DisposalMomentCut, destinations: Arc<Vec<Option<usize>>>,
    seeds: usize, reference: Interval, work: &mut dyn SolverWork,
) -> Result<Option<Disposal>> {
    work.charge(seeds)?;
    let mut largest = Interval::point(0.0);
    let mut enclosure = 0.0_f64;
    let mut errors = MomentErrorTerms::default();
    let mut valued = 0usize;
    // A switch destination without a certified value stays Unknown on its
    // own; the ordinary rows reading it stay Unknown with it.
    for row in 0..seeds {
        let (utility, diagnostics) = match physical.value(row, reference) {
            Ok(Some(read)) => read,
            Ok(None) => continue,
            Err(reason) if reason.starts_with("Unknown") => continue,
            Err(reason) => return Err(reason),
        };
        let midpoint = utility.midpoint();
        let error = utility.sub(Interval::point(midpoint))?;
        let span = Interval::point(error.upper.max(-error.lower)).scale(2.0)?.upper;
        // Every certified row, of any width, crosses the switch and is
        // part of this diagnostic: the budget sets accuracy, not existence.
        if !span.is_finite() { continue; }
        valued += 1;
        errors.merge(diagnostics);
        if span > enclosure {
            enclosure = span;
            largest = utility;
        }
    }
    // Reference-wealth diagnostics do not decide physical solvency.
    Ok(Some(Disposal {
        destinations, physical,
        reward: (valued > 0).then_some(EnclosureTerm {
            moment_errors: Some(errors),
            row: None, reward_lower: Some(largest.lower), reward_upper: Some(largest.upper),
            half_width: enclosure / 2.0, multiplier: 1.0, contribution: enclosure,
        }),
    }))
}

/// Final plan §5.2: the width of an unbuilt state's own first-exit
/// boundary certificate over `horizon`, the ΔV of the expansion priority
/// (infinite where none is certified: such a state is expanded first).
fn boundary_width<'a>(inputs: &'a ReleaseInputs<'a>, horizon: BoundaryWindow)
    -> impl FnMut(&ModelState, &mut dyn SolverWork) -> Result<[f64;3]> + 'a
{
    move |state, work| {
        let unknown = [f64::INFINITY, 0.0, 0.0];
        let refused = work.refusals();
        Ok(match inputs.law.boundary_certificate(state, horizon, inputs, work) {
            Err(reason) if reason.starts_with("Unknown:") && !work.refused_since(refused) => unknown,
            Err(reason) => return Err(reason),
            Ok(None) => unknown,
            Ok(Some(certificate)) => {
                let moments = certificate.moments;
                let w = inputs.wealth.lower;
                match moments.utility(inputs.wealth) {
                    Ok(u) if w > 0.0 => [u.width(), moments.mean.width() / w / w, 0.5 / w / w],
                    _ => unknown,
                }
            }
        })
    }
}

// First solve pays for the complete initial support. Each renewal
// attempts at least the previous graph before stopping at a new frontier.
// Calendar jumps still require explicit closure across cursor changes.
fn local_floor(inputs: &ReleaseInputs<'_>) -> Option<usize> {
    (inputs.rolling && inputs.funding.is_empty()).then(|| inputs.incumbent.filter(|_| inputs.same_bookings).map_or(0, |t| {
        // Advance at least one priced row. Absorbing exits are not
        // dynamic work and must not compound the next work floor.
        t.pieces.iter().map(|p| p.moments.rows.iter().flatten().count())
            .max().unwrap_or(t.rows.len()).saturating_add(1)
    }))
}

// Rows are built at the upper limit on H. A rolling search chooses
// its actual H strictly inside that interval. Check it again at use.
fn project_opening(inputs: &ReleaseInputs<'_>) -> bool {
    inputs.first_frontier && inputs.reprice && !inputs.widened && !inputs.track_volume
        && inputs.rolling && inputs.funding.is_empty() && !inputs.protective
        && inputs.operating_end_ns < inputs.cutoff_ns
        && (inputs.bridge_ns < inputs.operating_end_ns ||
            (inputs.bridge_ns == inputs.operating_end_ns && inputs.market_clock_ns.is_some()
                && inputs.bridge_ns.saturating_sub(inputs.now_ns) > 1))
}

fn ordinary_rows(
    inputs: &ReleaseInputs<'_>, representatives: &mut Representatives, policy: &ReferencePolicy,
    support_ends: &[usize], work: &mut dyn SolverWork,
) -> Result<(JointRows, usize, Option<super::kernel::generator::ExpansionStop>)> {
    let mut rows = super::kernel::generator::RowAssembly::default();
    rows.first_frontier = inputs.first_frontier;
    // Only a rolling cash repricing can use a stopped observation.
    // Full searches, refinements and volume mandates retain explicit FIFO.
    rows.integrate_depth = project_opening(inputs);
    if inputs.first_frontier && inputs.widened && !inputs.reprice
        && let Some(old) = inputs.incumbent
    {
        // Grow by at most one previous priced support per refinement.
        // Never use the count of unpriced successors as a work floor.
        rows.priced_floor = old.pieces.iter()
            .map(|p| p.moments.rows.iter().flatten().count())
            .max().unwrap_or(0).saturating_mul(2);
    }
    rows.prior_rows = inputs.prior_rows.cloned();
    rows.shared_horizon_ns = (inputs.rolling && inputs.funding.is_empty()
        && inputs.operating_end_ns < inputs.cutoff_ns).then_some(inputs.operating_end_ns - inputs.now_ns);
    rows.widened = inputs.widened;
    rows.local_floor = if inputs.widened || inputs.reprice { Some(0) } else { local_floor(inputs) };
    // Booking can change the event rates. Revisit at least the old
    // *priced* support, never promote its certified exits to seed rows.
    // This is a work floor only, not a new error or admission tolerance.
    if !inputs.first_frontier && rows.local_floor.is_some() && !inputs.same_bookings && let Some(old) = inputs.incumbent {
        rows.priced_floor = old.pieces.iter()
            .map(|p| p.moments.rows.iter().flatten().count()).max().unwrap_or(0);
    }
    // Share one tick of utility over the initial frontier. This orders
    // work only. Admission always uses actual conditional bounds.
    rows.resolution = inputs.rolling.then_some(inputs.budget);
    let mut width = boundary_width(inputs, boundary_window(inputs, inputs.now_ns)?);
    let mut funding_from = 0;
    loop {
        rows.expand_reward(
            representatives, inputs.law, policy, inputs.economics, inputs.bridge_ns - inputs.now_ns,
            Some(inputs.cutoff_ns - inputs.now_ns), support_ends, &mut width, work,
        )?;
        // Each calendar pass visits the prefix added since the last one.
        // Newly funded states first receive their ordinary policy rows.
        funding_from = admit_funding_successors(
            representatives, inputs.funding, inputs.now_ns, inputs.bridge_ns, inputs.contract, funding_from, work,
        )?;
        if rows.interrupted() || rows.covers(representatives.len()) {
            let reused = rows.reused;
            let stop = rows.stop;
            return rows.finish(representatives, policy, work).map(|rows| (rows, reused, stop));
        }
    }
}

use super::value::reward_moments::BoundaryReach;

struct OrdinaryMomentCut {
    // Sorted global row numbers in the same frozen representation.
    rows: Arc<Vec<usize>>,
    boundary_dependencies: Vec<BoundaryReach>,
    physical: DisposalMomentCut,
}

/// The reconciled wealth the release's own row values are stated at: the
/// hull of the exposure's wealth (`ReleaseInputs::wealth`), positive. The
/// rows carry no wealth coordinate; decisions read the published moments
/// at their own wealth, and these values serve the release's reference
/// proposals and diagnostics.
fn reference_wealth(inputs: &ReleaseInputs<'_>) -> Result<Interval> {
    super::reward::positive_wealth(inputs.wealth)
}

/// Local to one frozen release attempt. Only the sparse operator is
/// cached. The row map must match exactly after recertifying the frontier
/// at the new horizon. Cash, capital, terminal data and time never carry
/// over. A single slot bounds retention when the Funding cursor changes.
struct Projection {
    kept: Arc<Vec<usize>>,
    rows: JointRows,
}

/// Carry cash moments through consecutive calendar pieces. Convert to
/// the utility only for the published time grid's diagnostics at the
/// reference wealth; the moments themselves are published for reads at
/// any wealth, and a row is published whenever its moments are certified
/// (no wealth or cash-support condition gates a row).
fn ordinary_moment_piece(
    inputs: &ReleaseInputs<'_>, funded: &Representatives, band_rows: &JointRows, projection: &mut Option<Projection>,
    start_ns: u64, end_ns: u64, disposal: &Disposal, later: Option<&OrdinaryMomentCut>, tail_budget: f64,
    stages: &mut ReleaseStages,
    work: &mut dyn SolverWork,
) -> Result<Option<(PublishedPiece, Option<OrdinaryMomentCut>)>> {
    use super::value::reward_moments::RewardMoments;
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
        None if end_ns == inputs.bridge_ns => &disposal.physical,
        None => return Ok(None),
    };
    let before = work.remaining();
    let reference_wealth = reference_wealth(inputs)?;
    let minimum = reference_wealth.lower;
    // The band's one physical event structure, restricted to the class of
    // this piece's Funding cursor (ordinary events keep the cursor): no
    // second prediction or build.
    // ETFSP: keep the rows whose every reachable row is Built or a
    // certified boundary (the set kept is closed under the events); a row
    // reaching a Missing row or an uncertified boundary stays Unknown
    // without rejecting the others.
    let band_boundary = boundary_certificates(inputs, band_rows, funded, start_ns, work)?;
    let (certified, mut refused_dependencies) = certified_rows(band_rows, &band_boundary, start_ns == inputs.now_ns, work)?;
    // Even if the entire projection is empty, retain the actual
    // missing law blocking Keep. Its ordinary path has positive
    // probability over every strictly positive switch horizon.
    if start_ns == inputs.now_ns && stages.ordinary_missing_rows > 0 {
        for (state, _) in super::decide::Exposure::weighted(inputs.baseline, &[]) {
            work.charge(1)?;
            let root = funded.index(&state).ok_or("baseline row absent from the shared graph")?;
            if certified[root] { continue; }
            let dependency = refused_dependencies[root];
            if let Some(super::kernel::generator::RowStatus::Missing(reason)) = band_rows.status.get(dependency) {
                stages.first_unvalued_root = Some(root);
                stages.first_coverage_failure = Some(CoverageFailure::Missing(dependency));
                return Err(format!("Unknown: baseline row {root} reaches missing ordinary row {dependency}: {reason}"));
            }
        }
    }
    let selected = (0..funded.len())
        .filter(|&row| funded.nodes[row].funding_cursor == cursor && certified[row]);
    // Recheck every row, but do not allocate a second index just to
    // compare it to the previous projection.
    let kept = match projection.as_ref() {
        Some(prior) if selected.clone().eq(prior.kept.iter().copied()) => Arc::clone(&prior.kept),
        _ => {
            *projection = None;
            let count = selected.clone().count();
            if count == 0 { return Ok(None); }
            reserve_solver_items::<usize>(work, count)?;
            let mut index = Vec::with_capacity(count);
            index.extend(selected);
            Arc::new(index)
        }
    };
    drop(certified);
    let physical = |i: usize| funded.nodes[kept[i]].state();
    let full = kept.len() == band_rows.len();
    let rows = if full && band_rows.status.iter().all(|status| *status == super::kernel::generator::RowStatus::Built) {
        band_rows
    } else {
        if projection.is_none() {
            *projection = Some(Projection { kept: Arc::clone(&kept), rows: band_rows.restrict(&kept, work)? });
        }
        &projection.as_ref().ok_or("missing ordinary projection")?.rows
    };
    let boundary = if full {
        band_boundary
    } else {
        reserve_solver_items::<Option<super::value::reward_moments::BoundaryCertificate>>(work, kept.len())?;
        let subset = kept.iter().map(|&row| band_boundary[row]).collect();
        drop(band_boundary);
        subset
    };
    let marked = rows.reward_rows()?;
    reserve_solver_items::<Option<RewardMoments>>(work, kept.len())?;
    let mut terminal_moments = Vec::with_capacity(kept.len());
    let mut boundary_dependencies = if stages.stopped_print_rows > 0 || stages.expansion_stop.is_some() {
        use super::kernel::generator::RowStatus;
        reserve_solver_items::<BoundaryReach>(work, kept.len())?;
        rows.status.iter().map(|status| BoundaryReach {
            stopped_print: matches!(status, RowStatus::StoppedPrint),
            unbuilt: matches!(status, RowStatus::Unbuilt) && stages.expansion_stop.is_some(),
        }).collect::<Vec<_>>()
    } else { Vec::new() };
    reserve_solver_items::<Option<Interval>>(work, settlements.len())?;
    let mut settlement_ranges = vec![None::<Interval>; settlements.len()];
    let mut terminal_cash_hull = Interval::point(0.0);
    for index in 0..kept.len() {
        work.charge(1)?;
        if boundary[index].is_some() {
            // Set from the certificate (`apply_boundary`).
            terminal_moments.push(None);
            continue;
        }
        let mut state = physical(index);
        let mut funding_cash = Interval::point(0.0);
        for (offset, event) in settlements.iter().enumerate() {
            let (next, cash) = super::release::physical_funding_successor(
                state, inputs.contract, event.rate, cursor + offset,
            )?;
            state = next;
            let range = &mut settlement_ranges[offset];
            *range = Some(range.map_or(cash, |prior| prior.hull(cash)));
            funding_cash = funding_cash.add(cash)?;
        }
        let target = if let Some(later) = later {
            funded.index(&state).and_then(|row| later.rows.binary_search(&row).ok())
        } else {
            let ordinary = if settlements.is_empty() { Some(kept[index]) } else { funded.index(&state) };
            ordinary.and_then(|row| disposal.destinations[row])
        };
        terminal_cash_hull = terminal_cash_hull.hull(funding_cash);
        // A continuation that is not represented or not certified leaves
        // this row (and every row reaching it) Unknown, no other.
        let Some(target) = target else {
            terminal_moments.push(None);
            continue;
        };
        if let Some(later) = later && !boundary_dependencies.is_empty() {
            boundary_dependencies[index] = later.boundary_dependencies[target];
        }
        terminal_moments.push(after.moments[target].map(|moments: RewardMoments| moments.shifted(funding_cash)).transpose()?);
    }
    reserve_solver_items::<bool>(work, kept.len())?;
    let all_certified = vec![true; kept.len()];
    apply_boundary(&boundary, &all_certified, &mut terminal_moments, work)?;
    let mut terminal_error = after.poisson;
    let duration = disposal_duration(start_ns, end_ns)?;
    let mut rolling_grid = None;
    let mut snapshot = None;
    reserve_solver_items::<f64>(work, terminal_moments.len())?;
    let indicator: Vec<f64> = (0..terminal_moments.len())
        .map(|row| rolling::open(&physical(row))).collect();
    if continuous_reference(inputs) {
        // H ends the maker-volume observation, not the cash path. In a
        // homogeneous release both clocks share the same Poisson powers.
        let time = disposal_duration(inputs.bridge_ns, inputs.operating_end_ns)?;
        let cash = Interval::point(tail_budget).scale(0.25)?.mul(Interval::point(minimum))?;
        let tolerance = RewardMoments {
            mean: Interval::point(cash.lower),
            second: Interval::point(cash.mul(Interval::point(minimum))?.lower),
        };
        stages.shared_inventory_rows += rows.len();
        // A certified first exit is a fixed interval, never free
        // liquidation. Keep the actual T continuation for survivors.
        let settled = {
            reserve_solver_items::<bool>(work, kept.len())?;
            (0..kept.len()).map(|i| {
                boundary[i].is_some() || marked[i].settled
            }).collect::<Vec<_>>()
        };
        stages.absorption = None;
        stages.release_window = None;
        let tail = super::local::finite_tail(marked, &settled, time, &terminal_moments,
            tolerance, inputs.contract, &boundary, &mut stages.absorption, work)?;
        if let Some(values) = tail {
            terminal_moments = values;
        } else {
            // The final requested node alone carries the indicator and
            // volume. Reuse the H cash node if the two durations coincide.
            let total = disposal_duration(start_ns, inputs.operating_end_ns)?;
            let clock = [total, time, duration];
            debug_assert_eq!(terminal_error, Default::default());
            let (mut grid, columns) = rolling::solve(
                inputs.prior_values.map(Arc::as_ref), inputs.contract, physical, rows, &terminal_moments, clock, tolerance,
                &indicator, stages, work,
            )?;
            if full && terminal_moments.iter().all(Option::is_some) {
                snapshot = Some((clock, terminal_moments));
            }
            let (at_h, error) = grid.swap_remove(1);
            terminal_moments = at_h;
            terminal_error = error;
            let at_cut = grid.swap_remove(0);
            rolling_grid = Some((at_cut, columns));
        }
        if stages.absorption.is_none() && terminal_moments.iter().all(Option::is_some) {
            stages.release_window = super::absorption::window(marked, &settled, time,
                inputs.contract, &boundary, work);
        }
        drop_buffer(work, settled);
    }
    // Published rows: Built rows with certified moments (`uncertified`
    // below). A boundary row is never read as a start: its own event rate
    // (the time-interpolation coupling) is not read inside the projection.
    reserve_solver_items::<Option<(usize, Interval)>>(work, funded.len())?;
    let mut starts = vec![None; funded.len()];
    for (restricted, &row) in kept.iter().enumerate() {
        // A stopped print is a first exit, never a decision start.
        if boundary[restricted].is_none() {
            starts[row] = Some((restricted, reference_wealth));
        } else if start_ns == inputs.now_ns {
            // Reverse certification accepts this leaf as a successor,
            // but a decision starting here still lacks its own generator.
            // Preserve its row kind so Unbuilt schedules another pass.
            refused_dependencies[row] = row;
        }
    }
    // Differentiate the moment equations once. The first derivative
    // evolves by the stochastic semigroup, the second is forced by
    // 2 D m1'. Sup-norm contraction gives a tighter bound than 2 Λ M.
    let mut departure = 0.0_f64;
    let mut moment_slopes = [0.0_f64; 2];
    let mut coupling = 0.0_f64;
    let mag = |v: Interval| v.lower.abs().max(v.upper.abs());
    let missing = super::value::reward_moments::uncertified_with_sources(
        marked, &terminal_moments, work,
        (start_ns == inputs.now_ns).then_some((kept.as_slice(), refused_dependencies.as_mut_slice())),
        (!boundary_dependencies.is_empty()).then_some(boundary_dependencies.as_mut_slice()),
    )?;
    for (index, row) in marked.iter().enumerate() {
        if missing[index] {
            starts[kept[index]] = None;
            continue;
        }
        work.charge(row.marks.len().saturating_add(1))?;
        let here = terminal_moments[index].ok_or("missing derivative terminal")?;
        let mut first = row.flow;
        let mut second = row.flow.mul(here.mean)?.scale(2.0)?;
        let mut rate = Interval::point(0.0);
        let mut d = Interval::point(mag(row.flow));
        for mark in &row.marks {
            let target = terminal_moments[mark.target].ok_or("missing derivative successor")?;
            // Funding clock uncertainty couples all events, even cash-only jumps.
            rate = rate.add(mark.rate_bounds)?;
            d = d.add(Interval::point(mag(mark.first)))?;
            if mark.target != index {
                first = first.add(target.mean.sub(here.mean)?.mul(mark.rate_bounds)?)?;
                second = second.add(target.second.sub(here.second)?.mul(mark.rate_bounds)?)?;
            }
            first = first.add(mark.first)?;
            second = second.add(mark.first.mul(target.mean)?.scale(2.0)?)?.add(mark.second)?;
        }
        departure = departure.max(rate.upper);
        coupling = coupling.max(d.upper);
        moment_slopes[0] = moment_slopes[0].max(mag(first));
        moment_slopes[1] = moment_slopes[1].max(mag(second));
    }
    moment_slopes[1] = Interval::point(moment_slopes[1])
        .add(duration.scale(2.0)?.scale(coupling)?.scale(moment_slopes[0])?)?.upper;
    let mut timing_path_cash = after.timing_path_cash;
    let mut timing_mean_cash = after.timing_mean_cash;
    for (event, range) in settlements.iter().zip(settlement_ranges) {
        if event.window_ns != 0 && event.rate != Interval::point(0.0) {
            let range = range.ok_or("missing ordinary Funding cash range")?;
            let fastest = if boundary.iter().any(Option::is_some) { None } else { Some(departure) };
            let (prefix, mean) = moment_funding_timing(range, event.window_ns, fastest)?;
            timing_path_cash = timing_path_cash.add(prefix)?;
            timing_mean_cash = timing_mean_cash.add(mean)?;
        }
    }
    if starts.iter().all(Option::is_none) {
        return Ok(None);
    }
    reserve_solver_items::<Option<usize>>(work, starts.len())?;

    let mut moment_rows: Vec<_> = starts.iter().map(|entry| entry.map(|(row, _)| row)).collect();
    // The time slope of a row's utility enclosure at the reference wealth:
    // the lower end m₁/W − m₂/(2W²) moves at most s₁/W + s₂/(2W²); the
    // upper end u(m₁/W) at most u′(m₁/W)·s₁/W with u′(x) = 1/(1+x) ≤ 1 for
    // x ≥ 0 and 1 − x for x < 0, at the least mean over the piece
    // (terminal mean less s₁ times its duration).
    let mut slope = 0.0_f64;
    for entry in &starts {
        let Some((row, wealth)) = *entry else { continue };
        let Some(terminal) = terminal_moments[row] else { continue };
        let least = terminal.mean.sub(Interval::point(moment_slopes[0]).mul(duration)?)?.div_positive(wealth)?.lower;
        let steepest = Interval::point(1.0).add(Interval::point((-least).max(0.0)))?;
        // For positive means the variance-corrected lower endpoint
        // has derivative 1/(1+x)+x <= 1+max(x,0) in x = mean/W.
        let greatest = terminal.mean.add(Interval::point(moment_slopes[0]).mul(duration)?)?.div_positive(wealth)?.upper;
        let lower_slope = Interval::point(1.0).add(Interval::point(greatest.max(0.0)))?;
        let first = Interval::point(moment_slopes[0]).div_positive(wealth)?;
        let width = first.mul(steepest)?
            .add(first.mul(lower_slope)?)?
            .add(Interval::point(moment_slopes[1]).div_positive(wealth)?.div_positive(wealth)?.scale(0.5)?)?;
        slope = slope.max(width.upper);
    }
    let seconds = (end_ns - start_ns) as f64 / 1e9;
    let span_slope = Interval::point(slope).scale(2.0)?.upper;
    // The endpoints certify the full strip through the derivative cones.
    // A renewal may also need a tighter cut near its predicted delivery.
    // This scheduling estimate never changes the economic end or the law.
    let delivery = inputs.now_ns.saturating_add(inputs.publication_reserve_ns)
        .saturating_add(u64::try_from(work.elapsed().as_nanos()).unwrap_or(u64::MAX));
    let refine = inputs.refine_ranking && !inputs.rolling && start_ns < delivery && delivery < end_ns
        && (end_ns - delivery) as f64 / 1e9 < seconds
        && (delivery - start_ns).min(end_ns - delivery) as f64 / 1e9 * span_slope > inputs.budget;
    let count = 1 + usize::from(refine);
    let node_count = count + 1;
    work.charge(node_count.saturating_mul(kept.len()))?;
    let scale = Interval::point(minimum);
    // Moment tolerances for the utility target: the lower end m₁/W −
    // m₂/(2W²) moves by at most δ + δ/2 under errors e₁ ≤ δW, e₂ ≤ δW²
    // and the upper end u(m₁/W) by u′·δ (`RewardMoments::utility`); with
    // δ = target/2 the lower end moves by less than the target. A
    // precision target only; the published enclosure is the actual one.
    let delta = Interval::point(tail_budget).scale(0.5)?;
    let tolerance = RewardMoments {
        mean: Interval::point(delta.mul(scale)?.lower),
        second: Interval::point(delta.mul(scale)?.mul(scale)?.lower),
    };
    let mut enclosure = 0.0_f64;
    let mut time_error = 0.0_f64;
    let inherited = terminal_error.shifted(terminal_cash_hull)?;
    let mut errors = MomentErrorTerms::default();
    reserve_solver_items::<Interval>(work, node_count)?;
    let mut times = Vec::with_capacity(node_count);
    times.push(Interval::point(0.0));
    if refine { times.push(disposal_duration(delivery, end_ns)?); }
    times.push(duration);
    // r_H = e^{HL}g, g the indicator of an unresolved order or command
    // responsibility, in the same sparse propagation as the moments: one
    // more column sharing the Poisson weights and the CSR sweep (dr/ds =
    // Lr), not a second propagation of the moments.
    let (grid, unresolved) = if let Some((at_cut, columns)) = rolling_grid {
        debug_assert_eq!(times.len(), 2);
        (vec![(terminal_moments, terminal_error), at_cut], columns)
    } else {
        residual::propagate(
            inputs.incumbent, physical, rows, &terminal_moments, &times, tolerance, inherited, &indicator, stages, work,
        )?
    };
    drop_buffer(work, indicator);
    let columns = unresolved.ok_or("missing unresolved column")?;
    reserve_solver_items::<Option<Interval>>(work, columns.len())?;
    let unresolved = columns.iter().map(|entry| entry.map(|x| x[0])).collect();
    // Only rolling releases are read with the whole observation window.
    let maker_floor = if inputs.track_volume && inputs.rolling && columns.iter().flatten().any(|x| x[1].lower > 0.0) {
        reserve_solver_items::<f64>(work, columns.len())?;
        columns.iter().map(|entry| entry.map_or(0.0, |x| x[1].lower.max(0.0))).collect()
    } else { Vec::new() };
    let maker_ceiling = if maker_floor.is_empty() { Vec::new() } else {
        reserve_solver_items::<Option<f64>>(work, columns.len())?;
        // A certified cash boundary carries no proof of subsequent volume.
        // Reuse the reachability pass to exclude just its predecessors.
        let incomplete = if boundary.iter().any(Option::is_some) {
            reserve_solver_items::<Option<RewardMoments>>(work, columns.len())?;
            let ends: Vec<_> = grid.first().ok_or("missing terminal column")?.0.iter().zip(&boundary)
                .map(|(&m, b)| if b.is_some() { None } else { m }).collect();
            let incomplete = super::value::reward_moments::uncertified(marked, &ends, work)?;
            drop_buffer(work, ends);
            Some(incomplete)
        } else { None };
        let ceilings = columns.iter().enumerate().map(|(i, entry)| {
            if incomplete.as_ref().is_some_and(|v| v[i]) { None } else { entry.map(|x| x[1].upper) }
        }).collect();
        if let Some(mask) = incomplete { drop_buffer(work, mask); }
        ceilings
    };
    reserve_solver_items::<MomentNode>(work, node_count)?;
    // Move each grid column into the release. Only the interface at the
    // start of the band is also required by the preceding calendar piece.
    let mut moment_nodes = Vec::with_capacity(node_count);
    for (index, (at, (moments, poisson))) in times.into_iter().zip(grid).enumerate() {
        let elapsed = if index == count { seconds } else if index == 0 { 0.0 } else { (end_ns - delivery) as f64 / 1e9 };
        for (funded_row, entry) in starts.iter_mut().enumerate() {
            if funded.nodes[funded_row].exposure == 0.0 { continue; }
            let Some((row, wealth)) = *entry else { continue };
            let Some(row_moments) = moments[row] else {
                return Err("published row lost its certified moments".into());
            };
            let (utility, terms) = match moment_value(row_moments, wealth, poisson, timing_path_cash, timing_mean_cash) {
                Ok(read) => read,
                // A moment pair outside E C² ≥ (E C)² beyond its rounding
                // gives no diagnostic; every read of it is Unknown on its own.
                Err(reason) if reason.starts_with("Unknown") => { *entry = None; continue; }
                Err(reason) => return Err(reason),
            };
            errors.merge(terms);
            let offset = utility.sub(Interval::point(utility.midpoint()))?;
            let width = Interval::point(offset.upper.max(-offset.lower)).scale(2.0)?.upper;
            // The computation budget sets the propagation's accuracy and
            // work, never whether a value exists: a valid interval of any
            // width is published, and the decision's B = lower(Q(a)) −
            // upper(Q(a₀)) > 0 alone decides whether it trades (a 10-tick
            // edge read with 2 + 1 ticks of error is a trade). Only a
            // non-finite interval is not a value. Moment reads carry their
            // own interval at the reader's wealth; `enclosure` is the
            // widest exposure row at the reference wealth, a diagnostic
            // and the H selection's resolution, never a row gate.
            if !width.is_finite() {
                *entry = None;
                continue;
            }
            if funded.nodes[funded_row].exposure > 0.0 {
                enclosure = enclosure.max(width);
            }
        }
        let offset = Interval::point(elapsed).sub(at)?;
        time_error = time_error.max(offset.upper.abs().max(offset.lower.abs()));
        moment_nodes.push(MomentNode { seconds: elapsed, at, moments: Arc::new(moments), poisson });
    }
    drop_buffer(work, starts);
    if moment_nodes.windows(2).any(|pair| pair[1].seconds <= pair[0].seconds) {
        return Ok(None);
    }
    let spacing = moment_nodes.windows(2).map(|pair| pair[1].seconds - pair[0].seconds).fold(0.0, f64::max);
    let interpolation_error = Interval::point(spacing.next_up())
        .add(Interval::point(time_error))?.scale(span_slope)?.upper;
    // Moment reads bound their own time
    // interpolation at the reader's wealth (`moment_slopes`). Only a
    // non-finite error publishes nothing.
    if !interpolation_error.is_finite() {
        return Ok(None);
    }
    // When H is only an observation boundary the same generator
    // continues through T. Count that physical interval just once.
    let continuous = continuous_reference(inputs);
    let clock = if continuous { disposal_duration(start_ns, inputs.operating_end_ns)? } else { duration };
    stages.calendar_release = super::absorption::calendar(stages.calendar_release, marked,
        |i| boundary[i].is_some() || missing[i], clock, !continuous && later.is_none(), inputs.contract, work);
    drop_buffer(work, missing);
    let start = if start_ns > inputs.now_ns {
        let boundary = moment_nodes.last().ok_or("missing calendar boundary")?;
        Some(OrdinaryMomentCut {
            rows: kept,
            boundary_dependencies: std::mem::take(&mut boundary_dependencies),
            physical: DisposalMomentCut {
                moments: Arc::clone(&boundary.moments), poisson: boundary.poisson, timing_path_cash, timing_mean_cash,
            },
        })
    } else { None };
    // A diagnostic at the reference wealth cannot remove a physical
    // row. Only invalid moments themselves make that row unavailable.
    for row in &mut moment_rows {
        if let Some(index) = *row
            && moment_nodes.iter().any(|node| node.moments[index].is_none_or(|m| m.validate().is_err()))
        {
            *row = None;
        }
    }
    reserve_solver_items::<Option<f64>>(work, moment_nodes.first().map_or(0, |node| node.moments.len()))?;
    let mut released = ReleasedMoments::new(
        moment_rows, timing_path_cash, timing_mean_cash, moment_slopes, moment_nodes, unresolved,
    )?;
    released.maker_floor = maker_floor;
    released.maker_ceiling = maker_ceiling;
    let carry = if let Some((time, terminal)) = snapshot {
        Some(Carry {
            time, terminal, sides: columns, nodes: [released.nodes[0].clone(), released.nodes[1].clone()],
        })
    } else {
        drop_buffer(work, columns);
        None
    };
    Ok(Some((PublishedPiece {
        refused_dependencies,
        boundary_dependencies,
        carry, start_ns, end_ns, moments: released, reference_wealth,
        interpolation_error, enclosure,
        reward: EnclosureTerm { moment_errors: Some(errors), row: None, reward_lower: None, reward_upper: None,
            half_width: enclosure / 2.0, multiplier: 1.0, contribution: enclosure },
        solve_work: before.saturating_sub(work.remaining()),
    }, start)))
}

/// One all-or-nothing moment attempt for the band's calendar pieces.
fn ordinary_moment_band(
    inputs: &ReleaseInputs<'_>, funded: &Representatives, rows: &JointRows, projection: &mut Option<Projection>,
    disposal: &Disposal, tail_budget: f64,
    stages: &mut ReleaseStages,
    work: &mut dyn SolverWork,
) -> Result<Option<Vec<PublishedPiece>>> {
    let cursor = inputs.funding.partition_point(|event| event.at_ns <= inputs.now_ns);
    let end_cursor = inputs.funding.partition_point(|event| event.at_ns < inputs.bridge_ns);
    let count = end_cursor.saturating_sub(cursor).saturating_add(1);
    reserve_solver_items::<PublishedPiece>(work, count)?;
    let mut pieces = Vec::with_capacity(count);
    let mut end_ns = inputs.bridge_ns;
    let mut next = None;
    let start_times = inputs.funding[cursor.min(end_cursor)..end_cursor].iter().rev()
        .map(|event| event.at_ns).chain(std::iter::once(inputs.now_ns));
    for start_ns in start_times {
        if start_ns == end_ns {
            continue;
        }
        let Some((piece, cut)) = ordinary_moment_piece(
            inputs, funded, rows, projection, start_ns, end_ns, disposal,
            next.as_ref(), tail_budget, stages, work,
        )? else { return Ok(None) };
        end_ns = start_ns;
        pieces.push(piece);
        next = cut;
    }
    Ok((end_ns == inputs.now_ns).then_some(pieces))
}

/// The ordinary band's end H (final design "参考策略、局部生命周期与库存续值").
/// `inputs.bridge_ns` is the release's applicability bound (Funding, clock
/// proof, fee schedule, T), not the economic horizon. Every H in
/// (now, bridge] is a valid declared continuation (the finite-commitment
/// reference to H, the absorbing continuation to T, the remaining obligations to T_g).
///
/// The generator is shared: the ordinary rows are built once, at the bound,
/// and every candidate H reads the same rows. Rows are transitions of
/// physical states, independent of the horizon; their boundary
/// certificates are taken over the whole remaining time to T_g; a shorter
/// band only reaches a subset of what the longer one reached. Only the
/// part that depends on H is recomputed per candidate: the switch at H,
/// the continuation from H, and the moment propagation over [now, H).
///
/// Start inside the applicability window. Prefer covered exposure mass,
/// then smaller error, then longer service. Never turn an unknown row into
/// a value. All attempts share one work counter and one deadline.
pub(crate) fn build(
    inputs: &ReleaseInputs<'_>,
    projection: Option<(&super::kernel::market_events::ProductionLaw<'_>, super::condition::projection::Projection)>,
    work: &mut dyn SolverWork,
) -> Result<PublishedValue> {
    if !(inputs.now_ns < inputs.bridge_ns && inputs.bridge_ns <= inputs.operating_end_ns
        && inputs.operating_end_ns <= inputs.cutoff_ns)
        || !(inputs.budget.is_finite() && inputs.budget > 0.0) || inputs.baseline.is_empty()
        || inputs.funding.windows(2).any(|pair| pair[0].at_ns > pair[1].at_ns)
    {
        return Err("invalid release inputs".into());
    }
    // Cumulative reward moments: the rows are physical states; wealth
    // enters only when a read converts the published cash moments to finite
    // utility at its own wealth.
    reference_wealth(inputs)?;
    let rows_started = std::time::Instant::now();
    // A refusal while the shared rows are built names its stage and cost
    // too: a failed solve keeps what it spent, not only a successful one.
    let mut shared = SharedOrdinary::build(inputs, work).map_err(|reason| format!(
        "{reason} (stage ordinary rows after {} ns of a {} ns applicability, {} candidates, \
         delivery reserve {} ns)",
        elapsed_ns(rows_started), inputs.bridge_ns - inputs.now_ns, inputs.candidates.len(),
        inputs.publication_reserve_ns,
    ))?;
    // Count the physical operator before any quotient. A truncated row
    // contributes only a terminal enclosure. Its discarded partial CSR
    // entries must not appear as events of the published law.
    use super::kernel::generator::RowStatus;
    let mut stages = ReleaseStages {
        ordinary_rows_ns: elapsed_ns(rows_started),
        reused_generator_rows: shared.reused_rows,
        expansion_stop: shared.expansion_stop,
        ordinary_states: shared.rows.status.len(),
        market_clock_ns: inputs.market_clock_ns,
        relative_structures: shared.representatives.relative_states(),
        ..ReleaseStages::default()
    };
    let monetary = shared.rows.reward_rows()?;
    for (i, status) in shared.rows.status.iter().enumerate() {
        match status {
            RowStatus::Built => {
                stages.ordinary_built_rows += 1;
                let outgoing = shared.rows.row_start[i + 1] - shared.rows.row_start[i];
                stages.ordinary_edges += outgoing;
                // Monetary CSR omits only the true self mark. Every
                // aggregated monetary mark has a strictly positive rate.
                stages.ordinary_self_marks += usize::from(monetary[i].marks
                    .binary_search_by_key(&i, |mark| mark.target).is_ok());
                let departure = -shared.rows.diagonal[i];
                stages.ordinary_diagonal_nonzeros += usize::from(departure > 0.0);
                stages.maximum_exit_per_second = stages.maximum_exit_per_second.max(departure);
            }
            RowStatus::StoppedPrint => {
                stages.stopped_print_rows += 1;
                if let Some(node) = shared.representatives.nodes.get(i) {
                    let s = node.state();
                    if s.resolved_exit {
                        stages.marked_cash_exits += 1;
                        stages.marked_fill_exits += usize::from(s.core.unreported.iter().any(Option::is_some));
                    }
                }
            }
            RowStatus::Missing(_) => stages.ordinary_missing_rows += 1,
            RowStatus::Unbuilt => {}
        }
    }
    let limit = inputs.bridge_ns - inputs.now_ns;
    // An absolute (calendar-conditioned) table is read at absolute times:
    // the time already spent on the cut, and the delivery, must fit inside
    // H, or the release expires before it serves. A rolling table is read
    // at its own cut's table time by every later cut: computation and
    // delivery take nothing from H, which is chosen on economic grounds
    // only (A0: compute deadline separate from T and H).
    let delivery_ns = u128::from(inputs.publication_reserve_ns);
    let rolling = inputs.rolling;
    let used = |work: &dyn SolverWork| -> u128 {
        if rolling { 0 } else { work.elapsed().as_nanos().saturating_add(delivery_ns) }
    };
    let spent_ns = u64::try_from(used(&*work)).unwrap_or(u64::MAX);
    if spent_ns >= limit {
        return Err(format!("Unknown: applicability elapsed building ordinary rows (ordinary rows {} ns, delivery reserve {} ns, applicability {} ns)",
            stages.ordinary_rows_ns, inputs.publication_reserve_ns, limit));
    }
    // H is economic time from the cut. Do not add computation time
    // to it. Bisect only if the proposed boundary is unavailable or
    // already past, or would remove the absorbing continuation.
    let mut horizon = inputs.market_clock_ns.filter(|&h| spent_ns < h && h < limit)
        .unwrap_or_else(|| spent_ns + (limit - spent_ns).div_ceil(2));
    let mut best: Option<PublishedValue> = None;
    let mut score = (0.0, f64::INFINITY, 0);
    let mut refusal = None;
    loop {
        let before = work.remaining();
        let remaining = work.time_left();
        let refused = work.refusals();
        stages.horizons = stages.horizons.saturating_add(1);
        stages.absorption = None;
        stages.disposal_absorption = None;
        stages.release_window = None;
        stages.disposal_window = None;
        stages.residual_rows = 0;
        stages.compared_rows = 0;
        stages.changed_rows = 0;
        stages.reserved_for_change = false;
        stages.first_coverage_failure = None;
        stages.first_unvalued_root = None;
        let solved = shared.finish(inputs, inputs.now_ns + horizon, work, &mut stages)
            .and_then(|mut value| {
                if let Some((law, counts)) = projection {
                    if let Err(reason) = value.enclose_merge(inputs, law, counts, work) {
                        value.discard(work);
                        return Err(reason);
                    }
                }
                Ok(value)
            });
        match solved {
            Ok(mut candidate) => {
                let started = std::time::Instant::now();
                let coverage = candidate_coverage(&candidate, inputs, work, &mut stages, &shared.rows.status);
                if let Some(first) = candidate.pieces.last_mut() {
                    let bytes = vec_heap(&first.refused_dependencies).saturating_add(vec_heap(&first.boundary_dependencies));
                    drop(std::mem::take(&mut first.refused_dependencies));
                    drop(std::mem::take(&mut first.boundary_dependencies));
                    work.release_scratch(bytes);
                }
                stages.coverage_ns = stages.coverage_ns.saturating_add(elapsed_ns(started));
                candidate.stages = stages;
                candidate.coverage = coverage;
                let (mass, error, complete) = exposure_resolution(&candidate, inputs);
                let serves_candidate = mass > 1.0;
                // The physical graph is frozen across every proposed H.
                // Repeatedly halving H cannot repair an absent event law,
                // nor stage a plan omitted before generation. Return the
                // certified baseline with its explicit coverage gap.
                let graph_exhausted = coverage.0
                    && stages.graph_blocked_candidates + stages.unbuilt_candidate_roots == inputs.candidates.len();
                if (serves_candidate || complete || graph_exhausted)
                    && mass > 0.0 && error.is_finite()
                    && used(&*work) < u128::from(horizon)
                {
                    if let Some(prior) = best { prior.discard(work); }
                    return Ok(candidate);
                }
                if used(&*work) < u128::from(horizon)
                    && mass > 0.0 && error.is_finite() &&
                    (mass > score.0 || (mass == score.0 && (error < score.1 ||
                        (error == score.1 && horizon > score.2))))
                {
                    score = (mass, error, horizon);
                    if let Some(prior) = best.replace(candidate) { prior.discard(work); }
                } else {
                    candidate.discard(work);
                }
                if complete && best.is_some() { break; }
            }
            Err(reason) if reason.starts_with("Unknown:") || work.refused_since(refused) => {
                if work.refused_since(refused) { work.recovered(); }
                refusal = Some(reason);
                if matches!(stages.first_coverage_failure, Some(CoverageFailure::Missing(_))) { break; }
            }
            Err(reason) => return Err(reason),
        }
        let elapsed = used(&*work);
        if u128::from(horizon) <= elapsed + 1 { break; }
        horizon = elapsed as u64 + (horizon - elapsed as u64) / 2;
        let spent = before.saturating_sub(work.remaining());
        if horizon == 0 || work.remaining() == 0 || work.time_left().is_some_and(|left| {
            left.is_zero() || u128::from(horizon) <= elapsed ||
                best.is_some() && remaining.is_some_and(|prior| {
                    let estimate = prior.saturating_sub(left);
                    // Another attempt must fit the compute deadline; for an
                    // absolute table the best one found must also outlive it.
                    left <= estimate || (!rolling && u128::from(score.2) <= elapsed + estimate.as_nanos())
                })
        }) || best.is_some() && work.remaining() <= spent { break; }
    }
    // A release that does not arrive names where its time went.
    let spent = |reason: String| format!(
        "{reason} ({stages:?}, delivery reserve {} ns)", inputs.publication_reserve_ns);
    if used(&*work) >= u128::from(score.2) && let Some(expired) = best.take() {
        expired.discard(work);
        return Err(spent("Unknown: selected release expired during propagation".into()));
    }
    best.ok_or_else(|| spent(refusal.unwrap_or_else(||
        "Unknown: release lacks a certified baseline at its start".into())))
}

/// What a published value covers at its start, over the exposure it was
/// built for: whether every baseline state is valued, and how many of the
/// legal candidates have their whole staged support valued (a candidate
/// is estimable only on its joint support, never on state mass alone).
fn candidate_coverage(value: &PublishedValue, inputs: &ReleaseInputs<'_>, work: &mut dyn SolverWork,
    metrics: &mut ReleaseStages, status: &[super::kernel::generator::RowStatus]) -> (bool, usize)
{
    use super::decide::{advantage, delivery_bounds, score_read};
    use super::kernel::generator::RowStatus;
    use CoverageFailure as Failure;
    metrics.first_unvalued_candidate = None;
    metrics.first_unvalued_root = None;
    metrics.coverage_interrupted = false;
    metrics.graph_blocked_candidates = 0;
    metrics.unbuilt_candidate_roots = 0;
    metrics.positive_candidates = 0;
    metrics.zero_lower_candidates = 0;
    metrics.unresolved_candidates = 0;
    metrics.stopped_unresolved_candidates = 0;
    metrics.nonpositive_candidates = 0;
    metrics.best_lower_bound = None;
    metrics.leading_candidate = None;
    metrics.first_coverage_failure = Some(Failure::Calendar);
    let Some(piece) = value.pieces.last() else { return (false, 0) };
    let moments = &piece.moments;
    let remaining = (piece.end_ns - piece.start_ns) as f64 / 1e9;
    let scope = Arc::new(());
    let Ok(window) = moments.window(remaining) else { return (false, 0) };
    let root = std::cell::Cell::new(None);
    let reachable = std::cell::Cell::new(BoundaryReach::default());
    let score = |stage: &Staged| {
        root.set(None);
        let failure = std::cell::Cell::new(Failure::Valuation);
        let read = moments.read_law(&scope, &stage.states, stage.error != 0.0 && !stage.support_only,
            &window, |state| {
                let Some(i) = value.representatives.index(state) else {
                    failure.set(Failure::OutsideGraph);
                    return None;
                };
                if let Some(index) = moments.rows[i] {
                    if let Some(&reach) = piece.boundary_dependencies.get(index) {
                        reachable.set(reachable.get().union(reach));
                    }
                } else {
                    root.set(Some(i));
                    let dependency = piece.refused_dependencies[i];
                    failure.set(match status.get(dependency) {
                        Some(RowStatus::Missing(_)) => Failure::Missing(dependency),
                        Some(RowStatus::Unbuilt) => Failure::Unbuilt(dependency),
                        Some(RowStatus::StoppedPrint) => Failure::StoppedPrint(dependency),
                        Some(RowStatus::Built) => Failure::MissingTerminal(dependency),
                        None => Failure::NoMoments(i),
                    });
                }
                Some(i)
            });
        score_read(stage, read).map_err(|_| failure.get())
    };
    metrics.first_coverage_failure = Some(Failure::Baseline);
    let mut baseline = Vec::with_capacity(inputs.baseline.len());
    for stage in inputs.baseline {
        match score(stage) {
            Ok(keep) => baseline.push(keep),
            Err(reason) => {
                metrics.first_unvalued_root = root.get();
                metrics.first_coverage_failure = Some(reason);
                return (false, 0);
            }
        }
    }
    if baseline.is_empty() { return (false, 0); }
    metrics.first_coverage_failure = None;
    // The baseline is also a dependency of each advantage. A second
    // refinement needs actual progress, or it would keep installing the
    // same unresolved frontier without any new observation.
    let baseline_reach = reachable.get();
    let advancing = inputs.incumbent.is_none_or(|prior| {
        !inputs.same_bookings || inputs.widened || inputs.reprice
            || moments.rows.iter().flatten().count() > prior.covered_rows_at(inputs.now_ns)
    });
    let mut priced = 0;
    for (position, stages) in inputs.candidates.iter().enumerate() {
        if work.time_left().is_some_and(|left| left.is_zero()) {
            metrics.coverage_interrupted = true;
            metrics.first_unvalued_candidate.get_or_insert(position);
            metrics.first_coverage_failure.get_or_insert(Failure::Deadline);
            break;
        }
        root.set(None);
        reachable.set(BoundaryReach::default());
        let result = (|| {
            let (a,e) = delivery_bounds(stages, &baseline,
                |stage, keep| advantage(&score(stage)?, keep).map_err(|_| Failure::Advantage),
                |_| Failure::Staging)?;
            super::decide::score_interval(a, e)
                .map_err(|_| Failure::Ranking)
        })();
        match result {
            Err(reason) => {
                metrics.coverage_interrupted |= matches!(reason, Failure::Unbuilt(_));
                if matches!(reason, Failure::Unbuilt(i) if root.get() == Some(i)) {
                    metrics.unbuilt_candidate_roots += 1;
                }
                if matches!(reason, Failure::Missing(_) | Failure::OutsideGraph) {
                    metrics.graph_blocked_candidates += 1;
                }
                if metrics.first_coverage_failure.is_none() {
                    metrics.first_unvalued_candidate = Some(position);
                    metrics.first_unvalued_root = root.get();
                    metrics.first_coverage_failure = Some(reason);
                }
            }
            Ok(score) => {
                let (lower, upper) = (score.lower, score.upper);
                priced += 1;
                // Rank only the moments already built in this background
                // pass. Never expand the graph to finish ranking. A live
                // read still ends at its first certified positive action.
                if lower > 0. && metrics.best_lower_bound.is_none_or(|best| lower > best) {
                    metrics.leading_candidate = Some(position);
                }
                metrics.best_lower_bound = Some(metrics.best_lower_bound.map_or(lower, |b| b.max(lower)));
                if lower == 0.0 { metrics.zero_lower_candidates += 1; }
                if lower > 0.0 {
                    metrics.positive_candidates += 1;
                } else if upper > 0.0 {
                    metrics.unresolved_candidates += 1;
                    metrics.stopped_unresolved_candidates += usize::from(baseline_reach.stopped_print || reachable.get().stopped_print);
                    if advancing && (baseline_reach.unbuilt || reachable.get().unbuilt) {
                        metrics.coverage_interrupted = true;
                    }
                } else if lower < 0.0 {
                    metrics.nonpositive_candidates += 1;
                }
            }
        }
    }
    (true, priced)
}

fn exposure_resolution(value: &PublishedValue, inputs: &ReleaseInputs<'_>) -> (f64, f64, bool) {
    let Some(piece) = value.pieces.last() else { return (0.0, f64::INFINITY, false) };
    let (baseline, candidates) = value.coverage;
    if !baseline { return (0.0, f64::INFINITY, false); }
    let complete = inputs.exposure_ended.is_none() && candidates == inputs.candidates.len();
    (1.0 + candidates as f64, piece.enclosure, complete)
}

/// The ordinary generator shared by every candidate H: the representation
/// and the finite-commitment reference's rows, built once at the bound.
struct SharedOrdinary {
    strip: Option<ContinuationStrip>,
    projection: Option<Projection>,
    representatives: Arc<Representatives>,
    rows: Arc<JointRows>,
    reused_rows: usize,
    expansion_stop: Option<super::kernel::generator::ExpansionStop>,
    generator_bytes: u64,
}

impl SharedOrdinary {
    fn build(inputs: &ReleaseInputs<'_>, work: &mut dyn SolverWork) -> Result<Self> {
        let mut representatives = Representatives::priced(inputs.economics, None)?;
        // Assign physical rows by *complete* support in decision order,
        // before adding the aggregate exposure weights. Shared rows keep
        // their first index and each additional plan pays only its new rows.
        // This order survives Funding expansion, which only appends rows.
        let capacity = inputs.candidates.len().checked_add(1).ok_or("support count overflow")?;
        reserve_solver_items::<usize>(work, capacity)?;
        let mut support_ends = Vec::with_capacity(capacity);
        for (index, support) in std::iter::once(inputs.baseline).chain(inputs.candidates.iter().map(Vec::as_slice)).enumerate() {
            let before = representatives.len();
            for (state, weight) in super::decide::Exposure::weighted(support, &[]) {
                work.charge(1)?;
                representatives.add_exposure(state, weight, work)?;
            }
            if representatives.len() > before {
                support_ends.push(representatives.len());
            } else if index == 0 {
                return Err("Unknown: release baseline has no positive-mass state".into());
            }
        }
        let (rows, reused_rows, expansion_stop) = ordinary_rows(inputs, &mut representatives, inputs.reference, &support_ends, work)?;
        // A boundary certificate covers a first exit, never a decision
        // start. H changes neither the baseline's positive support nor
        // the status of its roots in this immutable graph.
        for root in 0..support_ends[0] {
            use super::kernel::generator::RowStatus;
            work.charge(1)?;
            match &rows.status[root] {
                RowStatus::Built => {}
                RowStatus::Missing(reason) => {
                    return Err(format!("Unknown: baseline ordinary row {root} lacks its law: {reason}"));
                }
                status => return Err(format!("Unknown: baseline ordinary row {root} is {status:?}")),
            }
        }
        let generator_bytes = rows.heap_bytes();
        Ok(Self { strip: None, projection: None, representatives: Arc::new(representatives), rows: Arc::new(rows), reused_rows, expansion_stop, generator_bytes })
    }

    /// The release with the ordinary band ending at `bridge_ns`, sharing
    /// the same immutable rows and canonical indices: the switch at H, the
    /// absorbing continuation and the disposal from H, and the moments.
    fn finish(
        &mut self, inputs: &ReleaseInputs<'_>, bridge_ns: u64, work: &mut dyn SolverWork,
        stages: &mut ReleaseStages,
    ) -> Result<PublishedValue> {
        if !(inputs.now_ns < bridge_ns && bridge_ns <= inputs.bridge_ns) {
            return Err("candidate H outside the release's applicability".into());
        }
        let candidate = ReleaseInputs { bridge_ns, ..*inputs };
        if project_opening(inputs) && !continuous_reference(&candidate) {
            return Err("Unknown: opening projection requires a passive continuous reference".into());
        }
        // H changes the switch and calendar, never the already admitted
        // graph. Retaining an earlier solution must not duplicate that graph.
        work.charge(1)?;
        let representatives = Arc::clone(&self.representatives);
        // One tick of utility is a quote scale, not a tolerable
        // integration error when a fill is rare. Resolve its quadratic
        // term where representable, limiting additional refinement to
        // half the binary64 mantissa. Keep tighter pre-existing targets.
        // This changes only Poisson work, never the acceptance threshold.
        let tail_budget = if inputs.rolling {
            inputs.budget.min((inputs.budget * inputs.budget).max(f64::EPSILON.sqrt()))
        } else { inputs.budget };
        stages.calendar_release = Some(super::absorption::Calendar::end(candidate.operating_end_ns));
        let disposal_started = std::time::Instant::now();
        let disposal = moment_disposal(&candidate, &representatives, &self.rows, tail_budget, &mut self.strip, work, stages);
        stages.disposal_ns = stages.disposal_ns.saturating_add(elapsed_ns(disposal_started));
        let disposal = disposal.map_err(|reason| format!("{reason} (disposal)"))?
            .ok_or("Unknown: the disposal's reward moments are not certified")?;
        let propagation_started = std::time::Instant::now();
        let evaluated = ordinary_moment_band(&candidate, &representatives, &self.rows, &mut self.projection,
            &disposal, tail_budget, stages, work);
        stages.propagation_ns = stages.propagation_ns.saturating_add(elapsed_ns(propagation_started));
        let pieces = evaluated.map_err(|reason| format!("{reason} (ordinary propagation)"))?
            .ok_or("Unknown: ordinary reward moments not certified")?;
        stages.calendar_release = stages.calendar_release.and_then(|mut report| {
            if report.transient_rows == 0 { return None; }
            report.finish(inputs.now_ns, inputs.funding).ok()?;
            Some(report)
        });
        for piece in &pieces {
            stages.time_nodes = stages.time_nodes.saturating_add(piece.moments.nodes.len());
        }
        Ok(PublishedValue {
            merged_memory_mass: None,
            representatives, generator: Arc::clone(&self.rows), generator_bytes: self.generator_bytes, pieces,
            operating_end_ns: candidate.operating_end_ns,
            bridge_ns,
            rolling: candidate.rolling,
            disposal_reward: disposal.reward,
            exposure_ended: candidate.exposure_ended.map(str::to_owned),
            stages: *stages, coverage: (false, 0),
        })
    }
}

// Fixed-horizon local evaluation. Never optimize H independently of the
// installed release. No persistent publication or prior cache is created.
pub(crate) fn live_support(
    cut: &super::select::ControlInputs<'_>, model: &super::model::Model,
    continuation: &super::snapshot::LocalContinuation,
    cache: &super::kernel::market_events::ConditionCache, exposure: &super::decide::Exposure,
    work: &mut dyn SolverWork,
) -> Result<ReleasedTable> {
    let table = continuation.released.as_ref().ok_or("Unknown: missing operating mandate")?;
    let funding = continuation.funding_evidence.as_ref().ok_or("Unknown: missing Funding evidence")?;
    if exposure.baseline.is_empty() || exposure.candidates.is_empty() {
        return Err("Unknown: no admissible local support".into());
    }
    // Calendar releases keep absolute breakpoints. A window already
    // reached needs fresh reconciled facts, never an inferred payment.
    let settlements = calendar(funding, cut.now_ns, table.rolling, work)?;
    let shift = continuation.calendar_shift_ns(cut.now_ns);
    let advance = |t: u64| t.checked_add(shift).ok_or("local calendar overflow");
    let bridge_ns = advance(table.bridge_ns)?;
    let operating_end_ns = advance(table.operating_end_ns)?;
    let cutoff_ns = advance(funding.disposal_cutoff_ns)?;
    if !(cut.now_ns < bridge_ns && bridge_ns <= operating_end_ns && operating_end_ns <= cutoff_ns) {
        return Err("Unknown: local calendar mismatch".into());
    }
    let mark = continuation.official_mark_risk.as_ref().ok_or("Unknown: missing mark evidence")?;
    let wealth = exposure.wealth.ok_or("Unknown: missing wealth")?;
    let budget = super::value::reward_moments::finite_utility(
        Interval::point(cut.money_per_lot_tick).div_positive(wealth)?)?.lower;
    if !budget.is_finite() || budget <= 0. { return Err("Unknown: invalid wealth resolution".into()); }
    let tick = cut.tick_atoms;
    let (economics, maker_until) = RowEconomics::ordinary(cut.contract, model, tick, cut.now_ns)?;
    let (disposal, taker_until) = RowEconomics::disposal(cut.contract, model, tick, cut.now_ns)?;
    if [maker_until, taker_until].into_iter().flatten().any(|t| t < bridge_ns) {
        return Err("Unknown: local horizon exceeds fee validity".into());
    }
    // Share the verified condition chain and frozen laws. State-specific
    // predictions, queue facts and cash bounds are still local to this cut.
    let owned = super::kernel::market_events::ProductionLaw::from_model(
        model, mark, tick, cut.contract.units().lot, &table.condition_partition, Some(cache), work)?;
    let law = owned.as_law();
    if law.phases != &table.command_phases { return Err("Unknown: command phases changed".into()); }
    let reference = ReferencePolicy {
        tick_atoms: tick, absorption: Some(super::reference::AbsorptionLegality::of(cut.contract)),
    };
    let inputs = ReleaseInputs {
        first_frontier: true, protective: cut.protective, widened: false, reprice: true,
        prior_values: None, prior_rows: None, market_clock_ns: None, track_volume: false,
        law: &law, economics: &economics, disposal_economics: &disposal, contract: cut.contract,
        baseline: &exposure.baseline, candidates: &exposure.candidates, publication_reserve_ns: 0,
        refine_ranking: false, incumbent: None, same_bookings: false, wealth,
        exposure_ended: exposure.ended.as_deref(), now_ns: cut.now_ns, operating_end_ns,
        bridge_ns, cutoff_ns, funding: &settlements, budget, rolling: table.rolling, reference: &reference,
    };
    reference_wealth(&inputs)?;
    let mut shared = SharedOrdinary::build(&inputs, work)?;
    let mut stages = ReleaseStages { expansion_stop: shared.expansion_stop, ..Default::default() };
    let mut value = shared.finish(&inputs, bridge_ns, work, &mut stages)?;
    if table.merged_memory_mass.is_some() {
        let proposed = model.market.conditional_exposure.partition.as_ref().unwrap_or(&table.condition_partition);
        let seconds = (((cutoff_ns - cut.now_ns) as f64).next_up() / 1e9).next_up();
        let counts = super::condition::projection::merged(model, proposed, &cut.memory_h, seconds, work)?;
        value.enclose_merge(&inputs, &law, counts, work)?;
    }
    value.take_table(tick, &cut.touch, &table.condition_partition, table.command_phases.clone(), work)
}
