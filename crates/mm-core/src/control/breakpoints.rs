//! Exact quantity breakpoints of the live joint search (R4 final A3
//! "精确数量断点枚举"; #407 A3).
//!
//! At a fixed price (and, for a pair, a fixed other leg), a plan's
//!
//!   B(q) = j + Σ_j w_j(q) V_j − Q(a0) − ε(q),   ε = ‖w − w_0‖₁ E_V/2 + other,
//!
//! is a function of its lots q only through the staged law S_q and the
//! released rows its states project on. The stage (`pipeline::StageCut::
//! stage`) carries q only as the size of the plan's own command and of the
//! generation it installs (the pending or held replacement's lots, the
//! installed order's remaining): the shared FIFO/phase belief, the
//! immediate answer law (by command kind), the installation's queue ahead
//! (the displayed level), the request reward (one per Send) and the
//! probability error do not read it. So S_q is S_{q0} with that size set
//! to q (`resized`), state by state in the same order, and a state's
//! features move only on the axes that are that size, by exactly q
//! (checked per state, `same_rows`), its class not at all. On the lots
//! interval where every resized state stays in the released leaf box it
//! projects on at q0, w(q) = w(q0) term by term and in the same summation
//! order, j and the probability error are unchanged, and so B(q) = B(q0)
//! exactly, bit for bit: B is constant (affine with slope zero) there, the
//! interval's ends are the breakpoints (leaf boundaries, the legal size
//! bounds of the level), and the points inside need no evaluation. The
//! lots-invariance of the stage is not inferred from the code alone: the
//! interval's far ends are staged and must equal the resized law exactly
//! (`same_law`), else the interval is not proven and the plan's lots are
//! enumerated one by one (§6.1: direct enumeration is the reference).
//!
//! Invariant (review against it whenever the stage or the features
//! change; `select::tests::a_staged_law_is_its_resized_law_at_every_lots`
//! checks it at every lots, interior points included). The stage reads
//! a plan's lots in exactly these places, each a copy:
//! - `pipeline::plan_intents`: a Post's lots become its
//!   `RequestedOrder.lots`; an Amend's become `RequestedOrder.lots =
//!   total_lots − filled`, where `decide::core_plan` set total_lots =
//!   lots + filled (so the copy is the lots; a saturated remainder is not,
//!   its feature is not the lots and `same_rows` returns None: lot by lot);
//! - `joint_fill::State::apply_change` (Send, held intents, Resolve of the
//!   installation): `RequestedOrder.lots` is carried as is and becomes the
//!   installed `Order.remaining`.
//! Nothing else at the stage reads it: the `StageCut` FIFO/phase belief,
//! `pipeline::immediate_answers` (the answer law by command kind),
//! `market_events::installation` (ahead = the displayed level),
//! `pipeline::track_own_levels` (the cut's book), the request reward (one
//! per Send), the probability error. The two size features are identity
//! functions of those copies: `generator::features` sets
//! `axis::REMAINING = order.remaining as f64` and
//! `axis::REPLACEMENT_LOTS = replacement.lots as f64`. A new read of the
//! lots, or a size feature that is not the lots itself, breaks the proof:
//! the per-state axis check and the far-end confirmation catch it at the
//! points they see, the invariant covers the rest.
//!
//! Legality is not part of the proof: every lots is still checked for the
//! venue, mandate, quota, support and quote gate where it is visited; only
//! a legal plan inside a proven interval is passed over, counted as proven.
//! The choice is unchanged: B ties go to the earlier visited plan
//! (`decide::choose_by_advantage`), and a passed-over plan is always
//! visited after the plan whose interval holds it, whatever the search
//! order (`reference::CandidateDomain::for_each_from`).

use super::inventory::SolverWork;
use super::kernel::generator::{ClassKey, FEATURES, ModelState, features};
use super::pipeline::Staged;
use super::publication::ReleasedTable;
use super::reference::RelativeCommand;
use crate::Result;
use crate::joint::control::OrderKey;
use std::collections::BTreeMap;

/// Where one side's quantity of a plan lives in a staged state: the Core
/// command's identity and the order key of the generation it installs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sized {
    pub side: usize,
    pub command: u64,
    pub key: OrderKey,
}

/// The state with the plan's size on `sized.side` set to `lots`: the
/// command in flight or held, and the installed generation.
pub(crate) fn resized(state: &ModelState, sized: Sized, lots: u64) -> ModelState {
    let mut out = *state;
    let core = &mut out.core;
    if let Some(command) = core.pending[sized.side].as_mut().filter(|command| command.id == sized.command)
        && let Some(requested) = command.replacement.as_mut()
    {
        requested.lots = lots;
    }
    if let Some(held) = core.deferred[sized.side].as_mut().filter(|held| held.command.id == sized.command)
        && let Some(requested) = held.command.replacement.as_mut()
    {
        requested.lots = lots;
    }
    if let Some(order) = core.orders[sized.side].as_mut().filter(|order| order.key == sized.key) {
        order.remaining = lots;
    }
    out
}

/// The integer lots q with `lower ≤ q < upper` on one leaf axis.
fn axis_interval(lower: Option<f64>, upper: Option<f64>) -> Option<(u64, u64)> {
    let least = match lower {
        Some(lower) if lower > 0.0 => {
            let least = lower.ceil();
            if !(least < (1u64 << 53) as f64) {
                return None;
            }
            least as u64
        }
        Some(lower) if lower.is_nan() => return None,
        _ => 0,
    };
    let most = match upper {
        Some(upper) if upper <= 0.0 || upper.is_nan() => return None,
        Some(upper) => {
            let most = upper.ceil() - 1.0;
            if most < (1u64 << 53) as f64 { most as u64 } else { u64::MAX }
        }
        None => u64::MAX,
    };
    (least <= most).then_some((least, most))
}

/// The lots interval inside `[least, most]` around `lots` on which every
/// state of every law in `laws` (one per inventory of the support),
/// resized, projects on the released row it projects on now (module doc).
/// None when a state's projection is not proven to move only through its
/// size axes (an axis that is not the size itself, a class that changes,
/// a state outside the rows). Work: one unit per state.
pub(crate) fn same_rows(
    table: &ReleasedTable, laws: &[Staged], sized: Sized, lots: u64, least: u64, most: u64, work: &mut dyn SolverWork,
) -> Result<Option<(u64, u64)>> {
    if !(least <= lots && lots <= most) {
        return Ok(None);
    }
    let Some(probe) = lots.checked_add(1) else { return Ok(None) };
    let (mut low, mut high) = (least, most);
    for law in laws {
        work.charge(law.states.len())?;
        for (state, _) in &law.states {
            let moved = resized(state, sized, probe);
            if ClassKey::of(&moved) != ClassKey::of(state) {
                return Ok(None);
            }
            let (at, next) = (features(state, table.tick_atoms)?, features(&moved, table.tick_atoms)?);
            let Some(row) = table.project(state)? else { return Ok(None) };
            let leaf = &table.leaves[row];
            for axis in 0..FEATURES {
                if at[axis] == next[axis] {
                    continue;
                }
                // A size axis: the feature is the lots themselves.
                if at[axis] != lots as f64 || next[axis] != probe as f64 {
                    return Ok(None);
                }
                let Some((axis_low, axis_high)) = axis_interval(leaf.lower[axis], leaf.upper[axis]) else { return Ok(None) };
                if !(axis_low <= lots && lots <= axis_high) {
                    return Ok(None);
                }
                low = low.max(axis_low);
                high = high.min(axis_high);
            }
        }
    }
    Ok(Some((low, high)))
}

/// Whether `staged` (the plan staged at `lots`) is `reference` (the plan
/// staged at another size) resized to `lots`, exactly: the same states in
/// the same order with bit-equal masses, the same request reward and
/// probability error.
pub(crate) fn same_law(staged: &[Staged], reference: &[Staged], sized: Sized, lots: u64) -> bool {
    staged.len() == reference.len() && staged.iter().zip(reference).all(|(staged, reference)| {
        staged.immediate == reference.immediate
            && staged.error.to_bits() == reference.error.to_bits()
            && staged.states.len() == reference.states.len()
            && staged.states.iter().zip(&reference.states).all(|((state, mass), (other, other_mass))| {
                *state == resized(other, sized, lots) && mass.to_bits() == other_mass.to_bits()
            })
    })
}

/// A plan's shape on `side` (its lots there set to zero) and those lots;
/// None when the side has no sized command in the plan.
pub(crate) fn shape(plan: &[RelativeCommand], side: usize) -> Option<(Vec<RelativeCommand>, u64)> {
    let mut lots = None;
    let shape = plan.iter().map(|&command| match command {
        RelativeCommand::Post { side: own, improve_ticks, lots: size } if own == side => {
            lots = Some(size);
            RelativeCommand::Post { side, improve_ticks, lots: 0 }
        }
        RelativeCommand::Amend { side: own, improve_ticks, lots: size } if own == side => {
            lots = Some(size);
            RelativeCommand::Amend { side, improve_ticks, lots: 0 }
        }
        other => other,
    }).collect();
    Some((shape, lots?))
}

/// The plan with its lots on `side` set to `lots`.
pub(crate) fn with_lots(plan: &[RelativeCommand], side: usize, lots: u64) -> Vec<RelativeCommand> {
    plan.iter().map(|&command| match command {
        RelativeCommand::Post { side: own, improve_ticks, .. } if own == side => RelativeCommand::Post { side, improve_ticks, lots },
        RelativeCommand::Amend { side: own, improve_ticks, .. } if own == side => RelativeCommand::Amend { side, improve_ticks, lots },
        other => other,
    }).collect()
}

/// The proven intervals of one search: per side and plan shape, the lots
/// intervals whose B equals that of a plan already valued.
#[derive(Default)]
pub(crate) struct QuantityRegions {
    regions: BTreeMap<(usize, Vec<RelativeCommand>), Vec<(u64, u64)>>,
}

impl QuantityRegions {
    /// Whether `plan` lies in an interval proven on one of its sides.
    pub(crate) fn covers(&self, plan: &[RelativeCommand]) -> bool {
        (0..2).any(|side| shape(plan, side).is_some_and(|(shape, lots)| {
            self.regions.get(&(side, shape))
                .is_some_and(|intervals| intervals.iter().any(|&(low, high)| low <= lots && lots <= high))
        }))
    }

    /// Record a proven interval of `plan` on `side`, admitted against
    /// `work` before it is retained. An interval of one lots proves nothing
    /// beyond the plan itself and is not kept.
    pub(crate) fn record(&mut self, plan: &[RelativeCommand], side: usize, interval: (u64, u64), work: &mut dyn SolverWork) -> Result<()> {
        let Some((shape, _)) = shape(plan, side) else { return Ok(()) };
        if interval.0 >= interval.1 {
            return Ok(());
        }
        let bytes = std::mem::size_of::<(u64, u64)>() + std::mem::size_of::<((usize, Vec<RelativeCommand>), Vec<(u64, u64)>)>()
            + shape.len() * std::mem::size_of::<RelativeCommand>();
        work.reserve(bytes)?;
        let intervals = self.regions.entry((side, shape)).or_default();
        intervals.try_reserve(1)
            .map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: quantity breakpoints"))?;
        intervals.push(interval);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaf_axis_bounds_are_integer_lots() {
        assert_eq!(axis_interval(None, None), Some((0, u64::MAX)));
        assert_eq!(axis_interval(Some(3.5), Some(7.0)), Some((4, 6)));
        assert_eq!(axis_interval(Some(3.0), Some(7.5)), Some((3, 7)));
        assert_eq!(axis_interval(Some(-1.0), Some(0.5)), Some((0, 0)));
        assert_eq!(axis_interval(Some(4.0), Some(4.0)), None);
    }

    #[test]
    fn shapes_set_one_side_free() {
        let pair = [
            RelativeCommand::Post { side: 0, improve_ticks: 1, lots: 3 },
            RelativeCommand::Amend { side: 1, improve_ticks: 0, lots: 2 },
        ];
        let (bid, lots) = shape(&pair, 0).unwrap();
        assert_eq!(lots, 3);
        assert_eq!(bid[0], RelativeCommand::Post { side: 0, improve_ticks: 1, lots: 0 });
        assert_eq!(bid[1], pair[1]);
        assert_eq!(with_lots(&pair, 1, 5)[1], RelativeCommand::Amend { side: 1, improve_ticks: 0, lots: 5 });
        assert!(shape(&[RelativeCommand::Cancel { side: 0 }], 0).is_none());
        let mut regions = QuantityRegions::default();
        regions.record(&pair, 0, (2, 5), &mut usize::MAX.clone()).unwrap();
        assert!(regions.covers(&with_lots(&pair, 0, 4)));
        assert!(!regions.covers(&with_lots(&pair, 0, 6)));
        // Another ask leg is another shape.
        assert!(!regions.covers(&with_lots(&with_lots(&pair, 1, 1), 0, 4)));
    }
}
