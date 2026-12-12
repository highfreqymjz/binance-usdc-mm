//! The one value release (final design §5; #407 A2): the reference π, its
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
    RowEconomics, mark_successor,
};
use super::kernel::joint_fill::Change;
use super::reference::{DecisionKey, Domain, ReferencePolicy, RelativeCommand, for_each_candidate, materialize};
use super::release::{DisposalPolicy, Switch, funding_successors};
use super::pipeline::Branch;
use super::reward::ValueVector;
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
    /// The hull of the exposure's reconciled wealth (`decide::Exposure::wealth`).
    pub wealth: Interval,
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
                moments: piece.moments.clone(),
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
    /// The piece's physical cash moments: every decision read evaluates
    /// log utility at its own wealth from them (`ReleasedReader`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moments: Option<ReleasedMoments>,
    /// Sorted row identities with certified negative-infinite utility.
    pub ruin_at_end: Vec<usize>,
    pub ruin_before_end: Vec<usize>,
    /// Ascending remaining seconds inside the piece, from 0 to its length.
    pub nodes: Vec<ReleasedNode>,
    pub interpolation_error: f64,
    pub enclosure: f64,
    /// The piece's own reward term of `enclosure` (A5 diagnostic).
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
    fn read(&self, row: usize, wealth: Interval, remaining: f64) -> Result<MomentRead> {
        let path = self.path(row, wealth)?;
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
        let moments = super::value::reward_moments::RewardMoments { mean, second };
        let (log, _) = match moments.log_growth(wealth, lower, upper) {
            Ok(value) => value,
            Err(reason) if reason.starts_with("Unknown") => return Ok(MomentRead::Unknown(reason)),
            Err(reason) => return Err(reason),
        };
        let timing = self.timing_mean_cash.div_positive(Interval::point(floor))?.upper;
        Ok(MomentRead::Value(log.add(Interval::new(-timing, timing)?)?))
    }

    /// Bound expected log across rows. Jensen only needs a mean ceiling.
    fn span(&self, wealth: Interval) -> Result<f64> {
        let prefix = self.timing_path_cash.upper;
        let path = self.support_hull.add(Interval::new(-prefix, prefix)?)?;
        let ceiling = match path.upper {
            Some(cap) => cap,
            None => {
                let first = self.nodes.first().ok_or("missing initial moment node")?;
                let last = self.nodes.last().ok_or("missing final moment node")?;
                let duration = last.at.sub(first.at)?.upper.max(0.0);
                let mean = first.moments.iter().flatten()
                    .map(|m| m.mean.upper).fold(0.0, f64::max);
                Interval::point(duration).scale(self.moment_slopes[0])?
                    .add(Interval::point(mean))?.add(Interval::point(prefix))?.upper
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

    /// The release's solve readings (`SolveSummary`): for the run log and
    /// status (A4).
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
            let valid_ruin = |ruin: &[usize]| {
                ruin.windows(2).all(|pair| pair[0] < pair[1])
                    && ruin.iter().all(|&row| piece.available.get(row) == Some(&false))
            };
            if piece.start_ns >= piece.end_ns || piece.available.len() != n || piece.nodes.len() < 2
                || !valid_ruin(&piece.ruin_at_end) || !valid_ruin(&piece.ruin_before_end)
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
            if let Some(moments) = &piece.moments {
                bytes = bytes.saturating_add(moments.heap_bytes());
            }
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
        self.read_wealth(states, false).map(|(read, _)| read)
    }

    /// Read a staged law, each branch at its own reconciled wealth; the
    /// read's independent enclosure half-width is returned beside it.
    pub(crate) fn read_with_wealth(&self, states: &[Branch]) -> Result<(ValueRead, f64)> {
        self.read_wealth(states, true)
    }

    /// A read on physical cash moments: each positive-mass state is read
    /// at its own wealth (`ReleasedMoments::read`) and classified before
    /// the read decides (ruined, finite, Unknown, as `read_wealth`). The
    /// interval is independent per read: its half-width is returned as the
    /// read's enclosure (charged to the plan's own rounding), with no span
    /// error shared across plans; `span` bounds every row at the least
    /// wealth read, for the staged law's unresolved mass.
    fn read_moments(&self, moments: &ReleasedMoments, states: &[Branch], total: f64) -> Result<(ValueRead, f64)> {
        let mut law: BTreeMap<usize, f64> = BTreeMap::new();
        let mut value = Interval::point(0.0);
        let mut ruined = false;
        let mut unknown: Option<String> = None;
        let mut least: Option<Interval> = None;
        for Branch { state, wealth, mass } in states.iter().filter(|branch| branch.mass > 0.0) {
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
            match moments.read(moment_row, wealth, self.remaining)? {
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
        let span = moments.span(least.ok_or("value read needs a state")?)?;
        Ok((ValueRead { value: midpoint, weights, span_error: 0.0, span }, half))
    }

    fn ruin_rows_at_read(&self) -> &[usize] {
        if self.remaining == 0.0 { &self.piece.ruin_at_end } else { &self.piece.ruin_before_end }
    }

    fn read_wealth(&self, states: &[Branch], allow_enclosure: bool) -> Result<(ValueRead, f64)> {
        let total: f64 = states.iter().map(|branch| branch.mass).sum();
        if !(total.is_finite() && total > 0.0) || states.iter().any(|branch| !branch.mass.is_finite() || branch.mass < 0.0) {
            return Err("value read needs a nonnegative normalized state law".into());
        }
        if let Some(moments) = &self.piece.moments {
            return self.read_moments(moments, states, total);
        }
        let mut law: BTreeMap<usize, f64> = BTreeMap::new();
        // Every positive-mass state is classified before the read decides:
        // finite (its rows available), certified ruin, or Unknown. The
        // expectation is −∞ only when some state is ruined and every other
        // is finite (bounded above); a ruined state beside an Unknown one is
        // Unknown (−∞ + ∞ undefined); otherwise any Unknown withholds it.
        let mut ruined = false;
        let mut unknown: Option<String> = None;
        for Branch { state, mass, .. } in states.iter().filter(|branch| branch.mass > 0.0) {
            let exact = self.table.project(state);
            if exact.is_some_and(|row| self.ruin_rows_at_read().binary_search(&row).is_ok()) {
                ruined = true;
                continue;
            }
            let row = match exact {
                Some(row) if self.piece.available[row] => row,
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

/// The disposal after T: its rows, representation and value at T.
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
        event.at_ns > inputs.operating_end_ns && event.at_ns <= inputs.cutoff_ns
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
            &mut physical, inputs.law, &policy, inputs.disposal_economics, event.at_ns - piece_start, work,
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
            let (successor, cash) = super::release::physical_funding_successor(
                node.state, inputs.contract, event.rate, ordinal,
            )?;
            let row = next.add_exposure(successor, 1.0, work)?;
            funding.push((row, cash));
        }
        if moving_cash {
            let range = funding.iter().map(|&(_, cash)| cash).reduce(Interval::hull)
                .ok_or("missing Funding cash range")?;
            let fastest = certified_departure(&rows, &boundary, &certified, work)?;
            let (prefix, mean) = moment_funding_timing(range, event.window_ns, fastest)?;
            timing_path_cash = timing_path_cash.add(prefix)?;
            timing_mean_cash = timing_mean_cash.add(mean)?;
        }
        segments.push(DisposalRewardSegment {
            rows, duration: disposal_duration(piece_start, event.at_ns)?, funding, boundary, certified,
        });
        piece_start = event.at_ns;
        physical = next;
    }
    let rows = super::kernel::generator::build_reward_rows(
        &mut physical, inputs.law, &policy, inputs.disposal_economics, inputs.cutoff_ns - piece_start, work,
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
        // The full enclosed moments, including wide ones, still cross
        // the switch. Only qualified rows contribute to this diagnostic.
        if span > budget { continue; }
        valued += 1;
        errors.merge(diagnostics);
        if span > enclosure {
            enclosure = span;
            largest = log;
        }
    }
    if valued == 0 || enclosure > budget {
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
        let mut rows = policies.iter()
            .map(|policy| super::kernel::generator::build_reward_rows(
                representatives, inputs.law, *policy, inputs.economics, inputs.operating_end_ns - inputs.now_ns, work,
            ))
            .collect::<Result<Vec<_>>>()?;
        admit_funding_successors(representatives, inputs.funding, inputs.now_ns, inputs.operating_end_ns, inputs.contract, work)?;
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
    let policy = DisposalPolicy { contract: inputs.contract };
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
    reserve_solver_items::<MomentNode>(work, node_count)?;
    reserve_solver_items::<RewardMoments>(work, node_count.checked_mul(physical.len())
        .ok_or("Unknown: ordinary reward grid too large")?)?;
    let mut moment_nodes = Vec::with_capacity(node_count);
    for (index, (at, (moments, poisson))) in times.into_iter().zip(grid).enumerate() {
        let elapsed_seconds = if index == count { seconds } else { seconds * index as f64 / count as f64 };
        moment_nodes.push(MomentNode { seconds: elapsed_seconds, at, moments: moments.clone(), poisson });
        let mut values = vec![0.0; funded.len()];
        for (value, entry) in values.iter_mut().zip(&mut starts) {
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
            if width > tail_budget {
                *entry = None;
                continue;
            }
            enclosure = enclosure.max(width);
        }
        if starts.iter().all(Option::is_none) { return Ok(None); }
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
    let support_hull = starts.iter().flatten().filter_map(|&(row, _)| support[row])
        .reduce(CashSupport::hull).ok_or("missing ordinary cash support")?;
    let released = ReleasedMoments {
        rows: moment_rows,
        support: support.clone(), support_hull, required_wealth: capital.clone(),
        timing_path_cash, timing_mean_cash, moment_slopes, nodes: moment_nodes,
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
    inputs: &ReleaseInputs<'_>, representatives: Representatives, bands: Vec<Band>, disposal: &Disposal,
    tail_budget: f64, interpolation_budget: f64, work: &mut dyn SolverWork,
) -> Result<Evaluated> {
    let total = (inputs.operating_end_ns - inputs.now_ns) as f64;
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
    // Reactions are valued at the release's own wealth: their cash moves
    // it, and the successor's moments are read at the moved wealth.
    let wealth = reference_wealth(inputs)?;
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
                        let value = match score_reaction(state, mark, changes, evaluated, piece, node, wealth, span, economics)? {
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
            .map(|(ordinal, settlement)| (settlement.at_ns, Some(ordinal))).collect();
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
                carried += forward.law_error;
                for (sum, add) in occupied.iter_mut().zip(&forward.occupancy) {
                    *sum += add;
                }
                law = forward.law;
                at = until;
            }
            if let Some(ordinal) = settlement {
                let successors = funding_successors(&evaluated.representatives, ordinal, inputs.contract, inputs.funding[ordinal].rate);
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

/// Q of one reaction at `node` of `piece`, at the release's wealth w:
/// ln((w + c)/w) for the reaction's cash c, plus the successor's log value
/// read from the piece's cash moments at its own wealth w + c
/// (`ReleasedMoments::read`), the read's enclosure carried as rounding. A
/// successor not certified (Unknown, ruin, outside the moments) does not
/// compete.
#[allow(clippy::too_many_arguments)]
fn score_reaction(
    state: &ModelState, mark: &JointMark, changes: Vec<Change>, evaluated: &Evaluated, piece: &PublishedPiece,
    node: usize, wealth: Interval, span: f64, economics: &RowEconomics<'_>,
) -> Result<Reaction> {
    let (successor, reward) = match mark_successor(state, mark, &Fixed(changes), economics) {
        Ok(successor) => successor,
        Err(error) if error.starts_with("Unknown") => return Ok(Reaction::Unavailable),
        Err(error) => return Err(error),
    };
    // Rows are physical: a reaction's successor is its own row or none.
    let Some(row) = evaluated.representatives.index(&successor) else {
        return Ok(Reaction::Outside(successor));
    };
    if !piece.values.available[row] {
        return Ok(Reaction::Unavailable);
    }
    let Some(moments) = &piece.moments else { return Ok(Reaction::Unavailable) };
    let Some(moment_row) = moments.rows[row] else { return Ok(Reaction::Unavailable) };
    reward.profit.validate()?;
    let moved = match super::reward::positive_wealth(wealth.add(reward.profit)?) {
        Ok(moved) => moved,
        Err(reason) if reason.starts_with("Unknown") => return Ok(Reaction::Unavailable),
        Err(reason) => return Err(reason),
    };
    let remaining = piece.values.nodes[node].seconds;
    let read = match moments.read(moment_row, moved, remaining)? {
        MomentRead::Value(read) => read,
        MomentRead::Ruin | MomentRead::Unknown(_) => return Ok(Reaction::Unavailable),
    };
    let mut immediate = ValueVector::zero();
    immediate.profit = moved.ln_positive()?.sub(wealth.ln_positive()?)?;
    // The decision's own Q(a) = j + wᵀV (`decide::score`) on the reaction's
    // one successor at its moved wealth.
    let staged = super::pipeline::Staged {
        states: vec![Branch { state: successor, wealth: Some(moved), mass: 1.0 }], immediate, error: 0.0,
    };
    let midpoint = read.midpoint();
    let offset = read.sub(Interval::point(midpoint))?;
    let half = offset.upper.max(-offset.lower);
    let value = ValueRead { value: midpoint, weights: vec![(row, 1.0)], span_error: 0.0, span };
    match super::decide::score(&staged, value) {
        Ok(mut value) => {
            value.rounding = Interval::point(value.rounding).add(Interval::point(half))?.upper;
            Ok(Reaction::Value(value))
        }
        Err(reason) if reason.starts_with("Unknown") => Ok(Reaction::Unavailable),
        Err(reason) => Err(reason),
    }
}

/// The full re-evaluation of §5.3 on one band: `proposed` differs from
/// `current` only by the band's reference, on the same physical rows,
/// calendar and disposal. Each piece's values are the absolute log values
/// its cash moments give at each row's reconciled wealth, with the reward
/// in the moments themselves (no separate b, no fixed-wealth log reward),
/// so the two policies are compared directly at one time, the band's
/// start where π' takes over (§5.3 "同一时间"; a first leg that costs
/// makes δV < 0 just before any switch, so later times are not the
/// comparison). Per available row the read error is each table's node
/// error plus its piece's whole log enclosure width. Accepted when no row
/// can degrade beyond its error (δ + E' + E ≥ 0, a certified ruin of π
/// that π' leaves only counts as a gain) and some row improves beyond it
/// (δ − E' − E > 0). Earlier bands keep their policy, and their values
/// are a positive expectation of the band start's, so the bound carries
/// to them. No coverage may be lost: every row available before stays
/// available.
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
    let first = |evaluated: &Evaluated| -> Option<PublishedPiece> {
        evaluated.pieces.iter().filter(|piece| piece.start_ns >= range.start_ns && piece.end_ns <= range.end_ns)
            .min_by_key(|piece| piece.start_ns).cloned()
    };
    let (Some(old), Some(new)) = (first(current), first(proposed)) else { return Ok(false) };
    if (old.start_ns, old.end_ns) != (new.start_ns, new.end_ns) || old.start_ns != range.start_ns {
        return Ok(false);
    }
    let in_band = |evaluated: &Evaluated, i: usize| evaluated.pieces.iter()
        .filter(|piece| piece.start_ns >= range.start_ns && piece.end_ns <= range.end_ns)
        .all(|piece| piece.values.available.get(i).copied().unwrap_or(false));
    work.charge(n.saturating_mul(2))?;
    let available: Vec<bool> = (0..n).map(|i| in_band(current, i)).collect();
    if (0..n).any(|i| available[i] && !in_band(proposed, i)) {
        return Ok(false);
    }
    let (Some(old_start), Some(new_start)) = (old.values.nodes.last(), new.values.nodes.last()) else { return Ok(false) };
    if old_start.seconds != new_start.seconds {
        return Ok(false);
    }
    let error = Interval::point(old_start.span_error).add(Interval::point(old.enclosure))?
        .add(Interval::point(new_start.span_error))?.add(Interval::point(new.enclosure))?.upper;
    let mut improved_somewhere = false;
    for j in (0..n).filter(|&j| available[j]) {
        let (before, after) = (old_start.values[j], new_start.values[j]);
        match (before == f64::NEG_INFINITY, after == f64::NEG_INFINITY) {
            (true, true) => continue,
            (false, true) => return Ok(false),
            (true, false) => { improved_somewhere = true; continue }
            (false, false) => {}
        }
        let delta = Interval::point(after).sub(Interval::point(before))?;
        if delta.upper + error < 0.0 {
            return Ok(false);
        }
        improved_somewhere |= delta.lower - error > 0.0;
    }
    Ok(improved_somewhere)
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
    // Cumulative reward moments (maintainer 12-11): the rows are physical
    // states; wealth enters only when a read converts the published cash
    // moments to log utility at its own wealth.
    reference_wealth(inputs)?;
    let mut representatives = Representatives::default();
    for (state, weight) in inputs.exposure {
        representatives.add_exposure(*state, *weight, work)?;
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
        let proposed_representatives = evaluated.representatives.clone();
        let refused = work.refusals();
        let step = (|| -> Result<Option<(Disposal, Evaluated, Vec<(u64, u64, ReferencePolicy)>)>> {
            // The proposal is kept only if the full re-evaluation of the
            // band's cash moments shows a meaningful improvement and no
            // degradation beyond the numerical error (§5.3).
            let mut next_ranges = ranges.clone();
            next_ranges[band].2 = proposal.clone();
            let (next_disposal, next) = evaluate_bands(proposed_representatives, &next_ranges, Some(&disposal), work)?;
            Ok(full_improvement(&evaluated, &next, band, work)?.then_some((next_disposal, next, next_ranges)))
        })();
        match step {
            Ok(Some((next_disposal, next, next_ranges))) => {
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
                // The improved band is reconsidered.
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

    fn one_row_moments(support: Interval, required: f64) -> ReleasedMoments {
        use super::super::value::reward_moments::{PoissonMomentError, RewardMoments};
        let moments = RewardMoments { mean: Interval::point(1.0), second: Interval::point(4.0) };
        ReleasedMoments {
            rows: vec![Some(0)], support: vec![Some(CashSupport::two_sided(support).unwrap())], support_hull: CashSupport::two_sided(support).unwrap(), required_wealth: vec![Some(required)],
            timing_path_cash: Interval::point(0.0), timing_mean_cash: Interval::point(0.0),
            moment_slopes: [1.0, 2.0],
            nodes: vec![
                MomentNode { seconds: 0.0, at: Interval::point(0.0), moments: vec![Some(moments)], poisson: PoissonMomentError::default() },
                MomentNode { seconds: 1.0, at: Interval::point(1.0), moments: vec![Some(moments)], poisson: PoissonMomentError::default() },
            ],
        }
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


    // The one JointRows test constructor (value::tests::chain).
    use crate::control::value::tests::chain;

    /// One band [0, 10 s) on rows (row i holding i lots) whose published
    /// absolute log values at the band's start are `start` (the values a
    /// piece's cash moments give at each row's wealth), on a 1 s node grid
    /// with node error `error` and enclosure `enclosure`.
    fn evaluated(rows: JointRows, start: &[f64], error: f64, enclosure: f64) -> Evaluated {
        let mut representatives = Representatives::default();
        for inventory in 0..rows.len() {
            let mut state = crate::control::kernel::generator::tests::base();
            state.core.inventory = inventory as i64;
            representatives.add_exposure(state, 1.0, &mut usize::MAX.clone()).unwrap();
        }
        let nodes = (0..=10).map(|seconds| NodeValue {
            seconds: f64::from(seconds),
            values: start.iter().map(|value| value * f64::from(seconds) / 10.0).collect(),
            span_error: error,
        }).collect();
        let values = PieceValues { available: vec![true; rows.len()], nodes };
        let end_ns = 10_000_000_000;
        Evaluated {
            representatives,
            bands: vec![Band { start_ns: 0, end_ns, policy: ReferencePolicy::default(), rows }],
            pieces: vec![PublishedPiece { start_ns: 0, end_ns, moments: None, values, interpolation_error: 0.0, enclosure, reward: EnclosureTerm { moment_errors: None, row: None, reward_lower: None, reward_upper: None, half_width: 0.0, multiplier: 0.0, contribution: 0.0 }, solve_work: 0 }],
            weights: std::cell::OnceCell::new(),
        }
    }

    /// §5.3/§8 "首腿为负、完整配对为正": the full re-evaluation compares
    /// the two policies' absolute log values at the band's start. A pair
    /// whose complete turnover gains on every row beyond both errors is
    /// accepted; one that loses on a row beyond them is refused; the same
    /// values (no meaningful improvement) and a gain inside the errors are
    /// refused; leaving a certified ruin is a gain and entering one a loss.
    #[test]
    fn paired_entry_and_exit_is_judged_by_the_full_re_evaluation() {
        let rows = || chain(2, &[(1, 0, 1.0)], &[0.0, 0.0]);
        let incumbent = evaluated(rows(), &[0.0, 0.0], 1e-6, 1e-6);
        let pair = evaluated(chain(2, &[(0, 1, 2.0), (1, 0, 1.0)], &[0.0, 0.0]), &[0.2, 0.4], 1e-6, 1e-6);
        assert!(full_improvement(&incumbent, &pair, 0, &mut usize::MAX.clone()).unwrap());
        let losing = evaluated(rows(), &[0.3, -0.1], 1e-6, 1e-6);
        assert!(!full_improvement(&incumbent, &losing, 0, &mut usize::MAX.clone()).unwrap());
        let same = evaluated(rows(), &[0.0, 0.0], 1e-6, 1e-6);
        assert!(!full_improvement(&incumbent, &same, 0, &mut usize::MAX.clone()).unwrap());
        let within = evaluated(rows(), &[3e-6, 3e-6], 1e-6, 1e-6);
        assert!(!full_improvement(&incumbent, &within, 0, &mut usize::MAX.clone()).unwrap());
        let ruined = evaluated(rows(), &[f64::NEG_INFINITY, 0.0], 0.0, 0.0);
        let rescued = evaluated(rows(), &[-1.0, 0.0], 0.0, 0.0);
        assert!(full_improvement(&ruined, &rescued, 0, &mut usize::MAX.clone()).unwrap());
        assert!(!full_improvement(&rescued, &ruined, 0, &mut usize::MAX.clone()).unwrap());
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
