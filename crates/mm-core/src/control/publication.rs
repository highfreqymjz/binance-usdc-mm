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
//! time. Otherwise π is kept.

use super::interval::Interval;
use super::inventory::SolverWork;
use super::kernel::generator::{
    EventLaw, JointMark, JointRows, ModelState, Observable, Projection, ReactivePolicy, Representatives,
    RowEconomics, RowStatus, build_rows, mark_successor,
};
use super::kernel::joint_fill::Change;
use super::reference::{DecisionKey, Domain, ReferencePolicy, RelativeCommand, for_each_candidate, materialize};
use super::release::{AfterCutoff, DisposalPolicy, Switch, funding_jump, settle_until_flat, settled};
use super::reward::OperatingConstraints;
use super::value::{
    CalendarJump, CenteredValues, NodeValue, Segment, TailRule, calendar_jump, evaluate, improvement_residual,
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
#[derive(Clone, Copy, Debug)]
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
    pub domain: Domain,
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
            anchor: 0,
            nodes: vec![NodeValue {
                seconds: 0.0, values: self.values.clone(), span_error: self.span_error, rule: TailRule::Direct,
            }],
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
}

/// One value read: Σ_j w_j V_j and the weights (for the action
/// difference error), with the span bound of the values read.
#[derive(Clone, Debug)]
pub(crate) struct ValueRead {
    pub value: f64,
    pub weights: Vec<(usize, f64)>,
    pub span_error: f64,
    /// Span of the values over the available rows at the nodes read: a
    /// mass e of the state law that is not resolved moves the read by at
    /// most e times it.
    pub span: f64,
}

impl PublishedValue {
    /// The published table: what decisions read and the WAL records.
    pub(crate) fn table(
        &self, tick_atoms: i64, constraints: &super::reward::OperatingConstraints,
        condition_partition: &super::condition::ConditionPartition,
    ) -> Result<ReleasedTable> {
        let bound = |value: f64| value.is_finite().then_some(value);
        let table = ReleasedTable {
            tick_atoms,
            constraints: constraints.clone(),
            operating_end_ns: self.operating_end_ns,
            improvements: self.improvements,
            condition_partition: condition_partition.clone(),
            reference: self.bands.first()
                .map(|band| band.policy.decisions.iter().map(|(key, plan)| (*key, plan.clone())).collect())
                .unwrap_or_default(),
            leaves: self.representatives.leaves.iter().map(|leaf| ReleasedLeaf {
                class: leaf.class,
                lower: leaf.lower.iter().map(|value| bound(*value)).collect(),
                upper: leaf.upper.iter().map(|value| bound(*value)).collect(),
            }).collect(),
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
            }).collect(),
        };
        table.validate()?;
        Ok(table)
    }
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
    /// The proved reference policy in force from the release's start (its
    /// first band): where the next release of the same model starts
    /// (`ReleaseInputs::reference`). Decision keys in relative ticks.
    pub(crate) reference: Vec<(super::reference::DecisionKey, Vec<super::reference::RelativeCommand>)>,
    /// The market condition leaves the release valued on (§4 residual
    /// refinement): decision keys and class keys name these leaves, and
    /// every decision reading the table projects onto them.
    pub(crate) condition_partition: super::condition::ConditionPartition,
    pub(crate) leaves: Vec<ReleasedLeaf>,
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
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleasedNode {
    pub seconds: f64,
    pub values: Vec<f64>,
    pub span_error: f64,
}

impl ReleasedTable {
    /// The reference the next release of the same model starts from.
    pub(crate) fn reference_policy(&self) -> super::reference::ReferencePolicy {
        super::reference::ReferencePolicy {
            tick_atoms: self.tick_atoms,
            decisions: self.reference.iter().cloned().collect(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        let channels = self.condition_partition.boxes.first().map_or(0, |leaf| leaf.lower.len());
        self.condition_partition.validate(channels)?;
        use super::kernel::generator::FEATURES;
        let n = self.leaves.len();
        self.constraints.validate()?;
        if self.tick_atoms <= 0 || n == 0 || self.pieces.is_empty()
            || self.leaves.iter().any(|leaf| leaf.lower.len() != FEATURES || leaf.upper.len() != FEATURES
                || leaf.lower.iter().chain(&leaf.upper).flatten().any(|bound| !bound.is_finite()))
            || self.pieces.first().map(|piece| piece.end_ns) != Some(self.operating_end_ns)
            || self.pieces.windows(2).any(|pair| pair[1].end_ns != pair[0].start_ns)
        {
            return Err("invalid released value table".into());
        }
        for piece in &self.pieces {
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
        let mut found = self.leaves.iter().enumerate().filter(|(_, leaf)| {
            leaf.class == class && (0..point.len()).all(|axis| {
                leaf.lower[axis].is_none_or(|lower| lower <= point[axis])
                    && leaf.upper[axis].is_none_or(|upper| point[axis] < upper)
            })
        }).map(|(index, _)| index);
        let leaf = found.next();
        if found.next().is_some() {
            return Err("released leaves overlap".into());
        }
        Ok(leaf)
    }

    /// The value of a state law at `at_ns`: each state projected on its
    /// row, the piece holding `at_ns`, linear interpolation between its
    /// neighbouring nodes. A state outside the rows, or on an unavailable
    /// row, has no value (Unknown).
    pub(crate) fn read(&self, states: &[(ModelState, f64)], at_ns: u64) -> Result<ValueRead> {
        let piece = self.pieces.iter().find(|piece| (piece.start_ns..piece.end_ns).contains(&at_ns))
            .ok_or("Unknown: the release does not cover this time")?;
        let total: f64 = states.iter().map(|(_, mass)| mass).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("value read needs a positive state law".into());
        }
        let mut law: BTreeMap<usize, f64> = BTreeMap::new();
        for (state, mass) in states {
            let row = self.project(state)?.ok_or("Unknown: a decision state lies outside the released rows")?;
            if !piece.available[row] {
                return Err(format!("Unknown: value of row {row} is unavailable"));
            }
            *law.entry(row).or_insert(0.0) += mass / total;
        }
        let normalized: f64 = law.values().sum();
        let weights: Vec<(usize, f64)> = law.into_iter().map(|(row, w)| (row, w / normalized)).collect();
        let at = |node: &ReleasedNode| weights.iter().map(|&(row, w)| w * node.values[row]).sum::<f64>();
        let remaining = (piece.end_ns - at_ns) as f64 / 1e9;
        let nodes = &piece.nodes;
        let upper = nodes.iter().position(|node| node.seconds >= remaining).ok_or("release node grid does not reach this time")?;
        let rounding = |value: f64| 4.0 * EPS * (weights.len() as f64 + 1.0) * value.abs();
        let (value, span_error) = if upper == 0 || nodes[upper].seconds == remaining {
            let value = at(&nodes[upper]);
            (value, nodes[upper].span_error + rounding(value))
        } else {
            let lower = upper - 1;
            let fraction = (remaining - nodes[lower].seconds) / (nodes[upper].seconds - nodes[lower].seconds);
            let (a, b) = (at(&nodes[lower]), at(&nodes[upper]));
            let value = a + fraction * (b - a);
            let error = nodes[lower].span_error.max(nodes[upper].span_error) + piece.interpolation_error
                + rounding(a) + rounding(b);
            (value, error)
        };
        let node_span = |node: &ReleasedNode| {
            let (low, high) = node.values.iter().zip(&piece.available).filter(|(_, available)| **available)
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), (value, _)| (low.min(*value), high.max(*value)));
            if low <= high { high - low } else { 0.0 }
        };
        let span = node_span(&nodes[upper]).max(node_span(&nodes[upper.saturating_sub(1)]));
        Ok(ValueRead { value, weights, span_error, span })
    }
}

fn reward_half(rows: &JointRows, available: &[bool]) -> f64 {
    (0..rows.len()).filter(|&i| available[i] && rows.status[i] == RowStatus::Built)
        .map(|i| rows.reward[i].width() / 2.0).filter(|w| w.is_finite()).fold(0.0, f64::max)
}

fn points(representatives: &Representatives) -> Vec<Vec<(ModelState, f64)>> {
    representatives.leaves.iter().map(|leaf| leaf.points()).collect()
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
    let mut pieces = Vec::new();
    let mut piece_end = end_ns;
    let mut index = 0;
    loop {
        // Settlements at the piece's end apply before (in backward time) it.
        while index < boundaries.len() && boundaries[index].at_ns == piece_end {
            let settlement = boundaries[index];
            if !settlement.rate.contains(settlement.point_rate) {
                return Err("Funding mean rate outside its support".into());
            }
            // The model jumps by the cash at the conditional mean rate; the
            // cash over the rate support is the enclosure: twice the largest
            // distance of a support end from the point.
            let (reward, successors) = funding_jump(&rows_points, contract, Interval::point(settlement.point_rate), constraints)?;
            let (support, _) = funding_jump(&rows_points, contract, settlement.rate, constraints)?;
            let (reward, rounding) = midpoint_jump(&reward);
            let width = reward.iter().zip(&support).filter(|(point, _)| point.lower.is_finite())
                .map(|(point, support)| 2.0 * (support.upper - point.lower).max(point.lower - support.lower))
                .fold(rounding, f64::max);
            let departure = (0..rows.len()).filter(|&i| terminal.available[i])
                .map(|i| -rows.diagonal[i]).fold(0.0_f64, f64::max);
            let largest = support.iter().filter(|cash| cash.lower.is_finite())
                .map(|cash| cash.lower.abs().max(cash.upper.abs())).fold(0.0_f64, f64::max);
            let timing = departure * settlement.window_ns as f64 / 1e9 * 2.0 * largest;
            let width = width + timing;
            let after = terminal.centered();
            let jumped = calendar_jump(&after, 0, &CalendarJump { reward: &reward, successors: &successors })?;
            terminal = Terminal {
                values: jumped.values, available: jumped.available, span_error: jumped.span_error,
                enclosure: terminal.enclosure + width,
            };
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
            let values = evaluate(&Segment {
                rows, terminal: &terminal.values, terminal_span_error: terminal.span_error,
                terminal_available: Some(&terminal.available), nodes: &nodes, budget, laziness: 1.0,
            }, work)?;
            let last = values.nodes.len() - 1;
            let next = Terminal::of_node(&values, last, enclosure);
            if let Some(interpolation) = interpolation_budget {
                let finite: Vec<f64> = terminal.values.iter().zip(&values.available)
                    .map(|(value, available)| if *available { *value } else { 0.0 }).collect();
                let spacing = values.nodes.windows(2).map(|pair| pair[1].seconds - pair[0].seconds).fold(0.0, f64::max);
                let error = interpolation_span_error(rows, &finite, spacing, &values.available)?;
                debug_assert!(error <= interpolation * (1.0 + 1e-9) || spacing == seconds);
                pieces.push(PublishedPiece { start_ns: piece_start, end_ns: piece_end, values, interpolation_error: error, enclosure });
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

/// Steps 2–4: the disposal rows from the switched points of `ordinary`,
/// G at T_g, then back to T.
fn disposal(inputs: &ReleaseInputs<'_>, ordinary: &Representatives, budget: f64, work: &mut dyn SolverWork) -> Result<Disposal> {
    let constraints = inputs.economics.constraints;
    let tick = inputs.economics.tick_atoms;
    let switch = Switch::new(ordinary, &DisposalPolicy, constraints, work)?;
    let mut representatives = Representatives::default();
    switch.add_points(&mut representatives, tick)?;
    let rows = build_rows(&mut representatives, inputs.law, &DisposalPolicy, inputs.disposal_economics, None, work)?;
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
    let switch = Switch::new(ordinary, &DisposalPolicy, inputs.economics.constraints, work)?;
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
    Ok(Evaluated { representatives, bands, pieces })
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

/// π' of one band: the legal plan of largest flux-weighted Q per
/// observation, read at the band's start node. A plan is compared only
/// where it is legal and its successor has a value at every occurrence of
/// the observation; the current plan is kept unless another exceeds it by
/// more than the error of the difference. Candidate successors outside the
/// rows are returned (with their flux) for the representation to take in
/// before any comparison: the rows are extended on demand, never valued
/// by a guess.
fn improved(
    inputs: &ReleaseInputs<'_>, band: usize, evaluated: &Evaluated, work: &mut dyn SolverWork,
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
    // Per observation: per plan, (Σ flux·Q, Σ flux·error, occurrences).
    let mut scores: BTreeMap<DecisionKey, BTreeMap<Vec<RelativeCommand>, (f64, f64, usize)>> = BTreeMap::new();
    let mut occurrences: BTreeMap<DecisionKey, usize> = BTreeMap::new();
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
                    let recorder = Recorder(RefCell::new(None));
                    mark_successor(state, mark, &recorder, economics)?;
                    let Some(observed) = recorder.0.into_inner() else { continue };
                    if observed.economic_bbo_atoms.is_none() {
                        continue;
                    }
                    let key = DecisionKey::of(&observed, tick)?;
                    *occurrences.entry(key).or_insert(0) += 1;
                    let entry = scores.entry(key).or_default();
                    // An observation of the model state carries no displayed
                    // level behind the best but its own order's: a reaction
                    // there has no depth law (`Domain::behind_ticks`).
                    let domain = Domain { behind_ticks: [0; 2], ..inputs.domain };
                    for_each_candidate(&observed, &domain, tick, work, &mut |plan, _| {
                        let Ok(changes) = materialize(&observed, plan, tick) else { return Ok(()) };
                        let (q, error) = match score_reaction(state, mark, changes, evaluated, values, node, span_error, economics)? {
                            Reaction::Value(q, error) => (q, error),
                            Reaction::Outside(successor) => {
                                outside.push((successor, flux));
                                return Ok(());
                            }
                            Reaction::Unavailable => return Ok(()),
                        };
                        let slot = entry.entry(plan.to_vec()).or_insert((0.0, 0.0, 0));
                        slot.0 += flux * q;
                        slot.1 += flux * error;
                        slot.2 += 1;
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
    for (key, plans) in scores {
        let count = occurrences[&key];
        let complete: Vec<(&Vec<RelativeCommand>, &(f64, f64, usize))> =
            plans.iter().filter(|(_, (_, _, seen))| *seen == count).collect();
        let present = current.decisions.get(&key).cloned().unwrap_or_default();
        let Some(&(_, &(base, base_error, _))) = complete.iter().find(|(plan, _)| **plan == present) else { continue };
        let best = complete.iter().copied()
            .filter(|(_, (q, error, _))| q - error > base + base_error)
            .max_by(|a, b| (a.1.0 - a.1.1).total_cmp(&(b.1.0 - b.1.1)));
        if let Some((plan, _)) = best {
            if plan.is_empty() {
                next.decisions.remove(&key);
            } else {
                next.decisions.insert(key, plan.clone());
            }
        }
    }
    Ok((next, outside))
}

enum Reaction {
    Value(f64, f64),
    /// The successor lies in no row yet.
    Outside(ModelState),
    Unavailable,
}

/// score(requests and reaction reward) + V(successor) at `node`, with the
/// error of the read.
#[allow(clippy::too_many_arguments)]
fn score_reaction(
    state: &ModelState, mark: &JointMark, changes: Vec<Change>, evaluated: &Evaluated, values: &CenteredValues,
    node: usize, span_error: f64, economics: &RowEconomics<'_>,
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
    let scored = economics.constraints.score(&reward)?;
    Ok(Reaction::Value(scored.midpoint() + values.nodes[node].values[row], scored.width() / 2.0 + span_error / 2.0))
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
    let mut representatives = Representatives::default();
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
        let reusable = disposal_in.filter(|disposal| {
            Switch::new(&representatives, &DisposalPolicy, inputs.economics.constraints, &mut usize::MAX.clone())
                .and_then(|switch| switch.successors(&disposal.representatives, tick)).is_ok()
        });
        let disposal = match reusable {
            Some(disposal) => disposal.clone(),
            None => disposal(inputs, &representatives, disposal_budget, work)?,
        };
        let evaluated = ordinary_values(inputs, representatives, bands, &disposal, tail_budget, interpolation_budget, work)?;
        Ok((disposal, evaluated))
    };
    let (mut disposal, mut evaluated) = evaluate_bands(representatives, &ranges, None, work)?;
    let mut improvements = 0;
    // Bands not improvable on the current representation.
    let mut settled_bands = vec![false; ranges.len()];
    loop {
        let Some(band) = settled_bands.iter().position(|settled| !settled) else { break };
        let (proposal, outside) = match improved(inputs, band, &evaluated, work) {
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
            settled_bands = vec![false; ranges.len()];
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
            let Some(split) = improvement_split(&evaluated, band, &proposed_representatives, &proposed_rows, work)? else {
                return Ok(None);
            };
            let (start, end, policy) = ranges[band].clone();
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
    })
}


#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::control::kernel::generator::{PredictedEvent, tests::{base, economics}};
    use crate::control::kernel::joint_fill::{CommandKind, Effect, Order, tests::test_contract};
    use crate::control::reward::MakerFee;
    use crate::joint::control::OrderKey;

    pub(crate) struct Law(Box<dyn Fn(&ModelState) -> Vec<PredictedEvent>>);
    impl EventLaw for Law {
        fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, _: &mut dyn SolverWork) -> Result<()> {
            out.extend((self.0)(state));
            Ok(())
        }
    }

    fn event(rate: f64, changes: Vec<Change>) -> PredictedEvent {
        PredictedEvent { rate, marks: vec![JointMark { probability: 1.0, changes, condition: 0, phase: None, observed: true }] }
    }

    /// Own orders fill at `fill` per second (whole remaining, at their
    /// price); commands resolve at 10/s (Post installs at the front,
    /// Cancel removes, Reduce sweeps at the touch); with `ticks`, an
    /// observed public message that changes nothing arrives at 1/s.
    pub(crate) fn law(fill: f64, ticks: bool) -> Law {
        Law(Box::new(move |state: &ModelState| {
            let core = &state.core;
            let mut out = Vec::new();
            if ticks {
                out.push(event(1.0, Vec::new()));
            }
            for side in 0..2 {
                if let Some(order) = core.orders[side] {
                    // Served with nothing ahead and reported at once.
                    out.push(event(fill, vec![
                        Change::Serve { side, price_ticks: order.price_ticks, lots: order.remaining + order.ahead },
                        Change::Report { side },
                    ]));
                }
                if let Some(command) = core.pending[side] {
                    let change = match command.kind {
                        CommandKind::Post => {
                            let requested = command.replacement.unwrap();
                            Change::Resolve { side, command: command.id, effect: Effect::Replace(Order {
                                key: command.key, price_ticks: requested.price_ticks, ahead: 0, remaining: requested.lots,
                            }) }
                        }
                        CommandKind::Cancel => Change::Resolve { side, command: command.id, effect: Effect::Cancel },
                        CommandKind::Reduce => Change::Reduction {
                            side, command: command.id, filled_lots: command.replacement.unwrap().lots, cost_ticks: 0.0,
                        },
                        // An amendment of an order no longer working is rejected.
                        CommandKind::Amend { previous_generation } if core.orders[side]
                            .is_none_or(|order| order.key.generation != previous_generation) =>
                        {
                            Change::Resolve { side, command: command.id, effect: Effect::Reject }
                        }
                        CommandKind::Amend { .. } => {
                            let requested = command.replacement.unwrap();
                            Change::Resolve { side, command: command.id, effect: Effect::Replace(Order {
                                key: command.key, price_ticks: requested.price_ticks, ahead: 0, remaining: requested.lots,
                            }) }
                        }
                    };
                    out.push(event(10.0, vec![change]));
                }
            }
            out
        }))
    }

    fn inputs<'a>(
        law: &'a Law, economics: &'a RowEconomics<'a>, disposal: &'a RowEconomics<'a>, exposure: &'a [(ModelState, f64)],
        domain: Domain, funding: &'a [FundingSettlement],
    ) -> ReleaseInputs<'a> {
        ReleaseInputs {
            law, economics, disposal_economics: disposal, contract: economics.pricing.contract, exposure,
            now_ns: 0, operating_end_ns: 20_000_000_000, cutoff_ns: 20_000_000_000, funding, after_cutoff: None,
            budget: 1e-3, domain, reference: ReferencePolicy::default(),
        }
    }

    /// The table as the WAL carries it: through its JSON and back.
    fn journaled(published: &PublishedValue) -> ReleasedTable {
        let json = serde_json::to_string(&published.table(1, &crate::control::reward::OperatingConstraints { running_risk: 0.5, resources: vec![0.25, 0.0] }, &crate::control::condition::ConditionPartition::coarse(1)).unwrap()).unwrap();
        let table: ReleasedTable = serde_json::from_str(&json).unwrap();
        table.validate().unwrap();
        table
    }

    pub(crate) fn disposal_economics(contract: &crate::contracts::Contract) -> RowEconomics<'static> {
        let mut disposal = economics(contract, &crate::control::reward::OperatingConstraints { running_risk: 0.5, resources: vec![0.25, 0.0] });
        disposal.pricing.taker_fee = Some(MakerFee::taker(contract, 1_000_000).unwrap());
        disposal
    }

    /// A working bid (A) fills at λ into a long position with no order
    /// (B, no further event before T). With Keep:
    ///   V_A(s) − V_B(s) = e^{−λs}(G_A − G_B) + (b_A − b_B)(1 − e^{−λs})/λ,
    /// G the switch terminal at T. The published read meets it within its
    /// span error at grid nodes and between them.
    #[test]
    fn published_values_follow_the_ordinary_chain_and_the_switch_terminal() {
        let contract = test_contract();
        let constraints = crate::control::reward::OperatingConstraints { running_risk: 0.5, resources: vec![0.25, 0.0] };
        let ordinary = economics(&contract, &constraints);
        let disposal = disposal_economics(&contract);
        let lambda = 0.3;
        let law = law(lambda, false);
        let mut a = base();
        a.core.orders[0] = Some(Order { key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 1 });
        let exposure = [(a, 1.0)];
        let domain = Domain { quote_sides: [false; 2], maximum_inventory_lots: 1, behind_ticks: [0; 2] };
        let release_inputs = inputs(&law, &ordinary, &disposal, &exposure, domain, &[]);
        let published = build(&release_inputs, &mut usize::MAX.clone()).unwrap();
        assert_eq!(published.improvements, 0);
        assert_eq!(published.pieces.len(), 1);
        assert_eq!(published.bands.len(), 1);
        let rows = &published.bands[0].rows;
        assert_eq!(rows.len(), 2);
        let (row_a, row_b) = (0, 1);
        assert_eq!(rows.diagonal, vec![-lambda, 0.0]);
        // The switch terminal of the same representation.
        let disposal_values = super::disposal(&release_inputs, &published.representatives, 1e-3 / 4.0, &mut usize::MAX.clone()).unwrap();
        let (terminal, _, _) = switch_terminal(&release_inputs, &published.representatives, &disposal_values, &mut usize::MAX.clone()).unwrap();
        assert!(terminal.available.iter().all(|&available| available));
        let g = terminal.values[row_a] - terminal.values[row_b];
        let b = rows.reward[row_a].midpoint() - rows.reward[row_b].midpoint();
        let table = journaled(&published);
        let mut b_state = a;
        b_state.core.orders[0] = None;
        b_state.core.inventory = 1;
        for at_ns in [0u64, 1_234_567_891, 10_000_000_000, 19_999_999_999] {
            let s = (20_000_000_000 - at_ns) as f64 / 1e9;
            let exact = (-lambda * s).exp() * g + b * (1.0 - (-lambda * s).exp()) / lambda;
            let read_a = table.read(&[(a, 1.0)], at_ns).unwrap();
            let read_b = table.read(&[(b_state, 1.0)], at_ns).unwrap();
            let gap = read_a.value - read_b.value;
            let bound = read_a.span_error + terminal.span_error.max(0.0) + rows.reward[row_a].width() * s + 1e-9;
            assert!((gap - exact).abs() <= bound, "{at_ns}: {gap} {exact} {bound}");
        }
        assert!(table.read(&[(a, 1.0)], 20_000_000_000).unwrap_err().starts_with("Unknown"));
    }

    /// From flat with frequent fills and observed public messages, a
    /// two-sided round trip earns the spread less fees and requests: the
    /// improvement is proved and posts at the flat observation.
    #[test]
    fn proved_improvement_posts_where_the_round_trip_pays() {
        let contract = test_contract();
        let constraints = crate::control::reward::OperatingConstraints { running_risk: 0.5, resources: vec![0.25, 0.0] };
        let ordinary = economics(&contract, &constraints);
        let disposal = disposal_economics(&contract);
        let law = law(5.0, true);
        let exposure = [(base(), 1.0)];
        let domain = Domain { quote_sides: [true; 2], maximum_inventory_lots: 1, behind_ticks: [0; 2] };
        let release_inputs = inputs(&law, &ordinary, &disposal, &exposure, domain, &[]);
        let published = build(&release_inputs, &mut usize::MAX.clone()).unwrap();
        assert!(published.improvements >= 1, "{:?}", published.bands);
        let flat = Observable::of(&base());
        let key = DecisionKey::of(&flat, 1).unwrap();
        // The band at the cut posts; bands end where the proof stops,
        // before T where posting no longer pays.
        assert_eq!(published.bands[0].start_ns, 0);
        let plan = published.bands[0].policy.decisions.get(&key).expect("a decision at the flat observation");
        // Bands tile [now, T]; just before T no reaction pays its requests.
        assert!(published.bands.windows(2).all(|pair| pair[0].end_ns == pair[1].start_ns));
        assert_eq!(published.bands.last().unwrap().end_ns, 20_000_000_000);
        assert!(published.bands.last().unwrap().policy.decisions.is_empty());
        assert!(plan.iter().any(|command| matches!(command, RelativeCommand::Post { .. })), "{plan:?}");
    }

    /// A Funding settlement inside the horizon splits the ordinary rows
    /// into two pieces and adds −q·M·f to the long row before it.
    #[test]
    fn funding_settlements_split_the_pieces() {
        let contract = test_contract();
        let constraints = crate::control::reward::OperatingConstraints { running_risk: 0.5, resources: vec![0.25, 0.0] };
        let ordinary = economics(&contract, &constraints);
        let disposal = disposal_economics(&contract);
        let law = law(0.3, false);
        let mut long = base();
        long.core.inventory = 1;
        let mut flat_order = base();
        flat_order.core.orders[0] = Some(Order { key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 1 });
        let exposure = [(flat_order, 1.0), (long, 1.0)];
        let domain = Domain { quote_sides: [false; 2], maximum_inventory_lots: 1, behind_ticks: [0; 2] };
        let settlement = [FundingSettlement { at_ns: 8_000_000_000, window_ns: 0, rate: Interval::point(0.01), point_rate: 0.01 }];
        let with = build(&inputs(&law, &ordinary, &disposal, &exposure, domain, &settlement), &mut usize::MAX.clone()).unwrap();
        let without = build(&inputs(&law, &ordinary, &disposal, &exposure, domain, &[]), &mut usize::MAX.clone()).unwrap();
        assert_eq!(with.pieces.len(), 2);
        assert_eq!((with.pieces[0].start_ns, with.pieces[0].end_ns, with.pieces[1].end_ns), (8_000_000_000, 20_000_000_000, 8_000_000_000));
        // Before the settlement the long row pays M·f = 100 × 0.01 = 1.00
        // relative to the order row, which is long only after a fill.
        let at = 1_000_000_000;
        let (with, without) = (journaled(&with), journaled(&without));
        let gap = |table: &ReleasedTable| {
            table.read(&[(long, 1.0)], at).unwrap().value - table.read(&[(flat_order, 1.0)], at).unwrap().value
        };
        let filled_by_settlement = 1.0 - (-0.3f64 * 7.0).exp();
        let expected = -1.0 * (1.0 - filled_by_settlement);
        let bound: f64 = [&with, &without].iter().flat_map(|published| {
            [long, flat_order].map(|state| published.read(&[(state, 1.0)], at).unwrap().span_error)
        }).sum();
        assert!((gap(&with) - gap(&without) - expected).abs() <= bound, "{} {} {bound}", gap(&with) - gap(&without), expected);
    }
}
