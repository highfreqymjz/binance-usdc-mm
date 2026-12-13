//! The one value release (final design §5): the reference π, its
//! ordinary rows from the cut to T, the switch to the authorized disposal
//! at T, the disposal's own value G until settled, and Regular Funding
//! calendar jumps, propagated by the one coupled cash moment uniformization
//! (`value::reward_moments::uniformize_grid`) into one published table that every decision reads.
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
//! One fixed reference per release. Optimize live actions only at the cut.

use std::sync::Arc;
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items};
use super::kernel::generator::{
    EventLaw, JointRows, ModelState, Observable, ReactivePolicy, Representatives,
    RowEconomics,
};

#[cfg(test)]
use super::reference::DecisionKey;
use super::reference::ReferencePolicy;
use super::release::{DisposalPolicy, Switch};
use super::pipeline::Branch;
use super::value::{PieceValues, NodeValue};
use super::value::reward_moments::CashSupport;

/// Decide a read only after every positive-mass successor is classified:
/// all finite → Ok (propagate); certified ruin with every other branch
/// finite (bounded above) → RUIN (−∞); ruin beside an unbounded branch →
/// Unknown (−∞ + ∞ is undefined); any Unknown without ruin → Unknown.
fn classify_successors(ruined: bool, unknown: Option<String>, ruin: &str) -> Result<()> {
    match (ruined, unknown) {
        (true, Some(reason)) => Err(format!(
            "Unknown: a branch reaches certified ruin while another is not bounded above ({reason})"
        )),
        (false, Some(reason)) => Err(reason),
        (true, None) => Err(format!("{}{ruin}", super::economic_value::RUIN)),
        (false, None) => Ok(()),
    }
}

/// Cash range over wealth: the floor ratio (always certified) and the
/// ceiling ratio when the upper side is, both rounded outwards.
fn normalized(support: CashSupport, wealth: Interval) -> Result<(f64, Option<f64>)> {
    let floor = Interval::point(support.lower).div_positive(wealth)?.lower;
    let ceiling = support
        .upper
        .map(|upper| Interval::point(upper).div_positive(wealth).map(|ratio| ratio.upper))
        .transpose()?;
    Ok((floor, ceiling))
}
use crate::Result;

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
    pub baseline: &'a [ModelState],
    pub candidates: &'a [Vec<ModelState>],
    pub publication_reserve_ns: u64,
    pub first_release: bool,
    /// The hull of the exposure's reconciled wealth (`decide::Exposure::wealth`).
    pub wealth: Interval,
    /// The resource that ended the exposure's enumeration before every
    /// legal plan was visited (`decide::Exposure::ended`): the plans not
    /// visited seed no row.
    pub exposure_ended: Option<&'a str>,
    pub now_ns: u64,
    /// T: ordinary operation stops.
    pub operating_end_ns: u64,
    /// The release's bridge (≤ T): the finite-commitment reference holds
    /// through it, then switches to the cancel-and-reduce continuation
    /// (`DisposalPolicy`) through T_g. It is the end of the release's own
    /// validity (the next Funding window, the clock proof, the fee
    /// schedule, or T): a declared reference continuation, a lower bound on
    /// the optimal value, never a cancel of the Trader's real orders.
    pub bridge_ns: u64,
    /// T_g: the disposal solve's cutoff (≥ T).
    pub cutoff_ns: u64,
    /// Ascending; those in (now, T_g] are applied.
    pub funding: &'a [FundingSettlement],
    /// Span budget of the published value.
    pub budget: f64,
    /// The reference to start from (the previous release's, or Keep).
    pub reference: ReferencePolicy,
}

/// One ordinary piece between calendar boundaries: [start, end), its
/// values at remaining seconds 0, h, 2h, …, (end − start) inside the
/// piece, and the interpolation error between neighbouring nodes.
#[derive(Clone, Debug)]
pub(crate) struct PublishedPiece {
    pub start_ns: u64,
    pub end_ns: u64,
    /// The physical cumulative cash moments the values came from, read at
    /// any wealth (`ReleasedMoments`).
    pub moments: Option<ReleasedMoments>,
    pub values: PieceValues,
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
    pub representatives: Arc<Representatives>,
    /// Policy bands ascending in time, each with its rows.
    pub bands: Vec<Band>,
    /// Descending in time: the first piece ends at the bridge.
    pub pieces: Vec<PublishedPiece>,
    pub operating_end_ns: u64,
    /// `ReleaseInputs::bridge_ns`.
    pub bridge_ns: u64,
    /// The disposal's reward term of the enclosure the ordinary terminal
    /// carries from T_g.
    pub disposal_reward: Option<EnclosureTerm>,
    /// `ReleaseInputs::exposure_ended`.
    exposure_ended: Option<String>,
    /// Measured duration of each stage of this release's solve.
    pub stages: ReleaseStages,
}

/// Wall time of each stage of one release solve, nanoseconds: what a
/// first release that fails to arrive spent where. `ordinary_rows_ns` is
/// the shared ordinary generator; `disposal_ns` and `propagation_ns` sum
/// over every candidate H tried (`horizons`), the selected one included.
/// Exposure and table encoding are measured by the caller.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReleaseStages {
    pub exposure_ns: u64,
    pub ordinary_rows_ns: u64,
    pub disposal_ns: u64,
    pub propagation_ns: u64,
    pub horizons: u32,
    pub table_ns: u64,
}

fn elapsed_ns(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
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
    /// Transfer the selected solution to the table the WAL and live
    /// decisions consume. The caller reads coverage first. The physical
    /// graph and stage measurements stay available for accounting.
    pub(crate) fn take_table(
        &mut self, tick_atoms: i64,
        condition_partition: &super::condition::ConditionPartition,
        command_phases: [Result<super::kernel::phases::PhaseLaw>; 3],
        work: &mut dyn SolverWork,
    ) -> Result<ReleasedTable> {
        let reference_count = self.bands.first().map_or(0, |band| band.policy.decisions.len());
        reserve_solver_items::<(super::reference::DecisionKey, Vec<super::reference::RelativeCommand>)>(work, reference_count)?;
        reserve_solver_items::<(ModelState, usize)>(work, self.representatives.len())?;
        reserve_solver_items::<ReleasedPiece>(work, self.pieces.len())?;
        for piece in &self.pieces {
            reserve_solver_items::<ReleasedNode>(work, piece.values.nodes.len())?;
        }
        let rows: Vec<ModelState> = self.representatives.nodes.iter().map(|node| node.state).collect();
        let mut rows_by_state: Vec<usize> = (0..rows.len()).collect();
        rows_by_state.sort_unstable_by_key(|&row| rows[row]);
        let table = ReleasedTable {
            tick_atoms,
            operating_end_ns: self.operating_end_ns,
            bridge_ns: self.bridge_ns,
            disposal_reward: self.disposal_reward,
            condition_partition: condition_partition.clone(),
            command_phases,
            reference: self.bands.first_mut()
                .map(|band| std::mem::take(&mut band.policy.decisions).into_iter().collect())
                .unwrap_or_default(),
            rows,
            rows_by_state,
            exposure_ended: self.exposure_ended.take(),
            pieces: std::mem::take(&mut self.pieces).into_iter().map(|piece| {
                let PieceValues { available, nodes } = piece.values;
                let nodes = nodes.into_iter().map(|mut node| {
                    // Preserve the canonical wire representation of an
                    // unavailable row. Its mask still forbids a finite read.
                    for (value, &present) in node.values.iter_mut().zip(&available) {
                        if !present { *value = 0.0; }
                    }
                    ReleasedNode { seconds: node.seconds, values: node.values, span_error: node.span_error }
                }).collect();
                ReleasedPiece {
                    start_ns: piece.start_ns,
                    end_ns: piece.end_ns,
                    available,
                    moments: piece.moments,
                    nodes,
                    interpolation_error: piece.interpolation_error,
                    enclosure: piece.enclosure,
                    reward: piece.reward,
                    solve_work: u64::try_from(piece.solve_work).unwrap_or(u64::MAX),
                }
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
    /// The bridge to the cancel-and-reduce continuation (≤ T): the first
    /// piece ends here (`ReleaseInputs::bridge_ns`).
    pub(crate) bridge_ns: u64,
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
    /// Descending in time: the first piece ends at the bridge.
    pub(crate) pieces: Vec<ReleasedPiece>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedPiece {
    pub start_ns: u64,
    pub end_ns: u64,
    pub available: Vec<bool>,
    /// The piece's physical cash moments: every decision read evaluates
    /// log utility at its own wealth from them (`ReleasedReader`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moments: Option<ReleasedMoments>,
    /// Ascending remaining seconds inside the piece, from 0 to its length.
    pub nodes: Vec<ReleasedNode>,
    pub interpolation_error: f64,
    pub enclosure: f64,
    /// The piece's own reward term of `enclosure` (diagnostic).
    pub reward: EnclosureTerm,
    /// Sparse work the piece's solve actually took (work units charged).
    pub solve_work: u64,
}

/// Physical cumulative cash moments of one published piece (§ reward
/// moments): the state space carries no wealth coordinate; a read at
/// wealth w converts them to log utility with the certified remainder
/// (`RewardMoments::log_growth`), the whole-path cash support and the
/// funded-reaction floor, and interpolates in time with the slope bound
/// at that wealth.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedMoments {
    /// The moment row of each released row (None: not certified).
    pub rows: Vec<Option<usize>>,
    /// Whole-path cumulative cash support per moment row (None: not
    /// certified; the row is not published).
    pub support: Vec<Option<CashSupport>>,
    /// The hull of the published rows' `support` (the span bound of any read).
    pub support_hull: CashSupport,
    /// A start wealth funding every reaction on every path (None: not
    /// certified).
    pub required_wealth: Vec<Option<f64>>,
    /// Funding settlement-clock coupling: path prefix and mean cash.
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
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MomentNode {
    pub seconds: f64,
    /// The exact remaining time the moments were computed at.
    pub at: Interval,
    /// Per moment row (None: the row reaches an uncertified row).
    pub moments: Vec<Option<super::value::reward_moments::RewardMoments>>,
    pub poisson: super::value::reward_moments::PoissonMomentError,
}

/// One state's moment read: a certified log interval, certified ruin
/// (every path ends at nonpositive wealth), or Unknown.
enum MomentRead {
    Value(Interval),
    Ruin,
    Unknown(String),
}

impl ReleasedMoments {
    fn validate(&self, rows: usize) -> Result<()> {
        let n = self.support.len();
        if self.rows.len() != rows || self.required_wealth.len() != n
            || self.rows.iter().flatten().any(|&row| row >= n)
            || self.nodes.is_empty()
            || self.nodes.iter().any(|node| node.moments.len() != n || !node.seconds.is_finite())
            || self.nodes.windows(2).any(|pair| pair[0].seconds >= pair[1].seconds)
            || self.moment_slopes.iter().any(|x| !x.is_finite() || *x < 0.0)
            || self.required_wealth.iter().flatten().any(|floor| !floor.is_finite())
            || self.rows.iter().flatten().any(|&row| {
                self.support[row].is_none() || self.required_wealth[row].is_none()
                    || self.nodes.iter().any(|node| node.moments[row].is_none())
            })
        {
            return Err("invalid released moments".into());
        }
        self.support_hull.validate()?;
        for support in self.support.iter().flatten() {
            support.validate()?;
        }
        self.timing_path_cash.validate()?;
        self.timing_mean_cash.validate()
    }

    fn heap_bytes(&self) -> u64 {
        self.nodes.iter().fold(
            vec_heap(&self.rows).saturating_add(vec_heap(&self.support))
                .saturating_add(vec_heap(&self.required_wealth)).saturating_add(vec_heap(&self.nodes)),
            |bytes, node| bytes.saturating_add(vec_heap(&node.moments)),
        )
    }

    /// The whole-path cash interval of `row` with the settlement-clock
    /// prefix, its terminal wealth floor at `wealth`, and the classification.
    fn path(&self, row: usize, wealth: Interval) -> Result<std::result::Result<(CashSupport, f64), MomentRead>> {
        let prefix = self.timing_path_cash.upper;
        let (Some(support), Some(required)) = (self.support[row], self.required_wealth[row]) else {
            return Ok(Err(MomentRead::Unknown("Unknown: the row has no certified cash floor".into())));
        };
        let path = support.add(Interval::new(-prefix, prefix)?)?;
        let terminal = path.add(wealth)?;
        // Ruin needs a certified upper side: every path at or below zero.
        if terminal.upper.is_some_and(|upper| upper <= 0.0) {
            return Ok(Err(MomentRead::Ruin));
        }
        if terminal.lower <= 0.0 {
            return Ok(Err(MomentRead::Unknown("Unknown: the whole-path cash support reaches zero wealth".into())));
        }
        if wealth.sub(self.timing_path_cash)?.lower < required {
            return Ok(Err(MomentRead::Unknown("Unknown: reactions are not funded on every path at this wealth".into())));
        }
        Ok(Ok((path, terminal.lower)))
    }

    /// Intersect the time cones in cash coordinates before evaluating log.
    /// No deterministic bound on gains is needed for either step.
    #[cfg(test)]
    fn read(&self, row: usize, wealth: Interval, remaining: f64) -> Result<MomentRead> {
        self.read_shifted(row, wealth, remaining, Interval::point(0.0))
    }

    fn read_shifted(&self, row: usize, wealth: Interval, remaining: f64, cash: Interval) -> Result<MomentRead> {
        let path = self.path(row, wealth.add(cash)?)?;
        let Some(support) = self.support[row] else {
            return Ok(MomentRead::Unknown("Unknown: missing cash support".into()));
        };
        let upper = self.nodes.partition_point(|node| node.seconds < remaining);
        let mut bounds: Option<[Interval; 2]> = None;
        for index in [upper.checked_sub(1), Some(upper)].into_iter().flatten() {
            let Some(node) = self.nodes.get(index) else { continue };
            let Some(moment) = node.moments[row] else {
                return Ok(MomentRead::Unknown("Unknown: missing cash moments".into()));
            };
            let distance = Interval::point(remaining).sub(node.at)?;
            let far = distance.upper.abs().max(distance.lower.abs());
            let mut next = [moment.mean, moment.second];
            for (k, value) in next.iter_mut().enumerate() {
                let reach = Interval::point(far).scale(self.moment_slopes[k])?.upper;
                *value = value.add(Interval::new(-reach, reach)?)?;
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
        // Shift before mixing: retain 2 * cash * conditional mean.
        let support = support.add(cash)?;
        let moments = super::value::reward_moments::RewardMoments { mean, second }.shifted(cash)?;
        let (mean, second) = (moments.mean, moments.second);
        // E[Y] <= 0 implies P(Y <= 0) > 0. With Y <= U, nonnegative
        // Y would also have E[Y²] <= U E[Y]. Either contradiction is
        // a ruin witness. Finite moments bound the positive log part.
        // Preserve the Funding timing envelope in both tests.
        let total_mean = mean.add(wealth)?.add(Interval::new(
            -self.timing_mean_cash.upper, self.timing_mean_cash.upper,
        )?)?;
        if total_mean.upper <= 0.0 {
            return Ok(MomentRead::Ruin);
        }
        if self.timing_path_cash.upper == 0.0 && let Some(cap) = support.upper {
            let upper = wealth.add(Interval::point(cap))?.upper;
            let total_second = second.add(mean.mul(wealth)?.scale(2.0)?)?.add(wealth.square()?)?;
            if upper <= 0.0 || total_second.lower > total_mean.scale(upper)?.upper {
                return Ok(MomentRead::Ruin);
            }
        }
        let (_, floor) = match path {
            Ok(path) => path,
            Err(read) => return Ok(read),
        };
        let (lower, upper) = normalized(support, wealth)?;
        let (log, _) = match moments.log_growth(wealth, lower, upper) {
            Ok(value) => value,
            Err(reason) if reason.starts_with("Unknown") => return Ok(MomentRead::Unknown(reason)),
            Err(reason) => return Err(reason),
        };
        let timing = self.timing_mean_cash.div_positive(Interval::point(floor))?.upper;
        Ok(MomentRead::Value(log.add(Interval::new(-timing, timing)?)?))
    }

    /// Bound expected log across rows. Jensen only needs a mean ceiling.
    #[cfg(test)]
    fn span(&self, wealth: Interval) -> Result<f64> {
        self.shifted_span(wealth, Interval::point(0.0))
    }

    fn shifted_span(&self, wealth: Interval, cash: Interval) -> Result<f64> {
        let prefix = self.timing_path_cash.upper;
        let path = self.support_hull.add(cash)?.add(Interval::new(-prefix, prefix)?)?;
        let ceiling = match path.upper {
            Some(cap) => cap,
            None => {
                let first = self.nodes.first().ok_or("missing initial moment node")?;
                let last = self.nodes.last().ok_or("missing final moment node")?;
                let duration = last.at.sub(first.at)?.upper.max(0.0);
                let mean = first.moments.iter().flatten()
                    .map(|m| m.mean.upper).fold(0.0, f64::max);
                Interval::point(duration).scale(self.moment_slopes[0])?
                    .add(Interval::point(mean))?.add(cash)?.add(Interval::point(prefix))?.upper
            }
        };
        let path = Interval::new(path.lower.min(0.0), ceiling.max(0.0))?;
        if wealth.add(path)?.lower <= 0.0 {
            return Ok(f64::INFINITY);
        }
        let log = path.div_positive(wealth)?.ln_1p()?;
        let timing = self.timing_mean_cash.div_positive(Interval::point(wealth.add(path)?.lower))?.upper;
        Interval::point(log.lower.abs().max(log.upper.abs())).add(Interval::point(timing))?.scale(2.0).map(|span| span.upper)
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedNode {
    pub seconds: f64,
    pub values: Vec<f64>,
    pub span_error: f64,
}

/// The solve readings of one release, summed over its ordinary pieces:
/// how many pieces, the sparse work the pieces' cash moment propagation
/// actually took, the largest value error of a released time node and the
/// largest interpolation error between neighbouring nodes (USDC log units).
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

impl ReleasedTable {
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

    /// The release's solve readings (`SolveSummary`): for the run log and
    /// status.
    pub fn solve_summary(&self) -> SolveSummary {
        let mut out = SolveSummary { pieces: self.pieces.len(), ..Default::default() };
        for piece in &self.pieces {
            out.actual_solve_work = out.actual_solve_work.saturating_add(piece.solve_work);
            out.interpolation_error_max = out.interpolation_error_max.max(piece.interpolation_error);
            for node in &piece.nodes {
                out.node_span_error_max = out.node_span_error_max.max(node.span_error);
            }
        }
        out
    }

    /// The reference the next release of the same model starts from.
    pub(crate) fn reference_policy(&self) -> super::reference::ReferencePolicy {
        super::reference::ReferencePolicy {
            tick_atoms: self.tick_atoms,
            decisions: self.reference.iter().cloned().collect(),
            absorption: None,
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
        if self.tick_atoms <= 0 || n == 0 || self.pieces.is_empty()
            || self.rows.iter().any(|state| *state != state.canonical())
            || self.bridge_ns > self.operating_end_ns
            || self.pieces.first().map(|piece| piece.end_ns) != Some(self.bridge_ns)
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
            if piece.start_ns >= piece.end_ns || piece.available.len() != n || piece.nodes.len() < 2
                || piece.moments.as_ref().is_some_and(|moments| moments.validate(n).is_err())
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

    /// Heap bytes of this table (memory accounting, the execution b_state double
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
            if let Some(moments) = &piece.moments {
                bytes = bytes.saturating_add(moments.heap_bytes());
            }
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
    /// and the span error of the read: for rig assertions and diagnostics,
    /// e.g. that two responsibility classes under one market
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
        if piece.moments.is_some() {
            // Cumulative cash moments are read at each state's own wealth
            // (`read_moments`), whose span comes from the moments: the
            // reference-wealth row extrema bound no read and prune nothing
            // (`score_upper_from` is infinite), so no O(rows) scan here.
            return Ok(ReleasedReader {
                table: self, piece, left, right, remaining,
                span: f64::INFINITY, maximum: f64::INFINITY, magnitude: f64::INFINITY,
                pending_maximum: [None; 2],
            });
        }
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
        if self.piece.moments.is_some() {
            // Reads evaluate the moments at each state's own wealth: the
            // reference-wealth row values bound none of them.
            return Ok(f64::INFINITY);
        }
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
    pub(crate) fn read(&self, states: &[Branch]) -> Result<ValueRead> {
        self.read_wealth(states, false, true).map(|(read, _)| read)
    }

    /// Read a staged law, each branch at its own reconciled wealth; the
    /// read's independent enclosure half-width is returned beside it.
    pub(crate) fn read_with_wealth(&self, states: &[Branch], needs_span: bool) -> Result<(ValueRead, f64)> {
        self.read_wealth(states, true, needs_span)
    }

    /// A read on physical cash moments: each positive-mass state is read
    /// at its own wealth (`ReleasedMoments::read`) and classified before
    /// the read decides (ruined, finite, Unknown, as `read_wealth`). The
    /// interval is independent per read: its half-width is returned as the
    /// read's enclosure (charged to the plan's own rounding), with no span
    /// error shared across plans; `span` bounds every row at the least
    /// wealth read, for the staged law's unresolved mass.
    fn read_moments(&self, moments: &ReleasedMoments, states: &[Branch], total: f64, needs_span: bool) -> Result<(ValueRead, f64)> {
        let mut law: BTreeMap<usize, f64> = BTreeMap::new();
        let mut value = Interval::point(0.0);
        let mut ruined = false;
        let mut unknown: Option<String> = None;
        let mut least: Option<Interval> = None;
        let mut cash_range = Interval::point(0.0);
        for Branch { state, wealth, cash, mass } in states.iter().filter(|branch| branch.mass > 0.0) {
            let Some(wealth) = *wealth else {
                unknown.get_or_insert_with(|| "Unknown: a decision state has no reconciled wealth".into());
                continue;
            };
            least = Some(least.map_or(wealth, |held| if wealth.lower < held.lower { wealth } else { held }));
            let Some(row) = self.table.project(state) else {
                unknown.get_or_insert_with(|| "Unknown: a decision state lies outside the released rows".into());
                continue;
            };
            let Some(moment_row) = moments.rows[row] else {
                unknown.get_or_insert_with(|| format!("Unknown: value of row {row} is unavailable"));
                continue;
            };
            cash_range = cash_range.hull(*cash);
            match moments.read_shifted(moment_row, wealth, self.remaining, *cash)? {
                MomentRead::Value(_) if !self.piece.available[row] => {
                    unknown.get_or_insert_with(|| format!("Unknown: row {row} exceeded the publication budget"));
                }
                MomentRead::Value(read) => {
                    let share = mass / total;
                    value = value.add(read.mul(Interval::point(share))?)?;
                    *law.entry(row).or_insert(0.0) += share;
                }
                MomentRead::Ruin => ruined = true,
                MomentRead::Unknown(reason) => { unknown.get_or_insert(reason); }
            }
        }
        classify_successors(ruined, unknown, "positive probability of nonpositive settled wealth")?;
        let normalized: f64 = law.values().sum();
        let weights: Vec<(usize, f64)> = law.into_iter().map(|(row, w)| (row, w / normalized)).collect();
        let midpoint = value.midpoint();
        let offset = value.sub(Interval::point(midpoint))?;
        let half = offset.upper.max(-offset.lower);
        // Only a positive unresolved probability needs a cross-row span.
        // An exact staged law depends on its own support alone. Keep an
        // uncomputed bound infinite so it cannot justify any later truncation.
        let span = if needs_span {
            moments.shifted_span(least.ok_or("value read needs a state")?, cash_range)?
        } else {
            f64::INFINITY
        };
        Ok((ValueRead { value: midpoint, weights, span_error: 0.0, span }, half))
    }

    fn read_wealth(&self, states: &[Branch], allow_enclosure: bool, needs_span: bool) -> Result<(ValueRead, f64)> {
        let total: f64 = states.iter().map(|branch| branch.mass).sum();
        if !(total.is_finite() && total > 0.0) || states.iter().any(|branch| !branch.mass.is_finite() || branch.mass < 0.0) {
            return Err("value read needs a nonnegative normalized state law".into());
        }
        if let Some(moments) = &self.piece.moments {
            return self.read_moments(moments, states, total, needs_span);
        }
        let mut law: BTreeMap<usize, f64> = BTreeMap::new();
        // A table without cash moments holds finite node values only
        // (`validate`): ruin is certified on the moment path alone, where
        // each row's whole-path cash law (every successor, Funding jump and
        // time node) is its own witness (`ReleasedMoments::read_shifted`),
        // so no graph closure of ruined rows exists to read here. Every
        // positive-mass state is still classified before the read decides.
        let ruined = false;
        let mut unknown: Option<String> = None;
        for Branch { state, mass, .. } in states.iter().filter(|branch| branch.mass > 0.0) {
            let exact = self.table.project(state);
            let row = match exact {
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
        classify_successors(ruined, unknown, "certified ruin, successor log wealth is negative infinity")?;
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
            self.piece.enclosure
        } else { 0.0 };
        let span = Interval::point(self.span).add(Interval::point(enclosure).scale(2.0)?)?.upper;
        Ok((ValueRead { value, weights, span_error, span }, enclosure))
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

/// The cancel-and-reduce continuation after the bridge (`ReleaseInputs::
/// bridge_ns`): its rows, representation and value at the bridge.
#[derive(Clone)]
struct Disposal {
    representatives: Representatives,
    /// The physical continuation before conversion to log utility.
    physical: Option<DisposalMomentCut>,
    /// The disposal rows' reward term of its enclosure.
    reward: EnclosureTerm,
}

/// Admit, once, the Funding successor (the next cursor) of every row
/// whose Funding boundary falls in (start, end]: the rows are then closed
/// under the ordinary events and the settlements of the horizon.
fn admit_funding_successors(
    representatives: &mut Representatives, funding: &[FundingSettlement], start_ns: u64, end_ns: u64,
    contract: &crate::contracts::Contract,
    work: &mut dyn SolverWork,
) -> Result<()> {
    let present = representatives.len();
    for row in 0..present {
        let point = representatives.nodes[row].state;
        let ordinal = point.funding_cursor;
        let Some(event) = funding.get(ordinal) else { continue };
        if event.at_ns <= start_ns || event.at_ns > end_ns {
            continue;
        }
        work.charge(1)?;
        let (successor, _) = super::release::physical_funding_successor(point, contract, event.rate, ordinal)?;
        if representatives.funding_index(&successor).is_none() {
            representatives.admit(&successor, work)?;
        }
    }
    Ok(())
}

fn operating_cutoff_switch(
    inputs: &ReleaseInputs<'_>, ordinary: &Representatives, work: &mut dyn SolverWork,
) -> Result<Switch> {
    let funding_cursor = inputs.funding.partition_point(|event| event.at_ns <= inputs.bridge_ns);
    Switch::new(ordinary, switch_policy(inputs).as_ref(), funding_cursor, work)
}

/// The one policy of the switch at H: it registers the continuation's
/// seeds (`operating_cutoff_switch`) and reads the ordinary rows'
/// terminal successors (`ordinary_moment_piece`), so the state registered
/// and the state read are the same.
fn switch_policy<'a>(inputs: &'a ReleaseInputs<'a>) -> Box<dyn super::kernel::generator::ReactivePolicy + 'a> {
    if absorbs(inputs) {
        Box::new(super::release::AbsorbingContinuation {
            contract: inputs.contract, tick_atoms: inputs.economics.tick_atoms,
        })
    } else {
        Box::new(DisposalPolicy { contract: inputs.contract })
    }
}

/// The low-dimensional absorbing continuation runs on [H, T) when the
/// ordinary band ends before T and the disposal has time after T.
fn absorbs(inputs: &ReleaseInputs<'_>) -> bool {
    inputs.bridge_ns < inputs.operating_end_ns && inputs.operating_end_ns < inputs.cutoff_ns
}

#[derive(Clone)]
struct DisposalMomentCut {
    /// Map each switch destination to its shared physical continuation.
    destination: Vec<usize>,
    /// Per physical row; None: not certified (the row reaches a Missing
    /// row, an uncertified boundary or a divergent cash cycle).
    support: Vec<Option<CashSupport>>,
    moments: Vec<Option<super::value::reward_moments::RewardMoments>>,
    required_wealth: Vec<Option<f64>>,
    poisson: super::value::reward_moments::PoissonMomentError,
    timing_path_cash: Interval,
    timing_mean_cash: Interval,
}

impl DisposalMomentCut {
    fn value(&self, row: usize, wealth: Interval) -> Result<Option<(Interval, MomentErrorTerms)>> {
        let (Some(support), Some(moments), Some(required)) =
            (self.support[row], self.moments[row], self.required_wealth[row])
        else {
            return Ok(None);
        };
        let (floor_ratio, ceiling_ratio) = normalized(support, wealth)?;
        // Both the reference and all coupled settlement timings must have
        // strictly positive wealth and preserve the funded reactions: only
        // the lower side is needed.
        let wealth_floor = Interval::point(support.lower).add(wealth)?.sub(self.timing_path_cash)?.lower;
        if floor_ratio <= -1.0 || wealth_floor <= 0.0
            || wealth.sub(self.timing_path_cash)?.lower < required
        {
            return Ok(None);
        }
        let timing = self.timing_mean_cash.div_positive(Interval::point(wealth_floor))?.upper;
        let (value, logarithm) = moments.log_growth(wealth, floor_ratio, ceiling_ratio)?;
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
    let horizon = disposal_duration(start_ns, inputs.cutoff_ns)?;
    reserve_solver_items::<Option<super::value::reward_moments::BoundaryCertificate>>(work, rows.len())?;
    let mut out = Vec::with_capacity(rows.len());
    for (index, status) in rows.status.iter().enumerate() {
        work.charge(1)?;
        let refused = work.refusals();
        let certificate = match (status, physical.nodes.get(index)) {
            (RowStatus::Unbuilt, Some(node)) => match inputs.law.boundary_certificate(&node.state, horizon, inputs, work) {
                Err(reason) if reason.starts_with("Unknown:") && !work.refused_since(refused) => None,
                other => other?,
            },
            _ => None,
        };
        if let Some(certificate) = &certificate {
            certificate.validate()?;
        }
        out.push(certificate);
    }
    Ok(out)
}

fn certified_rows(
    rows: &JointRows,
    boundary: &[Option<super::value::reward_moments::BoundaryCertificate>],
    work: &mut dyn SolverWork,
) -> Result<Vec<bool>> {
    reserve_solver_items::<bool>(work, boundary.len())?;
    let mask: Vec<bool> = boundary.iter().map(Option::is_some).collect();
    rows.certified(&mask, work)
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
            sum.add(Interval::point(mark.rate))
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
    support: &mut [Option<CashSupport>],
    moments: &mut [Option<super::value::reward_moments::RewardMoments>],
    required_wealth: &mut [Option<f64>],
    work: &mut dyn SolverWork,
) -> Result<()> {
    let n = boundary.len();
    if certified.len() != n || support.len() != n || moments.len() != n || required_wealth.len() != n {
        return Err("boundary terminals do not match the rows".into());
    }
    work.charge(n)?;
    for index in 0..n {
        if !certified[index] {
            support[index] = None;
            moments[index] = None;
            required_wealth[index] = None;
        } else if let Some(certificate) = boundary[index] {
            support[index] = certificate.support.map(CashSupport::with_zero);
            moments[index] = Some(certificate.moments);
            required_wealth[index] = certificate.required_wealth;
        }
    }
    Ok(())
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

/// Use physical reward moments when the fixed disposal policy has
/// complete terminal coverage and a certified cash domain.
fn moment_disposal(
    inputs: &ReleaseInputs<'_>, switch: &Switch, budget: f64, work: &mut dyn SolverWork,
) -> Result<Option<Disposal>> {
    use super::value::reward_moments::{RewardMoments, cash_support, required_start_wealth, uniformize};
    let boundaries = || inputs.funding.iter().enumerate().filter(|(_, event)| {
        event.at_ns > inputs.bridge_ns && event.at_ns <= inputs.cutoff_ns
    });

    let mut funded = Representatives::default();
    switch.add_points(&mut funded, work)?;
    if funded.nodes.is_empty() {
        return Ok(None);
    }
    // The seeds are physical; their values are stated at the reference
    // wealth (`reference_wealth`), the moments carried on for any wealth.
    let reference = reference_wealth(inputs)?;
    let mut physical = Representatives::default();
    let minimum_wealth = reference.lower;
    for node in &funded.nodes {
        let state = node.state;
        physical.add_exposure(state, 1.0, work)?;
    }
    reserve_solver_items::<(usize, Interval, f64, bool)>(work, funded.len())?;
    let starts: Vec<_> = funded.nodes.iter().map(|node| {
        let state = node.state;
        let row = physical.index(&state).ok_or("missing physical disposal seed")?;
        Ok((row, reference))
    }).collect::<Result<_>>()?;
    let policy = DisposalPolicy { contract: inputs.contract };
    let absorbing = super::release::AbsorbingContinuation {
        contract: inputs.contract, tick_atoms: inputs.economics.tick_atoms,
    };
    // Cuts of the continuation: each Funding settlement in (H, T_g], and
    // the policy switch at T from the absorbing continuation to the
    // disposal (final plan §4.3), merged with a settlement at T.
    let switch_at = absorbs(inputs).then_some(inputs.operating_end_ns);
    let mut cuts: Vec<(u64, Option<(usize, &FundingSettlement)>, bool)> = boundaries()
        .map(|(ordinal, event)| (event.at_ns, Some((ordinal, event)), Some(event.at_ns) == switch_at))
        .collect();
    if let Some(at) = switch_at && !cuts.iter().any(|&(cut, _, _)| cut == at) {
        let index = cuts.partition_point(|&(cut, _, _)| cut < at);
        cuts.insert(index, (at, None, true));
    }
    let segment_count = cuts.len().checked_add(1).ok_or("disposal segment count overflow")?;
    reserve_solver_items::<DisposalRewardSegment>(work, segment_count)?;
    let mut segments = Vec::with_capacity(segment_count);
    let mut piece_start = inputs.bridge_ns;
    let mut timing_path_cash = Interval::point(0.0);
    let mut timing_mean_cash = Interval::point(0.0);
    for (at_ns, settlement, switches) in cuts {
        let absorbing_segment = switch_at.is_some_and(|switch| at_ns <= switch);
        let (segment_policy, economics): (&dyn super::kernel::generator::ReactivePolicy, _) = if absorbing_segment {
            (&absorbing, inputs.economics)
        } else {
            (&policy, inputs.disposal_economics)
        };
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
            &mut physical, inputs.law, segment_policy, economics, at_ns - piece_start, None, &[],
            &mut boundary_width(inputs, disposal_duration(piece_start, inputs.cutoff_ns)?), work,
        )?;
        // Per row: a row reaching a Missing row or an unbuilt row without
        // a boundary certificate stays Unknown; no other row is rejected.
        let boundary = boundary_certificates(inputs, &rows, &physical, piece_start, work)?;
        let certified = certified_rows(&rows, &boundary, work)?;
        let mut next = Representatives::default();
        reserve_solver_items::<(usize, Interval)>(work, physical.len())?;
        let mut funding = Vec::with_capacity(physical.len());
        for node in &physical.nodes {
            work.charge(1)?;
            let (mut successor, cash) = match settlement {
                Some((ordinal, event)) => super::release::physical_funding_successor(
                    node.state, inputs.contract, event.rate, ordinal,
                )?,
                None => (node.state, Interval::point(0.0)),
            };
            if switches {
                // At T the disposal's reaction applies, as at the switch.
                for change in policy.react(&super::kernel::generator::Observable::of(&successor))? {
                    successor.core.apply_change([0; 2], change)?;
                }
                successor = policy.continuation_state(successor.without_transient());
            }
            let row = next.add_exposure(successor, 1.0, work)?;
            funding.push((row, cash));
        }
        if moving_cash && let Some((_, event)) = settlement {
            let range = funding.iter().map(|&(_, cash)| cash).reduce(Interval::hull)
                .ok_or("missing Funding cash range")?;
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
    }
    let rows = super::kernel::generator::build_reward_rows(
        &mut physical, inputs.law, &policy, inputs.disposal_economics, inputs.cutoff_ns - piece_start, None, &[],
        &mut boundary_width(inputs, disposal_duration(piece_start, inputs.cutoff_ns)?), work,
    )?;
    let boundary = boundary_certificates(inputs, &rows, &physical, piece_start, work)?;
    let certified = certified_rows(&rows, &boundary, work)?;
    reserve_solver_items::<(Option<CashSupport>, Option<RewardMoments>, Option<f64>)>(work, physical.len())?;
    let mut support = Vec::with_capacity(physical.len());
    let mut moments = Vec::with_capacity(physical.len());
    let mut required_wealth = Vec::with_capacity(physical.len());
    let zero = Interval::point(0.0);
    for (index, node) in physical.nodes.iter().enumerate() {
        work.charge(1)?;
        // A boundary row's terminal is set from its certificate below.
        let built = rows.status[index] == super::kernel::generator::RowStatus::Built;
        let cash = if built && certified[index] {
            super::terminal::covered_closeout_cash(
                &node.state, inputs.contract, inputs.disposal_economics, inputs.cutoff_ns,
                inputs.law.disposal_depth(), work,
            )?
        } else {
            None
        };
        moments.push(cash.map(RewardMoments::deterministic).transpose()?);
        // Include the prefix before closeout in the positivity proof.
        support.push(cash.map(|cash| CashSupport::two_sided(cash.hull(zero))).transpose()?);
        required_wealth.push(cash.map(|_| 0.0));
    }
    segments.push(DisposalRewardSegment {
        rows, duration: disposal_duration(piece_start, inputs.cutoff_ns)?, funding: Vec::new(),
        boundary, certified,
    });
    let wealth = Interval::point(minimum_wealth);
    let delta = Interval::point(budget).scale(0.25)?
        .div_positive(Interval::from_integer(segment_count as i128))?;
    let tolerance = RewardMoments {
        mean: Interval::point(delta.mul(wealth)?.lower),
        second: Interval::point(delta.mul(wealth)?.mul(wealth)?.lower),
    };
    let mut poisson = super::value::reward_moments::PoissonMomentError::default();
    for segment in segments.into_iter().rev() {
        if !segment.funding.is_empty() {
            reserve_solver_items::<(Option<CashSupport>, Option<RewardMoments>, Option<f64>)>(work, segment.funding.len())?;
            let mut jumped_support = Vec::with_capacity(segment.funding.len());
            let mut jumped_moments = Vec::with_capacity(segment.funding.len());
            let mut jumped_wealth = Vec::with_capacity(segment.funding.len());
            let mut cash_hull = zero;
            for (target, cash) in segment.funding {
                work.charge(1)?;
                jumped_support.push(support[target].map(|after: CashSupport| Ok::<_, String>(after.add(cash)?.with_zero())).transpose()?);
                jumped_moments.push(moments[target].map(|after: RewardMoments| after.shifted(cash)).transpose()?);
                cash_hull = cash_hull.hull(cash);
                jumped_wealth.push(required_wealth[target].map(|after: f64| {
                    Ok::<_, String>(Interval::point(after).sub(cash)?.upper.max(0.0))
                }).transpose()?);
            }
            support = jumped_support;
            moments = jumped_moments;
            required_wealth = jumped_wealth;
            poisson = poisson.shifted(cash_hull)?;
        }
        apply_boundary(&segment.boundary, &segment.certified, &mut support, &mut moments, &mut required_wealth, work)?;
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
    let mut largest = Interval::point(0.0);
    let mut enclosure = 0.0_f64;
    let mut errors = MomentErrorTerms::default();
    let mut valued = 0usize;
    // A switch destination without a certified value stays Unknown on its
    // own; the ordinary rows reading it stay Unknown with it.
    for (row, wealth) in starts {
        let Some((log, diagnostics)) = physical.value(row, wealth)? else { continue };
        let midpoint = log.midpoint();
        let error = log.sub(Interval::point(midpoint))?;
        let span = Interval::point(error.upper.max(-error.lower)).scale(2.0)?.upper;
        // Every certified row, of any width, crosses the switch and is
        // part of this diagnostic: the budget sets accuracy, not existence.
        if !span.is_finite() { continue; }
        valued += 1;
        errors.merge(diagnostics);
        if span > enclosure {
            enclosure = span;
            largest = log;
        }
    }
    if valued == 0 {
        return Ok(None);
    }
    Ok(Some(Disposal {
        representatives: funded,
        physical: Some(physical),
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
    // The disposal's value is its physical reward moments or Unknown.
    let switch = operating_cutoff_switch(inputs, ordinary, work)?;
    moment_disposal(inputs, &switch, budget, work)?
        .ok_or_else(|| "Unknown: the disposal's reward moments are not certified".into())
}

/// One policy band of the ordinary horizon: [start, end) under one
/// frozen reference, with its rows (§5.3: a frozen policy segment).
#[derive(Clone, Debug)]
pub(crate) struct Band {
    pub start_ns: u64,
    pub end_ns: u64,
    pub policy: ReferencePolicy,
    pub rows: Arc<JointRows>,
}

/// The ordinary representation, its bands (ascending in time) and their
/// pieces (descending in time: the first ends at T).
struct Evaluated {
    representatives: Arc<Representatives>,
    bands: Vec<Band>,
    pieces: Vec<PublishedPiece>,

}

/// Rows of every band on one representation. A band's build may reach
/// canonical states no row had (its reference reacts differently): every
/// band is then rebuilt on the extended representation, until a pass
/// reaches no new state, so all bands read the same rows.
/// Final plan §5.2: the width of an unbuilt state's own first-exit
/// boundary certificate over `horizon`, the ΔV of the expansion priority
/// (infinite where none is certified: such a state is expanded first).
fn boundary_width<'a>(inputs: &'a ReleaseInputs<'a>, horizon: Interval)
    -> impl FnMut(&ModelState, &mut dyn SolverWork) -> Result<f64> + 'a
{
    move |state, work| {
        let refused = work.refusals();
        Ok(match inputs.law.boundary_certificate(state, horizon, inputs, work) {
            Err(reason) if reason.starts_with("Unknown:") && !work.refused_since(refused) => f64::INFINITY,
            Err(reason) => return Err(reason),
            Ok(None) => f64::INFINITY,
            Ok(Some(certificate)) => certificate.support.and_then(|support| support.interval())
                .map_or(f64::INFINITY, |range| range.width()),
        })
    }
}

fn band_rows(
    inputs: &ReleaseInputs<'_>, representatives: &mut Representatives, policies: &[&ReferencePolicy],
    support_ends: &[usize], work: &mut dyn SolverWork,
) -> Result<Vec<JointRows>> {
    loop {
        let mut rows = policies.iter()
            .map(|policy| super::kernel::generator::build_reward_rows(
                representatives, inputs.law, *policy, inputs.economics, inputs.bridge_ns - inputs.now_ns,
                Some(inputs.cutoff_ns - inputs.now_ns), support_ends,
                &mut boundary_width(inputs, disposal_duration(inputs.now_ns, inputs.cutoff_ns)?), work,
            ))
            .collect::<Result<Vec<_>>>()?;
        admit_funding_successors(representatives, inputs.funding, inputs.now_ns, inputs.bridge_ns, inputs.contract, work)?;
        // Stable: no new canonical state reached by a band or a Funding jump.
        if rows.iter().all(|rows| rows.len() == representatives.len()) {
            return Ok(rows);
        }
        // A liquidation exit remains a boundary even with unlimited
        // resources. It must not prevent another band from closing its
        // newly discovered ordinary states.
        let mut interrupted = false;
        'bands: for band in &rows {
            for (index, status) in band.status.iter().enumerate() {
                if matches!(status, super::kernel::generator::RowStatus::Unbuilt)
                    && !representatives.nodes.get(index).is_some_and(|node|
                        matches!(node.state.core.liquidation(inputs.contract), Ok(true)))
                {
                    interrupted = true;
                    break 'bands;
                }
            }
        }
        if interrupted {
            for band in &mut rows {
                band.extend_frontier(representatives.len(), work)?;
            }
            return Ok(rows);
        }
    }
}

struct OrdinaryMomentCut {
    rows: std::collections::BTreeMap<ModelState, usize>,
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

/// Carry cash moments through consecutive ordinary policies. Convert to
/// log only for the published time grid at the reference wealth; the
/// moments themselves are published for reads at any wealth.
fn ordinary_moment_piece(
    inputs: &ReleaseInputs<'_>, funded: &Representatives, band_rows: &JointRows,
    start_ns: u64, end_ns: u64, disposal: &Disposal, later: Option<&OrdinaryMomentCut>, tail_budget: f64,
    interpolation_budget: f64, work: &mut dyn SolverWork,
) -> Result<Option<(PublishedPiece, OrdinaryMomentCut)>> {
    use super::value::reward_moments::{RewardMoments, cash_support, required_start_wealth};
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
        None if end_ns == inputs.bridge_ns => {
            let Some(cut) = &disposal.physical else { return Ok(None) };
            cut
        }
        None => return Ok(None),
    };
    let before = work.remaining();
    let reference_wealth = reference_wealth(inputs)?;
    let minimum = reference_wealth.lower;
    // The band's one physical event structure, restricted to the class of
    // this piece's Funding cursor (ordinary events keep the cursor): no
    // second prediction or build.
    reserve_solver_items::<(usize, ModelState)>(work, funded.len())?;
    // ETFSP: keep the rows whose every reachable row is Built or a
    // certified boundary (the set kept is closed under the events); a row
    // reaching a Missing row or an uncertified boundary stays Unknown
    // without rejecting the others.
    let band_boundary = boundary_certificates(inputs, band_rows, funded, start_ns, work)?;
    let certified = certified_rows(band_rows, &band_boundary, work)?;
    let kept: Vec<usize> = (0..funded.len())
        .filter(|&row| funded.nodes[row].state.funding_cursor == cursor && certified[row])
        .collect();
    if kept.is_empty() {
        return Ok(None);
    }
    let physical: Vec<ModelState> = kept.iter().map(|&row| funded.nodes[row].state).collect();
    let rows = band_rows.restrict(&kept, work)?;
    reserve_solver_items::<Option<super::value::reward_moments::BoundaryCertificate>>(work, kept.len())?;
    let boundary: Vec<_> = kept.iter().map(|&row| band_boundary[row]).collect();
    let marked = rows.reward_rows()?;
    let mut disposal_destinations = std::collections::BTreeMap::new();
    if later.is_none() {
        reserve_solver_items::<(ModelState, usize)>(work, disposal.representatives.len())?;
        for (i, node) in disposal.representatives.nodes.iter().enumerate() {
            let state = node.state;
            disposal_destinations.insert(state.canonical(), after.destination[i]);
        }
    }
    let policy = switch_policy(inputs);
    reserve_solver_items::<(Option<CashSupport>, Option<RewardMoments>, Option<f64>)>(work, physical.len())?;
    let mut terminal_support = Vec::with_capacity(physical.len());
    let mut terminal_moments = Vec::with_capacity(physical.len());
    let mut terminal_capital = Vec::with_capacity(physical.len());
    reserve_solver_items::<Option<Interval>>(work, settlements.len())?;
    let mut settlement_ranges = vec![None::<Interval>; settlements.len()];
    let mut terminal_cash_hull = Interval::point(0.0);
    for (index, &start_state) in physical.iter().enumerate() {
        work.charge(1)?;
        if boundary[index].is_some() {
            // Set from the certificate (`apply_boundary`).
            terminal_support.push(None);
            terminal_moments.push(None);
            terminal_capital.push(None);
            continue;
        }
        let mut state = start_state;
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
        terminal_cash_hull = terminal_cash_hull.hull(funding_cash);
        // A continuation that is not represented or not certified leaves
        // this row (and every row reaching it) Unknown, no other.
        let Some(&target) = target else {
            terminal_support.push(None);
            terminal_moments.push(None);
            terminal_capital.push(None);
            continue;
        };
        terminal_support.push(after.support[target].map(|cash: CashSupport| {
            Ok::<_, String>(cash.add(funding_cash)?.hull(CashSupport::two_sided(funding_support)?))
        }).transpose()?);
        terminal_moments.push(after.moments[target].map(|moments: RewardMoments| moments.shifted(funding_cash)).transpose()?);
        terminal_capital.push(after.required_wealth[target].map(|floor: f64| {
            Ok::<_, String>(Interval::point(floor).sub(funding_cash)?.upper.max(0.0))
        }).transpose()?);
    }
    reserve_solver_items::<bool>(work, physical.len())?;
    let all_certified = vec![true; physical.len()];
    apply_boundary(&boundary, &all_certified, &mut terminal_support, &mut terminal_moments, &mut terminal_capital, work)?;
    let duration = disposal_duration(start_ns, end_ns)?;
    let support = cash_support(&rows, &terminal_support, duration.upper, work)?;
    let capital = required_start_wealth(&rows, &terminal_capital, duration.upper, work)?;
    // Published rows: Built rows with a certified support and funding
    // floor. A boundary row is never read as a start: its own event rate
    // (the time-interpolation coupling) is not read inside the projection.
    reserve_solver_items::<Option<(usize, Interval)>>(work, funded.len())?;
    let mut starts = vec![None; funded.len()];
    for (restricted, &row) in kept.iter().enumerate() {
        if boundary[restricted].is_none() && support[restricted].is_some() && capital[restricted].is_some() {
            starts[row] = Some((restricted, reference_wealth));
        }
    }
    // Differentiate the moment equations once. The first derivative
    // evolves by the stochastic semigroup, the second is forced by
    // 2 D m1'. Sup-norm contraction gives a tighter bound than 2 Λ M.
    let mut departure = 0.0_f64;
    let mut moment_slopes = [0.0_f64; 2];
    let mut coupling = 0.0_f64;
    let mag = |v: Interval| v.lower.abs().max(v.upper.abs());
    let missing = super::value::reward_moments::uncertified(marked, &terminal_moments, work)?;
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
            rate = rate.add(Interval::point(mark.rate))?;
            d = d.add(Interval::point(mag(mark.first)))?;
            first = first.add(target.mean.sub(here.mean)?.scale(mark.rate)?)?.add(mark.first)?;
            second = second.add(target.second.sub(here.second)?.scale(mark.rate)?)?
                .add(mark.first.mul(target.mean)?.scale(2.0)?)?.add(mark.second)?;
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
    // Retain the mapping for ruin proofs even when the reference cut
    // cannot publish a finite logarithm for this row.
    reserve_solver_items::<Option<usize>>(work, starts.len())?;
    let moment_rows = starts.iter().map(|entry| entry.map(|(row, _)| row)).collect();
    let mut slope = 0.0_f64;
    for entry in starts.iter_mut() {
        let Some((row, wealth)) = *entry else { continue };
        let (Some(row_support), Some(row_capital)) = (support[row], capital[row]) else {
            return Err("published row lost its certified support".into());
        };
        let path = row_support.add(Interval::new(-timing_path_cash.upper, timing_path_cash.upper)?)?;
        let floor = path.add(wealth)?.lower;
        // Solvency needs only the lower side.
        if floor <= 0.0 || wealth.sub(timing_path_cash)?.lower < row_capital {
            // Not positive or not funded at the reference wealth: this row
            // is not published; the others are.
            *entry = None;
            continue;
        }
        // Propagate the moment widening through the Taylor enclosure.
        // The lower remainder coefficient is loss/(3(1-loss)); the
        // quadratic and upper remainder together cost at most one.
        let (lo, _) = normalized(row_support, wealth)?;
        let loss = Interval::point((-lo).max(0.0));
        let penalty = loss.div_positive(Interval::point(1.0).sub(loss)?.scale(3.0)?)?;
        let width = Interval::point(moment_slopes[0]).div_positive(wealth)?
            .add(Interval::point(moment_slopes[1]).div_positive(wealth)?.div_positive(wealth)?
                .mul(Interval::point(1.0).add(penalty)?)?)?;
        slope = slope.max(width.upper);
    }
    if starts.iter().all(Option::is_none) {
        return Ok(None);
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
    // Moment tolerances for a log-utility target: log_growth reads
    // m1/W − ½m2/W² plus a remainder whose m2 coefficient is at most ½
    // (`RewardMoments::log_growth`), so errors e1 ≤ δW and e2 ≤ δW² move
    // the bound by at most δ + (½ + ½)δ = 2δ: δ = target/2. A precision
    // target only; the published enclosure is the actual one.
    let delta = Interval::point(tail_budget).scale(0.5)?;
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
    // r_H = e^{HL}g, g the indicator of an unresolved order or command
    // responsibility, in the same sparse propagation as the moments: one
    // more column sharing the Poisson weights and the CSR sweep (dr/ds =
    // Lr), not a second propagation of the moments.
    let open = |state: &ModelState| (0..2).any(|side| state.core.orders[side].is_some()
        || state.core.pending[side].is_some() || state.core.deferred[side].is_some()
        || state.core.unreported[side].is_some());
    reserve_solver_items::<f64>(work, terminal_moments.len())?;
    let indicator: Vec<f64> = (0..terminal_moments.len())
        .map(|row| if physical.get(row).is_some_and(open) { 1.0 } else { 0.0 }).collect();
    let (grid, unresolved) = super::value::reward_moments::uniformize_grid_with(
        &rows, &terminal_moments, &times, tolerance, inherited, Some(&indicator), work,
    )?;
    let unresolved = unresolved.ok_or("missing unresolved column")?;
    reserve_solver_items::<MomentNode>(work, node_count)?;
    // Move each grid column into the release. Only the interface at the
    // start of the band is also required by the preceding calendar piece.
    reserve_solver_items::<Option<RewardMoments>>(work, physical.len())?;
    let mut moment_nodes = Vec::with_capacity(node_count);
    for (index, (at, (moments, poisson))) in times.into_iter().zip(grid).enumerate() {
        let elapsed_seconds = if index == count { seconds } else { seconds * index as f64 / count as f64 };
        let mut values = vec![0.0; funded.len()];
        for (funded_row, (value, entry)) in values.iter_mut().zip(&mut starts).enumerate() {
            let Some((row, wealth)) = *entry else { continue };
            let (Some(row_support), Some(row_moments)) = (support[row], moments[row]) else {
                return Err("published row lost its certified moments".into());
            };
            let (floor_ratio, ceiling_ratio) = normalized(row_support, wealth)?;
            let floor = Interval::point(row_support.lower).add(wealth)?.sub(timing_path_cash)?.lower;
            let timing = timing_mean_cash.div_positive(Interval::point(floor))?.upper;
            let (log, logarithm) = row_moments.log_growth(wealth, floor_ratio, ceiling_ratio)?;
            let log = log.add(Interval::new(-timing, timing)?)?;
            errors.merge(MomentErrorTerms {
                poisson: poisson.utility_span(wealth)?,
                logarithm,
                funding_clock: Interval::point(timing).scale(2.0)?.upper,
            });
            *value = log.midpoint();
            let offset = log.sub(Interval::point(*value))?;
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
        if starts.iter().all(Option::is_none) { return Ok(None); }
        let elapsed = if index == count { seconds } else { seconds * index as f64 / count as f64 };
        let offset = Interval::point(elapsed).sub(at)?;
        time_error = time_error.max(offset.upper.abs().max(offset.lower.abs()));
        nodes.push(NodeValue { seconds: elapsed, values, span_error: 0.0 });
        if index == count {
            start_moments = moments.clone();
            start_poisson = poisson;
        }
        moment_nodes.push(MomentNode { seconds: elapsed_seconds, at, moments, poisson });
    }
    if nodes.windows(2).any(|pair| pair[1].seconds <= pair[0].seconds) {
        return Ok(None);
    }
    let spacing = nodes.windows(2).map(|pair| pair[1].seconds - pair[0].seconds).fold(0.0, f64::max);
    let interpolation_error = Interval::point(spacing.next_up())
        .add(Interval::point(time_error))?.scale(span_slope)?.upper;
    // The node count was chosen from `interpolation_budget`; the error that
    // results is carried, not a gate: moment reads bound their own time
    // interpolation at the reader's wealth (`moment_slopes`). Only a
    // non-finite error publishes nothing.
    if !interpolation_error.is_finite() {
        return Ok(None);
    }
    let support_hull = starts.iter().flatten().filter_map(|&(row, _)| support[row])
        .reduce(CashSupport::hull).ok_or("missing ordinary cash support")?;
    let released = ReleasedMoments {
        rows: moment_rows,
        support: support.clone(), support_hull, required_wealth: capital.clone(),
        timing_path_cash, timing_mean_cash, moment_slopes, nodes: moment_nodes, unresolved,
    };
    reserve_solver_items::<(ModelState, usize)>(work, physical.len())?;
    let start = OrdinaryMomentCut {
        rows: physical.iter().enumerate().map(|(row, state)| (state.canonical(), row)).collect(),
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
        start_ns: start_ns, end_ns: end_ns, moments: Some(released),
        values: PieceValues {
            available: starts.iter().map(Option::is_some).collect(),
            nodes,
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
    if later.is_none() && band.end_ns != inputs.bridge_ns {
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
            inputs, funded, &band.rows, start_ns, end_ns, disposal,
            next.as_ref().or(later), tail_budget, interpolation_budget, work,
        )? else { return Ok(None) };
        end_ns = start_ns;
        pieces.push(piece);
        next = Some(cut);
    }
    Ok(next.map(|cut| (pieces, cut)))
}

fn ordinary_values(
    inputs: &ReleaseInputs<'_>, representatives: Arc<Representatives>, bands: Vec<Band>, disposal: &Disposal,
    tail_budget: f64, interpolation_budget: f64, work: &mut dyn SolverWork,
) -> Result<Evaluated> {
    let total = (inputs.bridge_ns - inputs.now_ns) as f64;
    let mut pieces = Vec::new();
    let mut later = None;
    for band in bands.iter().rev() {
        let share = tail_budget * (band.end_ns - band.start_ns) as f64 / total;
        // The band's value is its physical reward moments or Unknown: no
        // wealth-coordinate continuation stands in for an uncertified band.
        let (moment_pieces, start) = ordinary_moment_band(
            inputs, &representatives, band, disposal, later.as_ref(), share, interpolation_budget, work,
        )?.ok_or("Unknown: an ordinary band's reward moments are not certified")?;
        later = Some(start);
        pieces.extend(moment_pieces);
    }
    Ok(Evaluated { representatives, bands, pieces })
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
    /// Precision targets of a build. No row is withheld for its error (the
    /// actual enclosure is published and enters B with its size), so a
    /// source's target sets only how far its series is expanded: every
    /// source is expanded to the release resolution itself, with no
    /// arbitrary split between them; their actual sum is what each read
    /// carries (`exposure_resolution` compares candidate H on it).
    pub(crate) fn targets(total: f64) -> Self {
        Self { disposal: total, tail: total, interpolation: total }
    }
    fn validate(&self) -> Result<()> {
        if [self.disposal, self.tail, self.interpolation].iter().all(|share| share.is_finite() && *share > 0.0) {
            Ok(())
        } else {
            Err("invalid release error budget".into())
        }
    }
}

/// The ordinary band's end H (final design "参考策略、局部生命周期与库存续值").
/// `inputs.bridge_ns` is the release's applicability bound (Funding, clock
/// proof, fee schedule, T), not the economic horizon. Every H in
/// (now, bridge] is a valid declared continuation (the finite-commitment
/// reference to H, the absorbing continuation to T, the disposal to T_g).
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
pub(crate) fn build(inputs: &ReleaseInputs<'_>, work: &mut dyn SolverWork) -> Result<PublishedValue> {
    let budget = ErrorBudget::targets(inputs.budget);
    budget.validate()?;
    if !(inputs.now_ns < inputs.bridge_ns && inputs.bridge_ns <= inputs.operating_end_ns
        && inputs.operating_end_ns <= inputs.cutoff_ns)
        || !(inputs.budget.is_finite() && inputs.budget > 0.0) || inputs.exposure.is_empty()
        || inputs.funding.windows(2).any(|pair| pair[0].at_ns > pair[1].at_ns)
    {
        return Err("invalid release inputs".into());
    }
    // Cumulative reward moments: the rows are physical states; wealth
    // enters only when a read converts the published cash moments to log
    // utility at its own wealth.
    reference_wealth(inputs)?;
    let rows_started = std::time::Instant::now();
    // A refusal while the shared rows are built names its stage and cost
    // too: a failed solve keeps what it spent, not only a successful one.
    let shared = SharedOrdinary::build(inputs, work).map_err(|reason| format!(
        "{reason} (stage ordinary rows after {} ns of a {} ns applicability, {} exposure points, {} candidates, \
         delivery reserve {} ns)",
        elapsed_ns(rows_started), inputs.bridge_ns - inputs.now_ns, inputs.exposure.len(), inputs.candidates.len(),
        inputs.publication_reserve_ns,
    ))?;
    let mut stages = ReleaseStages { ordinary_rows_ns: elapsed_ns(rows_started), ..ReleaseStages::default() };
    let limit = inputs.bridge_ns - inputs.now_ns;
    // Keep the time already spent on the cut inside H. A shorter
    // horizon would expire before the shared rows even reach the solver.
    let delivery_ns = u128::from(inputs.publication_reserve_ns);
    let spent_ns = u64::try_from(work.elapsed().as_nanos().saturating_add(delivery_ns)).unwrap_or(u64::MAX);
    if spent_ns >= limit {
        return Err(format!("Unknown: applicability elapsed building ordinary rows (ordinary rows {} ns, delivery reserve {} ns, applicability {} ns)",
            stages.ordinary_rows_ns, inputs.publication_reserve_ns, limit));
    }
    let mut horizon = spent_ns + (limit - spent_ns).div_ceil(2);
    let mut best = None;
    let mut score = (0.0, f64::INFINITY, 0);
    let mut refusal = None;
    loop {
        let before = work.remaining();
        let remaining = work.time_left();
        let refused = work.refusals();
        stages.horizons = stages.horizons.saturating_add(1);
        match shared.finish(inputs, inputs.now_ns + horizon, budget, work, &mut stages) {
            Ok(mut candidate) => {
                candidate.stages = stages;
                let (mass, error, complete) = exposure_resolution(&candidate, inputs);
                let serves_candidate = mass > 1.0;
                if inputs.first_release && (serves_candidate || complete)
                    && mass > 0.0 && error.is_finite()
                    && work.elapsed().as_nanos().saturating_add(delivery_ns) < u128::from(horizon)
                {
                    return Ok(candidate);
                }
                if work.elapsed().as_nanos().saturating_add(delivery_ns) < u128::from(horizon)
                    && mass > 0.0 && error.is_finite() &&
                    (mass > score.0 || (mass == score.0 && (error < score.1 ||
                        (error == score.1 && horizon > score.2))))
                {
                    score = (mass, error, horizon);
                    best = Some(candidate);
                }
                if complete && best.is_some() { break; }
            }
            Err(reason) if reason.starts_with("Unknown:") || work.refused_since(refused) => {
                if work.refused_since(refused) { work.recovered(); }
                refusal = Some(reason);
            }
            Err(reason) => return Err(reason),
        }
        let elapsed = work.elapsed().as_nanos().saturating_add(delivery_ns);
        if u128::from(horizon) <= elapsed + 1 { break; }
        horizon = elapsed as u64 + (horizon - elapsed as u64) / 2;
        let spent = before.saturating_sub(work.remaining());
        if horizon == 0 || work.remaining() == 0 || work.time_left().is_some_and(|left| {
            left.is_zero() || u128::from(horizon) <= elapsed ||
                best.is_some() && remaining.is_some_and(|prior| {
                    let estimate = prior.saturating_sub(left);
                    left <= estimate || u128::from(score.2) <= elapsed + estimate.as_nanos()
                })
        }) || best.is_some() && work.remaining() <= spent { break; }
    }
    // A release that does not arrive names where its time went.
    let spent = |reason: String| format!(
        "{reason} (stages ns: ordinary rows {}, disposal {}, propagation {} over {} horizons, delivery reserve {})",
        stages.ordinary_rows_ns, stages.disposal_ns, stages.propagation_ns, stages.horizons, inputs.publication_reserve_ns);
    if best.is_some() && work.elapsed().as_nanos().saturating_add(delivery_ns) >= u128::from(score.2) {
        return Err(spent("Unknown: selected release expired during propagation".into()));
    }
    best.map(|mut best: PublishedValue| { best.stages = stages; best }).ok_or_else(|| spent(refusal.unwrap_or_else(||
        "Unknown: release lacks a certified baseline at its start".into())))
}

/// What a published value covers at its start, over the exposure it was
/// built for: whether every baseline state is valued, and how many of the
/// legal candidates have their whole staged support valued (a candidate
/// is estimable only on its joint support, never on state mass alone).
pub(crate) fn candidate_coverage(value: &PublishedValue, inputs: &ReleaseInputs<'_>) -> (bool, usize) {
    let Some(piece) = value.pieces.last() else { return (false, 0) };
    let Some(node) = piece.values.nodes.last() else { return (false, 0) };
    let available = |row| piece.values.available.get(row) == Some(&true)
        && node.values.get(row).is_some_and(|v: &f64| v.is_finite());
    let covered = |states: &[ModelState]| !states.is_empty() && states.iter().all(|state|
        value.representatives.index(state).is_some_and(available));
    (covered(inputs.baseline), inputs.candidates.iter().filter(|states| covered(states)).count())
}

fn exposure_resolution(value: &PublishedValue, inputs: &ReleaseInputs<'_>) -> (f64, f64, bool) {
    let Some(piece) = value.pieces.last() else { return (0.0, f64::INFINITY, false) };
    let Some(node) = piece.values.nodes.last() else { return (0.0, f64::INFINITY, false) };
    let available = |row| piece.values.available.get(row) == Some(&true)
        && node.values.get(row).is_some_and(|v: &f64| v.is_finite());
    let covered = |states: &[ModelState]| !states.is_empty() && states.iter().all(|state|
        value.representatives.index(state).is_some_and(available));
    if !covered(inputs.baseline) {
        return (0.0, f64::INFINITY, false);
    }
    let candidates = inputs.candidates.iter().filter(|states| covered(states)).count();
    let complete = inputs.exposure_ended.is_none() && candidates == inputs.candidates.len();
    (1.0 + candidates as f64, node.span_error + piece.enclosure, complete)
}

/// The ordinary generator shared by every candidate H: the representation
/// and the finite-commitment reference's rows, built once at the bound.
struct SharedOrdinary {
    representatives: Arc<Representatives>,
    reference: ReferencePolicy,
    rows: Arc<JointRows>,
}

impl SharedOrdinary {
    fn build(inputs: &ReleaseInputs<'_>, work: &mut dyn SolverWork) -> Result<Self> {
        let mut representatives = Representatives::default();
        // Assign physical rows by *complete* support in decision order,
        // before adding the aggregate exposure weights. Shared rows keep
        // their first index and each additional plan pays only its new rows.
        // This order survives Funding expansion, which only appends rows.
        let capacity = inputs.candidates.len().checked_add(1).ok_or("support count overflow")?;
        reserve_solver_items::<usize>(work, capacity)?;
        let mut support_ends = Vec::with_capacity(capacity);
        for support in std::iter::once(inputs.baseline).chain(inputs.candidates.iter().map(Vec::as_slice)) {
            work.charge(support.len())?;
            let before = representatives.len();
            for state in support {
                representatives.admit(state, work)?;
            }
            if representatives.len() > before {
                support_ends.push(representatives.len());
            }
        }
        for (state, weight) in inputs.exposure {
            representatives.add_exposure(*state, *weight, work)?;
        }
        let mut reference = inputs.reference.clone();
        reference.tick_atoms = inputs.economics.tick_atoms;
        reference.absorption = Some(super::reference::AbsorptionLegality::of(inputs.contract));
        let mut rows = band_rows(inputs, &mut representatives, &[&reference], &support_ends, work)?;
        let rows = rows.pop().ok_or("missing ordinary generator")?;
        Ok(Self { representatives: Arc::new(representatives), reference, rows: Arc::new(rows) })
    }

    /// The release with the ordinary band ending at `bridge_ns`, sharing
    /// the same immutable rows and canonical indices: the switch at H, the
    /// absorbing continuation and the disposal from H, and the moments.
    fn finish(
        &self, inputs: &ReleaseInputs<'_>, bridge_ns: u64, budget: ErrorBudget, work: &mut dyn SolverWork,
        stages: &mut ReleaseStages,
    ) -> Result<PublishedValue> {
        if !(inputs.now_ns < bridge_ns && bridge_ns <= inputs.bridge_ns) {
            return Err("candidate H outside the release's applicability".into());
        }
        let candidate = ReleaseInputs { bridge_ns, reference: self.reference.clone(), ..*inputs };
        let ErrorBudget { disposal: disposal_budget, tail: tail_budget, interpolation: interpolation_budget } = budget;
        // H changes the switch and calendar, never the already admitted
        // graph. Retaining an earlier solution must not duplicate that graph.
        work.charge(1)?;
        let representatives = Arc::clone(&self.representatives);
        let band = Band {
            start_ns: candidate.now_ns, end_ns: bridge_ns, policy: self.reference.clone(), rows: Arc::clone(&self.rows),
        };
        let disposal_started = std::time::Instant::now();
        let disposal = disposal(&candidate, &representatives, disposal_budget, work);
        stages.disposal_ns = stages.disposal_ns.saturating_add(elapsed_ns(disposal_started));
        let disposal = disposal?;
        let propagation_started = std::time::Instant::now();
        let evaluated = ordinary_values(&candidate, representatives, vec![band], &disposal,
            tail_budget, interpolation_budget, work);
        stages.propagation_ns = stages.propagation_ns.saturating_add(elapsed_ns(propagation_started));
        let evaluated = evaluated?;
        Ok(PublishedValue {
            representatives: evaluated.representatives,
            bands: evaluated.bands,
            pieces: evaluated.pieces,
            operating_end_ns: candidate.operating_end_ns,
            bridge_ns,
            disposal_reward: Some(disposal.reward),
            exposure_ended: candidate.exposure_ended.map(str::to_owned),
            stages: *stages,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_row_moments(support: Interval, required: f64) -> ReleasedMoments {
        use super::super::value::reward_moments::{PoissonMomentError, RewardMoments};
        let moments = RewardMoments { mean: Interval::point(1.0), second: Interval::point(4.0) };
        ReleasedMoments {
            rows: vec![Some(0)], support: vec![Some(CashSupport::two_sided(support).unwrap())], support_hull: CashSupport::two_sided(support).unwrap(), required_wealth: vec![Some(required)],
            timing_path_cash: Interval::point(0.0), timing_mean_cash: Interval::point(0.0),
            moment_slopes: [1.0, 2.0],
            unresolved: vec![Some(Interval::point(0.0))],
            nodes: vec![
                MomentNode { seconds: 0.0, at: Interval::point(0.0), moments: vec![Some(moments)], poisson: PoissonMomentError::default() },
                MomentNode { seconds: 1.0, at: Interval::point(1.0), moments: vec![Some(moments)], poisson: PoissonMomentError::default() },
            ],
        }
    }

    #[test]
    fn small_domain_immediate_cash_uses_common_cut_wealth() {
        let moments = one_row_moments(Interval::new(-2.0, 4.0).unwrap(), 0.0);
        let MomentRead::Value(value) = moments.read_shifted(
            0, Interval::point(100.0), 1.0, Interval::point(-1.0),
        ).unwrap() else { panic!() };
        // E[C-1]=0, E[(C-1)^2]=4-2+1=3. Omitting the cross term gives 5.
        assert!(value.contains(-0.00015) && !value.contains(-0.00025));
    }

    /// A moment read classifies by the whole-path support at its own
    /// wealth: finite log interval, certified ruin when every path ends at
    /// nonpositive wealth, Unknown when the support reaches zero or the
    /// funded-reaction floor is not met.
    #[test]
    fn moment_reads_classify_at_their_own_wealth() {
        let moments = one_row_moments(Interval::new(-5.0, 6.0).unwrap(), 20.0);
        moments.validate(1).unwrap();
        // At a node: E log(1 + C/100) with E C = 1, E C² = 4 is near
        // 0.0098, enclosed tightly by the Taylor remainder.
        let MomentRead::Value(at_node) = moments.read(0, Interval::point(100.0), 1.0).unwrap() else { panic!() };
        assert!(at_node.contains(0.0098) && at_node.width() < 0.001, "{at_node:?}");
        // Between nodes the slope bound at this wealth widens it, and the
        // read still contains the node value.
        let MomentRead::Value(between) = moments.read(0, Interval::point(100.0), 0.5).unwrap() else { panic!() };
        assert!(between.contains(0.0098) && between.width() > at_node.width());
        let mut one_sided = moments.clone();
        one_sided.support[0].as_mut().unwrap().upper = None;
        one_sided.support_hull.upper = None;
        assert!(one_sided.span(Interval::point(100.0)).unwrap().is_finite());
        assert!(matches!(one_sided.read(0, Interval::point(100.0), 0.5).unwrap(),
            MomentRead::Value(value) if value.contains(0.0098)));
        assert!(matches!(moments.read(0, Interval::point(4.0), 0.5).unwrap(), MomentRead::Unknown(_)));
        assert!(matches!(moments.read(0, Interval::point(-7.0), 0.5).unwrap(), MomentRead::Ruin));
        let unfunded = one_row_moments(Interval::new(-5.0, 6.0).unwrap(), 200.0);
        assert!(matches!(unfunded.read(0, Interval::point(100.0), 0.5).unwrap(), MomentRead::Unknown(_)));
        assert!(moments.heap_bytes() > 0);
    }

    /// Ruin and positivity use the whole-path support widened by the
    /// Funding settlement-clock prefix, so a settlement inside the window
    /// can neither hide a ruined path nor certify a finite value whose
    /// prefix reaches zero wealth; the classification is the same at every
    /// remaining time of the piece (the support bounds all of them).
    #[test]
    fn funding_clock_prefix_enters_the_ruin_and_positivity_classification() {
        let mut moments = one_row_moments(Interval::new(-5.0, 6.0).unwrap(), 0.0);
        // Without a prefix, wealth 8 is finite at every remaining time.
        for remaining in [0.0, 0.25, 0.5, 1.0] {
            assert!(matches!(moments.read(0, Interval::point(8.0), remaining).unwrap(), MomentRead::Value(_)));
        }
        moments.timing_path_cash = Interval::point(3.0);
        for remaining in [0.0, 0.25, 0.5, 1.0] {
            // 8 + (−5 − 3) reaches zero: Unknown, not finite.
            assert!(matches!(moments.read(0, Interval::point(8.0), remaining).unwrap(), MomentRead::Unknown(_)));
            // −10 + (6 + 3) < 0 on every path: certified ruin.
            assert!(matches!(moments.read(0, Interval::point(-10.0), remaining).unwrap(), MomentRead::Ruin));
            // Even with some positive outcomes allowed by the support,
            // the negative mean proves positive probability of ruin.
            assert!(matches!(moments.read(0, Interval::point(-8.0), remaining).unwrap(), MomentRead::Ruin));
        }
        assert_eq!(moments.span(Interval::point(8.0)).unwrap(), f64::INFINITY);
    }

    /// Policy memory: two hidden queues ahead of the same shown order with
    /// the same observable bound give one DecisionKey; another bound is
    /// another key. The latent ahead itself never reaches the key.
    #[test]
    fn ahead_bound_keys_the_decision_and_hidden_ahead_does_not() {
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
        // Different bound: different keys.
        assert_ne!(decision(&state(4, 5)), decision(&state(4, 2)));
    }



    /// The read decides only on the whole successor set (the four cases).
    #[test]
    fn successor_classification_reads_every_branch_first() {
        let ruin = super::super::economic_value::RUIN;
        assert!(classify_successors(false, None, "x").is_ok());
        let err = classify_successors(true, None, "x").unwrap_err();
        assert!(err.starts_with(ruin), "{err}");
        let err = classify_successors(true, Some("Unknown: open".into()), "x").unwrap_err();
        assert!(err.starts_with("Unknown") && !err.starts_with(ruin), "{err}");
        assert_eq!(classify_successors(false, Some("Unknown: open".into()), "x").unwrap_err(), "Unknown: open");
    }

}
