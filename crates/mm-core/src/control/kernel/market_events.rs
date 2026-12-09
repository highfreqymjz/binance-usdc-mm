//! Production event law of the joint generator (final design §3; #407 A1
//! interface, inputs from #409 A6 and the installed model).
//!
//! At a model state with public condition leaf c it predicts:
//!
//! * the condition chain's trades (rate per channel, total quantity and
//!   successor leaf). The joint mark of a trade — service at the resting
//!   side's level and the BBO change of its event node — comes from the
//!   aligned trade shares of that exact total quantity. Per the
//!   maintainer's decision (2026-12-09) a share without an aligned quote is
//!   Unknown: an event with unresolved mass makes the row Unknown, never
//!   a renormalized or default mark;
//! * the condition's decay exits (not observed by the Trader);
//! * touch shifts: the empirical joint law of (Δbid, Δask) frames over the
//!   covered exposure. A side whose own order rests at its best cannot move
//!   away (the own lots stay displayed): those marks are structurally
//!   impossible there and their rate is removed, the rest keep theirs.
//!   Unresolved frames make the shift law Unknown;
//! * commands in flight: the finite-phase answer law of the operation at
//!   the side's phase (answer by outcome → resolution at the receipt,
//!   ageing → next phase, unobserved).
//!
//! Inputs the model state does not carry are Unknown where needed: the
//! displayed level behind the queue ahead (queue removal), the queue a new
//! generation joins (an applied Post/Amend), the report clock of an own
//! fill, and the forward law of the Official Mark for a state whose
//! capital reads it.

use super::generator::{EventLaw, JointMark, ModelState, PredictedEvent};
use super::joint_fill::{Change, CommandKind, Effect};
use super::phases::PhaseLaw;
use crate::Result;
use crate::control::inventory::SolverWork;
use crate::control::condition::ConditionRow;
use crate::joint::response::PriceResponse;

/// The empirical touch-shift law: frames per second and the joint marks
/// in ticks with their shares.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShiftLaw {
    pub rate: f64,
    pub marks: Vec<([i64; 2], f64)>,
}

impl ShiftLaw {
    /// From the published evidence; Unknown with unresolved frames, no
    /// exposure, or a change that is not a whole number of ticks.
    pub(crate) fn of(evidence: &crate::control::model::ExecutionEvidence, tick_atoms: i64) -> Result<Self> {
        if evidence.touch_shift_unresolved > 0 {
            return Err("Unknown: touch-shift frames without retained marks".into());
        }
        if !(evidence.touch_exposure_seconds.is_finite() && evidence.touch_exposure_seconds > 0.0) || tick_atoms <= 0 {
            return Err("Unknown: no covered touch exposure".into());
        }
        let frames: u64 = evidence.touch_shift_marks.iter().map(|(_, count)| count).sum();
        let mut marks = Vec::with_capacity(evidence.touch_shift_marks.len());
        for &([bid, ask], count) in &evidence.touch_shift_marks {
            if bid % tick_atoms != 0 || ask % tick_atoms != 0 || (bid == 0 && ask == 0) {
                return Err("touch-shift mark is not a nonzero whole-tick change".into());
            }
            marks.push(([bid / tick_atoms, ask / tick_atoms], count as f64 / frames as f64));
        }
        Ok(Self { rate: frames as f64 / evidence.touch_exposure_seconds, marks })
    }
}

/// The forward law of the Official Mark: its update clock and, at an
/// update, its basis to the economic BBO mid (final design §2–§3: the joint
/// mark carries M; M only enters margin, accounting and Funding). From the
/// published receipt pairs: the rate is the pairs over their covered
/// receipt intervals (the venue's discrete update clock read as an
/// exponential clock of the same mean: the declared clock approximation),
/// and each pair's closing basis 2M − (bid + ask) is one atom of an
/// empirical law of equal weight. A pair without its closing BBO leaves the
/// law Unknown, never a basis imputed from another receipt.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MarkUpdateLaw {
    pub rate: f64,
    /// Doubled basis in units of 10^-MARK_EXACT_SCALE price atoms, with
    /// its share.
    pub bases: Vec<(i128, f64)>,
}

impl MarkUpdateLaw {
    pub(crate) fn of(pairs: &[crate::control::mark_risk::MarkReceiptPair]) -> Result<Self> {
        if pairs.is_empty() {
            return Err("Unknown: no Official Mark receipt pairs".into());
        }
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let mut seconds = 0.0;
        let mut counts = std::collections::BTreeMap::<i128, u64>::new();
        for pair in pairs {
            let [bid, ask] = pair.closing_bbo_atoms.ok_or("Unknown: an Official Mark receipt without its BBO")?;
            let mid = (i128::from(bid) + i128::from(ask)).checked_mul(scale).ok_or("Official Mark basis overflow")?;
            let basis = pair.exact_atoms[1].checked_mul(2).and_then(|mark| mark.checked_sub(mid))
                .ok_or("Official Mark basis overflow")?;
            *counts.entry(basis).or_default() += 1;
            seconds += (pair.receive_ns[1] - pair.receive_ns[0]) as f64 / 1e9;
        }
        if !(seconds.is_finite() && seconds > 0.0) {
            return Err("Unknown: Official Mark receipts cover no time".into());
        }
        let total = pairs.len() as f64;
        Ok(Self {
            rate: total / seconds,
            bases: counts.into_iter().map(|(basis, count)| (basis, count as f64 / total)).collect(),
        })
    }

    /// The Mark update event at a state with BBO `bbo`.
    fn event(&self, bbo: [i64; 2], condition: usize) -> Result<PredictedEvent> {
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let mid = (i128::from(bbo[0]) + i128::from(bbo[1])).checked_mul(scale).ok_or("Official Mark basis overflow")?;
        let mut marks = Vec::with_capacity(self.bases.len());
        for &(basis, share) in &self.bases {
            let doubled = mid.checked_add(basis).ok_or("Official Mark overflow")?;
            if doubled <= 0 || doubled % 2 != 0 {
                return Err("Official Mark basis does not give a native Mark at this BBO".into());
            }
            marks.push(JointMark {
                probability: share,
                changes: vec![Change::OfficialMark { exact_atoms: doubled / 2 }],
                condition,
                phase: None,
                observed: true,
            });
        }
        normalize(&mut marks)?;
        Ok(PredictedEvent { rate: self.rate, marks })
    }
}

pub(crate) struct ProductionLaw<'a> {
    pub condition: &'a [ConditionRow],
    pub response: &'a PriceResponse,
    /// The installed market law: its mark laws split a quantity range.
    pub market: &'a crate::joint::hawkes::Parameters,
    /// The aggressor side of each market law channel (+1 buyer, −1 seller).
    pub aggressor: &'a [i8],
    pub shift: std::result::Result<ShiftLaw, String>,
    pub mark: std::result::Result<MarkUpdateLaw, String>,
    /// Price atoms per tick: the BBO is in atoms, order prices in ticks.
    pub tick_atoms: i64,
    /// The removal law of the external queue ahead of an own order.
    pub queue: Option<&'a crate::control::model::QueueRemovalLaw>,
    /// Post, Cancel, Amend.
    pub phases: [std::result::Result<PhaseLaw, String>; 3],
    /// The external depth a protective reduction sweeps (§5.2 disposal).
    pub disposal: Option<&'a crate::control::model::DisposalDepthLaw>,
    /// The external lots at a new best level.
    pub touch: Option<&'a crate::control::model::TouchDepthLaw>,
    /// The private report clock of own fills.
    pub report: Option<&'a crate::control::model::ReportDelayLaw>,
    /// δ per side (own bids, own asks), ticks per filled lot: the private
    /// residual tilt of an own fill's marks; zero is the base law.
    pub price_residual: [f64; 2],
}

/// The condition chain of one frozen market law and its exposure evidence
/// (`condition::build_evidence_rows`): a pure function of the two, built
/// once and read by every decision and release of the model (A4). Not
/// journaled: it is rebuilt from the model after a restart.
#[derive(Debug, Default)]
pub(crate) struct ConditionCache {
    built: std::sync::Mutex<Option<CachedCondition>>,
}

#[derive(Debug)]
struct CachedCondition {
    parameters: crate::joint::hawkes::Parameters,
    exposure: crate::control::model::ConditionalExposureEvidence,
    partition: crate::control::condition::ConditionPartition,
    chain: std::sync::Arc<(crate::control::condition::ConditionLeaves, Vec<ConditionRow>)>,
}

impl ConditionCache {
    /// The chain of `parameters` at `exposure` on `partition`: the cached
    /// one when all three are equal to those it was built from, otherwise
    /// built and cached.
    pub(crate) fn chain(
        &self,
        parameters: &crate::joint::hawkes::Parameters,
        exposure: &crate::control::model::ConditionalExposureEvidence,
        partition: &crate::control::condition::ConditionPartition,
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<(crate::control::condition::ConditionLeaves, Vec<ConditionRow>)>> {
        let mut built = self.built.lock().map_err(|_| "condition cache poisoned")?;
        if let Some(cached) = built.as_ref()
            && cached.parameters == *parameters && cached.exposure == *exposure && cached.partition == *partition
        {
            return Ok(cached.chain.clone());
        }
        let chain = std::sync::Arc::new(crate::control::condition::build_evidence_rows(parameters, exposure, partition, work)?);
        *built = Some(CachedCondition {
            parameters: parameters.clone(), exposure: exposure.clone(), partition: partition.clone(), chain: chain.clone(),
        });
        Ok(chain)
    }
}

pub(crate) struct OwnedProductionLaw<'a> {
    pub chain: std::sync::Arc<(crate::control::condition::ConditionLeaves, Vec<ConditionRow>)>,
    pub response: &'a PriceResponse,
    pub market: &'a crate::joint::hawkes::Parameters,
    pub aggressor: Vec<i8>,
    pub shift: std::result::Result<ShiftLaw, String>,
    pub mark: std::result::Result<MarkUpdateLaw, String>,
    pub tick_atoms: i64,
    pub queue: Option<&'a crate::control::model::QueueRemovalLaw>,
    pub phases: [std::result::Result<PhaseLaw, String>; 3],
    pub disposal: Option<&'a crate::control::model::DisposalDepthLaw>,
    pub touch: Option<&'a crate::control::model::TouchDepthLaw>,
    pub report: Option<&'a crate::control::model::ReportDelayLaw>,
    /// δ per side (own bids, own asks), ticks per filled lot: the private
    /// residual tilt of an own fill's marks; zero is the base law.
    pub price_residual: [f64; 2],
}

impl OwnedProductionLaw<'_> {
    pub(crate) fn as_law(&self) -> ProductionLaw<'_> {
        ProductionLaw {
            condition: &self.chain.1,
            response: self.response,
            market: self.market,
            aggressor: &self.aggressor,
            shift: self.shift.clone(),
            mark: self.mark.clone(),
            tick_atoms: self.tick_atoms,
            queue: self.queue,
            phases: self.phases.clone(),
            disposal: self.disposal,
            touch: self.touch,
            report: self.report,
            price_residual: self.price_residual,
        }
    }
}

/// The private residual δ on one event's marks (final design §12: a
/// support-preserving exponential tilt of the same joint mark law). Marks
/// are grouped by the lots f they fill of the own order on `side`; within
/// each group p'_m ∝ p_m e^{θΔM_m}, ΔM the mark's mid change in ticks,
/// rescaled to the group's own mass. Every group keeps its mass, so the
/// fill probability and E[F] of the event are the queue law's; θ (one per
/// event) makes the lot-weighted conditional mid change
/// Σ_f f M_f E'_f[ΔM] / Σ_f f M_f move by δ. g(θ) is that mean: each E'_f
/// is a tilted mean, nondecreasing in θ, so g is monotone and θ is found
/// by bisection to the mean's rounding. A δ outside the open range of g on
/// the support (every group's ΔM extremes) is not attainable without new
/// support: Unknown. An event that does not fill the order is untouched.
fn tilt_fill_marks(
    marks: &mut [JointMark], side: usize, order: crate::control::kernel::joint_fill::Order, bbo: [i64; 2],
    tick_atoms: i64, delta: f64,
) -> Result<()> {
    let mid = (bbo[0] + bbo[1]) as f64 / 2.0;
    let mut points: Vec<(u64, f64, f64)> = Vec::with_capacity(marks.len());
    for mark in marks.iter() {
        let mut filled = 0u64;
        let mut next = None;
        for change in &mark.changes {
            match *change {
                Change::Serve { side: served, price_ticks, lots } if served == side && price_ticks == order.price_ticks => {
                    filled = lots.saturating_sub(order.ahead).min(order.remaining);
                }
                Change::EconomicBbo(Some([bid, ask])) => next = Some((bid + ask) as f64 / (2.0 * tick_atoms as f64)),
                _ => {}
            }
        }
        let next = next.ok_or("a trade mark has no economic BBO")?;
        points.push((filled, next - mid, mark.probability));
    }
    let weight: f64 = points.iter().map(|&(f, _, p)| f as f64 * p).sum();
    if weight <= 0.0 {
        return Ok(());
    }
    let groups: std::collections::BTreeSet<u64> = points.iter().map(|&(f, ..)| f).filter(|&f| f > 0).collect();
    // The lot-weighted mean under θ, groups shifted by their largest |ΔM|
    // so e^{θΔM} stays finite.
    let mean = |theta: f64| -> f64 {
        let mut total = 0.0;
        for &group in &groups {
            let members = points.iter().filter(|&&(f, ..)| f == group);
            let scale = members.clone().map(|&(_, d, _)| theta * d).fold(f64::NEG_INFINITY, f64::max);
            let (mut mass, mut tilted, mut moment) = (0.0, 0.0, 0.0);
            for &(_, d, p) in members {
                let w = p * (theta * d - scale).exp();
                mass += p;
                tilted += w;
                moment += w * d;
            }
            total += group as f64 * mass * moment / tilted;
        }
        total / weight
    };
    let base = mean(0.0);
    let target = base + delta;
    let (mut low, mut high) = (0.0f64, 0.0f64);
    let span = points.iter().map(|&(_, d, _)| d.abs()).fold(0.0, f64::max).max(0.5);
    // The tilt saturates at the support's extremes: θ beyond 2^10 / span
    // places all but e^{−1024} of each group's mass at its extreme.
    let limit = 1024.0 / span;
    let resolution = 64.0 * f64::EPSILON * (span + target.abs());
    if delta > 0.0 {
        high = 1.0 / span;
        while mean(high) < target {
            if high >= limit {
                return Err("Unknown: the private fill price residual exceeds the support of the fill's marks".into());
            }
            low = high;
            high = (2.0 * high).min(limit);
        }
    } else {
        low = -1.0 / span;
        while mean(low) > target {
            if low <= -limit {
                return Err("Unknown: the private fill price residual exceeds the support of the fill's marks".into());
            }
            high = low;
            low = (2.0 * low).max(-limit);
        }
    }
    // Bisection halves the bracket: f64 has fewer than 2^11 representable
    // halvings between any two finite values.
    for _ in 0..2100 {
        if high - low <= f64::EPSILON * high.abs().max(low.abs()) {
            break;
        }
        let theta = 0.5 * (low + high);
        let value = mean(theta);
        if (value - target).abs() <= resolution {
            low = theta;
            high = theta;
            break;
        }
        if value < target { low = theta } else { high = theta }
    }
    let theta = 0.5 * (low + high);
    for &group in &groups {
        let indices: Vec<usize> = (0..marks.len()).filter(|&i| points[i].0 == group).collect();
        let scale = indices.iter().map(|&i| theta * points[i].1).fold(f64::NEG_INFINITY, f64::max);
        let mass: f64 = indices.iter().map(|&i| points[i].2).sum();
        let tilted: f64 = indices.iter().map(|&i| points[i].2 * (theta * points[i].1 - scale).exp()).sum();
        for &i in &indices {
            marks[i].probability = mass * points[i].2 * (theta * points[i].1 - scale).exp() / tilted;
        }
    }
    Ok(())
}

impl<'a> ProductionLaw<'a> {
    /// Construct the event law exclusively from a frozen market model and
    /// its parameter-bound, complete stay-time evidence.
    pub(crate) fn from_model(
        model: &'a crate::control::model::Model,
        mark: &'a crate::control::mark_risk::OfficialMarkRiskEvidence,
        tick_atoms: i64,
        partition: &crate::control::condition::ConditionPartition,
        cache: Option<&ConditionCache>,
        work: &mut dyn SolverWork,
    ) -> Result<OwnedProductionLaw<'a>> {
        if !model.built_through.covers(&model.market.conditional_exposure.through) {
            return Err("Unknown: condition exposure is outside the frozen model cut".into());
        }
        let chain = match cache {
            Some(cache) => cache.chain(&model.market.parameters, &model.market.conditional_exposure, partition, work)?,
            None => std::sync::Arc::new(crate::control::condition::build_evidence_rows(
                &model.market.parameters, &model.market.conditional_exposure, partition, work,
            )?),
        };
        let response = mark.price_response.as_ref()
            .filter(|_| mark.price_response_unavailable.is_none())
            .ok_or("Unknown: no qualified conditional price response")?;
        if response.market_parameters_sha256 != model.market.parameters_sha256 {
            return Err("conditional price response belongs to another frozen market law".into());
        }
        // Only trade channels have a joint mark in the model state. A book,
        // reference or Mark channel changes coordinates the state does not
        // carry (the visible depth), and a book removal would count the
        // queue-ahead removal law a second time: Unknown, not a mapping.
        let aggressor = model.market.parameters.channels.iter().map(|channel| {
            match channel.kind {
                crate::joint::hawkes::EventKind::ConsumeAsk => Ok(1),
                crate::joint::hawkes::EventKind::ConsumeBid => Ok(-1),
                kind => Err(format!("Unknown: Hawkes channel {kind:?} has no joint mark in the model state")),
            }
        }).collect::<Result<Vec<_>>>()?;
        let queue = model.execution.queue_removal.as_ref();
        let phases = [
            crate::control::model::CommandOperation::Post,
            crate::control::model::CommandOperation::Cancel,
            crate::control::model::CommandOperation::Amend,
        ].map(|operation| {
            model.execution.confirmation_latency.as_ref()
                .ok_or_else(|| "Unknown: no command resolution law".to_string())
                .and_then(|latency| PhaseLaw::of(latency, operation, None).map_err(|reason| unknown(&reason)))
        });
        let shift = ShiftLaw::of(&model.execution.evidence, tick_atoms).map_err(|reason| unknown(&reason));
        let mark = MarkUpdateLaw::of(&mark.receipt_pairs).map_err(|reason| unknown(&reason));
        Ok(OwnedProductionLaw {
            chain,
            response,
            market: &model.market.parameters,
            aggressor,
            shift,
            mark,
            tick_atoms,
            queue,
            phases,
            disposal: model.execution.disposal_depth.as_ref(),
            touch: model.execution.touch_depth.as_ref(),
            report: model.execution.report_delay.as_ref(),
            price_residual: model.execution.price_residual.ticks,
        })
    }
}

impl ProductionLaw<'_> {
    /// The answer of an in-flight protective reduction: every accepting
    /// answer (Post outcomes 0 and 1) executes f = min(lots, D) against
    /// the disposal depth law, one mark per f with its expected cost; the
    /// rejecting answer is the ordinary Resolve.
    fn reduction(
        &self, state: &ModelState, side: usize, command: super::joint_fill::PendingCommand,
        current: &super::phases::Phase, events: &mut Vec<PredictedEvent>,
    ) -> Result<()> {
        let rate = current.answer[0] + current.answer[1];
        if rate == 0.0 {
            return Ok(());
        }
        let law = self.disposal.ok_or("Unknown: no disposal depth law for a protective reduction")?;
        if law.tick_atoms != self.tick_atoms {
            return Err("disposal depth law is in another tick basis".into());
        }
        let requested = command.replacement.ok_or("joint reduction lacks its size")?;
        if requested.price_ticks != 0 {
            // The depth law gives the swept lots and their cost, not the
            // depth at or better than a limit price.
            return Err("Unknown: the disposal depth law does not resolve a limited reduction by price".into());
        }
        // Reduce-only: the venue caps the order at the position (the
        // actual one; the Trader may not yet have seen every fill).
        let reducible = if side == 1 { state.core.inventory.max(0) } else { state.core.inventory.min(0).saturating_neg() };
        let lots = requested.lots.min(reducible.unsigned_abs());
        // Order side 0 buys from the asks (law side 1); 1 sells into the bids (law side 0).
        let outcomes = law.sweep(1 - side, lots)?;
        let mut phases = state.phase;
        phases[side] = 0;
        let marks = outcomes.into_iter().map(|outcome| JointMark {
            probability: outcome.probability,
            changes: vec![Change::Reduction {
                side, command: command.id, filled_lots: outcome.filled_lots, cost_ticks: outcome.cost_ticks,
            }],
            condition: state.core.market,
            phase: Some(phases),
            observed: true,
        }).collect();
        events.push(PredictedEvent { rate, marks });
        Ok(())
    }
}

fn unknown(reason: &str) -> String {
    if reason.starts_with("Unknown") { reason.to_string() } else { format!("Unknown: {reason}") }
}

impl ProductionLaw<'_> {
    fn trades(&self, state: &ModelState, row: &ConditionRow, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<()> {
        let ConditionRow::Built { trades, .. } = row else { unreachable!() };
        let bbo = bbo_ticks(state, self.tick_atoms, "a trade's marks")?;
        for transition in trades.iter().filter(|transition| transition.rate > 0.0) {
            let (lower, upper) = transition.quantity;
            let resting = match self.aggressor.get(transition.channel) {
                Some(1) => 1,
                Some(-1) => 0,
                _ => return Err("trade channel has no aggressor side".into()),
            };
            let marks_law = &self.market.channels.get(transition.channel).ok_or("unknown trade channel")?.marks;
            // The quantities of the transition: its bounded range, or for an
            // unbounded tail the totals its prints were observed to take
            // with a same-event mark (a print larger than every observed one
            // has no mark to take).
            let quantities: Vec<i64> = match upper {
                Some(upper) => {
                    work.charge(usize::try_from(upper - lower + 1).map_err(|_| "trade range overflow")?)?;
                    (lower..=upper).collect()
                }
                None => self.response.aligned_totals(transition.channel, lower),
            };
            // Each quantity's same-event marks, and its mass under the
            // channel's mark law. A print whose millisecond has no
            // identifiable owner (prints of both aggressors, or one without
            // its quantities) and a quantity with no aligned print take the
            // joint mark law of the identified prints of the same channel
            // and range (declared approximation: identification independent
            // of the mark); the unidentified share is not a mark.
            let mut resolved = Vec::with_capacity(quantities.len());
            let mut resolved_mass = 0.0;
            for lots in quantities {
                let shares = self.response.aligned_trade_shares(transition.channel, lots, |_| true, work)?;
                if shares.marks.is_empty() {
                    continue;
                }
                let mass = marks_law.quantity_interval_mass(transition.offset, lots, Some(lots))?;
                if mass > 0.0 {
                    resolved_mass += mass;
                    resolved.push((lots, shares, mass));
                }
            }
            if resolved.is_empty() || !(resolved_mass > 0.0) {
                return Err("Unknown: no identified print of this trade range carries a mark".into());
            }
            for (_lots, shares, mass) in resolved {
                let share = mass / resolved_mass;
                let mut marks = Vec::with_capacity(shares.marks.len());
                for (mark, probability) in &shares.marks {
                    if probability.width() > 64.0 * f64::EPSILON {
                        return Err("aligned trade share is not a point".into());
                    }
                    let mut changes = Vec::new();
                    let print_ticks = bbo[resting] + mark.price_offset_ticks;
                    if let Some(order) = state.core.orders[resting]
                        && order.price_ticks == print_ticks
                    {
                        let service = mark.ordinary_lots.ok_or("Unknown: no ordinary service lots at the own level")?;
                        changes.push(Change::Serve {
                            side: resting,
                            price_ticks: print_ticks,
                            lots: u64::try_from(service).map_err(|_| "negative service lots")?,
                        });
                    } else if let Some(order) = state.core.orders[resting]
                        && (if resting == 0 { print_ticks < order.price_ticks } else { print_ticks > order.price_ticks })
                    {
                        return Err("Unknown: a print through the own price fills it before its report".into());
                    }
                    let next = [bbo[0] + mark.bid_change_ticks, bbo[1] + mark.ask_change_ticks];
                    // A print reaching a tracked own level behind the best,
                    // or a best moved past a held one, sweeps lots the
                    // own level counts by an amount the print law does not
                    // split between the levels it took.
                    if let Some(level) = state.core.own_level[resting]
                        && (!beyond(resting, level.price_ticks, print_ticks)
                            || holding_own_level(&state.core, resting).is_some_and(|price| beyond(resting, next[resting], price)))
                    {
                        return Err("Unknown: a print sweeps into the own displayed level behind the best".into());
                    }
                    if next[0] <= 0 || next[1] <= next[0] {
                        return Err("aligned trade mark crosses the book at this BBO".into());
                    }
                    // A print at a kept best consumes its external lots: those
                    // ahead of an own order there, then the own order, then
                    // those behind. With no own order a kept best still shows
                    // at least one external lot (declared: the lots beyond the
                    // model's level are not a coordinate); a moved best takes
                    // its new level in `complete`.
                    if let Some(level) = state.core.touch_lots[resting]
                        && print_ticks == bbo[resting] && next[resting] == bbo[resting]
                    {
                        let served = u64::try_from(mark.ordinary_lots.ok_or("Unknown: no ordinary lots of a print at the best")?)
                            .map_err(|_| "negative service lots")?;
                        let external = match state.core.orders[resting].filter(|order| order.price_ticks == print_ticks) {
                            Some(order) => (served.min(order.ahead) + served.saturating_sub(order.ahead + order.remaining)).min(level),
                            None => served.min(level.saturating_sub(1)),
                        };
                        if external > 0 {
                            changes.push(Change::LevelRemove { side: resting, lots: external });
                        }
                    }
                    changes.push(Change::EconomicBbo(Some(next.map(|ticks| ticks * self.tick_atoms))));
                    marks.push(JointMark {
                        probability: probability.midpoint(),
                        changes,
                        condition: transition.successor,
                        phase: None,
                        observed: true,
                    });
                }
                let identified: f64 = marks.iter().map(|mark| mark.probability).sum();
                if !(identified > 0.0) {
                    return Err("Unknown: no identified print of this trade quantity carries a mark".into());
                }
                for mark in &mut marks {
                    mark.probability /= identified;
                }
                normalize(&mut marks)?;
                if let Some(order) = state.core.orders[resting]
                    && self.price_residual[resting] != 0.0
                {
                    tilt_fill_marks(&mut marks, resting, order, bbo, self.tick_atoms, self.price_residual[resting])?;
                }
                out.push(PredictedEvent { rate: transition.rate * share, marks });
            }
        }
        Ok(())
    }

    fn shifts(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        let law = self.shift.as_ref().map_err(|reason| unknown(reason))?;
        let bbo = bbo_ticks(state, self.tick_atoms, "a touch shift")?;
        let at_touch = [0, 1].map(|side| state.core.orders[side].is_some_and(|order| order.price_ticks == bbo[side]));
        // A held own level behind the best stops the best there: moves past
        // it are conditioned out like moves past an own order at the touch.
        let held = [0, 1].map(|side| holding_own_level(&state.core, side));
        let mut kept = 0.0;
        let mut marks = Vec::new();
        for &([bid, ask], share) in &law.marks {
            if (at_touch[0] && bid < 0) || (at_touch[1] && ask > 0) {
                continue;
            }
            let next = [bbo[0] + bid, bbo[1] + ask];
            if (0..2).any(|side| held[side].is_some_and(|price| beyond(side, next[side], price))) {
                continue;
            }
            if next[0] <= 0 || next[1] <= next[0] {
                return Err("Unknown: a touch shift mark crosses the book at this BBO".into());
            }
            kept += share;
            marks.push(JointMark {
                probability: share,
                changes: vec![Change::EconomicBbo(Some(next.map(|ticks| ticks * self.tick_atoms)))],
                condition: state.core.market, phase: None, observed: true,
            });
        }
        if kept > 0.0 {
            for mark in &mut marks {
                mark.probability /= kept;
            }
            normalize(&mut marks)?;
            out.push(PredictedEvent { rate: law.rate * kept, marks });
        }
        Ok(())
    }

    /// Removal of the external queue ahead of an own order without a trade
    /// (§3 FIFO): each lot ahead leaves at `ahead_rate`, one lot per event
    /// (the per-lot exchangeability the base law states; the design's
    /// declared approximation). The base law is measured at the best level
    /// only, so an order behind its touch is Unknown. With ω ≠ 1 the rate
    /// reads the displayed level L, which the model state does not carry:
    /// Unknown. With ω = 1 the rate is κ for any L, exactly.
    fn queue_removals(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        // A tracked best level carries its own removals (`levels`).
        // So does a tracked own level behind the best (`own_levels`).
        let waiting: Vec<usize> = (0..2).filter(|&side| {
            state.core.touch_lots[side].is_none() && state.core.own_level[side].is_none()
                && state.core.orders[side].is_some_and(|order| order.ahead > 0)
        }).collect();
        if waiting.is_empty() {
            return Ok(());
        }
        let law = self.queue.ok_or("Unknown: no queue removal law")?;
        let bbo = bbo_ticks(state, self.tick_atoms, "the queue ahead")?;
        for side in waiting {
            let order = state.core.orders[side].expect("filtered");
            if order.price_ticks != bbo[side] {
                return Err("Unknown: the queue removal law is measured at the best level only".into());
            }
            if law.ahead_odds != 1.0 {
                return Err("Unknown: the displayed level behind the queue ahead is not in the model state".into());
            }
            let sign = if side == 0 { 1 } else { -1 };
            let ahead = i64::try_from(order.ahead).map_err(|_| "queue ahead overflow")?;
            let rate = order.ahead as f64 * law.ahead_rate(sign, ahead, ahead);
            if !(rate.is_finite() && rate >= 0.0) {
                return Err("queue removal rate is not a rate".into());
            }
            if rate > 0.0 {
                out.push(PredictedEvent { rate, marks: vec![JointMark {
                    probability: 1.0,
                    changes: vec![Change::RemoveAhead { side, price_ticks: order.price_ticks, lots: 1 }],
                    condition: state.core.market,
                    phase: None,
                    observed: true,
                }] });
            }
        }
        Ok(())
    }

    fn commands(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        for side in 0..2 {
            let Some(command) = state.core.pending[side] else { continue };
            // A reduction is a new order (immediate-or-cancel) on the same
            // order endpoint as Post: its answer clock is the Post answer
            // law (declared: the venue answers both new-order kinds alike).
            let operation = match command.kind {
                CommandKind::Post | CommandKind::Reduce => 0,
                CommandKind::Cancel => 1,
                CommandKind::Amend { .. } => 2,
            };
            let law = self.phases[operation].as_ref().map_err(|reason| unknown(reason))?;
            let phase = usize::from(state.phase[side]);
            let current = law.phases.get(phase).ok_or("command phase outside its law")?;
            let mut events = Vec::new();
            // An effect already applied (seen before its receipt): the
            // outcome is known, so every answer of the current phase is
            // the receipt — the same time-to-answer law, conditioned on
            // the outcome (§3 receipt clock).
            if state.core.awaiting_receipt[side].is_some() {
                let rate: f64 = current.answer.iter().sum();
                if rate > 0.0 {
                    let mut phases = state.phase;
                    phases[side] = 0;
                    events.push(PredictedEvent { rate, marks: vec![JointMark {
                        probability: 1.0,
                        changes: vec![Change::Receipt { side, command: command.id }],
                        condition: state.core.market,
                        phase: Some(phases),
                        observed: true,
                    }] });
                }
                if current.advance > 0.0 {
                    let mut phases = state.phase;
                    phases[side] = u8::try_from(phase + 1).map_err(|_| "command phase overflow")?;
                    events.push(PredictedEvent { rate: current.advance, marks: vec![JointMark {
                        probability: 1.0, changes: Vec::new(), condition: state.core.market, phase: Some(phases), observed: false,
                    }] });
                }
                out.extend(events);
                continue;
            }
            if command.kind == CommandKind::Reduce {
                self.reduction(state, side, command, current, &mut events)?;
            }
            for (outcome, &rate) in current.answer.iter().enumerate() {
                if rate == 0.0 || (command.kind == CommandKind::Reduce && outcome != 2) {
                    continue;
                }
                let effect = match (outcome, command.kind) {
                    (2, _) => Effect::Reject,
                    (_, CommandKind::Cancel) | (1, _) => Effect::Cancel,
                    (0, CommandKind::Post | CommandKind::Amend { .. }) => {
                        let mut phases = state.phase;
                        phases[side] = 0;
                        events.push(PredictedEvent { rate, marks: vec![JointMark {
                            probability: 1.0,
                            changes: installation(&state.core, side, command, self.tick_atoms)?,
                            condition: state.core.market,
                            phase: Some(phases),
                            observed: true,
                        }] });
                        continue;
                    }
                    _ => unreachable!(),
                };
                let mut phases = state.phase;
                phases[side] = 0;
                events.push(PredictedEvent { rate, marks: vec![JointMark {
                    probability: 1.0,
                    changes: vec![Change::Resolve { side, command: command.id, effect }],
                    condition: state.core.market,
                    phase: Some(phases),
                    observed: true,
                }] });
            }
            if current.advance > 0.0 {
                let mut phases = state.phase;
                phases[side] = u8::try_from(phase + 1).map_err(|_| "command phase overflow")?;
                events.push(PredictedEvent { rate: current.advance, marks: vec![JointMark {
                    probability: 1.0, changes: Vec::new(), condition: state.core.market, phase: Some(phases), observed: false,
                }] });
            }
            out.extend(events);
        }
        Ok(())
    }
}

/// The changes of a new generation's installation (an applied Post or
/// Amend, final design §3: "新单真正生效时由条件可见同价队列…确定起始信念"):
/// at the side's best price it joins behind every external lot displayed
/// there (FIFO, the amended generation loses priority); strictly better
/// than the best it becomes the best with nothing ahead (the public best
/// moves to it, its external level is empty); behind the best the level it
/// joins is not a coordinate of the model state: Unknown.
pub(crate) fn installation(
    core: &super::joint_fill::State, side: usize, command: super::joint_fill::PendingCommand, tick_atoms: i64,
) -> Result<Vec<Change>> {
    let requested = command.replacement.ok_or("installation lacks its requested order")?;
    let bbo = core.economic_bbo_atoms.ok_or("Unknown: no identified BBO for an installation")?;
    if tick_atoms <= 0 || bbo.iter().any(|atoms| atoms % tick_atoms != 0) {
        return Err("BBO is not on the tick grid".into());
    }
    let best = bbo.map(|atoms| atoms / tick_atoms);
    let price = requested.price_ticks;
    let order = |ahead| super::joint_fill::Order { key: command.key, price_ticks: price, ahead, remaining: requested.lots };
    let resolve = |ahead| Change::Resolve { side, command: command.id, effect: Effect::Replace(order(ahead)) };
    let better = if side == 0 { price > best[0] } else { price < best[1] };
    if price == best[side] {
        let ahead = core.touch_lots[side].ok_or("Unknown: the displayed best level is not tracked")?;
        Ok(vec![resolve(ahead)])
    } else if better {
        let crosses = if side == 0 { price >= best[1] } else { price <= best[0] };
        if crosses {
            return Err("a passive installation crosses the book".into());
        }
        let mut next = best;
        next[side] = price;
        Ok(vec![
            Change::EconomicBbo(Some(next.map(|ticks| ticks * tick_atoms))),
            Change::LevelSet { side, lots: 0 },
            resolve(0),
        ])
    } else {
        // Behind the best: the new generation joins behind the external
        // lots the own level has come to display while the order was in
        // flight (§3: the start belief from the visible same-price queue
        // and its evolution in flight, not the cut's depth).
        let level = core.own_level[side].filter(|level| level.price_ticks == price)
            .ok_or("Unknown: the displayed level behind the best is not in the model state")?;
        Ok(vec![resolve(level.lots)])
    }
}

impl ProductionLaw<'_> {
    /// The private reports of unreported own fills, one clock per side.
    fn reports(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        for side in 0..2 {
            if state.core.unreported[side].is_none() {
                continue;
            }
            let law = self.report.ok_or("Unknown: no fill report clock")?;
            let rate = law.rate().ok_or("an unreported fill under a law whose reports all come with the print")?;
            out.push(PredictedEvent { rate, marks: vec![JointMark {
                probability: 1.0, changes: vec![Change::Report { side }], condition: state.core.market, phase: None, observed: true,
            }] });
        }
        Ok(())
    }

    /// A mark that fills an own order: its report comes with the print with
    /// the law's immediate share (the report carries the cumulative executed
    /// quantity, so it reports every unreported fill of the side), and is
    /// delayed otherwise.
    fn report_split(&self, state: &ModelState, mark: JointMark, out: &mut Vec<JointMark>) -> Result<()> {
        let mut next = state.core;
        for &change in &mark.changes {
            if let Change::EconomicBbo(bbo) = change {
                next.economic_bbo_atoms = bbo;
            } else if !matches!(change, Change::OfficialMark { .. }) {
                next.apply_change([0; 2], change)?;
            }
        }
        let filled: Vec<usize> = (0..2).filter(|&side| {
            next.unreported[side].map(|unreported| unreported.lots) > state.core.unreported[side].map(|unreported| unreported.lots)
        }).collect();
        if filled.is_empty() {
            out.push(mark);
            return Ok(());
        }
        let law = self.report.ok_or("Unknown: no fill report clock")?;
        let immediate = law.immediate_share();
        let mut variants = vec![mark];
        for side in filled {
            let mut split = Vec::with_capacity(variants.len() * 2);
            for variant in variants {
                if immediate > 0.0 {
                    let mut now = variant.clone();
                    now.probability *= immediate;
                    now.changes.push(Change::Report { side });
                    split.push(now);
                }
                if immediate < 1.0 {
                    let mut later = variant;
                    later.probability *= 1.0 - immediate;
                    split.push(later);
                }
            }
            variants = split;
        }
        out.extend(variants);
        Ok(())
    }

    /// α (lots/s) and κ (1/s per lot) of one side's best level.
    fn level_rates(&self, side: usize) -> Result<(f64, f64)> {
        let law = self.queue.ok_or("Unknown: no displayed level law")?;
        let seconds = law.evidence.level_seconds[side];
        if !(seconds.is_finite() && seconds > 0.0) {
            return Err("Unknown: the best level was never followed".into());
        }
        let addition = law.evidence.added_lots[side] / seconds;
        let removal = law.per_lot_second[side];
        if !(addition.is_finite() && addition >= 0.0 && removal.is_finite() && removal >= 0.0) {
            return Err("displayed level rates are not rates".into());
        }
        Ok((addition, removal))
    }

    /// Lots added to and removed without a trade from each tracked best
    /// level (§3 FIFO): additions join behind at α; the level loses κ per
    /// displayed lot. With an own order at the best (a lots ahead, L
    /// external), one lot ahead leaves at ωκL/(ωa + L − a) (`ahead_rate`)
    /// and one behind at κL/(ωa + L − a): together κL. With no own order
    /// there the level's last lot leaves only with a move of the best (the
    /// shift law counts every move, depletions included), so the level
    /// loses κ(L − 1).
    fn levels(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        for side in 0..2 {
            let Some(level) = state.core.touch_lots[side] else { continue };
            let (addition, removal) = self.level_rates(side)?;
            let bbo = bbo_ticks(state, self.tick_atoms, "a displayed level")?;
            let mark = |changes: Vec<Change>| JointMark {
                probability: 1.0, changes, condition: state.core.market, phase: None, observed: true,
            };
            if addition > 0.0 {
                out.push(PredictedEvent { rate: addition, marks: vec![mark(vec![Change::LevelAdd { side, lots: 1 }])] });
            }
            let own = state.core.orders[side].filter(|order| order.price_ticks == bbo[side]);
            if let Some(order) = own {
                if order.ahead > level {
                    return Err("the queue ahead exceeds the displayed level".into());
                }
                let law = self.queue.expect("level_rates read it");
                let sign = if side == 0 { 1 } else { -1 };
                let (ahead, total) = (order.ahead as f64, level as f64);
                let ahead_lot = law.ahead_rate(sign, i64::try_from(order.ahead).map_err(|_| "queue ahead overflow")?,
                    i64::try_from(level).map_err(|_| "displayed level overflow")?);
                let denominator = law.ahead_odds * ahead + total - ahead;
                let behind_lot = if denominator > 0.0 { removal * total / denominator } else { 0.0 };
                if order.ahead > 0 {
                    out.push(PredictedEvent { rate: ahead * ahead_lot, marks: vec![mark(vec![
                        Change::RemoveAhead { side, price_ticks: order.price_ticks, lots: 1 },
                        Change::LevelRemove { side, lots: 1 },
                    ])] });
                }
                let behind = total - ahead;
                if behind > 0.0 && behind_lot > 0.0 {
                    out.push(PredictedEvent { rate: behind * behind_lot, marks: vec![mark(vec![Change::LevelRemove { side, lots: 1 }])] });
                }
            } else if level >= 2 && removal > 0.0 {
                out.push(PredictedEvent { rate: removal * (level - 1) as f64, marks: vec![mark(vec![Change::LevelRemove { side, lots: 1 }])] });
            }
        }
        Ok(())
    }

    /// The displayed level at an own price behind the best (§3 FIFO): it
    /// evolves by the depth law of its distance from the best
    /// (`QueueRemovalLaw::depth_rates`): additions join behind at α_d; the
    /// level loses κ_d per external lot. With the own order resting there
    /// (a lots ahead, L external) one lot ahead leaves at ωκ_dL/(ωa + L − a)
    /// and one behind at κ_dL/(ωa + L − a), together κ_dL, as at the best.
    /// While the own price only awaits an in-flight or held order, the
    /// level is the queue that order will join.
    fn own_levels(&self, state: &ModelState, out: &mut Vec<PredictedEvent>) -> Result<()> {
        for side in 0..2 {
            let Some(level) = state.core.own_level[side] else { continue };
            let law = self.queue.ok_or("Unknown: no displayed level law")?;
            let bbo = bbo_ticks(state, self.tick_atoms, "an own displayed level")?;
            let distance = if side == 0 { bbo[0] - level.price_ticks } else { level.price_ticks - bbo[1] };
            let distance = u64::try_from(distance).ok().filter(|distance| *distance > 0)
                .ok_or("an own displayed level is not behind the best")?;
            let (removal, addition) = law.depth_rates(side, distance)?;
            if !(removal.is_finite() && removal >= 0.0 && addition.is_finite() && addition >= 0.0) {
                return Err("depth level rates are not rates".into());
            }
            let mark = |changes: Vec<Change>| JointMark {
                probability: 1.0, changes, condition: state.core.market, phase: None, observed: true,
            };
            if addition > 0.0 {
                out.push(PredictedEvent { rate: addition, marks: vec![mark(vec![Change::OwnLevelAdd { side, lots: 1 }])] });
            }
            if removal == 0.0 || level.lots == 0 {
                continue;
            }
            let total = level.lots as f64;
            match state.core.orders[side].filter(|order| order.price_ticks == level.price_ticks) {
                Some(order) => {
                    if order.ahead > level.lots {
                        return Err("the queue ahead exceeds the own displayed level".into());
                    }
                    let ahead = order.ahead as f64;
                    let ahead_lot = law.ahead_rate_at(removal, order.ahead, level.lots);
                    let denominator = law.ahead_odds * ahead + total - ahead;
                    let behind_lot = if denominator > 0.0 { removal * total / denominator } else { 0.0 };
                    if order.ahead > 0 && ahead_lot > 0.0 {
                        out.push(PredictedEvent { rate: ahead * ahead_lot, marks: vec![mark(vec![
                            Change::RemoveAhead { side, price_ticks: order.price_ticks, lots: 1 },
                            Change::OwnLevelRemove { side, lots: 1 },
                        ])] });
                    }
                    let behind = total - ahead;
                    if behind > 0.0 && behind_lot > 0.0 {
                        out.push(PredictedEvent { rate: behind * behind_lot, marks: vec![mark(vec![Change::OwnLevelRemove { side, lots: 1 }])] });
                    }
                }
                None => out.push(PredictedEvent { rate: removal * total, marks: vec![mark(vec![Change::OwnLevelRemove { side, lots: 1 }])] }),
            }
        }
        Ok(())
    }

    /// Complete one mark's displayed levels (§3–§4): every tracked side
    /// whose best price the mark moves takes its new level's lots from the
    /// touch depth law (at least the lots ahead of an own order already at
    /// the new best); a tracked side whose best the mark leaves with no
    /// external lot and no own order (an own order that alone held it left
    /// or was filled) moves away by the shift law's moves of that side
    /// alone, with the new level from the worsened law. Probabilities
    /// multiply; the mark keeps its rate.
    fn complete(&self, state: &ModelState, mark: JointMark, out: &mut Vec<JointMark>, depth: u8) -> Result<()> {
        if state.core.touch_lots == [None; 2] && state.core.own_level == [None; 2] {
            out.push(mark);
            return Ok(());
        }
        let mut next = state.core;
        for &change in &mark.changes {
            if let Change::EconomicBbo(bbo) = change {
                next.economic_bbo_atoms = bbo;
            } else if !matches!(change, Change::OfficialMark { .. }) {
                next.apply_change([0; 2], change)?;
            }
        }
        let before = bbo_ticks(state, self.tick_atoms, "a displayed level")?;
        let after = bbo_ticks(&ModelState { core: next, phase: state.phase }, self.tick_atoms, "a displayed level")?;
        for side in 0..2 {
            // The own price behind the best and the best (§3): a best that
            // falls back to the own level takes that level; a best that
            // passes an empty, unheld own level leaves it better than the
            // best; a best that improves past the own price leaves the old
            // best's external lots as the own level.
            let own_set = mark.changes.iter().any(|change| matches!(change, Change::OwnLevelSet { side: s, .. } if *s == side));
            if !own_set && after[side] != before[side] {
                if let Some(level) = next.own_level[side] {
                    let mut handed = mark.clone();
                    if after[side] == level.price_ticks {
                        handed.changes.push(Change::LevelSet { side, lots: level.lots });
                        handed.changes.push(Change::OwnLevelSet { side, level: None });
                    } else if beyond(side, after[side], level.price_ticks) {
                        if holding_own_level(&next, side).is_some() {
                            return Err("a best moved past a held own level".into());
                        }
                        handed.changes.push(Change::OwnLevelSet { side, level: None });
                    } else {
                        handed.changes.push(Change::OwnLevelSet { side, level: Some(level) });
                    }
                    return self.complete(state, handed, out, depth);
                }
                if let (Some(price), Some(lots)) = (next.own_level_price(side), next.touch_lots[side])
                    && price == before[side] && beyond(side, price, after[side])
                {
                    let mut handed = mark.clone();
                    handed.changes.push(Change::OwnLevelSet {
                        side, level: Some(super::joint_fill::OwnLevel { price_ticks: price, lots }),
                    });
                    return self.complete(state, handed, out, depth);
                }
            }
            if state.core.touch_lots[side].is_none() {
                continue;
            }
            let set = mark.changes.iter().any(|change| matches!(change, Change::LevelSet { side: s, .. } if *s == side));
            if after[side] != before[side] && !set {
                let law = self.touch.ok_or("Unknown: no touch depth law for a new best level")?;
                let improved = if side == 0 { after[side] > before[side] } else { after[side] < before[side] };
                let minimum = next.orders[side].filter(|order| order.price_ticks == after[side]).map_or(0, |order| order.ahead);
                for (lots, probability) in law.after(side, improved, minimum)? {
                    let mut expanded = mark.clone();
                    expanded.probability *= probability;
                    expanded.changes.push(Change::LevelSet { side, lots });
                    self.complete(state, expanded, out, depth)?;
                }
                return Ok(());
            }
            let held = next.orders[side].is_some_and(|order| order.price_ticks == after[side]);
            if after[side] == before[side] && next.touch_lots[side] == Some(0) && !held {
                if depth > 0 {
                    return Err("Unknown: a vacated best level vacates again".into());
                }
                let shift = self.shift.as_ref().map_err(|reason| unknown(reason))?;
                // A held own level behind it stops the move (conditioned
                // out, as a move past an own order at the touch is).
                let held = holding_own_level(&next, side);
                let away: Vec<(i64, f64)> = shift.marks.iter().filter_map(|&([bid, ask], share)| {
                    let (own, other) = if side == 0 { (bid, ask) } else { (ask, bid) };
                    let moves_away = if side == 0 { own < 0 } else { own > 0 };
                    let passes = held.is_some_and(|price| beyond(side, after[side] + own, price));
                    (moves_away && other == 0 && !passes).then_some((own, share))
                }).collect();
                let total: f64 = away.iter().map(|(_, share)| share).sum();
                if !(total > 0.0) {
                    return Err("Unknown: no observed move away of a vacated best level".into());
                }
                for (step, share) in away {
                    let mut moved = after;
                    moved[side] += step;
                    if moved[0] <= 0 || moved[1] <= moved[0] {
                        return Err("Unknown: a vacated level's move crosses the book".into());
                    }
                    let mut expanded = mark.clone();
                    expanded.probability *= share / total;
                    expanded.changes.push(Change::EconomicBbo(Some(moved.map(|ticks| ticks * self.tick_atoms))));
                    self.complete(state, expanded, out, depth + 1)?;
                }
                return Ok(());
            }
        }
        out.push(mark);
        Ok(())
    }
}

/// The own price behind the best that `side`'s best cannot move past: a
/// tracked own level with external lots displayed, or with the own order
/// resting there (its own displayed quantity holds the level).
fn holding_own_level(core: &super::joint_fill::State, side: usize) -> Option<i64> {
    let level = core.own_level[side]?;
    let resting = core.orders[side].is_some_and(|order| order.price_ticks == level.price_ticks);
    (level.lots > 0 || resting).then_some(level.price_ticks)
}

/// Whether `price` is past `limit` away from the inside on `side` (below a
/// bid, above an ask).
fn beyond(side: usize, price: i64, limit: i64) -> bool {
    if side == 0 { price < limit } else { price > limit }
}

/// The BBO of a state in ticks.
fn bbo_ticks(state: &ModelState, tick_atoms: i64, what: &str) -> Result<[i64; 2]> {
    let bbo = state.core.economic_bbo_atoms.ok_or_else(|| format!("Unknown: no identified BBO for {what}"))?;
    if tick_atoms <= 0 || bbo.iter().any(|atoms| atoms % tick_atoms != 0) {
        return Err("BBO is not on the tick grid".into());
    }
    Ok(bbo.map(|atoms| atoms / tick_atoms))
}

fn normalize(marks: &mut [JointMark]) -> Result<()> {
    let total: f64 = marks.iter().map(|mark| mark.probability).sum();
    if !(total > 0.0) || (total - 1.0).abs() > 64.0 * f64::EPSILON * marks.len().max(1) as f64 {
        return Err("event marks are not one law".into());
    }
    Ok(())
}

impl EventLaw for ProductionLaw<'_> {
    fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<()> {
        let row = self.condition.get(state.core.market).ok_or("unknown public condition leaf")?;
        let ConditionRow::Built { decay, .. } = row else {
            return Err("Unknown: no observed exposure in this public condition".into());
        };
        let first = out.len();
        self.queue_removals(state, out)?;
        self.levels(state, out)?;
        self.own_levels(state, out)?;
        // The Mark is a coordinate of every state that carries one: it
        // evolves by its own law whether or not the state's capital reads
        // it now. A state whose capital reads the Mark needs one.
        if state.core.official_mark_exact_atoms.is_none() && (state.core.inventory != 0 || !state.core.settled()) {
            return Err("Unknown: no Official Mark for a state whose capital reads it".into());
        }
        self.trades(state, row, out, work)?;
        for &(successor, rate) in decay {
            out.push(PredictedEvent { rate, marks: vec![JointMark {
                probability: 1.0, changes: Vec::new(), condition: successor, phase: None, observed: false,
            }] });
        }
        self.shifts(state, out)?;
        if state.core.official_mark_exact_atoms.is_some() {
            let law = self.mark.as_ref().map_err(|reason| unknown(reason))?;
            let bbo = state.core.economic_bbo_atoms.ok_or("Unknown: no identified BBO for an Official Mark update")?;
            out.push(law.event(bbo, state.core.market)?);
        }
        self.commands(state, out)?;
        self.reports(state, out)?;
        // Every mark's displayed levels and fill reports, completed in place.
        let mut marks = Vec::new();
        let mut completed = Vec::new();
        for event in &mut out[first..] {
            marks.clear();
            for mark in std::mem::take(&mut event.marks) {
                completed.clear();
                self.complete(state, mark, &mut completed, 0)?;
                for mark in completed.drain(..) {
                    self.report_split(state, mark, &mut marks)?;
                }
            }
            event.marks = std::mem::take(&mut marks);
            normalize(&mut event.marks)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::condition::TradeTransition;

    /// δ on a print's marks: groups by own filled lots keep their mass,
    /// the lot-weighted mid change moves by δ, an unattainable δ is Unknown.
    #[test]
    fn the_fill_price_tilt_keeps_fill_mass_and_moves_the_lot_mean_by_delta() {
        use crate::control::kernel::joint_fill::Order;
        let order = Order { key: crate::joint::control::OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 2 };
        let mark = |serve: Option<u64>, bbo: [i64; 2], probability: f64| JointMark {
            probability,
            changes: serve.into_iter().map(|lots| Change::Serve { side: 0, price_ticks: 100, lots })
                .chain([Change::EconomicBbo(Some(bbo))]).collect(),
            condition: 0, phase: None, observed: true,
        };
        let base = vec![
            mark(Some(1), [100, 101], 0.3), mark(Some(1), [99, 101], 0.2),
            mark(Some(3), [99, 101], 0.1), mark(Some(3), [99, 100], 0.1), mark(None, [100, 102], 0.3),
        ];
        let (filled, moved) = ([1.0, 1.0, 2.0, 2.0, 0.0], [0.0, -0.5, -0.5, -1.0, 0.5]);
        let lot_mean = |marks: &[JointMark]| {
            let weight: f64 = marks.iter().zip(filled).map(|(m, f)| f * m.probability).sum();
            marks.iter().zip(filled).zip(moved).map(|((m, f), d)| f * m.probability * d).sum::<f64>() / weight
        };
        let delta = -0.1;
        let mut tilted = base.clone();
        tilt_fill_marks(&mut tilted, 0, order, [100, 101], 1, delta).unwrap();
        assert!((tilted[0].probability + tilted[1].probability - 0.5).abs() < 1e-14);
        assert!((tilted[2].probability + tilted[3].probability - 0.2).abs() < 1e-14);
        assert_eq!(tilted[4].probability, 0.3);
        assert!((lot_mean(&tilted) - lot_mean(&base) - delta).abs() < 1e-12, "{} {}", lot_mean(&tilted), lot_mean(&base));
        assert!(tilted[1].probability > 0.2 && tilted[3].probability > 0.1);
        // The largest attainable mean is −2/9 (every group at its top); base −4/9.
        let error = tilt_fill_marks(&mut base.clone(), 0, order, [100, 101], 1, 0.3).unwrap_err();
        assert!(error.starts_with("Unknown"), "{error}");
        // A print that does not fill the order is untouched.
        let mut unfilled = vec![mark(None, [100, 101], 0.4), mark(None, [99, 101], 0.6)];
        tilt_fill_marks(&mut unfilled, 0, order, [100, 101], 1, delta).unwrap();
        assert_eq!((unfilled[0].probability, unfilled[1].probability), (0.4, 0.6));
    }
    use crate::control::kernel::generator::{Observable, ReactivePolicy, Representatives, RowStatus, build_rows};
    use crate::joint::response::{AlignedTradeMark, EventImpact, JointQuantityImpact, QuantityImpact};

    fn response(aligned_weight: f64, unaligned_weight: f64) -> PriceResponse {
        let impact = EventImpact {
            weight: 1.0, excitation_strength: 0.5, jump_weight: 1.0, effective_jump_events: 2.0, jump_ticks: 0.5,
            jump_ticks_squared: 0.5, shared_node_weight: 0.0, class_forecast_weight: 0.0, class_log_likelihood: 0.0,
            class_frequency_log_likelihood: 0.0,
        };
        let class = QuantityImpact {
            lower_lots: 1, weight: 1.0, tilt: Vec::new(), mean_lots: 1.0, excitation_strength: 0.5, jump_weight: 1.0,
            effective_jump_events: 2.0, jump_ticks: 0.5, jump_ticks_squared: 0.5, touch_weight: 1.0, touch_changed_weight: 0.5,
            forecast_weight: 0.0, forecast_error_ticks: 0.0, forecast_error_ticks_squared: 0.0,
        };
        let mark = |bid_change| AlignedTradeMark {
            total_lots: 1, ordinary_lots: Some(1), event_offset_ms: Some(0), price_offset_ticks: 0,
            bid_change_ticks: bid_change, ask_change_ticks: 0, touch_quantities: None,
        };
        let total = aligned_weight + unaligned_weight;
        let joint = JointQuantityImpact {
            total_lower_lots: 1, total_upper_lots: Some(1), ordinary_lower_lots: Some(0), ordinary_upper_lots: Some(1),
            weight: total, tilt: Vec::new(), excitation_strength: 0.5, jump_weight: aligned_weight, jump_ticks: 0.0,
            jump_ticks_squared: 0.0, touch_weight: aligned_weight, touch_changed_weight: aligned_weight / 2.0,
            aligned_marks: vec![(mark(-1), aligned_weight / 2.0), (mark(0), aligned_weight / 2.0)],
            quantity_weights: Vec::new(), unresolved_quantity_weight: None,
        };
        PriceResponse::new("a".repeat(64), vec![impact], vec![vec![class]], vec![vec![joint]], 1.0).unwrap()
    }

    struct Wait;
    impl ReactivePolicy for Wait {
        fn react(&self, _: &Observable) -> Result<Vec<Change>> {
            Ok(Vec::new())
        }
    }

    fn flat() -> ModelState {
        let mut state = crate::control::kernel::generator::tests_support::base();
        state.core.official_mark_exact_atoms = None;
        state
    }

    fn law<'a>(rows: &'a [ConditionRow], response: &'a PriceResponse) -> ProductionLaw<'a> {
        ProductionLaw {
            condition: rows,
            response,
            market: Box::leak(Box::new(market())),
            aggressor: &[-1],
            mark: Err("Unknown: test".into()),
            tick_atoms: 1,
            queue: None,
            shift: Ok(ShiftLaw { rate: 0.5, marks: vec![([1, 1], 0.5), ([-1, -1], 0.5)] }),
            phases: [Err("Unknown: test".into()), Err("Unknown: test".into()), Err("Unknown: test".into())],
            disposal: None,
            touch: None,
            report: None,
            price_residual: [0.0; 2],
        }
    }

    fn market() -> crate::joint::hawkes::Parameters {
        use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw};
        let marks = MarkLaw {
            bins: vec![MarkBin { lower: 1, upper: 1, offset: 0, probability: 0.5 }],
            tail_start: 2, tail_probability: 0.5, tail_success: 0.5, tail_offset: 0,
        };
        crate::joint::hawkes::Parameters {
            beta: vec![1.0],
            excitation: vec![vec![vec![0.0]]],
            channels: vec![Channel { kind: EventKind::ConsumeBid, cap: 1.0, weights: vec![0.0], mark_scale: 1.0, marks }],
        }
    }

    /// The chain is built once per law and exposure: an equal pair reads
    /// the same build; a changed exposure or law is rebuilt.
    #[test]
    fn the_condition_chain_is_built_once_per_law_and_exposure() {
        use crate::control::model::{ConditionExposurePoint, ConditionalExposureEvidence, Watermark};
        let parameters = market();
        let through = Watermark { sequence: 3, chain_sha256: "ab".repeat(32) };
        let mut exposure = ConditionalExposureEvidence::empty("cd".repeat(32), through);
        exposure.points.push(ConditionExposurePoint { memory: vec![vec![0.5]], features: vec![0.0], seconds: 2.0, events: Vec::new() });
        exposure.covered_seconds = 2.0;
        let cache = ConditionCache::default();
        let mut work = usize::MAX;
        let coarse = crate::control::condition::ConditionPartition::coarse(1);
        let first = cache.chain(&parameters, &exposure, &coarse, &mut work).unwrap();
        let again = cache.chain(&parameters, &exposure, &coarse, &mut work).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &again));
        let direct = crate::control::condition::build_evidence_rows(&parameters, &exposure, &coarse, &mut usize::MAX.clone()).unwrap();
        assert_eq!(format!("{:?}", first.1), format!("{:?}", direct.1));
        let mut longer = exposure.clone();
        longer.points[0].seconds = 3.0;
        longer.covered_seconds = 3.0;
        let rebuilt = cache.chain(&parameters, &longer, &coarse, &mut work).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first, &rebuilt));
        let mut other = parameters.clone();
        other.channels[0].cap = 2.0;
        assert!(!std::sync::Arc::ptr_eq(&rebuilt, &cache.chain(&other, &longer, &coarse, &mut work).unwrap()));
    }

    fn rows() -> Vec<ConditionRow> {
        vec![ConditionRow::Built {
            channel_rates: vec![2.0],
            trades: vec![TradeTransition { channel: 0, offset: 0, quantity: (1, Some(1)), rate: 2.0, successor: 0 }],
            decay: Vec::new(),
        }]
    }

    /// A fully aligned trade class gives its joint marks; one unaligned
    /// observation makes the row Unknown (maintainer decision), never a
    /// renormalized mark law.
    #[test]
    fn aligned_marks_feed_rows_and_unaligned_mass_is_unknown() {
        let rows = rows();
        let aligned = response(2.0, 0.0);
        let production = law(&rows, &aligned);
        let mut events = Vec::new();
        production.predict(&flat(), &mut events, &mut usize::MAX.clone()).unwrap();
        let trade = &events[0];
        assert_eq!(trade.rate, 2.0);
        assert_eq!(trade.marks.len(), 2);
        assert!(trade.marks.iter().all(|mark| (mark.probability - 0.5).abs() < 1e-15));
        let partly = response(2.0, 1.0);
        let production = law(&rows, &partly);
        let error = production.predict(&flat(), &mut Vec::new(), &mut usize::MAX.clone()).unwrap_err();
        assert!(error.contains("unaligned"), "{error}");
    }

    /// Shifts away from an own order resting at its best are impossible;
    /// the other marks keep their rates.
    #[test]
    fn a_side_held_by_an_own_order_does_not_move_away() {
        let rows = rows();
        let aligned = response(2.0, 0.0);
        let production = law(&rows, &aligned);
        let mut events = Vec::new();
        production.shifts(&flat(), &mut events).unwrap();
        assert_eq!(events[0].rate, 0.5);
        let mut held = flat();
        held.core.orders[0] = Some(crate::control::kernel::joint_fill::Order {
            key: crate::joint::control::OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 1,
        });
        let mut events = Vec::new();
        production.shifts(&held, &mut events).unwrap();
        assert_eq!(events[0].rate, 0.25);
        assert_eq!(events[0].marks.len(), 1);
        assert!(matches!(events[0].marks[0].changes[0], Change::EconomicBbo(Some([101, 102]))));
    }

    /// The Mark law: rate over covered receipt time, the closing bases as
    /// an empirical law, the successor Mark at the state's BBO; a receipt
    /// without its BBO is Unknown.
    #[test]
    fn mark_updates_follow_the_basis_to_the_mid() {
        use crate::control::mark_risk::MarkReceiptPair;
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let pair = |at: u64, mark: i128, bbo| MarkReceiptPair {
            sequences: [at, at + 1], receive_ns: [at * 1_000_000_000, (at + 2) * 1_000_000_000],
            exact_atoms: [mark, mark], opening_coordinates: [0.0; 5], closing_bbo_atoms: bbo,
        };
        // Mid 100.5: bases +0.5 atom twice, −1 atom once.
        let pairs = [pair(1, 101 * scale, Some([100, 101])), pair(3, 101 * scale, Some([100, 101])), pair(5, 99 * scale + scale / 2, Some([100, 101]))];
        let law = MarkUpdateLaw::of(&pairs).unwrap();
        assert!((law.rate - 0.5).abs() < 1e-15);
        assert_eq!(law.bases, vec![(-2 * scale, 1.0 / 3.0), (scale, 2.0 / 3.0)]);
        let event = law.event([200, 202], 0).unwrap();
        let marks: Vec<i128> = event.marks.iter().map(|mark| match mark.changes[0] {
            Change::OfficialMark { exact_atoms } => exact_atoms, _ => unreachable!(),
        }).collect();
        assert_eq!(marks, vec![200 * scale, 201 * scale + scale / 2]);
        let missing = [pair(1, 101 * scale, None)];
        assert!(MarkUpdateLaw::of(&missing).unwrap_err().starts_with("Unknown"));
    }

    /// With ω = 1 each lot ahead of an order at its touch leaves at κ;
    /// ω ≠ 1 (needs the level) and an order behind its touch are Unknown.
    #[test]
    fn queue_ahead_leaves_at_the_base_rate() {
        use crate::control::model::{CalibrationInformation, QueueRemovalEvidence, QueueRemovalLaw};
        let information = CalibrationInformation {
            prior_information: 0.0, prior_vector: 0.0, information: 0.0, vector: 0.0, forgetting_per_second: 0.0, labels: 0,
        };
        let evidence = QueueRemovalEvidence {
            entry_cohorts: std::sync::Arc::from(Vec::new()), removed_lots: [0.0; 2], lot_seconds: [0.0; 2], added_lots: [0.0; 2], level_seconds: [0.0; 2], depth: Vec::new(),
            reached_generations: 0, unreached_generations: 0, informative_generations: 0,
            odds_score: 0.0, odds_information: 0.0, information,
        };
        let rows = rows();
        let aligned = response(2.0, 0.0);
        let mut removal = QueueRemovalLaw { per_lot_second: [0.25, 0.5], ahead_odds: 1.0, evidence };
        let mut state = flat();
        state.core.orders[0] = Some(crate::control::kernel::joint_fill::Order {
            key: crate::joint::control::OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 4, remaining: 1,
        });
        let mut production = law(&rows, &aligned);
        production.queue = Some(&removal);
        let mut events = Vec::new();
        production.queue_removals(&state, &mut events).unwrap();
        assert_eq!(events.len(), 1);
        assert!((events[0].rate - 1.0).abs() < 1e-15);
        assert!(matches!(events[0].marks[0].changes[0], Change::RemoveAhead { side: 0, price_ticks: 100, lots: 1 }));
        let mut behind = state;
        behind.core.orders[0].as_mut().unwrap().price_ticks = 99;
        assert!(production.queue_removals(&behind, &mut Vec::new()).unwrap_err().starts_with("Unknown"));
        removal.ahead_odds = 2.0;
        let mut production = law(&rows, &aligned);
        production.queue = Some(&removal);
        assert!(production.queue_removals(&state, &mut Vec::new()).unwrap_err().starts_with("Unknown"));
    }

    /// The visible best level (§3–§4): additions α join behind; with an
    /// own order at the best (2 ahead of L = 5, ω = 2, κ = 0.25) one lot
    /// ahead leaves at ωκL/(ωa + L − a) = 2.5/7 and one behind at 1.25/7,
    /// together κL; with no own order the last lot leaves only with a move
    /// (κ(L − 1)). A new generation joins behind the whole level at the
    /// best, sets the best with nothing ahead inside the spread, and is
    /// Unknown behind the best.
    #[test]
    fn displayed_levels_drive_the_queue_and_the_join() {
        use crate::control::kernel::joint_fill::{CommandKind, Order, PendingCommand, RequestedOrder};
        use crate::control::model::{CalibrationInformation, QueueRemovalEvidence, QueueRemovalLaw};
        use crate::joint::control::OrderKey;
        let information = CalibrationInformation {
            prior_information: 0.0, prior_vector: 0.0, information: 0.0, vector: 0.0, forgetting_per_second: 0.0, labels: 0,
        };
        let evidence = QueueRemovalEvidence {
            entry_cohorts: std::sync::Arc::from(Vec::new()), removed_lots: [0.0; 2], lot_seconds: [0.0; 2],
            added_lots: [3.0, 0.0], level_seconds: [2.0, 1.0], depth: Vec::new(),
            reached_generations: 0, unreached_generations: 0, informative_generations: 0,
            odds_score: 0.0, odds_information: 0.0, information,
        };
        let removal = QueueRemovalLaw { per_lot_second: [0.25, 0.5], ahead_odds: 2.0, evidence };
        let rows = rows();
        let aligned = response(2.0, 0.0);
        let mut production = law(&rows, &aligned);
        production.queue = Some(&removal);
        let mut state = flat();
        state.core.touch_lots = [Some(5), Some(2)];
        state.core.orders[0] = Some(Order { key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 2, remaining: 1 });
        let mut events = Vec::new();
        production.levels(&state, &mut events).unwrap();
        let rates: Vec<f64> = events.iter().map(|event| event.rate).collect();
        assert_eq!(rates.len(), 4);
        for (rate, exact) in rates.iter().zip([1.5, 5.0 / 7.0, 3.75 / 7.0, 0.5]) {
            assert!((rate - exact).abs() < 1e-15, "{rates:?}");
        }
        assert!((rates[1] + rates[2] - 0.25 * 5.0).abs() < 1e-15);
        assert!(matches!(events[1].marks[0].changes.as_slice(),
            [Change::RemoveAhead { side: 0, lots: 1, .. }, Change::LevelRemove { side: 0, lots: 1 }]));

        let post = |price_ticks| PendingCommand {
            id: 7, kind: CommandKind::Post, key: OrderKey { id: 9, generation: 1 },
            replacement: Some(RequestedOrder { price_ticks, lots: 2 }),
        };
        let mut open = flat();
        open.core.economic_bbo_atoms = Some([100, 103]);
        open.core.touch_lots = [Some(5), Some(2)];
        let at_best = installation(&open.core, 0, post(100), 1).unwrap();
        assert!(matches!(at_best.as_slice(), [Change::Resolve { effect: Effect::Replace(order), .. }] if order.ahead == 5));
        let inside = installation(&open.core, 0, post(101), 1).unwrap();
        assert!(matches!(inside.as_slice(), [
            Change::EconomicBbo(Some([101, 103])), Change::LevelSet { side: 0, lots: 0 },
            Change::Resolve { effect: Effect::Replace(order), .. },
        ] if order.ahead == 0));
        assert!(installation(&open.core, 0, post(99), 1).unwrap_err().starts_with("Unknown"));
        assert!(installation(&open.core, 0, post(103), 1).is_err());
    }

    /// A moved best takes its new level from the touch depth law (each
    /// moved side, probabilities multiplied); a best left with no external
    /// lot and no own order moves away by the shift law's moves of that
    /// side alone, then takes a worsened level.
    #[test]
    fn moved_and_vacated_best_levels_take_the_touch_depth_law() {
        use crate::control::model::TouchDepthLaw;
        let touch = TouchDepthLaw {
            lot_atoms: 1,
            after_shift: [[vec![(1, 0.5), (3, 0.5)], vec![(4, 1.0)]], [vec![(1, 1.0)], vec![(2, 1.0)]]],
            observations: [[2, 1], [1, 1]],
        };
        let rows = rows();
        let aligned = response(2.0, 0.0);
        let mut production = law(&rows, &aligned);
        production.touch = Some(&touch);
        production.shift = Ok(ShiftLaw { rate: 1.0, marks: vec![([-2, 0], 0.25), ([-1, 0], 0.25), ([1, 1], 0.5)] });
        let mut state = flat();
        state.core.touch_lots = [Some(5), Some(2)];
        let shift = JointMark {
            probability: 0.5, changes: vec![Change::EconomicBbo(Some([101, 102]))], condition: 0, phase: None, observed: true,
        };
        let mut marks = Vec::new();
        production.complete(&state, shift, &mut marks, 0).unwrap();
        // Bid improved (1 or 3 lots), ask worsened (2 lots).
        let sets: Vec<(f64, Vec<(usize, u64)>)> = marks.iter().map(|mark| (mark.probability, mark.changes.iter().filter_map(|change| match change {
            Change::LevelSet { side, lots } => Some((*side, *lots)), _ => None,
        }).collect())).collect();
        assert_eq!(sets, vec![(0.25, vec![(0, 1), (1, 2)]), (0.25, vec![(0, 3), (1, 2)])]);

        state.core.touch_lots = [Some(1), Some(2)];
        let last = JointMark {
            probability: 1.0, changes: vec![Change::LevelRemove { side: 0, lots: 1 }], condition: 0, phase: None, observed: true,
        };
        let mut marks = Vec::new();
        production.complete(&state, last, &mut marks, 0).unwrap();
        let moved: Vec<(f64, [i64; 2])> = marks.iter().map(|mark| (mark.probability, mark.changes.iter().rev().find_map(|change| match change {
            Change::EconomicBbo(Some(bbo)) => Some(*bbo), _ => None,
        }).unwrap())).collect();
        assert_eq!(moved, vec![(0.5, [98, 101]), (0.5, [99, 101])]);
        assert!(marks.iter().all(|mark| matches!(mark.changes.last(), Some(Change::LevelSet { side: 0, lots: 4 }))));
    }

    /// A print that fills an own order is reported with it at the law's
    /// immediate share and later otherwise; until the report the Trader
    /// sees the order and the position as before the fill, and the report
    /// clock runs at the law's delayed rate.
    #[test]
    fn own_fills_are_reported_on_the_private_clock() {
        use crate::control::kernel::generator::Observable;
        use crate::control::kernel::joint_fill::Order;
        use crate::control::model::ReportDelayLaw;
        use crate::joint::control::OrderKey;
        let report = ReportDelayLaw { reports: 3, immediate: 1, delayed_seconds: 2.0 };
        let rows = rows();
        let aligned = response(2.0, 0.0);
        let mut production = law(&rows, &aligned);
        production.report = Some(&report);
        let mut state = flat();
        let order = Order { key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 2 };
        state.core.orders[0] = Some(order);
        let print = JointMark {
            probability: 1.0, changes: vec![Change::Serve { side: 0, price_ticks: 100, lots: 1 }], condition: 0, phase: None, observed: true,
        };
        let mut marks = Vec::new();
        production.report_split(&state, print, &mut marks).unwrap();
        assert_eq!(marks.len(), 2);
        assert!((marks[0].probability - 1.0 / 3.0).abs() < 1e-15 && matches!(marks[0].changes.last(), Some(Change::Report { side: 0 })));
        assert!((marks[1].probability - 2.0 / 3.0).abs() < 1e-15 && marks[1].changes.len() == 1);
        let mut later = state;
        later.core.apply_change([0; 2], marks[1].changes[0]).unwrap();
        assert_eq!(later.core.inventory, 1);
        let seen = Observable::of(&later);
        assert_eq!((seen.inventory, seen.orders[0].map(|order| order.remaining)), (0, Some(2)));
        let mut events = Vec::new();
        production.reports(&later, &mut events).unwrap();
        assert!(matches!(events.as_slice(), [event] if event.rate == 1.0 && matches!(event.marks[0].changes[0], Change::Report { side: 0 })));
        production.report = None;
        assert!(production.reports(&later, &mut Vec::new()).unwrap_err().starts_with("Unknown"));
    }

    /// An effect seen before its receipt: the receipt arrives at the whole
    /// answer rate of the command's current phase (its outcome is known),
    /// the phase ages as before, and the receipt resolves the command with
    /// the outcome already applied.
    #[test]
    fn an_applied_effect_awaits_its_receipt_on_the_answer_clock() {
        use crate::control::kernel::joint_fill::{AwaitingReceipt, CommandOutcome, Order, PendingCommand, RequestedOrder};
        use crate::control::kernel::phases::{Phase, PhaseLaw};
        use crate::joint::control::OrderKey;
        let rows = rows();
        let aligned = response(2.0, 0.0);
        let mut production = law(&rows, &aligned);
        production.phases[0] = Ok(PhaseLaw {
            immediate: [0.0; 3],
            phases: vec![Phase { answer: [2.0, 0.0, 0.5], advance: 1.0 }, Phase { answer: [3.0, 0.0, 0.0], advance: 0.0 }],
            breakpoints: vec![0.1],
        });
        let mut state = flat();
        let key = OrderKey { id: 3, generation: 1 };
        state.core.pending[0] = Some(PendingCommand {
            id: 9, kind: CommandKind::Post, key, replacement: Some(RequestedOrder { price_ticks: 100, lots: 1 }),
        });
        state.core.orders[0] = Some(Order { key, price_ticks: 100, ahead: 0, remaining: 1 });
        state.core.awaiting_receipt[0] = Some(AwaitingReceipt { outcome: CommandOutcome::Installed, outcome_support_ns: [0; 2] });
        let mut events = Vec::new();
        production.commands(&state, &mut events).unwrap();
        assert_eq!(events.len(), 2);
        assert!(events[0].rate == 2.5 && matches!(events[0].marks[0].changes.as_slice(), [Change::Receipt { side: 0, command: 9 }])
            && events[0].marks[0].phase == Some([0, 0]));
        assert!(events[1].rate == 1.0 && events[1].marks[0].changes.is_empty() && events[1].marks[0].phase == Some([1, 0]));
        let mut aged = state;
        aged.phase = [1, 0];
        events.clear();
        production.commands(&aged, &mut events).unwrap();
        assert!(matches!(events.as_slice(), [event] if event.rate == 3.0));
        let mut received = state;
        received.core.apply_change([0; 2], events[0].marks[0].changes[0]).unwrap();
        assert!(received.core.pending[0].is_none() && received.core.awaiting_receipt[0].is_none());
        assert_eq!(received.core.orders[0], Some(Order { key, price_ticks: 100, ahead: 0, remaining: 1 }));
    }

    /// Rows from the production law: a flat state whose trade marks are
    /// all aligned builds; with unaligned mass the row is Missing.
    #[test]
    fn production_rows_follow_the_alignment_decision() {
        let contract = crate::control::kernel::joint_fill::tests::test_contract();
        let economics = crate::control::kernel::generator::tests_support::economics(&contract);
        let rows = rows();
        for (response, built) in [(response(2.0, 0.0), true), (response(2.0, 1.0), false)] {
            let production = law(&rows, &response);
            let mut representatives = Representatives::default();
            representatives.add_exposure(flat(), 1.0, 1).unwrap();
            let joint = build_rows(&mut representatives, &production, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
            assert_eq!(joint.status[0] == RowStatus::Built, built, "{:?}", joint.status[0]);
        }
    }
}
