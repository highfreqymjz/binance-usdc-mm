//! Public first-arrival probability and holding moments for the joint
//! economic kernel. Public events are conditioned on the observed market
//! cut. The path kernel attaches private command events and retains
//! unresolved order obligations.
use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items};
use super::market::Touch;
use super::model::{ExecutionLaw, MarketLaw};
use crate::Result;
pub(crate) mod joint_fill;

/// The cut a review is formed at: the committed market state and the laws
/// in force (final design §4).
#[derive(Clone)]
pub struct KernelInput<'a> {
    pub now_ns: u64,
    pub law: &'a MarketLaw,
    pub execution: &'a ExecutionLaw,
    /// Hawkes memory coordinates at the cut, h[channel][basis].
    pub memory_h: &'a [Vec<f64>],
    /// Baseline covariates at the cut.
    pub features: &'a [f64],
    pub touch: Touch,
    /// Review horizon of the local event law, in seconds.
    pub horizon_seconds: f64,
    /// Conditional BBO price response of the market law (K1), when
    /// published. This is not an Official Mark transition law.
    pub price_response: Option<&'a crate::joint::response::PriceResponse>,

}

/// Shared strata for prediction and prospective execution evidence.
pub const ARRIVAL_BOUNDARIES_NS: [u64; 6] = [
    1_000_000,
    5_000_000,
    20_000_000,
    100_000_000,
    500_000_000,
    2_000_000_000,
];

/// Shared public inputs of a frozen comparison cut.
pub struct InventoryReview {
    hazards: PublicArrivalHazards,
    market_parameters_sha256: String,
    touch: Touch,
}

impl InventoryReview {
    pub fn live(
        input: &KernelInput<'_>,
        operating_end_ns: u64,
        review_end_ns: u64,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if review_end_ns > operating_end_ns
            || review_end_ns.checked_sub(input.now_ns)
                .is_none_or(|duration| duration == 0 || duration as f64 / 1e9 != input.horizon_seconds)
        {
            return Err("inventory review deadline differs from its kernel horizon".into());
        }
        input.validate()?;
        let shift = PublicArrivalHazards::shift_rates(input.execution)?;
        let beta = &input.law.parameters.beta;
        reserve_solver_items::<f64>(work, beta.len())?;
        Ok(Self {
            hazards: PublicArrivalHazards { shift, beta: beta.clone() },
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            touch: input.touch.clone(),
        })
    }

    /// Public first arrivals on a partition ending at the next actual
    /// boundary, including its survival atom. The intensity coefficients
    /// are shared across panels and depend only on the public input support.
    /// Private clocks and public marks are outside this measure.
    pub(super) fn conditional_public_panels(
        &self,
        hawkes: &PublicHawkesState<'_>,
        features: &[Interval],
        incoming_ns: [u64; 2],
        boundaries_ns: &[u64],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<PublicArrivalCell>> {
        let [first, last] = incoming_ns;
        if hawkes.law.parameters_sha256 != self.market_parameters_sha256
            || first > last
            || boundaries_ns.len() < 2
            || boundaries_ns[0] != first
            || boundaries_ns[1] < last
            || boundaries_ns.windows(2).any(|ends| ends[0] >= ends[1])
        {
            return Err("invalid public successor partition".into());
        }
        let hazards = &self.hazards;
        let (baseline, coefficients) = hawkes.rates(features, work)?;
        let rates = (&baseline[..], &coefficients[..]);
        let panels = boundaries_ns.len() - 1;
        let sources = baseline.len().saturating_add(hazards.shift.len());
        let capacity = panels.saturating_mul(sources).saturating_add(1);
        reserve_solver_items::<PublicArrivalCell>(work, capacity)?;
        work.charge(capacity)?;
        let mut cells = Vec::with_capacity(capacity);
        for (index, ends) in boundaries_ns.windows(2).enumerate() {
            let [from_ns, to_ns] = [ends[0], ends[1]];
            let from = public_elapsed_ns(incoming_ns, [from_ns; 2])?;
            let to = public_elapsed_ns(incoming_ns, [to_ns; 2])?;
            // Both endpoints depend on the same incoming time. Keep the
            // exact width when the whole panel follows the incoming cell.
            let span = public_elapsed_ns(
                [from_ns, from_ns.max(last)],
                [to_ns; 2],
            )?;
            let panel = hazards.arrival_panel(from, to, span, rates, work)?;
            for (source, (mass, first_moment)) in panel.sources.into_iter().enumerate() {
                if mass.upper == 0.0 {
                    continue;
                }
                let source = if source < baseline.len() {
                    RowSource::Channel(source)
                } else {
                    RowSource::Shift(source - baseline.len())
                };
                cells.push(PublicArrivalCell { source, time_support_ns: [from_ns, to_ns], mass, first_moment });
            }
            if index + 1 == panels && panel.survival_at_end.upper > 0.0 {
                cells.push(PublicArrivalCell {
                    source: RowSource::Deadline,
                    time_support_ns: [to_ns; 2],
                    mass: panel.survival_at_end,
                    first_moment: panel.survival_at_end.mul(to)?.max(Interval::point(0.0)),
                });
            }
        }
        if !Interval::sum(cells.iter().map(|cell| cell.mass))?.contains(1.0) {
            return Err("public first-arrival cells do not enclose unit mass".into());
        }
        Ok(cells)
    }

    /// Materialize the public first-arrival marginal. A retained print
    /// bounds possible ordinary service, but does not identify private FIFO
    /// service when depth and private events can interleave.
    fn economic_public_successors_from(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        state: &joint_fill::State,
        incoming_ns: [u64; 2],
        end: u64,
        command_receipts: [Option<CommandReceiptSupport>; 2],
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<joint_fill::ConditionalEvent>> {
        if cut.now_ns != input.now_ns
            || cut.memory_h.as_slice() != input.memory_h
            || cut.features.as_slice() != input.features
            || cut.touch != input.touch
            || cut.touch != self.touch
            || cut.book.invalid.is_some()
            || cut.book.coverage.is_none()
            || cut.book.receive_ns > cut.now_ns
            || cut.official_mark.receive_ns > cut.now_ns
            || cut.official_mark_risk.is_none()
            || end <= cut.now_ns
            || end > cut.operating_end_ns
            || incoming_ns[0] < cut.now_ns
            || incoming_ns[0] > incoming_ns[1]
            || incoming_ns[1] != state.time
            || incoming_ns[0] >= end
            || state.time > end
        {
            return Err("joint public successors require one evidenced Core market cut".into());
        }
        let risk = cut.official_mark_risk.ok_or("joint public successors lack Mark path evidence")?;
        let depth_history_matches_cut = risk.depth_transitions.last()
            .is_some_and(|transition| transition.ends_at_book(cut.book));
        let opening_mark_exact = cut.official_mark.exact_atoms()?;
        let mark_history_matches_cut = risk.receipt_pairs.last().is_some_and(|pair| {
            pair.receive_ns[1] == cut.official_mark.receive_ns
                && pair.exact_atoms[1] == opening_mark_exact
        });
        let unchanged_mark =
            risk.variation == super::mark_risk::MarkVariation::ZERO
            || cut.mark_domain_ticks.lower == cut.mark_domain_ticks.upper;
        // The public projection has no update for private queue or
        // command state. Only use it on a settled path with fixed Mark.
        let project_public = state.settled() && unchanged_mark
            && matches!(&cut.unallocated, Ok([0, 0])) && cut.own_price_bounds.is_empty();
        if state.market != 0 && !project_public {
            return Err("joint market continuation lost its fixed private state or Official Mark".into());
        }
        let mut outstanding_funding = cut.funding_horizon.into_iter()
            .flat_map(|horizon| horizon.settlements.iter().rev())
            .filter(|payment| state.last_funding_ns.is_none_or(|booked| booked < payment.latest_ns));
        let next_funding = outstanding_funding.next();
        let following_funding = outstanding_funding.next();
        // A public survival branch with neither working nor in-flight
        // orders fixes inventory. If Official Mark is fixed as well, the
        // settlement cash is independent of where in its clock support the
        // payment lands. Publish it at the end of that support so earlier
        // branches still carry the unbooked settlement.
        let funding_window = next_funding.filter(|payment| {
            unchanged_mark
                && state.time < payment.earliest_ns && payment.latest_ns <= end
                && following_funding.is_none_or(|following| payment.latest_ns < following.earliest_ns)
        });
        let stop = funding_window.map_or(end, |payment| payment.latest_ns);
        let no_funding_before_end = next_funding.is_none_or(|payment| payment.earliest_ns > end);
        let identified_deadline = state.settled() && unchanged_mark
            && (funding_window.is_some() || no_funding_before_end);
        let materialized = (|| -> Result<Vec<joint_fill::ConditionalEvent>> {
            let mut events = Vec::new();
            let mut emit = |
                cell: PublicArrivalCell,
                trade: Option<PublicTradeSupport>,
                successor_market: Option<usize>,
                receipts: [Option<CommandReceipt>; 2],
                public_parent: (usize, Interval),
                probability: Interval,
                split: bool,
                work: &mut dyn SolverWork,
            | -> Result<()> {
                if probability.upper == 0.0 {
                    return Ok(());
                }
                if events.len() == events.capacity() {
                    let additional = events.capacity().max(1);
                    reserve_solver_items::<joint_fill::ConditionalEvent>(work, additional)?;
                    events.try_reserve_exact(additional)
                        .map_err(|_| "joint public successor allocation failed")?;
                }
                let public_survival = cell.source == RowSource::Deadline;
                let identified = identified_deadline && public_survival;
                let mut changes = Vec::new();
                let time_support = cell.time_support_ns;
                if identified && let Some(payment) = funding_window {
                    reserve_solver_items::<joint_fill::Change>(work, 1)?;
                    changes.push(joint_fill::Change::FundingRateSupport {
                        window_ns: [payment.earliest_ns, payment.latest_ns],
                        rate: payment.rate,
                        cash: Interval::point(payment.cash.at(state.inventory)),
                    });
                }
                let knowledge = if identified || successor_market.is_some() {
                    joint_fill::SuccessorKnowledge::Bounded
                } else {
                    joint_fill::SuccessorKnowledge::Unidentified(PublicSuccessorSupport {
                        source: cell.source,
                        trade,
                        depth_history_matches_cut,
                        mark_history_matches_cut,
                        receipts,
                        resource_limited: false,
                    })
                };
                let holding_moment = if split {
                    let elapsed = public_elapsed_ns(incoming_ns, cell.time_support_ns)?;
                    let complement = cell.mass.sub(probability)?.probability()?;
                    let inherited = cell.first_moment.sub(complement.mul(elapsed)?)?;
                    let by_clock = probability.mul(elapsed)?.max(Interval::point(0.0));
                    Some(by_clock.clamp(inherited.lower, inherited.upper)?)
                } else {
                    Some(cell.first_moment)
                };
                events.push(joint_fill::ConditionalEvent {
                    event: joint_fill::Event {
                        mass: 0.0,
                        time: time_support[1],
                        market: successor_market.unwrap_or(state.market),
                        changes,
                    },
                    probability,
                    public_parent: Some(public_parent),
                    time_support_ns: time_support,
                    holding_moment,
                    successor_knowledge: knowledge,
                });
                Ok(())
            };
            let key = (state.market, incoming_ns, stop, project_public, no_funding_before_end);
            if !partitions.cells.contains_key(&key) {
                reserve_solver_items::<(EconomicPublicPartitionKey, Vec<EconomicPublicCell>)>(work, 1)?;
                let cells = self.economic_public_partition(cut, input, key, partitions, work)?;
                partitions.cells.insert(key, cells);
            }
            let cells = &partitions.cells[&key];
            let branches = |side: usize| {
                command_receipts[side].map_or_else(
                    CommandReceiptSupport::unrestricted,
                    |receipt| receipt.branches,
                )
            };
            let bid = branches(0);
            let ask = branches(1);
            let branch_count = |branches: &[ReceiptBranch; 7]| {
                branches.iter().filter(|(_, mass)| mass.upper > 0.0).count()
            };
            let split = command_receipts.iter().any(Option::is_some);
            let one = Interval::point(1.0);
            work.charge(cells.len().saturating_mul(branch_count(&bid).saturating_mul(branch_count(&ask))))?;
            for &EconomicPublicCell { arrival: cell, trade, successor_market, public_parent } in cells {
                if !split {
                    emit(cell, trade, successor_market, [None; 2], public_parent, cell.mass, false, work)?;
                    continue;
                }
                // All three marginals refer to the same conditioning node.
                // No public/private or cross-side independence is assumed.
                for (bid_by, bid_mass) in bid.into_iter().filter(|(_, mass)| mass.upper > 0.0) {
                    for (ask_by, ask_mass) in ask.into_iter().filter(|(_, mass)| mass.upper > 0.0) {
                        let lower = cell.mass.add(bid_mass)?.add(ask_mass)?
                            .sub(one)?.sub(one)?.lower.max(0.0);
                        let upper = cell.mass.upper.min(bid_mass.upper).min(ask_mass.upper);
                        emit(
                            cell, trade, successor_market, [bid_by, ask_by], public_parent,
                            Interval::new(lower, upper)?, true, work,
                        )?;
                    }
                }
            }
            Ok(events)
        })();
        match materialized {
            Ok(events) => Ok(events),
            Err(error) if super::inventory::solver_resource_exhausted(&error.to_string()) => {
                Self::economic_unread_successor(state, incoming_ns, end, true, work)
            }
            Err(error) => Err(error),
        }
    }

    fn economic_unread_successor(
        state: &joint_fill::State,
        incoming_ns: [u64; 2],
        end: u64,
        resource_limited: bool,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<joint_fill::ConditionalEvent>> {
        work.reserve_memory(std::mem::size_of::<joint_fill::ConditionalEvent>())?;
        Ok(vec![joint_fill::ConditionalEvent {
            event: joint_fill::Event {
                mass: 0.0,
                time: end,
                market: state.market,
                changes: Vec::new(),
            },
            probability: Interval::point(1.0),
            public_parent: None,
            time_support_ns: [incoming_ns[0], end],
            holding_moment: None,
            successor_knowledge: joint_fill::SuccessorKnowledge::Unidentified(
                PublicSuccessorSupport {
                    source: RowSource::Unresolved,
                    trade: None,
                    depth_history_matches_cut: false,
                    mark_history_matches_cut: false,
                    receipts: [None; 2],
                    resource_limited,
                },
            ),
        }])
    }

    /// Add private queue service events (Serve/ServeGeneration) adjusted by the
    /// calibrated queue removal odds ω. The public first-arrival measure
    /// conditions on the observed aggregate trades and touch shifts; the
    /// private FIFO service of our own resting generations occurs at a
    /// relative rate ω compared to the base law (ω = 1). We add these as
    /// additional event branches with probability mass proportional to ω.
    fn economic_public_partition(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        (market, incoming_ns, stop, project_public, no_funding_before_end): EconomicPublicPartitionKey,
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<EconomicPublicCell>> {
        let (hawkes, features, bbo, touch_atoms) = if market == 0 {
            let opening = PublicHawkesState::at_cut(input, work)?;
            let hawkes = if incoming_ns == [input.now_ns; 2] {
                opening
            } else {
                opening.after_event(public_elapsed_ns([input.now_ns; 2], incoming_ns)?, None, work)?
            };
            reserve_solver_items::<Interval>(work, input.features.len())?;
            let features = input.features.iter().copied().map(Interval::point).collect::<Vec<_>>();
            let touch_atoms = cut.book.bids.last_key_value().zip(cut.book.asks.first_key_value())
                .map(|((_, &bid), (_, &ask))| [bid, ask]);
            (hawkes, features, Some([input.touch.bid_ticks, input.touch.ask_ticks]), touch_atoms)
        } else {
            let node = partitions.markets.get(market - 1)
                .ok_or("joint public partition has no conditioning state")?;
            reserve_solver_items::<Interval>(work, node.memory.len().saturating_add(node.features.len()))?;
            let hawkes = PublicHawkesState { law: input.law, memory: node.memory.clone() };
            // A funding or calendar survival atom may have advanced the
            // clock without changing this market coordinate.
            let hawkes = if node.time_support_ns == incoming_ns {
                hawkes
            } else {
                hawkes.after_event(public_elapsed_ns(node.time_support_ns, incoming_ns)?, None, work)?
            };
            (hawkes, node.features.clone(), node.bbo, node.touch_atoms)
        };
        let mut stops = [stop; ARRIVAL_BOUNDARIES_NS.len() + 2];
        stops[0] = incoming_ns[0];
        let mut last = 1;
        for offset in ARRIVAL_BOUNDARIES_NS {
            let Some(at) = incoming_ns[0].checked_add(offset).filter(|&at| at < stop) else {
                break;
            };
            if at >= incoming_ns[1] {
                stops[last] = at;
                last += 1;
            }
        }
        let can_project = |cell: PublicArrivalCell| {
            let last = cell.time_support_ns[1];
            // A continuous public event can stop the empty reference in
            // the final panel. A Funding window must travel with the path
            // if it can have started by the event's stopping time.
            project_public && incoming_ns[1] < last && (last < stop || no_funding_before_end)
        };
        let mut cells = Vec::new();
        let mut retain = |
            public_parent: (usize, Interval),
            cell: PublicArrivalCell,
            trade: Option<PublicTradeSupport>,
            next: Option<&PublicHawkesState<'_>>,
            work: &mut dyn SolverWork,
        | -> Result<()> {
            if cells.len() == cells.capacity() {
                let additional = cells.capacity().max(1);
                reserve_solver_items::<EconomicPublicCell>(work, additional)?;
                cells.try_reserve_exact(additional)
                    .map_err(|_| "joint public partition allocation failed")?;
            }
            let successor_market = if can_project(cell) && let Some(next) = next
            {
                let mark = trade.and_then(|trade| trade.aligned);
                Some(partitions.push_market_node(input, next, cell.time_support_ns, mark, work)?)
            } else {
                None
            };
            cells.push(EconomicPublicCell { arrival: cell, trade, successor_market, public_parent });
            Ok(())
        };
        for (index, cell) in self.conditional_public_panels(
            &hawkes,
            &features,
            incoming_ns,
            &stops[..=last],
            work,
        )?.into_iter().enumerate() {
            let public_parent = (index, cell.mass);
            let is_aggregate_trade = match cell.source {
                RowSource::Channel(channel) => matches!(
                    input.law.parameters.channels
                        .get(channel)
                        .ok_or("public successor names an unknown market channel")?
                        .kind,
                    crate::joint::hawkes::EventKind::ConsumeBid
                        | crate::joint::hawkes::EventKind::ConsumeAsk,
                ),
                RowSource::Shift(_) | RowSource::Deadline | RowSource::Unresolved => false,
            };
            if is_aggregate_trade {
                cell.trade_successors(
                    &hawkes,
                    incoming_ns,
                    bbo,
                    touch_atoms,
                    // The unread private suffix uses the full feasible depth
                    // support. Keep the whole quantity-cell mass together
                    // when none of its observed L2 refinements changes that
                    // suffix. Duplicating the parent bound over samples
                    // would allow mass from other public events to move here.
                    input.price_response.filter(|_| can_project(cell)),
                    work,
                    |next, piece, trade, work| retain(public_parent, piece, Some(trade), Some(next), work),
                )?;
            } else if can_project(cell) && matches!(cell.source, RowSource::Shift(_)) {
                let elapsed = public_elapsed_ns(incoming_ns, cell.time_support_ns)?;
                let next = hawkes.after_event(elapsed, None, work)?;
                retain(public_parent, cell, None, Some(&next), work)?;
            } else {
                retain(public_parent, cell, None, None, work)?;
            }
        }
        Ok(cells)
    }

    /// Open an economic review from the committed Core market cut using
    /// the public first-arrival marginal. The tail reader must retain every
    /// joint ordering compatible with each public cell, including reviews
    /// before that cell. The opening private-state law is supplied by the
    /// Core action builder. Unidentified-path economics are bounded from this
    /// cut's actual Mark, Funding, order and capital supports.
    fn economic_public_review_from(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        initial: Vec<(joint_fill::State, joint_fill::ConditionalMass)>,
        opening_coverage: OpeningQueueCoverage,
        plan: Option<&crate::joint::control::Plan>,
        boundary: joint_fill::ReviewBoundary,
        requests_at_cut: u32,
        price_running_risk: bool,
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<joint_fill::TerminalLaw> {
        if cut.now_ns != input.now_ns
            || cut.memory_h.as_slice() != input.memory_h
            || cut.features.as_slice() != input.features
            || cut.touch != input.touch
            || cut.touch != self.touch
            || cut.book.invalid.is_some()
            || cut.book.coverage.is_none()
            || cut.book.receive_ns > cut.now_ns
            || cut.official_mark.receive_ns > cut.now_ns
            || cut.official_mark_risk.is_none()
            || cut.funding_horizon.is_none()
            || cut.funding_time_support_ns[0] > cut.funding_time_support_ns[1]
        {
            return Err("joint public review requires one evidenced Core economic cut".into());
        }
        let risk = cut.official_mark_risk.ok_or("joint public review lacks Mark path evidence")?;
        risk.validate(&input.law.parameters_sha256, cut.now_ns, cut.operating_end_ns)?;
        input.execution.fill_price_residual.validate()?;
        let mark_scale = i128::from(cut.tick_atoms)
            .checked_mul(10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)))
            .filter(|scale| *scale > 0)
            .ok_or("joint Official Mark tick scale overflow")?;
        let current_mark_ticks = Interval::from_integer(cut.official_mark.exact_atoms()?)
            .div_positive(Interval::from_integer(mark_scale))?;
        if current_mark_ticks.lower < cut.mark_domain_ticks.lower
            || current_mark_ticks.upper > cut.mark_domain_ticks.upper
        {
            return Err("joint Official Mark lies outside the evidenced valuation domain".into());
        }
        let funding = cut.funding_horizon.ok_or("joint public review lacks Funding horizon evidence")?;
        let next_funding_matches_cut = funding.settlements.last().is_some_and(|settlement| {
            settlement.earliest_ns <= cut.funding_time_support_ns[0]
                && cut.funding_time_support_ns[1] <= settlement.latest_ns
        }) || (funding.settlements.is_empty()
            && cut.funding_time_support_ns[0] > cut.operating_end_ns);
        if funding.operating_end_ns != cut.operating_end_ns
            || funding.valid_until_ns < cut.operating_end_ns
            || funding.first_excluded_earliest_ns <= cut.operating_end_ns
            || !next_funding_matches_cut
            || !super::model::is_sha256(&funding.model_sha256)
            || !super::model::is_sha256(&funding.authorization_sha256)
            || !super::model::is_sha256(&funding.schedule_sha256)
            || !super::model::is_sha256(&funding.valuation_cut_sha256)
            || funding.settlements.windows(2).any(|pair|
                pair[0].earliest_ns <= pair[1].latest_ns)
            || funding.settlements.iter().any(|settlement|
                settlement.earliest_ns <= cut.now_ns
                    || settlement.latest_ns < settlement.earliest_ns
                    || settlement.latest_ns > cut.operating_end_ns
                    || settlement.rate.validate().is_err()
                    || !settlement.point_rate.is_finite()
                    || !settlement.rate.contains(settlement.point_rate)
                    || !settlement.point_data_weight.is_finite()
                    || settlement.point_data_weight < 0.0
                    || !super::model::is_sha256(&settlement.rate_evidence_sha256)
                    || settlement.cash.validate().is_err())
        {
            return Err("joint public review Funding evidence does not cover this cut".into());
        }
        funding.through.validate()?;
        let fixed_mark = risk.variation == super::mark_risk::MarkVariation::ZERO
            || cut.mark_domain_ticks.lower == cut.mark_domain_ticks.upper;
        let mark_at = |market| {
            if market == 0 || fixed_mark {
                Ok(cut.official_mark.clone())
            } else {
                Err("joint public review market is outside its Core cut".into())
            }
        };
        let maker_fee = super::reward::MakerFee::new(cut.contract, cut.now_ns)?
            .with_fee_residual_law(&input.execution.fee_residual)?;
        let unresolved_tail = |state: &joint_fill::State, path: joint_fill::UnresolvedPath| {
            Self::core_joint_tail_economics(
                cut,
                state,
                path,
                &maker_fee,
                &input.execution.fill_price_residual,
                price_running_risk,
            )
        };
        let economics = joint_fill::PathEconomics {
            contract: cut.contract,
            maker_fee: &maker_fee,
            fill_price_residual: &input.execution.fill_price_residual,
            requests_at_cut,
            official_mark: &mark_at,
            unresolved_tail: &unresolved_tail,
        };
        let end = cut.operating_end_ns.min(boundary.deadline_ns());
        let mut command_receipts = [None; 2];
        if let (OpeningQueueCoverage::Expanded, Some((state, _)), Some(latency)) = (
            opening_coverage, initial.first(), input.execution.confirmation_latency.as_ref(),
        ) {
            let checkpoint = funding.settlements.iter().rev()
                .map(|payment| payment.earliest_ns)
                .find(|&at| cut.now_ns < at && at < end)
                .unwrap_or_else(|| cut.now_ns + end.saturating_sub(cut.now_ns) / 2);
            for (side, support) in command_receipts.iter_mut().enumerate() {
                let Some(command) = state.pending[side].filter(|_| state.awaiting_receipt[side].is_none()) else {
                    continue;
                };
                let existing = cut.pending.iter().find(|existing| existing.command_id == command.id);
                let decision_ns = if let Some(existing) = existing {
                    if existing.sent_ns.is_none() || existing.booked_filled_lots > 0 {
                        continue;
                    }
                    existing.decision_ns
                } else {
                    let is_immediate = plan.is_some_and(|plan| plan.commands.iter()
                        .any(|candidate| candidate.id == command.id && candidate.after_ack.is_empty()));
                    if !is_immediate {
                        continue;
                    }
                    cut.now_ns
                };
                *support = CommandReceiptSupport::from_clock(
                    state, command, existing.is_some(), latency, decision_ns, checkpoint, end,
                )?;
            }
        }
        joint_fill::economic_review_from(
            initial.iter().copied(),
            cut.operating_end_ns,
            boundary,
            |state, incoming, limit, work| {
                if limit != end {
                    return Err("joint economic successor horizon differs from its Core cut".into());
                }
                match opening_coverage {
                    OpeningQueueCoverage::Expanded => {}
                    OpeningQueueCoverage::Unobserved => {
                        return Self::economic_unread_successor(state, incoming, end, false, work);
                    }
                    OpeningQueueCoverage::Budget => {
                        return Self::economic_unread_successor(state, incoming, end, true, work);
                    }
                }
                let mut receipts = [None; 2];
                if state.time == cut.now_ns && command_receipts.iter().any(Option::is_some) {
                    let index = initial.binary_search_by_key(state, |(opening, _)| *opening)
                        .map_err(|_| "receipt support lost its opening FIFO atom")?;
                    let opening_mass = initial[index].1.enclosure.lower;
                    for (conditioned, marginal) in receipts.iter_mut().zip(command_receipts) {
                        if let Some(marginal) = marginal {
                            *conditioned = Some(marginal.on_opening_atom(opening_mass)?);
                        }
                    }
                }
                self.economic_public_successors_from(
                    cut, input, state, incoming, end, receipts, partitions, work,
                )
            },
            &economics,
            work,
        )?.with_fill_price_residual(&input.execution.fill_price_residual)
    }

    /// Build the opening joint state directly from the Core cut. The queue
    /// beliefs on the two sides are kept as a support coupling. A missing
    /// belief uses every position within its Core depth bound. A single
    /// unread tail retains the exposure when depth is unobserved or the
    /// work budget prevents expansion.
    fn core_initial_joint_states(
        cut: &super::select::ControlInputs<'_>,
        plan: Option<&crate::joint::control::Plan>,
        work: &mut dyn SolverWork,
    ) -> Result<(Vec<(joint_fill::State, joint_fill::ConditionalMass)>, OpeningQueueCoverage)> {
        fn queue_atoms(
            order: &super::execution::OrderBelief,
            fallback_upper: Option<i64>,
            work: &mut dyn SolverWork,
        ) -> Result<Vec<(u64, Interval)>> {
            if let Some(belief) = &order.queue_ahead {
                work.charge(belief.atoms().len())?;
                reserve_solver_items::<(u64, Interval)>(work, belief.atoms().len())?;
                return belief.atoms().iter().map(|&(lots, mass)| {
                    let ahead = u64::try_from(lots).map_err(|_| "negative Core FIFO belief")?;
                    Ok((ahead, Interval::point(mass).probability()?))
                }).collect();
            }
            let upper = match (fallback_upper, order.same_level_ahead_lots) {
                (Some(current), Some(tracked)) => Some(current.min(tracked)),
                (current, tracked) => current.or(tracked),
            }.ok_or("Unknown: working order has no FIFO support or covered depth bound")?;
            let upper = u64::try_from(upper).map_err(|_| "negative Core FIFO limit")?;
            let count = usize::try_from(upper.checked_add(1).ok_or("FIFO support size overflow")?)
                .map_err(|_| "FIFO support size overflow")?;
            work.charge(count)?;
            reserve_solver_items::<(u64, Interval)>(work, count)?;
            let mass = if upper == 0 { Interval::point(1.0) } else { Interval::new(0.0, 1.0)? };
            Ok((0..=upper).map(|ahead| (ahead, mass)).collect())
        }

        let mut orders = [None; 2];
        let mut queue_orders = [None; 2];
        for order in cut.orders.iter().filter(|order| order.remaining_lots > 0) {
            if order.reduce_only {
                return Err("joint economic kernel requires protective-order successor evidence".into());
            }
            let pending_post = cut.pending.iter().any(|command| {
                command.order_id == order.order_id
                    && command.operation == super::model::CommandOperation::Post
            });
            if pending_post && !order.resting {
                continue;
            }
            if !matches!(order.side, -1 | 1) {
                return Err("joint Core cut has an order on an invalid side".into());
            }
            let side = usize::from(order.side < 0);
            if orders[side].is_some() {
                return Err("joint Core cut has more than one working order on a side".into());
            }
            let generation = order.generation;
            let ahead = order
                .queue_ahead
                .as_ref()
                .and_then(|belief| belief.deepest().try_into().ok())
                .or_else(|| order.same_level_ahead_lots.and_then(|lots| lots.max(0).try_into().ok()))
                .unwrap_or(0);
            orders[side] = Some(joint_fill::Order {
                generation,
                price_ticks: order.price_ticks,
                ahead,
                remaining: order.remaining_lots as u64,
            });
            let price_atoms = order.price_ticks.checked_mul(cut.tick_atoms)
                .ok_or("joint working order price exceeds native precision")?;
            let fallback = super::execution::covered_depth_lots(
                cut.book, order.side, price_atoms, cut.lot_atoms,
            );
            queue_orders[side] = Some((order, fallback));
        }

        let mut pending = [None; 2];
        let mut awaiting_receipt = [None; 2];
        let mut deferred = [None; 2];
        for command in &cut.pending {
            if !matches!(command.side, -1 | 1) {
                return Err("joint Core command has an invalid physical side".into());
            }
            let side = usize::from(command.side < 0);
            if command.waiting_after_ack.is_none() && pending[side].is_some() {
                return Err("joint Core cut has more than one command on a side".into());
            }
            if command.command_id == 0 {
                return Err("joint Core command has no committed identity".into());
            }
            let observed_order = cut.orders.iter()
                .find(|order| order.order_id == command.order_id)
                .filter(|order| order.resting && order.remaining_lots > 0);
            let (generation, kind, replacement, observed_outcome) = match command.operation {
                super::model::CommandOperation::Post => {
                    if let Some(order) = observed_order {
                        if order.generation != command.order_generation {
                            return Err("joint observed Post generation differs from its Core command".into());
                        }
                        let sent_ns = command.sent_ns
                            .ok_or("joint observed Post has no durable send time")?;
                        if sent_ns > cut.now_ns {
                            return Err("joint observed Post send follows the Core cut".into());
                        }
                        (
                            order.generation,
                            joint_fill::CommandKind::Post,
                            Some(joint_fill::RequestedOrder {
                                price_ticks: order.price_ticks,
                                lots: u64::try_from(order.remaining_lots)
                                    .map_err(|_| "joint observed Post remainder is negative")?,
                            }),
                            Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                        )
                    } else if command.fully_filled_generation == Some(command.order_generation) {
                        let (_, price, _) = command.post.ok_or("joint filled Post lost its order intent")?;
                        let sent_ns = command.sent_ns.or(command.attempted_ns)
                            .ok_or("joint filled Post has no durable attempt")?;
                        (
                            command.order_generation,
                            joint_fill::CommandKind::Post,
                            Some(joint_fill::RequestedOrder { price_ticks: price, lots: 0 }),
                            Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                        )
                    } else {
                        let (_, price, lots) = command.post.ok_or("joint Post lost its order intent")?;
                        let remaining = lots.checked_sub(command.booked_filled_lots)
                            .filter(|&remaining| remaining > 0 && remaining <= lots)
                            .ok_or("joint Post remainder contradicts the Core cut")?;
                        (
                            command.order_generation,
                            joint_fill::CommandKind::Post,
                            Some(joint_fill::RequestedOrder {
                                price_ticks: price,
                                lots: u64::try_from(remaining)
                                    .map_err(|_| "joint Post quantity is negative")?,
                            }),
                            None,
                        )
                    }
                }
                super::model::CommandOperation::Cancel => (
                    command.order_generation,
                    joint_fill::CommandKind::Cancel,
                    None,
                    None,
                ),
                super::model::CommandOperation::Amend => {
                    let new_generation = command.new_generation
                        .ok_or("joint Amend lost its requested generation")?;
                    let (price, total) = command.amend.ok_or("joint Amend lost its order intent")?;
                    if let Some(order) = observed_order.filter(|order| order.generation == new_generation) {
                        let sent_ns = command.sent_ns
                            .ok_or("joint observed Amend has no durable send time")?;
                        if sent_ns > cut.now_ns {
                            return Err("joint observed Amend send follows the Core cut".into());
                        }
                        (
                            new_generation,
                            joint_fill::CommandKind::Amend {
                                previous_generation: command.order_generation,
                            },
                            Some(joint_fill::RequestedOrder {
                                price_ticks: order.price_ticks,
                                lots: u64::try_from(order.remaining_lots)
                                    .map_err(|_| "joint observed Amend remainder is negative")?,
                            }),
                            Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                        )
                    } else {
                        let lots = total.saturating_sub(command.booked_filled_lots).max(0);
                        let observed = if command.fully_filled_generation == Some(new_generation) {
                            let sent_ns = command.sent_ns.or(command.attempted_ns)
                                .ok_or("joint filled Amend has no durable attempt")?;
                            Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns]))
                        } else {
                            None
                        };
                        (
                            new_generation,
                            joint_fill::CommandKind::Amend {
                                previous_generation: command.order_generation,
                            },
                            Some(joint_fill::RequestedOrder {
                                price_ticks: price,
                                lots: u64::try_from(lots)
                                    .map_err(|_| "joint Amend remainder is negative")?,
                            }),
                            observed,
                        )
                    }
                }
            };
            let intent = joint_fill::PendingCommand {
                id: command.command_id,
                kind,
                generation,
                replacement,
            };
            if let Some(after_ack) = command.waiting_after_ack {
                if observed_outcome.is_some() || deferred[side].is_some()
                    || command.attempted_ns.is_some() || command.sent_ns.is_some()
                {
                    return Err("joint waiting command contradicts the Core cut".into());
                }
                deferred[side] = Some(joint_fill::DeferredCommand { command: intent, after_ack });
                continue;
            }
            pending[side] = Some(intent);
            if let Some((outcome, outcome_support_ns)) = observed_outcome {
                awaiting_receipt[side] = Some(joint_fill::AwaitingReceipt {
                    outcome,
                    outcome_support_ns,
                });
            }
        }

        if let Some(plan) = plan {
            plan.validate()?;
            if plan.commands.is_empty() {
                return Err("joint Core candidate plan is empty".into());
            }
            let side_for_order = |order_id: u64| {
                cut.orders
                    .iter()
                    .find(|order| order.order_id == order_id)
                    .map(|order| usize::from(order.side < 0))
                    .ok_or("joint candidate command names no Core order")
            };
            for command in &plan.commands {
                let (side, pending_command) = match &command.action {
                    crate::joint::control::Action::Post { key, side, price, lots } => (
                        usize::from(*side < 0),
                        joint_fill::PendingCommand {
                            id: command.id,
                            kind: joint_fill::CommandKind::Post,
                            generation: key.generation,
                            replacement: Some(joint_fill::RequestedOrder {
                                price_ticks: *price,
                                lots: *lots as u64,
                            }),
                        },
                    ),
                    crate::joint::control::Action::Cancel { key } => (
                        side_for_order(key.id)?,
                        joint_fill::PendingCommand {
                            id: command.id,
                            kind: joint_fill::CommandKind::Cancel,
                            generation: key.generation,
                            replacement: None,
                        },
                    ),
                    crate::joint::control::Action::Amend {
                        key,
                        new_generation,
                        price,
                        total_lots,
                    } => {
                        let order = cut.orders
                            .iter()
                            .find(|order| order.order_id == key.id)
                            .ok_or("joint candidate amendment names no Core order")?;
                        let side = side_for_order(key.id)?;
                        let remaining = total_lots.saturating_sub(order.filled_lots.max(0));
                        (
                            side,
                            joint_fill::PendingCommand {
                                id: command.id,
                                kind: joint_fill::CommandKind::Amend {
                                    previous_generation: key.generation,
                                },
                                generation: *new_generation,
                                replacement: Some(joint_fill::RequestedOrder {
                                    price_ticks: *price,
                                    lots: u64::try_from(remaining)
                                        .map_err(|_| "joint candidate amendment remainder is negative")?,
                                }),
                            },
                        )
                    }
                    crate::joint::control::Action::Reduce { .. } => {
                        return Err("joint economic kernel does not price protective Reduce commands".into())
                    }
                };
                if command.after_ack.is_empty() {
                    if pending[side].is_some() {
                        return Err("joint candidate commands conflict on a Core order side".into());
                    }
                    pending[side] = Some(pending_command);
                } else {
                    if deferred[side].is_some() || command.after_ack.len() > joint_fill::MAX_COMMAND_DEPENDENCIES {
                        return Err("joint candidate exceeds the waiting command support on its side".into());
                    }
                    let mut after_ack = [0; joint_fill::MAX_COMMAND_DEPENDENCIES];
                    after_ack[..command.after_ack.len()].copy_from_slice(&command.after_ack);
                    after_ack.sort_unstable();
                    deferred[side] = Some(joint_fill::DeferredCommand { command: pending_command, after_ack });
                }
            }
        }

        let initial = joint_fill::State {
            market: 0,
            time: cut.now_ns,
            orders,
            pending,
            deferred,
            awaiting_receipt,
            fills: [0; 2],
            inventory: cut.inventory_lots,
            last_funding_ns: None,
        };
        let unread = |coverage, work: &mut dyn SolverWork| -> Result<_> {
            // These envelopes use the generations and remainders for
            // every possible queue position, including an unseen level.
            work.reserve_memory(std::mem::size_of::<(joint_fill::State, joint_fill::ConditionalMass)>())?;
            let unit = joint_fill::ConditionalMass::from_estimate(1.0, Interval::point(1.0))?;
            Ok((vec![(initial, unit)], coverage))
        };
        if queue_orders.iter().flatten().any(|(order, within_depth)| {
            order.queue_ahead.is_none() && order.same_level_ahead_lots.is_none() && within_depth.is_none()
        }) {
            return unread(OpeningQueueCoverage::Unobserved, work);
        }
        let expand = |work: &mut dyn SolverWork| -> Result<_> {
            let build = |side: usize, work: &mut dyn SolverWork| {
                queue_orders[side].map_or_else(
                    || Ok(Vec::new()),
                    |(order, fallback)| queue_atoms(order, fallback, work),
                )
            };
            let order_atoms = [build(0, work)?, build(1, work)?];
            let empty_queue = [(0, Interval::point(1.0))];
            let [left, right] = order_atoms.each_ref().map(|atoms| {
                if atoms.is_empty() { &empty_queue[..] } else { atoms.as_slice() }
            });
            let capacity = left.len().checked_mul(right.len()).ok_or("joint FIFO support size overflow")?;
            work.charge(capacity)?;
            reserve_solver_items::<(joint_fill::State, joint_fill::ConditionalMass)>(work, capacity)?;
            let mut states = Vec::with_capacity(capacity);
            let one = Interval::point(1.0);
            for &(bid_ahead, bid_bound) in left {
                for &(ask_ahead, ask_bound) in right {
                    let lower = bid_bound.add(ask_bound)?.sub(one)?.lower.max(0.0);
                    let upper = bid_bound.upper.min(ask_bound.upper);
                    if upper == 0.0 {
                        continue;
                    }
                    let enclosure = Interval::new(lower, upper)?;
                    let estimate = if enclosure.lower == enclosure.upper {
                        enclosure.lower
                    } else {
                        0.0
                    };
                    let mut state = initial;
                    if let Some(order) = &mut state.orders[0] {
                        order.ahead = bid_ahead;
                    }
                    if let Some(order) = &mut state.orders[1] {
                        order.ahead = ask_ahead;
                    }
                    states.push((
                        state,
                        joint_fill::ConditionalMass::from_estimate(estimate, enclosure)?,
                    ));
                }
            }
            if states.is_empty() {
                return Err("joint Core cut has no positive opening queue support".into());
            }
            Ok(states)
        };
        match expand(work) {
            Ok(states) => Ok((states, OpeningQueueCoverage::Expanded)),
            Err(error) if super::inventory::solver_resource_exhausted(&error) => {
                unread(OpeningQueueCoverage::Budget, work)
            }
            Err(error) => Err(error),
        }
    }

    /// Convenience producer used by the Core and Live Search. It is the
    /// single entry point that turns a real cut into a joint terminal law.
    pub(super) fn economic_core_review_from(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        plan: Option<&crate::joint::control::Plan>,
        boundary: joint_fill::ReviewBoundary,
        requests_at_cut: u32,
        price_running_risk: bool,
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<joint_fill::TerminalLaw> {
        let requests_at_cut = if let Some(plan) = plan {
            if usize::try_from(requests_at_cut).ok() != Some(plan.commands.len()) {
                return Err("joint candidate request count differs from its plan".into());
            }
            u32::try_from(plan.commands.iter().filter(|command| command.after_ack.is_empty()).count())
                .map_err(|_| "joint opening request count overflow")?
        } else {
            requests_at_cut
        };
        let (initial, opening_coverage) = Self::core_initial_joint_states(cut, plan, work)?;
        self.economic_public_review_from(
            cut,
            input,
            initial,
            opening_coverage,
            plan,
            boundary,
            requests_at_cut,
            price_running_risk,
            partitions,
            work,
        )
    }

    /// Bound every economic contribution on an unresolved path using only
    /// the Core cut's reachable order, Mark, Funding and capital domains.
    /// These bounds deliberately retain unidentified event orderings instead
    /// of assigning them a point mass.
    pub(super) fn core_joint_tail_economics(
        cut: &super::select::ControlInputs<'_>,
        state: &joint_fill::State,
        path: joint_fill::UnresolvedPath,
        maker_fee: &super::reward::MakerFee,
        fill_price_residual: &super::model::FillPriceResidualLaw,
        price_running_risk: bool,
    ) -> Result<joint_fill::TailEconomics> {
        let stop_ns = path.deadline_ns();
        let start_ns = path.incoming_ns[0].min(stop_ns);
        let duration_ns = stop_ns.saturating_sub(start_ns);
        let seconds = Interval::from_integer(i128::from(duration_ns))
            .div_positive(Interval::point(1_000_000_000.0))?;
        let max_seconds = seconds.upper;

        let deferred = path.retained_deferred(state);
        let order_exposures = [0, 1].map(|side| [
            state.orders[side].map(|order| (order.price_ticks, order.remaining)),
            state.pending[side].filter(|_| state.awaiting_receipt[side].is_none())
                .and_then(|command| command.replacement)
                .filter(|order| order.lots > 0)
                .map(|order| (order.price_ticks, order.lots)),
            deferred[side].and_then(|deferred| deferred.command.replacement)
                .filter(|order| order.lots > 0)
                .map(|order| (order.price_ticks, order.lots)),
        ]);
        let fill_capacity = [path.remaining_fill_capacity(state, 0)?, path.remaining_fill_capacity(state, 1)?];
        let inventory_bounds = [
            i128::from(state.inventory) - i128::from(fill_capacity[1]),
            i128::from(state.inventory) + i128::from(fill_capacity[0]),
        ];
        let [lowest_inventory, highest_inventory] = [
            i64::try_from(inventory_bounds[0]).map_err(|_| "joint tail inventory support overflow")?,
            i64::try_from(inventory_bounds[1]).map_err(|_| "joint tail inventory support overflow")?,
        ];
        let inventory_lots = i64::try_from(lowest_inventory.unsigned_abs().max(highest_inventory.unsigned_abs()))
            .map_err(|_| "joint tail inventory support overflow")?;
        let position_atoms = inventory_lots
            .checked_mul(cut.lot_atoms)
            .ok_or("joint tail position atoms overflow")?;
        let exact_scale = i128::from(cut.tick_atoms)
            .checked_mul(10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)))
            .ok_or("joint tail Official Mark tick scale overflow")?;
        let opening_mark = Interval::from_integer(cut.official_mark.exact_atoms()?)
            .div_positive(Interval::from_integer(exact_scale))?;
        let fixed_mark = cut.official_mark_risk
            .is_some_and(|risk| risk.variation == super::mark_risk::MarkVariation::ZERO)
            || cut.mark_domain_ticks.lower == cut.mark_domain_ticks.upper;
        let mark_support = if fixed_mark { opening_mark } else { cut.mark_domain_ticks };
        let max_mark_atoms = mark_support
            .mul(Interval::from_integer(i128::from(cut.tick_atoms)))?
            .upper
            .ceil();
        if !max_mark_atoms.is_finite() || max_mark_atoms <= 0.0 {
            return Err("joint tail Mark support is not positive and finite".into());
        }
        if max_mark_atoms >= i64::MAX as f64 {
            return Err("joint tail Mark support exceeds native price precision".into());
        }
        let max_mark_atoms = i64::try_from(max_mark_atoms as i128)
            .map_err(|_| "joint tail Mark support overflow")?;
        let money_scale = 10_i128
            .checked_pow(u32::from(cut.contract.money_decimals))
            .ok_or("joint tail money scale overflow")?;
        let money_units = Interval::from_integer(money_scale);
        let maximum_position_margin = cut.contract.opening_order_margin_upper(position_atoms, position_atoms, max_mark_atoms)?;
        let money_seconds = |atoms, time: Interval| {
            Interval::from_integer(atoms).div_positive(money_units)?.mul(time)
        };
        let mut capital_seconds = money_seconds(maximum_position_margin, seconds)?;
        let mut maximum_capital_atoms = maximum_position_margin;
        for side in 0..2 {
            // Reserve against the entire potential order, including a
            // rejected replacement up to its receipt. Old-generation
            // fills consume the same Amend capacity as its replacement.
            let waiting_lots = deferred[side].and_then(|waiting| waiting.command.replacement)
                .map_or(0, |requested| requested.lots);
            let aligned = if side == 0 { i128::from(state.inventory) } else { -i128::from(state.inventory) };
            let gross_lots = (aligned + i128::from(state.active_fill_capacity(side)?)
                + i128::from(waiting_lots)).max(0);
            let gross_atoms = i64::try_from(gross_lots)
                .ok().and_then(|lots| lots.checked_mul(cut.lot_atoms))
                .ok_or("joint tail gross position overflow")?;
            let margin = |exposure: Option<(i64, u64)>| -> Result<i128> {
                let Some((price_ticks, lots)) = exposure else {
                    return Ok(0);
                };
                let lots = i64::try_from(lots)
                    .map_err(|_| "joint tail order size overflow")?;
                let quantity_atoms = lots
                    .checked_mul(cut.lot_atoms)
                    .ok_or("joint tail order quantity overflow")?;
                let price_atoms = price_ticks
                    .checked_mul(cut.tick_atoms)
                    .ok_or("joint tail order price overflow")?;
                cut.contract.opening_order_margin_upper(gross_atoms, quantity_atoms, price_atoms)
            };
            let [working, requested, deferred] = order_exposures[side];
            let working_margin = margin(working)?;
            let permanent_working = if path.previous_generation_ends_by_ns(side).is_some() {
                0
            } else {
                working_margin
            };
            let requested_margin = margin(requested)?;
            let permanent_request = if path.replacement_excluded(side) { 0 } else { requested_margin };
            let permanent_margin = permanent_working.max(permanent_request).max(margin(deferred)?);
            let side_margin = permanent_margin.max(working_margin).max(requested_margin);
            maximum_capital_atoms = maximum_capital_atoms
                .checked_add(side_margin)
                .ok_or("joint tail capital overflow")?;
            let lease_ns = path.replacement_receipt_by_ns(side).or(path.previous_generation_ends_by_ns(side))
                .map_or(duration_ns, |receipt| receipt.min(stop_ns).saturating_sub(start_ns));
            let lease = Interval::from_integer(i128::from(lease_ns))
                .div_positive(Interval::point(1_000_000_000.0))?;
            // While the sent command is unresolved, its reservation can
            // add to the maximum over the old and any later activated order.
            capital_seconds = capital_seconds
                .add(money_seconds(permanent_margin, seconds)?)?
                .add(money_seconds(side_margin - permanent_margin, lease)?)?;
        }

        let zero = Interval::point(0.0);
        // Mark cash and fill edges telescope to terminal Mark on every
        // ordered path. Use the opening Mark from this exact node and
        // keep path variation in the separate risk component.
        let incoming_mark = if state.market == 0 || fixed_mark { opening_mark } else { cut.mark_domain_ticks };
        let lot_tick_value = Interval::from_integer(cut.contract.notional(cut.tick_atoms, cut.lot_atoms)?)
            .div_positive(money_units)?;
        let mut cash = if fixed_mark {
            zero
        } else {
            mark_support.sub(incoming_mark)?
                .mul(Interval::from_integer(i128::from(state.inventory)))?
                .mul(lot_tick_value)?
                .hull(zero)
        };
        let mut maker_notional_bound = zero;
        for (side, exposures) in order_exposures.iter().enumerate() {
            let signed_side = if side == 0 { 1 } else { -1 };
            let mut per_lot_cash = zero;
            let mut per_lot_notional = zero;
            let [working, requested, deferred] = *exposures;
            let requested = requested.filter(|_| !path.replacement_excluded(side));
            for (price_ticks, _) in [working, requested, deferred].into_iter().flatten() {
                let price_atoms = price_ticks
                    .checked_mul(cut.tick_atoms)
                    .ok_or("joint tail order price overflow")?;
                let notional = Interval::from_integer(cut.contract.notional(price_atoms, cut.lot_atoms)?)
                    .div_positive(money_units)?;
                per_lot_notional = per_lot_notional.hull(notional);
                let fee = maker_fee.split_lot(price_ticks)
                    .ok_or("joint tail Maker fee is outside its numeric domain")?;
                let execution_edge = mark_support
                    .sub(Interval::from_integer(i128::from(price_ticks)))?
                    .add(Interval::point(fill_price_residual.of_side(signed_side)))?
                    .mul(lot_tick_value)?
                    .scale(f64::from(signed_side))?
                    .sub(fee)?;
                per_lot_cash = per_lot_cash.hull(execution_edge);
            }
            // An unread continuation carries every fill count from zero
            // through the jointly feasible side capacity. Charging the
            // capacity as a certain fill would turn a support bound into a
            // point estimate and can reverse a signed action difference.
            let lots = zero.hull(Interval::from_integer(i128::from(fill_capacity[side])));
            cash = cash.add(per_lot_cash.mul(lots)?)?;
            maker_notional_bound = maker_notional_bound.add(per_lot_notional.mul(lots)?)?;
        }

        if let Some(funding) = cut.funding_horizon {
            let opening_position = Interval::from_integer(i128::from(state.inventory));
            let position = Interval::from_integer(inventory_bounds[0])
                .hull(Interval::from_integer(inventory_bounds[1]));
            let notional_per_lot = mark_support.mul(lot_tick_value)?;
            let mut opening_funding = zero;
            let mut independent_funding = zero;
            let mut published_funding = zero;
            let mut fill_funding_ending_here = zero;
            let mut fill_funding = zero;
            for settlement in funding.settlements.iter().rev() {
                if settlement.earliest_ns > stop_ns || settlement.latest_ns < start_ns
                    || state.last_funding_ns.is_some_and(|booked| settlement.latest_ns <= booked)
                {
                    continue;
                }
                let per_long_lot = notional_per_lot.mul(settlement.rate)?.scale(-1.0)?;
                let mandatory = path.incoming_ns[1] < settlement.earliest_ns
                    && (settlement.latest_ns < stop_ns
                        || settlement.latest_ns == path.operating_end_ns
                            && stop_ns == path.operating_end_ns);
                let booked = if mandatory { per_long_lot } else { per_long_lot.hull(zero) };
                opening_funding = opening_funding.add(opening_position.mul(booked)?)?;
                independent_funding = independent_funding.add(position.mul(booked)?)?;
                let mut published = position.scale(settlement.cash.per_long_lot)?;
                for lots in [lowest_inventory, highest_inventory].into_iter().chain(
                    settlement.cash.conditional_per_long_lot.keys().flat_map(|&lots| {
                        [lots.saturating_sub(1), lots, lots.saturating_add(1)]
                    }),
                ) {
                    if (lowest_inventory..=highest_inventory).contains(&lots) {
                        published = published.hull(Interval::point(settlement.cash.at(lots)));
                    }
                }
                published_funding = published_funding.add(if mandatory {
                    published
                } else {
                    published.hull(zero)
                })?;


                // One signed fill contributes from its first settlement
                // after execution up to the path stop. The Core calendar
                // has disjoint ordered windows, so each lot sees one
                // consecutive block. This retains the inventory linkage
                // when settled rates change sign across the horizon.
                fill_funding_ending_here = fill_funding_ending_here.add(per_long_lot)?.hull(zero);
                fill_funding = fill_funding.hull(fill_funding_ending_here);
            }
            // Buy and sell fills can enter at different settlements. Keep
            // their signed contributions separate even when net fills are zero.
            let bid_lots = zero.hull(Interval::from_integer(i128::from(fill_capacity[0])));
            let ask_lots = zero.hull(Interval::from_integer(-i128::from(fill_capacity[1])));
            let linked_funding = opening_funding
                .add(bid_lots.mul(fill_funding)?)?
                .add(ask_lots.mul(fill_funding)?)?;
            let rate_funding = linked_funding.clamp(independent_funding.lower, independent_funding.upper)?;
            cash = cash.add(rate_funding.hull(published_funding))?;
        }

        let mark_variance = if inventory_lots == 0 || !price_running_risk || max_seconds == 0.0 || fixed_mark
            || cut.mark_domain_ticks.lower == cut.mark_domain_ticks.upper
        {
            zero
        } else {
            let variation = cut
                .official_mark_risk
                .ok_or("joint tail lacks Official Mark variation evidence")?
                .variation;
            variation.validate()?;
            let covered = match variation.clock {
                super::mark_risk::MarkClock::LocalRenewalEstimate { .. } => {
                    return Err("Unknown: local Official Mark estimate lacks stopped-tail risk coverage".into());
                }
                super::mark_risk::MarkClock::Continuous { ticks_squared_per_second } =>
                    ticks_squared_per_second.mul(Interval::point(max_seconds))?,
                super::mark_risk::MarkClock::Discrete {
                    window_ns,
                    maximum_updates_per_window,
                    conditional_ticks_squared_per_update,
                } => {
                    // The closed support may intersect one more half-open
                    // evidence window than its length alone indicates.
                    let windows = duration_ns.div_ceil(window_ns.max(1)).saturating_add(1);
                    Interval::from_integer(i128::from(windows))
                        .mul(Interval::from_integer(i128::from(maximum_updates_per_window)))?
                        .mul(conditional_ticks_squared_per_update)?
                }
            };
            covered.add(variation.uncovered_review_ticks_squared.unwrap_or(zero))?
        };
        let risk_bound = lot_tick_value.square()?
            .mul(Interval::from_integer(i128::from(inventory_lots)).square()?)?
            .mul(mark_variance)?
            .upper;
        let value = super::reward::ValueVector {
            maker_notional: Interval::new(0.0, maker_notional_bound.upper.next_up())?,
            profit: cash,
            running_risk: Interval::new(0.0, risk_bound.next_up())?,
            resources: [
                Interval::new(0.0, deferred.iter().flatten().count() as f64)?,
                Interval::new(0.0, capital_seconds.upper.next_up())?,
            ],
        };
        value.validate()?;
        Ok(joint_fill::TailEconomics {
            value,
            max_legal_capital_atoms: maximum_capital_atoms,
        })
    }

}

/// The first-arrival source of a review row: its mass on any part of its
/// time bucket is that source's point integral there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RowSource {
    /// An aggregate-trade channel of the market law.
    Channel(usize),
    /// A touch shift of the bid (0) or the ask (1); its up and down rows
    /// share one time law.
    Shift(usize),
    /// Nothing by the deadline.
    Deadline,
    /// The conditional successor measure could not be materialized.
    Unresolved,
}

impl KernelInput<'_> {
    fn validate(&self) -> Result<()> {
        let p = &self.law.parameters;
        if self.memory_h.len() != p.channels.len()
            || self
                .memory_h
                .iter()
                .any(|h| h.len() != p.beta.len() || h.iter().any(|v| !v.is_finite() || *v < 0.0))
            || p.channels.first().is_none_or(|channel| self.features.len() != channel.weights.len())
            || self.features.iter().any(|f| !f.is_finite())
            || !self.horizon_seconds.is_finite()
            || self.horizon_seconds <= 0.0
            || self.touch.bid_ticks >= self.touch.ask_ticks
            || self.touch.mark_ticks.validate().is_err()
            || self.touch.mark_ticks.lower <= 0.0
            || self.touch.mark_floor_ticks <= 0
            || self.touch.margin_mark_atoms <= 0
        {
            return Err("invalid kernel input".into());
        }
        Ok(())
    }
}

struct PublicArrivalHazards {
    beta: Vec<f64>,
    shift: [f64; 2],
}

/// An unmarked cell of a frozen public first-arrival measure. Its raw
/// moment is in seconds from the conditioning state.
#[derive(Clone, Copy)]
pub(super) struct PublicArrivalCell {
    pub source: RowSource,
    pub time_support_ns: [u64; 2],
    pub mass: Interval,
    pub first_moment: Interval,
}

/// A cell of the public marginal. Its time and mark may remain latent at
/// the actual review if a private event or Funding stops the action first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PublicSuccessorSupport {
    pub source: RowSource,
    pub trade: Option<PublicTradeSupport>,
    /// The latest retained L2 delta ends at the actual committed Core book.
    /// False when no aligned terminal depth observation is available.
    pub depth_history_matches_cut: bool,
    /// The latest retained Official Mark receipt pair ends at the actual
    /// committed Mark. This is alignment evidence, not a future point law.
    pub mark_history_matches_cut: bool,
    pub(super) receipts: [Option<CommandReceipt>; 2],
    /// The full successor marginal could not be materialized within the
    /// publication resources. The single unread cell retains unit mass.
    pub resource_limited: bool,
}

#[derive(Clone, Copy)]
enum OpeningQueueCoverage {
    Expanded,
    Unobserved,
    Budget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct CommandReceipt {
    pub(super) command: u64,
    pub(super) outcome: joint_fill::CommandOutcome,
    pub(super) window_ns: [u64; 2],
}

type ReceiptBranch = (Option<CommandReceipt>, Interval);

#[derive(Clone, Copy)]
struct CommandReceiptSupport {
    branches: [ReceiptBranch; 7],
}

impl CommandReceiptSupport {
    fn unrestricted() -> [ReceiptBranch; 7] {
        let mut branches = [(None, Interval::point(0.0)); 7];
        branches[0].1 = Interval::point(1.0);
        branches
    }

    fn from_clock(
        state: &joint_fill::State,
        command: joint_fill::PendingCommand,
        in_flight: bool,
        latency: &super::model::ConfirmationLatencyLaw,
        decision_ns: u64,
        checkpoint: u64,
        end: u64,
    ) -> Result<Option<Self>> {
        use joint_fill::CommandOutcome::{Installed, Rejected, Removed};
        use super::model::{CommandOperation, ShareSource};
        let (operation, law) = match command.kind {
            joint_fill::CommandKind::Post => (CommandOperation::Post, 0),
            joint_fill::CommandKind::Cancel => (CommandOperation::Cancel, 1),
            joint_fill::CommandKind::Amend { .. } => (CommandOperation::Amend, 2),
        };
        if decision_ns > state.time {
            return Err("joint command decision follows the conditioning cut".into());
        }
        // A working generation observed since send can select a different
        // risk set from survival alone. The operation-level clock has no
        // conditional calibration for that observation.
        if in_flight && operation != CommandOperation::Post {
            return Ok(None);
        }
        let one = Interval::point(1.0);
        let zero = Interval::point(0.0);
        let unknown = Interval::new(0.0, 1.0)?;
        let error = latency.discretization();
        let answered_by = |at: u64| -> Result<Option<Interval>> {
            let elapsed = public_elapsed_ns([decision_ns; 2], [at; 2])?;
            let (Some(lower), Some(upper)) = (
                latency.answered_point(operation, elapsed.lower),
                latency.answered_point(operation, elapsed.upper),
            ) else {
                return Ok(None);
            };
            Ok(Some(Interval::new(lower, upper)?
                .add(Interval::new(-error[law], error[law])?)?.probability()?))
        };
        let past = if in_flight {
            let Some(answered) = answered_by(state.time)? else {
                return Ok(None);
            };
            answered
        } else {
            zero
        };
        let survival = one.sub(past)?.probability()?;
        if survival.lower == 0.0 {
            return Ok(None);
        }
        let Some(late) = answered_by(end)? else {
            return Ok(None);
        };
        let early = if checkpoint == state.time {
            past
        } else {
            answered_by(checkpoint)?.unwrap_or(unknown)
        };
        let basis = latency.basis[law];
        let rejected = if basis.rejection_source == ShareSource::OwnAnswers {
            basis.rejection_share.map_or(unknown, Interval::point)
        } else {
            unknown
        };
        let accepted = one.sub(rejected)?.probability()?;
        let removed = match operation {
            CommandOperation::Post => zero,
            CommandOperation::Cancel => accepted,
            CommandOperation::Amend => basis.termination_share.map_or(unknown, Interval::point),
        };
        let installed = match operation {
            CommandOperation::Post => accepted,
            CommandOperation::Cancel => zero,
            CommandOperation::Amend => accepted.sub(removed)?.probability()?,
        };
        let mut branches = Self::unrestricted();
        branches[0].1 = Self::probability_ratio(one.sub(late)?.probability()?, survival)?;
        let clocks = [
            ([state.time, checkpoint], early.sub(past)?.probability()?),
            ([checkpoint, end], late.sub(early)?.probability()?),
        ];
        for (window_index, (window_ns, clock_mass)) in clocks.into_iter().enumerate() {
            for (outcome_index, (outcome, share)) in
                [(Rejected, rejected), (Removed, removed), (Installed, installed)].into_iter().enumerate()
            {
                // Both marginals are on the unconditional answer law. The
                // joint window already lies in the surviving risk set.
                let lower = clock_mass.add(share)?.sub(one)?.lower.max(0.0);
                let upper = clock_mass.upper.min(share.upper);
                let mass = Self::probability_ratio(Interval::new(lower, upper)?, survival)?;
                branches[1 + 3 * window_index + outcome_index] = (
                    Some(CommandReceipt { command: command.id, outcome, window_ns }),
                    mass,
                );
            }
        }
        Ok(Some(Self { branches }))
    }

    fn on_opening_atom(mut self, mass_lower: f64) -> Result<Self> {
        let one = Interval::point(1.0);
        for (_, mass) in &mut self.branches {
            // The unselected opening atoms can carry up to 1 - P(atom) of
            // either outcome. Divide through by P(atom) using its lower bound.
            if mass_lower == 0.0 {
                if mass.lower != 1.0 && mass.upper != 0.0 {
                    *mass = Interval::new(0.0, 1.0)?;
                }
            } else {
                let selected = Interval::point(mass_lower);
                let complement = one.sub(*mass)?.probability()?;
                let lower = one.sub(Self::probability_ratio(complement, selected)?)?.lower.max(0.0);
                let upper = Self::probability_ratio(*mass, selected)?.upper;
                *mass = Interval::new(lower, upper)?;
            }
        }
        Ok(self)
    }

    fn probability_ratio(numerator: Interval, denominator: Interval) -> Result<Interval> {
        if denominator.lower <= 0.0 {
            return Err("joint receipt conditioning has no positive mass".into());
        }
        let divide = |n: f64, d: f64| {
            Interval::point(n.min(d)).div_positive(Interval::point(d))
        };
        Interval::new(
            divide(numerator.lower, denominator.upper)?.lower.max(0.0),
            divide(numerator.upper, denominator.lower)?.upper.min(1.0),
        )
    }
}

/// Safe duration support by subtraction of two absolute time cells.
fn public_elapsed_ns([before_first, before_last]: [u64; 2], [after_first, after_last]: [u64; 2]) -> Result<Interval> {
    let least = Interval::from_integer(i128::from(after_first.saturating_sub(before_last)));
    let most = Interval::from_integer(i128::from(after_last.saturating_sub(before_first)));
    least.hull(most).div_positive(Interval::point(1e9))
        .map(|span| span.max(Interval::point(0.0)))
}

type EconomicPublicPartitionKey = (usize, [u64; 2], u64, bool, bool);

#[derive(Clone, Copy)]
struct EconomicPublicCell {
    public_parent: (usize, Interval),
    arrival: PublicArrivalCell,
    trade: Option<PublicTradeSupport>,
    successor_market: Option<usize>,
}

struct EconomicMarketNode {
    memory: Vec<Interval>,
    features: Vec<Interval>,
    bbo: Option<[i64; 2]>,
    touch_atoms: Option<[i64; 2]>,
    time_support_ns: [u64; 2],
}

/// Shared only inside one frozen Core cut. The partition key includes the
/// entire public node identity and the time support. Distinct projected
/// trade nodes receive distinct identities even when their BBOs coincide.
#[derive(Default)]
pub(super) struct EconomicPublicPartitions {
    cells: std::collections::BTreeMap<EconomicPublicPartitionKey, Vec<EconomicPublicCell>>,
    markets: Vec<EconomicMarketNode>,
}

impl EconomicPublicPartitions {
    fn push_market_node(
        &mut self,
        input: &KernelInput<'_>,
        next: &PublicHawkesState<'_>,
        time_support_ns: [u64; 2],
        mark: Option<PublicTradeEvidence>,
        work: &mut dyn SolverWork,
    ) -> Result<usize> {
        use super::model::MarketFeature;
        if self.markets.len() == self.markets.capacity() {
            let additional = self.markets.capacity().max(1);
            reserve_solver_items::<EconomicMarketNode>(work, additional)?;
            self.markets.try_reserve_exact(additional)
                .map_err(|_| "joint public market allocation failed")?;
        }
        let width = next.memory.len().saturating_add(input.law.features.len());
        work.charge(width)?;
        reserve_solver_items::<Interval>(work, width)?;
        let touch_atoms = mark.and_then(|mark| mark.touch_quantities)
            .map(|quantities| quantities.after);
        let imbalance = touch_atoms.and_then(|after| {
            let [bid, ask] = after.map(i128::from);
            (bid >= 0 && ask >= 0 && bid + ask > 0).then_some((bid, ask))
        }).map(|(bid, ask)| {
            Interval::from_integer(bid - ask).div_positive(Interval::from_integer(bid + ask))
        }).transpose()?;
        let unknown = Interval::new(-1.0, 1.0)?;
        let features = input.law.features.iter().map(|coordinate| match coordinate {
            MarketFeature::Intercept => Interval::point(1.0),
            MarketFeature::DisabledReference => Interval::point(0.0),
            MarketFeature::DepthImbalance { levels: 1 } => imbalance.unwrap_or(unknown),
            MarketFeature::DepthImbalance { .. } | MarketFeature::ReferenceImbalance => unknown,
        }).collect();
        self.markets.push(EconomicMarketNode {
            memory: next.memory.clone(),
            features,
            bbo: mark.map(|mark| mark.bbo_ticks),
            touch_atoms,
            time_support_ns,
        });
        Ok(self.markets.len())
    }
}

impl PublicArrivalCell {
    /// Visit a complete partition of the public trade cell. The installed
    /// quantity bins and geometric tail supply the mass. Split out exact
    /// sizes with same-event BBO observations and keep every intervening
    /// range and the open tail on the same Hawkes basis.
    pub(super) fn trade_successors<'a>(
        &self,
        hawkes: &PublicHawkesState<'a>,
        incoming_ns: [u64; 2],
        bbo_ticks: Option<[i64; 2]>,
        touch_atoms: Option<[i64; 2]>,
        response: Option<&crate::joint::response::PriceResponse>,
        work: &mut dyn SolverWork,
        mut visit: impl FnMut(&PublicHawkesState<'a>, Self, PublicTradeSupport, &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        let RowSource::Channel(channel) = self.source else {
            return Err("total-quantity cell requires an aggregate trade channel".into());
        };
        let channel_law = hawkes.law.parameters.channels.get(channel)
            .ok_or("unknown public quantity channel")?;
        let resting_side = match channel_law.kind {
            crate::joint::hawkes::EventKind::ConsumeBid => 0,
            crate::joint::hawkes::EventKind::ConsumeAsk => 1,
            _ => return Err("aggregate trade source has no resting side".into()),
        };
        let response = response.filter(|response| {
            bbo_ticks.is_some() && response.market_parameters_sha256 == hawkes.law.parameters_sha256
        });
        let classes = response.and_then(|model| model.joint_classes.get(channel));
        let mark_count = classes.into_iter().flatten()
            .map(|class| class.aligned_marks.len()).fold(0usize, usize::saturating_add);
        work.charge(mark_count.saturating_mul(mark_count.max(1).ilog2() as usize + 1))?;
        reserve_solver_items::<i64>(work, mark_count)?;
        let mut exact: Vec<i64> = classes.into_iter().flatten()
            .flat_map(|class| &class.aligned_marks)
            .filter(|(mark, _)| mark.event_offset_ms == Some(0))
            .map(|(mark, _)| mark.total_lots)
            .collect();
        exact.sort_unstable();
        exact.dedup();
        let marks = &channel_law.marks;
        work.charge(marks.bins.len().saturating_add(1))?;
        let normalizer = Interval::sum(marks.bins.iter().map(|bin| Interval::point(bin.probability))
            .chain(std::iter::once(Interval::point(marks.tail_probability))))?;
        let elapsed = public_elapsed_ns(incoming_ns, self.time_support_ns)?;
        let mut total = Interval::point(0.0);
        let mut split = |initial: i64, ceiling: Option<i64>, weight: f64, work: &mut dyn SolverWork| -> Result<()> {
            if weight == 0.0 {
                return Ok(());
            }
            let weight = Interval::point(weight).div_positive(normalizer)?.probability()?;
            let start = exact.partition_point(|&size| size < initial);
            let mut lower = Some(initial);
            let mut emit = |lower: i64, upper: Option<i64>, work: &mut dyn SolverWork| -> Result<()> {
                work.charge(1)?;
                let fraction = match ceiling {
                    Some(ceiling) => {
                        let upper = upper.ok_or("finite Hawkes quantity bin has an open split")?;
                        let count = |lo, hi| Interval::from_integer(i128::from(hi) - i128::from(lo) + 1);
                        count(lower, upper).div_positive(count(initial, ceiling))?.probability()?
                    }
                    None => PublicHawkesState::geometric_quantity_fraction(
                        marks.tail_success, lower - initial, upper.map(|hi| hi - lower + 1), work,
                    )?,
                };
                let share = weight.mul(fraction)?.probability()?;
                total = total.add(share)?;
                self.trade_quantity_successors(
                    hawkes, elapsed, resting_side, (lower, upper), channel, share, bbo_ticks, touch_atoms, response, work, &mut visit,
                )
            };
            for &size in exact[start..].iter().take_while(|&&size| ceiling.is_none_or(|hi| size <= hi)) {
                let from = lower.ok_or("Hawkes quantity split follows the integer limit")?;
                if from < size {
                    emit(from, Some(size - 1), work)?;
                }
                // The open geometric suffix must also cover values above
                // the integer-representable retained marks.
                if size == i64::MAX && ceiling.is_none() {
                    lower = Some(size);
                    break;
                }
                emit(size, Some(size), work)?;
                lower = size.checked_add(1);
            }
            if let Some(lower) = lower.filter(|&lo| ceiling.is_none_or(|hi| lo <= hi)) {
                emit(lower, ceiling, work)?;
            }
            Ok(())
        };
        for bin in &marks.bins {
            split(bin.lower, Some(bin.upper), bin.probability, work)?;
        }
        split(marks.tail_start, None, marks.tail_probability, work)?;
        if !total.contains(1.0) {
            return Err("Hawkes quantity successors do not enclose unit conditional mass".into());
        }
        Ok(())
    }

    /// Interpret one part of the quantity partition. Aligned public
    /// observations identify neither own fills nor Official Mark changes.
    #[allow(clippy::too_many_arguments)]
    fn trade_quantity_successors<'a>(
        &self,
        hawkes: &PublicHawkesState<'a>,
        elapsed: Interval,
        resting_side: usize,
        quantity: (i64, Option<i64>),
        channel: usize,
        share: Interval,
        bbo_ticks: Option<[i64; 2]>,
        touch_atoms: Option<[i64; 2]>,
        response: Option<&crate::joint::response::PriceResponse>,
        work: &mut dyn SolverWork,
        visit: &mut impl FnMut(&PublicHawkesState<'a>, Self, PublicTradeSupport, &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        let (lower, upper) = quantity;
        let mass = self.mass.mul(share)?.probability()?;
        if mass.upper == 0.0 {
            return Ok(());
        }
        let next = hawkes.after_event(elapsed, Some((channel, lower, upper)), work)?;
        let moment = self.first_moment.mul(share)?.max(Interval::point(0.0));
        let mut partition = Interval::point(0.0);
        let mut emit = |
            empirical_share: Interval,
            certified_share: Interval,
            evidence,
            work: &mut dyn SolverWork,
        | -> Result<()> {
            partition = partition.add(empirical_share)?;
            let part = mass.mul(certified_share)?.probability()?;
            if part.upper == 0.0 {
                return Ok(());
            }
            // The aligned fraction does not identify which times within
            // the cell carry the mark. Intersect its direct support with
            // the parent's moment minus the complement's moment support.
            let remaining = mass.sub(part)?.probability()?;
            let by_support = part.mul(elapsed)?.max(Interval::point(0.0));
            let from_parent = moment.sub(remaining.mul(elapsed)?)?;
            let first_moment = by_support.clamp(from_parent.lower, from_parent.upper)?;
            visit(&next, Self {
                source: self.source,
                time_support_ns: self.time_support_ns,
                mass: part,
                first_moment,
            }, PublicTradeSupport { resting_side, quantity, aligned: evidence }, work)
        };
        let one = Interval::point(1.0);
        let (Some(response), Some(bbo_ticks)) = (response.filter(|_| upper == Some(lower)), bbo_ticks) else {
            return emit(one, one, None, work);
        };

        let project = |mark: crate::joint::response::AlignedTradeMark| {
            if let (Some(touch), Some(quantities)) = (touch_atoms, mark.touch_quantities)
                && quantities.before != touch
            {
                return None;
            }
            PublicTradeEvidence::project(mark, bbo_ticks, resting_side)
        };
        let mut aligned = response.aligned_trade_shares(
            channel, lower, |mark| project(*mark).is_some(), work,
        )?;
        if aligned.marks.is_empty() {
            return emit(one, one, None, work);
        }
        // The aligned shares measure the retained observations. Their
        // rounding bounds give no out-of-sample coverage of a depth mark.
        // Use the empirical shares to order candidate successors and keep
        // the entire feasible unobserved support at this quantity.
        let count = aligned.marks.len();
        work.charge(count.saturating_mul(count.ilog2() as usize + 1))?;
        aligned.marks.sort_unstable_by(|(_, left), (_, right)| right.upper.total_cmp(&left.upper));
        let unknown = Interval::new(0.0, 1.0)?;
        emit(aligned.unresolved, unknown, None, work)?;
        for (mark, fraction) in aligned.marks {
            let evidence = project(mark).ok_or("invalid projected public mark")?;
            emit(fraction, unknown, Some(evidence), work)?;
        }
        if !partition.contains(1.0) {
            return Err("aligned trade marks do not enclose unit conditional mass".into());
        }
        Ok(())
    }
}

/// One public print cell shared by both FIFO states. An open upper
/// endpoint keeps the Hawkes tail even when a working order's service
/// has already saturated. The rest of the placement law must condition
/// on this same cell, including when there is no aligned quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PublicTradeSupport {
    pub resting_side: usize,
    pub quantity: (i64, Option<i64>),
    pub aligned: Option<PublicTradeEvidence>,
}

impl PublicTradeSupport {
    /// Bound the lots the print can serve at one observed working order.
    /// The print is at one price and consumes one passive side. It cannot
    /// serve both FIFO states or identify removals from other causes.
    pub(super) fn service_upper_lots(&self, side: usize, order: joint_fill::Order) -> u64 {
        if side != self.resting_side
            || self.aligned.as_ref().is_some_and(|mark| mark.print_ticks != order.price_ticks)
        {
            return 0;
        }
        let cap = order.ahead.saturating_add(order.remaining);
        let total = self.quantity.1.map_or(cap, |lots| u64::try_from(lots).unwrap_or(cap));
        self.aligned.as_ref().map_or(cap, |mark| mark.same_price_service_upper_lots)
            .min(total).min(cap)
    }
}

/// Retained public trade/BBO observation at this cut, in venue units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PublicTradeEvidence {
    pub print_ticks: i64,
    pub bbo_ticks: [i64; 2],
    pub touch_quantities: Option<crate::joint::response::TouchQuantities>,
    /// Exact ordinary print quantity from the aligned trade record.
    pub ordinary_service_lots: Option<u64>,
    /// Same-price ordinary service has this upper bound, including when
    /// ordinary quantity is unclassified. It may be zero at any own order.
    pub same_price_service_upper_lots: u64,
}

impl PublicTradeEvidence {
    fn project(
        mark: crate::joint::response::AlignedTradeMark,
        [bid, ask]: [i64; 2],
        resting_side: usize,
    ) -> Option<Self> {
        let bid_after = bid.checked_add(mark.bid_change_ticks)?;
        let ask_after = ask.checked_add(mark.ask_change_ticks)?;
        let print_ticks = [bid, ask][resting_side].checked_add(mark.price_offset_ticks)?;
        if bid_after <= 0 || ask_after <= bid_after || print_ticks <= 0 {
            return None;
        }
        let total_lots = u64::try_from(mark.total_lots).ok()?;
        let ordinary = mark.ordinary_lots
            .map(u64::try_from)
            .transpose()
            .ok()?
            .unwrap_or(total_lots);
        if ordinary > total_lots {
            return None;
        }
        Some(Self {
            print_ticks,
            bbo_ticks: [bid_after, ask_after],
            touch_quantities: mark.touch_quantities,
            ordinary_service_lots: mark.ordinary_lots
                .and_then(|lots| u64::try_from(lots).ok()),
            same_price_service_upper_lots: ordinary,
        })
    }
}

/// Memory support on the installed market model's channel/decay basis.
/// A successor can carry a total-quantity interval, including the open
/// geometric tail, without using an average excitation or FIFO quantity.
pub(super) struct PublicHawkesState<'a> {
    law: &'a MarketLaw,
    memory: Vec<Interval>,
}

impl<'a> PublicHawkesState<'a> {
    pub(super) fn at_cut(input: &KernelInput<'a>, work: &mut dyn SolverWork) -> Result<Self> {
        input.validate()?;
        let p = &input.law.parameters;
        for channel in &p.channels {
            work.charge(channel.marks.bins.len().saturating_add(1))?;
            validate_aggregate_quantity(&channel.marks)?;
        }
        let count = p.channels.len().saturating_mul(p.beta.len());
        reserve_solver_items::<Interval>(work, count)?;
        work.charge(count)?;
        let memory = input.memory_h.iter().flatten().copied().map(Interval::point).collect();
        Ok(Self { law: input.law, memory })
    }

    /// Apply h'_{jk}=h_{jk} exp(-β_k Δt) + 1{j=channel} β_k g(q).
    /// An absent mark means no aggregate print at the successor time.
    pub(super) fn after_event(
        &self,
        elapsed_seconds: Interval,
        trade: Option<(usize, i64, Option<i64>)>,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        elapsed_seconds.validate()?;
        if elapsed_seconds.lower < 0.0 {
            return Err("negative public successor duration".into());
        }
        let p = &self.law.parameters;
        let kick = trade.map(|(channel, lower, upper)| -> Result<_> {
            let scale = p.channels.get(channel).ok_or("unknown Hawkes mark channel")?.mark_scale;
            if lower < 1 || upper.is_some_and(|upper| upper < lower) {
                return Err("invalid Hawkes total-quantity support".into());
            }
            let gain = |lots: i64| -> Result<Interval> {
                let quantity = Interval::from_integer(i128::from(lots));
                let scale = Interval::point(scale);
                let one = Interval::point(1.0);
                // Divide by quantity before adding, so scale+quantity
                // cannot overflow for a valid published mark scale.
                one.div_positive(one.add(scale.div_positive(quantity)?)?)?.probability()
            };
            let least = gain(lower)?.lower;
            let most = upper.map(gain).transpose()?.map_or(1.0, |bound| bound.upper);
            Ok((channel, Interval::new(least, most)?))
        }).transpose()?;

        reserve_solver_items::<Interval>(work, self.memory.len().saturating_add(p.beta.len()))?;
        work.charge(self.memory.len().saturating_add(p.beta.len()))?;
        let decay = p.beta.iter().map(|&beta| {
            PublicArrivalHazards::decay_enclosure(elapsed_seconds.scale(beta)?.max(Interval::point(0.0)))
        }).collect::<Result<Vec<_>>>()?;
        let mut memory = Vec::with_capacity(self.memory.len());
        for (channel, row) in self.memory.chunks_exact(p.beta.len()).enumerate() {
            for (k, &stored) in row.iter().enumerate() {
                let decayed = stored.mul(decay[k])?;
                let next = match kick {
                    Some((source, gain)) if source == channel => decayed.add(gain.scale(p.beta[k])?)?,
                    _ => decayed,
                };
                memory.push(next.max(Interval::point(0.0)));
            }
        }
        Ok(Self { law: self.law, memory })
    }

    /// Mass fraction of a finite run or the open suffix of geometric
    /// quantities. Accumulate first successes directly so a rare finite
    /// part survives even when the complementary survival rounds to one.
    fn geometric_quantity_fraction(
        success: f64, offset: i64, length: Option<i64>, work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        let success = Interval::point(success);
        let failure = one.sub(success)?.probability()?;
        let outcomes = |mut steps: i64, work: &mut dyn SolverWork| -> Result<(Interval, Interval)> {
            let (mut survives, mut ends) = (one, zero);
            let (mut block_survives, mut block_ends) = (failure, success);
            while steps != 0 {
                work.charge(1)?;
                if steps & 1 == 1 {
                    ends = ends.add(survives.mul(block_ends)?)?.probability()?;
                    survives = survives.mul(block_survives)?.probability()?;
                }
                steps >>= 1;
                if steps != 0 {
                    block_ends = block_ends.mul(one.add(block_survives)?)?.probability()?;
                    block_survives = block_survives.square()?.probability()?;
                }
            }
            let complement = one.sub(ends)?;
            Ok((survives.clamp(complement.lower, complement.upper)?, ends))
        };
        let (reaching, _) = outcomes(offset, work)?;
        let ending = match length {
            Some(length) => outcomes(length, work)?.1,
            None => one,
        };
        reaching.mul(ending)?.probability()
    }

    /// Enclose the same validated QR-Hawkes baseline and excitation tensor
    /// used at the cut. Coefficients are stored by target and decay basis.
    fn rates(&self, features: &[Interval], work: &mut dyn SolverWork) -> Result<(Vec<Interval>, Vec<Interval>)> {
        let p = &self.law.parameters;
        let basis = p.beta.len();
        let channels = p.channels.len();
        if features.len() != self.law.features.len()
            || p.channels.iter().any(|channel| channel.weights.len() != features.len())
        {
            return Err("invalid public successor feature support".into());
        }
        let coefficients = channels.saturating_mul(basis);
        reserve_solver_items::<Interval>(work, channels.saturating_add(coefficients))?;
        work.charge(channels.saturating_mul(coefficients.saturating_add(features.len())))?;
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        let sigmoid = |x: f64| -> Result<Interval> {
            let e = Interval::point(-x.abs()).exp()?.probability()?;
            let denominator = one.add(e)?;
            let numerator = if x >= 0.0 { one } else { e };
            numerator.div_positive(denominator)?.probability()
        };
        let mut baseline = Vec::with_capacity(channels);
        for channel in &p.channels {
            let predictor = features.iter().zip(&channel.weights)
                .try_fold(zero, |sum, (&feature, &weight)| sum.add(feature.scale(weight)?))?;
            let lo = sigmoid(predictor.lower)?;
            let hi = sigmoid(predictor.upper)?;
            baseline.push(Interval::new(lo.lower, hi.upper)?.scale(channel.cap)?.clamp(0.0, channel.cap)?);
        }
        let mut excitation = vec![zero; coefficients];
        for (target, weights) in p.excitation.iter().enumerate() {
            let row = &mut excitation[target * basis..][..basis];
            for (source, weights) in weights.iter().enumerate() {
                for (k, &weight) in weights.iter().enumerate() {
                    row[k] = row[k].add(self.memory[source * basis + k].scale(weight)?)?.max(zero);
                }
            }
        }
        Ok((baseline, excitation))
    }
}

struct ArrivalPanel {
    sources: Vec<(Interval, Interval)>,
    survival_at_end: Interval,
}

impl PublicArrivalHazards {
    fn shift_rates(execution: &ExecutionLaw) -> Result<[f64; 2]> {
        let evidence = &execution.evidence;
        let exposure = evidence.touch_exposure_seconds;
        if !exposure.is_finite() || exposure <= 0.0 {
            return Err("Unknown: public successor has no touch-shift law".into());
        }
        let rates = evidence.touch_shifts.map(|shifts| shifts as f64 / exposure);
        if rates.iter().any(|rate| !rate.is_finite()) {
            return Err("public touch-shift rate is not finite".into());
        }
        Ok(rates)
    }

    fn arrival_panel(
        &self,
        a: Interval,
        b: Interval,
        span: Interval,
        (baseline_rates, coefficients): (&[Interval], &[Interval]),
        work: &mut dyn SolverWork,
    ) -> Result<ArrivalPanel> {
        let zero = Interval::point(0.0);
        let channels = baseline_rates.len();
        let basis = self.beta.len();
        if coefficients.len() != channels.saturating_mul(basis) {
            return Err("invalid enclosure dimensions for competing hazards".into());
        }
        let sources = channels.saturating_add(self.shift.len());
        let baseline = |channel: usize| baseline_rates[channel];
        let coefficient = |channel: usize, k: usize| coefficients[channel * basis + k];
        work.charge(sources.saturating_mul(basis.saturating_add(1)))?;
        reserve_solver_items::<(Interval, Interval)>(work, sources)?;
        let time_support = Interval::new(a.lower, b.upper)?;
        reserve_solver_items::<(Interval, Interval)>(work, self.beta.len())?;
        let decays = self.beta.iter().map(|&beta| {
            let rate = Interval::point(beta);
            Ok((
                Self::decay_enclosure(rate.mul(a)?.max(Interval::point(0.0)))?,
                Self::decay_enclosure(rate.mul(b)?.max(Interval::point(0.0)))?,
            ))
        }).collect::<Result<Vec<_>>>()?;
        let bound = |clock: Interval, end: usize| -> Result<Interval> {
            let mut cumulative = Interval::point(0.0);
            for channel in 0..channels {
                cumulative = cumulative.add(clock.mul(baseline(channel))?)?;
            }
            for &shift in &self.shift {
                cumulative = cumulative.add(clock.scale(shift)?)?;
            }
            for (k, (&beta, &(left, right))) in self.beta.iter().zip(&decays).enumerate() {
                let decay = if end == 0 { left } else { right };
                let monotone_exposure = clock.mul(Interval::new(decay.lower, 1.0)?)?;
                // Avoid subtracting nearly equal numbers near zero.
                let exposure = if beta * clock.lower >= 0.125 {
                    let closed_form = Interval::point(1.0).sub(decay)?
                        .div_positive(Interval::point(beta))?;
                    monotone_exposure.clamp(closed_form.lower, closed_form.upper)?
                } else {
                    monotone_exposure
                };
                for channel in 0..channels {
                    cumulative = cumulative.add(exposure.mul(coefficient(channel, k))?)?;
                }
            }
            Self::decay_enclosure(cumulative.max(Interval::point(0.0)))
        };
        let left_survival = bound(a, 0)?;
        let right_survival = bound(b, 1)?;
        let integrated_time = span.mul(a.add(b)?.scale(0.5)?)?.max(zero);
        let mut out = Vec::with_capacity(sources);
        let mut append = |mut left: Interval, channel: Option<usize>| -> Result<()> {
            let mut right = left;
            if let Some(channel) = channel {
                for (k, &(at_a, at_b)) in decays.iter().enumerate() {
                    let gain = coefficient(channel, k);
                    left = left.add(at_a.mul(gain)?)?;
                    right = right.add(at_b.mul(gain)?)?;
                }
            }
            let minimum = right.mul(right_survival)?.lower.max(0.0);
            let maximum = left.mul(left_survival)?.upper;
            let density = Interval::new(minimum, maximum)?;
            let mass = span.mul(density)?.probability()?;
            let moment = integrated_time.mul(density)?.max(zero);
            let moment_support = mass.mul(time_support)?.max(zero);
            out.push((
                mass,
                moment.clamp(moment_support.lower, moment_support.upper)?,
            ));
            Ok(())
        };
        for channel in 0..channels {
            append(baseline(channel), Some(channel))?;
        }
        for &rate in &self.shift {
            append(Interval::point(rate), None)?;
        }
        // The disjoint sources exhaust the first-arrival measure on
        // (a, b]. Its total is S(a) - S(b), independent of quadrature.
        // Constrain each component by the other sources' endpoint sums.
        let arrived = if span == zero {
            zero
        } else {
            left_survival.sub(right_survival)?.probability()?
        };
        let lower_sum = Interval::sum(out.iter().map(|(mass, _)| Interval::point(mass.lower)))?;
        let upper_sum = Interval::sum(out.iter().map(|(mass, _)| Interval::point(mass.upper)))?;
        work.charge(sources)?;
        for (mass, moment) in &mut out {
            let other_lower = lower_sum.sub(Interval::point(mass.lower))?.lower.max(0.0);
            let other_upper = upper_sum.sub(Interval::point(mass.upper))?.upper.max(0.0);
            let remaining = arrived.sub(Interval::new(other_lower, other_upper)?)?;
            *mass = mass.clamp(remaining.lower, remaining.upper)?;
            let moment_bound = mass.mul(time_support)?;
            *moment = moment.clamp(moment_bound.lower.max(0.0), moment_bound.upper)?;
        }
        Ok(ArrivalPanel { sources: out, survival_at_end: right_survival })
    }

    fn decay_enclosure(x: Interval) -> Result<Interval> {
        if x.lower < 0.0 {
            return Err("negative decay argument".into());
        }
        Interval::new(-x.upper, -x.lower)?.exp()?.probability()
    }

}

/// A public aggregate channel describes one notification at one price.
fn validate_aggregate_quantity(marks: &crate::joint::hawkes::MarkLaw) -> Result<()> {
    if marks
        .bins
        .iter()
        .any(|bin| bin.offset != 0 && bin.probability > 0.0)
        || (marks.tail_offset != 0 && marks.tail_probability > 0.0)
    {
        return Err("Unknown: aggregate quantity law has unsupported price offsets".into());
    }
    let total_weight = Interval::sum(
        marks
            .bins
            .iter()
            .map(|bin| Interval::point(bin.probability))
            .chain(std::iter::once(Interval::point(marks.tail_probability))),
    )?;
    if total_weight.lower <= 0.0 {
        return Err("Unknown: aggregate quantity law lacks positive total weight".into());
    }
    Ok(())
}
