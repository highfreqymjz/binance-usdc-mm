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
pub(crate) mod tail_bounds;
pub(crate) mod private;
pub(crate) mod generator;
pub(crate) mod phases;
pub(crate) mod market_events;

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
    /// Declared market support of the installed model. Its maximum spread
    /// bounds the economic price support of unread suffixes.
    pub market_support: &'a super::model::MarketSupport,
    /// Authorized risk and resource prices of the scored reward
    /// r_X = D − μR − νᵀc: the scale on which refinement ranks the
    /// unread suffixes' contributions to the value width.
    pub constraints: &'a super::reward::OperatingConstraints,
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
    opening_ns: u64,
    operating_end_ns: u64,
    review_end_ns: u64,
}

impl InventoryReview {
    pub fn live(
        input: &KernelInput<'_>,
        operating_end_ns: u64,
        review_end_ns: u64,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let boundary = joint_fill::ReviewBoundary { scheduled_ns: review_end_ns };
        boundary.validate(input.now_ns, operating_end_ns, input.horizon_seconds)?;
        input.validate()?;
        let shift = PublicArrivalHazards::shift_rates(input.execution)?;
        let beta = &input.law.parameters.beta;
        reserve_solver_items::<f64>(work, beta.len())?;
        Ok(Self {
            hazards: PublicArrivalHazards { shift, beta: beta.clone() },
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            touch: input.touch.clone(),
            opening_ns: input.now_ns,
            operating_end_ns,
            review_end_ns,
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
        command_decisions: &std::collections::BTreeMap<u64, u64>,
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
        // Public nodes are projected under a fixed Official Mark when the
        // cut has no responsibility outside the Maker orders and commands
        // the joint state represents. Each private state then reads the
        // shared node through `project_private_successors`.
        let project_public = unchanged_mark
            && matches!(&cut.unallocated, Ok([0, 0])) && cut.terminal_obligations_covered;
        if state.market != 0 && !project_public {
            return Err("joint market continuation lost its fixed private state or Official Mark".into());
        }
        let booked_regular = state.booked_funding;
        let mut outstanding_funding = cut.funding_horizon.into_iter()
            .flat_map(|horizon| horizon.settlements.iter().rev())
            .filter(|payment| booked_regular.is_none_or(|booked| booked.settlement_ms < payment.settlement_ms));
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
        // A working order with nothing in flight keeps its inventory on the
        // survival branch only up to a Funding window: the window's cash is
        // booked on settled branches alone.
        let identified_working_survival = unchanged_mark && no_funding_before_end;
        // The others' BBO of the conditioning node: own resting orders are
        // added back by the private projection (X counts the own quote).
        let node_bbo_ticks = if state.market == 0 {
            others_bbo_at_cut(cut)
        } else {
            partitions.markets.get(state.market - 1)
                .ok_or("joint state names no public market node")?.bbo
        };
        // Answer clocks of the commands in flight. Every one must have its
        // anchored clock for the private state to be projected. An intent
        // waiting only for commands in flight here is released by their
        // answers; one waiting for anything else, or an owed receipt, is
        // read by the tail.
        let mut clocks: [Option<private::CommandClock<'_>>; 2] = [None, None];
        let waits_on_flight = state.deferred.iter().flatten().all(|waiting| {
            waiting.after_ack.iter().filter(|&&id| id != 0).all(|&id| {
                state.pending.iter().flatten().any(|pending| pending.id == id)
            })
        });
        let mut in_flight_known = waits_on_flight && state.awaiting_receipt == [None; 2];
        for side in 0..2 {
            let Some(command) = state.pending[side] else { continue };
            let operation = match command.kind {
                joint_fill::CommandKind::Post => super::model::CommandOperation::Post,
                joint_fill::CommandKind::Cancel => super::model::CommandOperation::Cancel,
                joint_fill::CommandKind::Amend { .. } => super::model::CommandOperation::Amend,
            };
            let decision = state.sent_ns[side]
                .or_else(|| command_decisions.get(&command.id).map(|&decision| [decision; 2]));
            let clock = match (input.execution.confirmation_latency.as_ref(), decision) {
                (Some(latency), Some(decision)) => private::CommandClock::new(latency, operation, decision)
                    .and_then(|clock| clock.survival_given(incoming_ns, incoming_ns[1]).map(|_| clock)),
                _ => Err("Unknown: command in flight has no anchored answer clock".into()),
            };
            match clock {
                Ok(clock) => clocks[side] = Some(clock),
                Err(error) if error.to_string().starts_with("Unknown") => in_flight_known = false,
                Err(error) => return Err(error),
            }
        }
        if !in_flight_known {
            clocks = [None, None];
        }
        let materialized = (|| -> Result<Vec<joint_fill::ConditionalEvent>> {
            let key = (state.market, incoming_ns, stop, project_public, no_funding_before_end);
            if !partitions.cells.contains_key(&key) {
                reserve_solver_items::<(EconomicPublicPartitionKey, Vec<EconomicPublicCell>)>(work, 1)?;
                let cells = self.economic_public_partition(cut, input, key, partitions, work)?;
                partitions.cells.insert(key, cells);
            }
            let cells = &partitions.cells[&key];
            let mut events = Vec::new();
            let mut emit = |
                cell: PublicArrivalCell,
                trade: Option<PublicTradeSupport>,
                successor_market: Option<usize>,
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
                let successor_bbo_ticks = successor_market.map(|market| {
                    partitions.markets.get(market - 1).map(|node| node.bbo)
                        .ok_or("joint successor has no public market node")
                }).transpose()?;
                let projection = project_private_successors(
                    state, input.execution.queue_removal.as_ref(), node_bbo_ticks,
                    cell, trade, successor_bbo_ticks, incoming_ns,
                    identified, identified_working_survival, in_flight_known, work,
                )?;
                let unidentified_support = PublicSuccessorSupport {
                    source: cell.source,
                    trade,
                    depth_history_matches_cut,
                    mark_history_matches_cut,
                    resource_limited: false,
                };
                let holding_moment = if split {
                    let elapsed = public_elapsed_ns(incoming_ns, cell.time_support_ns)?;
                    let complement = cell.mass.sub(probability)?.probability()?;
                    let inherited = cell.first_moment.sub(complement.mul(elapsed)?)?;
                    let by_clock = probability.mul(elapsed)?.max(Interval::point(0.0));
                    by_clock.clamp(inherited.lower, inherited.upper)?
                } else {
                    cell.first_moment
                };
                let unidentified = |mass: Interval, moment: Option<Interval>| joint_fill::ConditionalEvent {
                    event: joint_fill::Event {
                        mass: 0.0, time: time_support[1], market: state.market, changes: Vec::new(),
                    },
                    probability: mass,
                    public_parent: Some(public_parent),
                    time_support_ns: time_support,
                    holding_moment: moment,
                    successor_knowledge: joint_fill::SuccessorKnowledge::Unidentified(unidentified_support),
                };
                let Some(projection) = projection else {
                    events.push(unidentified(probability, Some(holding_moment)));
                    return Ok(());
                };
                if identified && let Some(payment) = funding_window {
                    reserve_solver_items::<joint_fill::Change>(work, 1)?;
                    changes.push(joint_fill::Change::FundingRateSupport {
                        settlement_ms: payment.settlement_ms,
                        window_ns: [payment.earliest_ns, payment.latest_ns],
                        rate: payment.rate,
                    });
                }
                let to_atoms = |bbo: Option<[i64; 2]>| bbo.map(|[bid, ask]| -> Result<_> {
                    let bid = bid.checked_mul(cut.tick_atoms).ok_or("economic bid price overflow")?;
                    let ask = ask.checked_mul(cut.tick_atoms).ok_or("economic ask price overflow")?;
                    Ok([bid, ask])
                }).transpose();
                let single = projection.rows.len() == 1 && projection.residual.upper == 0.0
                    && projection.rows[0].mass == Interval::point(1.0);
                let extra = projection.rows.len().saturating_add(usize::from(projection.residual.upper > 0.0));
                if events.capacity() - events.len() < extra {
                    reserve_solver_items::<joint_fill::ConditionalEvent>(work, extra)?;
                    events.try_reserve_exact(extra)
                        .map_err(|_| "joint private successor allocation failed")?;
                }
                for row in projection.rows {
                    let mass = probability.mul(row.mass)?.probability()?;
                    if mass.upper == 0.0 {
                        continue;
                    }
                    let mut row_changes = Vec::new();
                    reserve_solver_items::<joint_fill::Change>(work, changes.len() + row.changes.len() + 1)?;
                    row_changes.extend_from_slice(&changes);
                    row_changes.extend_from_slice(&row.changes);
                    if successor_market.is_some() {
                        row_changes.push(joint_fill::Change::EconomicBbo(to_atoms(row.successor_bbo_ticks)?));
                    }
                    events.push(joint_fill::ConditionalEvent {
                        event: joint_fill::Event {
                            mass: 0.0,
                            time: time_support[1],
                            market: successor_market.unwrap_or(state.market),
                            changes: row_changes,
                        },
                        probability: mass,
                        public_parent: Some(public_parent),
                        time_support_ns: time_support,
                        // A private split depends on the elapsed time: its
                        // moment keeps only the time support.
                        holding_moment: single.then_some(holding_moment),
                        successor_knowledge: joint_fill::SuccessorKnowledge::Bounded,
                    });
                }
                if projection.residual.upper > 0.0 {
                    events.push(unidentified(probability.mul(projection.residual)?.probability()?, None));
                }
                Ok(())
            };
            // Public cells and the answer clocks of the commands in flight
            // compete as independent first arrivals given the conditioning
            // state (private.rs model statement). A public cell is first when
            // no command has answered by its time: its mass times each clock's
            // conditional survival over the cell, enclosed between the
            // survivals at the cell's two ends.
            let split = clocks.iter().any(Option::is_some);
            work.charge(cells.len())?;
            for &EconomicPublicCell { arrival: cell, trade, successor_market, public_parent } in cells {
                let mut probability = cell.mass;
                for clock in clocks.iter().flatten() {
                    probability = probability.mul(clock.survival_over(incoming_ns, cell.time_support_ns)?)?;
                }
                emit(cell, trade, successor_market, public_parent, probability.probability()?, split, work)?;
            }
            // An answer is first in a panel (a, b] when no public event and no
            // other answer came before it: its conditional cause increment
            // times the public survival and the other clocks' survivals over
            // the panel.
            if split {
                let (stops, last) = panel_stops(incoming_ns, stop);
                let public_survival = |at: u64| -> Result<Interval> {
                    Interval::sum(cells.iter()
                        .filter(|cell| cell.arrival.time_support_ns[0] >= at)
                        .map(|cell| cell.arrival.mass))?
                        .probability()
                };
                for side in 0..2 {
                    let Some(clock) = &clocks[side] else { continue };
                    for window in stops[..=last].windows(2) {
                        let window_ns = [window[0], window[1]];
                        let mut others = Interval::new(
                            public_survival(window_ns[1])?.lower,
                            public_survival(window_ns[0])?.upper,
                        )?;
                        if let Some(other) = &clocks[1 - side] {
                            others = others.mul(other.survival_over(incoming_ns, window_ns)?)?;
                        }
                        let elapsed = public_elapsed_ns(incoming_ns, window_ns)?;
                        for (cause, mass) in clock.causes_given(incoming_ns, window_ns)? {
                            let probability = mass.mul(others)?.probability()?;
                            if probability.upper == 0.0 {
                                continue;
                            }
                            work.charge(1)?;
                            let projection = project_answer(
                                state, side, cause, node_bbo_ticks,
                                input.execution.queue_removal.as_ref(), elapsed, window_ns,
                                cut.operating_end_ns, work,
                            )?;
                            let unidentified = |mass: Interval| joint_fill::ConditionalEvent {
                                event: joint_fill::Event {
                                    mass: 0.0, time: window_ns[1], market: state.market, changes: Vec::new(),
                                },
                                probability: mass,
                                public_parent: None,
                                time_support_ns: window_ns,
                                holding_moment: None,
                                successor_knowledge: joint_fill::SuccessorKnowledge::Unidentified(PublicSuccessorSupport {
                                    source: RowSource::Unresolved,
                                    trade: None,
                                    depth_history_matches_cut,
                                    mark_history_matches_cut,
                                    resource_limited: false,
                                }),
                            };
                            reserve_solver_items::<joint_fill::ConditionalEvent>(work, 1)?;
                            let Some(projection) = projection else {
                                events.try_reserve(1).map_err(|_| "joint answer successor allocation failed")?;
                                events.push(unidentified(probability));
                                continue;
                            };
                            let extra = projection.rows.len() + 1;
                            reserve_solver_items::<joint_fill::ConditionalEvent>(work, extra)?;
                            events.try_reserve(extra).map_err(|_| "joint answer successor allocation failed")?;
                            for row in projection.rows {
                                let mass = probability.mul(row.mass)?.probability()?;
                                if mass.upper == 0.0 {
                                    continue;
                                }
                                let mut changes = row.changes;
                                if let Some([bid, ask]) = row.successor_bbo_ticks {
                                    let atoms = [bid, ask].map(|ticks| ticks.checked_mul(cut.tick_atoms));
                                    let [Some(bid), Some(ask)] = atoms else {
                                        return Err("economic BBO price overflow".into());
                                    };
                                    changes.push(joint_fill::Change::EconomicBbo(Some([bid, ask])));
                                }
                                events.push(joint_fill::ConditionalEvent {
                                    event: joint_fill::Event {
                                        mass: 0.0, time: window_ns[1], market: state.market, changes,
                                    },
                                    probability: mass,
                                    public_parent: None,
                                    time_support_ns: window_ns,
                                    holding_moment: None,
                                    successor_knowledge: joint_fill::SuccessorKnowledge::Bounded,
                                });
                            }
                            if projection.residual.upper > 0.0 {
                                events.push(unidentified(probability.mul(projection.residual)?.probability()?));
                            }
                        }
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
                    resource_limited,
                },
            ),
        }])
    }

    /// The public first-arrival partition of one conditioning node, shared
    /// by every private state and action read at that node: aggregate
    /// trade cells split by the installed quantity bins (and aligned BBO
    /// observations when a price response is installed), touch-shift cells
    /// and the survival atom. It carries no private change.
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
            let bbo = cut.economic_bbo.and_then(|bbo| {
                (cut.tick_atoms > 0 && bbo.bid % cut.tick_atoms == 0 && bbo.ask % cut.tick_atoms == 0)
                    .then(|| [bbo.bid / cut.tick_atoms, bbo.ask / cut.tick_atoms])
            });
            let touch_atoms = cut.economic_bbo.map(|bbo| [bbo.bid_quantity, bbo.ask_quantity]);
            (hawkes, features, bbo, touch_atoms)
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
        let (stops, last) = panel_stops(incoming_ns, stop);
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
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<joint_fill::TerminalLaw> {
        boundary.validate(input.now_ns, cut.operating_end_ns, input.horizon_seconds)?;
        if cut.now_ns != self.opening_ns
            || cut.operating_end_ns != self.operating_end_ns
            || input.law.parameters_sha256 != self.market_parameters_sha256
            || cut.now_ns != input.now_ns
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
            settlement.settlement_ms == cut.next_funding_settlement_ms
                && settlement.earliest_ns <= cut.funding_time_support_ns[0]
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
                pair[0].earliest_ns <= pair[1].latest_ns || pair[0].settlement_ms <= pair[1].settlement_ms)
            || funding.settlements.iter().any(|settlement|
                settlement.settlement_ms == 0 || settlement.earliest_ns <= cut.now_ns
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
        // The tail reader needs the memory of the public node a state was
        // read at; successors and tails never run at the same time.
        let partitions = std::cell::RefCell::new(partitions);
        let unresolved_tail = |state: &joint_fill::State, path: joint_fill::UnresolvedPath| {
            let partitions = partitions.try_borrow()
                .map_err(|_| "joint tail read overlaps its successor partition")?;
            let memory = if state.market == 0 {
                None
            } else {
                Some(partitions.market_memory(state.market)?)
            };
            self.core_joint_tail_economics(cut, input, state, path, memory)
        };
        let economics = joint_fill::PathEconomics {
            contract: cut.contract,
            maker_fee: super::reward::MakerFee::new(cut.contract, cut.now_ns)?
                .with_fee_residual_law(&input.execution.fee_residual)?,
            requests_at_cut,
            constraints: input.constraints,
            unresolved_tail: &unresolved_tail,
        };
        let end = boundary.deadline_ns();
        // The decision cut each opening command's answer clock is anchored
        // at: a sent Core command's own decision, and the Core cut for the
        // candidate's immediate commands. A command without one (no durable
        // Send yet, or sent later inside the model) has no clock.
        let mut command_decisions = std::collections::BTreeMap::new();
        for existing in &cut.pending {
            if existing.sent_ns.is_some() && existing.waiting_after_ack.is_none() {
                command_decisions.insert(existing.command_id, existing.decision_ns);
            }
        }
        for command in plan.into_iter().flat_map(|plan| &plan.commands) {
            if command.after_ack.is_empty() {
                command_decisions.insert(command.id, cut.now_ns);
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
                let mut partitions = partitions.try_borrow_mut()
                    .map_err(|_| "joint successor partition overlaps a tail read")?;
                self.economic_public_successors_from(
                    cut, input, state, incoming, end, &command_decisions, &mut partitions, work,
                )
            },
            &economics,
            work,
        )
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
            let ahead = order
                .queue_ahead
                .as_ref()
                .and_then(|belief| belief.deepest().try_into().ok())
                .or_else(|| order.same_level_ahead_lots.and_then(|lots| lots.max(0).try_into().ok()))
                .unwrap_or(0);
            orders[side] = Some(joint_fill::Order {
                key: crate::joint::control::OrderKey { id: order.order_id, generation: order.generation },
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
                key: crate::joint::control::OrderKey { id: command.order_id, generation },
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
                            key: *key,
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
                            key: *key,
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
                                key: crate::joint::control::OrderKey { id: key.id, generation: *new_generation },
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
            economic_bbo_atoms: cut.economic_bbo.map(|quote| [quote.bid, quote.ask]),
            official_mark_exact_atoms: Some(cut.official_mark.exact_atoms()?),
            time: cut.now_ns,
            orders,
            pending,
            deferred,
            awaiting_receipt,
            sent_ns: [None; 2],
            fills: [0; 2],
            inventory: cut.inventory_lots,
            booked_funding: None,
            trading_cash_change: joint_fill::TradingCashChange::default(),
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
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<joint_fill::TerminalLaw> {
        if boundary.deadline_ns() != self.review_end_ns {
            return Err("Unknown: live economic row differs from the frozen comparison deadline".into());
        }
        let requests_at_cut = u32::try_from(plan.into_iter().flat_map(|plan| &plan.commands)
            .filter(|command| command.after_ack.is_empty()).count())
            .map_err(|_| "joint opening request count overflow")?;
        let (initial, opening_coverage) = Self::core_initial_joint_states(cut, plan, work)?;
        self.economic_public_review_from(
            cut,
            input,
            initial,
            opening_coverage,
            plan,
            boundary,
            requests_at_cut,
            partitions,
            work,
        )
    }

    /// Evaluate one representative reference state through the same
    /// conditional economic kernel used by the live comparison (final design
    /// §7, §9). The row starts from the representative node itself: its
    /// own economic BBO and touch, Official Mark, Hawkes memory and
    /// features enter as the opening public node, and the opening joint
    /// state carries the node's inventory, order and queue. Only the frozen
    /// model, contract, calendar, Funding schedule and authorization come
    /// from the cut. The opening state must agree with its condition, so a
    /// row producer cannot substitute the live market or Core orders.
    pub(super) fn economic_reference_review_from(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        mut initial: joint_fill::State,
        condition: &RepresentativeCondition,
        boundary: joint_fill::ReviewBoundary,
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<joint_fill::TerminalLaw> {
        let p = &input.law.parameters;
        let [bid, ask] = condition.economic_bbo_ticks;
        let bbo_atoms = [bid, ask].map(|ticks| ticks.checked_mul(cut.tick_atoms));
        let mark_scale = i128::from(cut.tick_atoms)
            .checked_mul(10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)))
            .filter(|scale| *scale > 0)
            .ok_or("representative Official Mark tick scale overflow")?;
        let mark_ticks = Interval::from_integer(condition.official_mark_exact_atoms)
            .div_positive(Interval::from_integer(mark_scale))?;
        if condition.memory.len() != p.channels.len().saturating_mul(p.beta.len())
            || condition.memory.iter().any(|h| h.validate().is_err() || h.lower < 0.0)
            || condition.features.len() != input.law.features.len()
            || condition.features.iter().any(|x| x.validate().is_err())
            || bid <= 0 || ask <= bid
            || condition.touch_atoms.is_some_and(|touch| touch.iter().any(|&q| q <= 0))
            || mark_ticks.lower < cut.mark_domain_ticks.lower
            || mark_ticks.upper > cut.mark_domain_ticks.upper
        {
            return Err("invalid representative market condition".into());
        }
        let bbo_atoms = match bbo_atoms {
            [Some(bid), Some(ask)] => [bid, ask],
            _ => return Err("representative economic BBO overflow".into()),
        };
        if initial.time != cut.now_ns
            || initial.market != 0
            || initial.economic_bbo_atoms != Some(bbo_atoms)
            || initial.official_mark_exact_atoms != Some(condition.official_mark_exact_atoms)
            || initial.fills != [0; 2]
            || initial.trading_cash_change != joint_fill::TradingCashChange::default()
            || initial.pending != [None; 2]
            || initial.deferred != [None; 2]
            || initial.awaiting_receipt != [None; 2]
        {
            return Err("reference row does not match its representative condition or has unsupported command state".into());
        }
        initial.market = partitions.push_representative_node(condition, cut.now_ns, work)?;
        let opening = joint_fill::ConditionalMass::from_estimate(
            1.0,
            Interval::point(1.0),
        )?;
        self.economic_public_review_from(
            cut,
            input,
            vec![(initial, opening)],
            OpeningQueueCoverage::Expanded,
            None,
            boundary,
            0,
            partitions,
            work,
        )
    }

    /// Bound every economic contribution on an unresolved path using only
    /// the Core cut's reachable order, Mark, Funding and capital domains.
    /// These bounds deliberately retain unidentified event orderings instead
    /// of assigning them a point mass.
    pub(super) fn core_joint_tail_economics(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        state: &joint_fill::State,
        path: joint_fill::UnresolvedPath,
        node_memory: Option<&[Interval]>,
    ) -> Result<super::reward::ValueVector> {
        let stop_ns = path.deadline_ns();
        let start_ns = path.incoming_ns[0].min(stop_ns);
        let duration_ns = stop_ns.saturating_sub(start_ns);
        let seconds = Interval::from_integer(i128::from(duration_ns))
            .div_positive(Interval::point(1_000_000_000.0))?;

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
        let branch_mark = state.official_mark_exact_atoms
            .ok_or("Unknown: joint tail has no last identified Official Mark")?;
        let opening_mark = Interval::from_integer(branch_mark)
            .div_positive(Interval::from_integer(exact_scale))?;
        if opening_mark.lower < cut.mark_domain_ticks.lower
            || opening_mark.upper > cut.mark_domain_ticks.upper
        {
            return Err("Unknown: joint tail Official Mark lies outside its valuation domain".into());
        }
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
            super::reward::capital_money_seconds(cut.contract, atoms, time)
        };
        let mut capital_seconds = money_seconds(maximum_position_margin, seconds)?;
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
            let order_reserve = |exposure: Option<(i64, u64)>| -> Result<i128> {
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
                super::reward::economic_opening_order_reserve_upper_atoms(
                    cut.contract,
                    gross_atoms,
                    quantity_atoms,
                    price_atoms,
                    state.time,
                )
            };
            let [working, requested, deferred] = order_exposures[side];
            let working_margin = order_reserve(working)?;
            // The answer time is unread on this path: the old generation, the
            // requested replacement and a waiting intent can each hold their
            // reservation through the whole suffix.
            let requested_margin = order_reserve(requested)?;
            let side_margin = working_margin.max(requested_margin).max(order_reserve(deferred)?);
            capital_seconds = capital_seconds.add(money_seconds(side_margin, seconds)?)?;
        }

        let zero = Interval::point(0.0);
        let lot_tick_value = Interval::from_integer(cut.contract.notional(cut.tick_atoms, cut.lot_atoms)?)
            .div_positive(money_units)?;
        let mut cash = zero;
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
                    || state.booked_funding
                        .is_some_and(|booked| settlement.settlement_ms <= booked.settlement_ms)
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

        // Economic price cash and risk of exposed inventory and of every
        // fill the remaining order and command support can produce. In the
        // X coordinate the suffix wealth change is exactly
        //   q₀(X_stop − X₀) + Σ_fills s·(X_stop − p) − fees,
        // and its running risk is Σ_j (u q_{j−} ΔX_j)² over the BBO jumps.
        let mut running_risk = zero;
        if inventory_lots != 0 || fill_capacity != [0; 2] {
            let support = tail_bounds::EconomicPriceSupport::from_cut(
                cut, input.market_support.maximum_spread_ticks,
            )?;
            let [bid, ask] = state.economic_bbo_atoms
                .ok_or("Unknown: joint tail exposure lacks its economic BBO")?;
            let opening2 = i128::from(bid) + i128::from(ask);
            if !support.contains2(opening2) {
                return Err("Unknown: joint tail economic price lies outside its declared support".into());
            }
            let price = |twice: i128| -> Result<super::reward::EconomicPrice> {
                let low = i64::try_from((twice - 1) / 2).map_err(|_| "economic price support overflow")?;
                let high = i64::try_from(twice - i128::from(low)).map_err(|_| "economic price support overflow")?;
                super::reward::EconomicPrice::from_bbo_atoms(low, high)
            };
            let value_at = |lots: i64, twice: i128| -> Result<Interval> {
                let atoms = lots.checked_mul(cut.lot_atoms).ok_or("joint tail position atoms overflow")?;
                price(twice)?.inventory_value(cut.contract, atoms)
            };
            let ends = [support.lower2, support.upper2];
            if state.inventory != 0 {
                let opening = value_at(state.inventory, opening2)?;
                let mut revaluation: Option<Interval> = None;
                for end in ends {
                    let change = value_at(state.inventory, end)?.sub(opening)?;
                    revaluation = Some(revaluation.map_or(change, |held| held.hull(change)));
                }
                cash = cash.add(revaluation.ok_or("joint tail has no price support")?)?;
            }
            let maker_fee = super::reward::MakerFee::new(cut.contract, cut.now_ns)?
                .with_fee_residual_law(&input.execution.fee_residual)?;
            for side in 0..2 {
                if fill_capacity[side] == 0 {
                    continue;
                }
                let sign = if side == 0 { 1 } else { -1 };
                let mut per_lot: Option<Interval> = None;
                for (price_ticks, _) in order_exposures[side].iter().flatten() {
                    let limit2 = i128::from(*price_ticks).checked_mul(i128::from(cut.tick_atoms))
                        .and_then(|atoms| atoms.checked_mul(2))
                        .ok_or("joint tail order price overflow")?;
                    let fee = maker_fee.split_lot(*price_ticks)
                        .ok_or("joint tail Maker fee is not representable")?;
                    for end in ends {
                        let edge = value_at(sign, end)?.sub(value_at(sign, limit2)?)?.sub(fee)?;
                        per_lot = Some(per_lot.map_or(edge, |held| held.hull(edge)));
                    }
                }
                let per_lot = per_lot.ok_or("joint tail fill capacity has no order price")?;
                let lots = Interval::from_integer(i128::from(fill_capacity[side]));
                let most = per_lot.mul(lots)?;
                cash = cash.add(Interval::new(most.lower.min(0.0), most.upper.max(0.0))?)?;
            }
            let memory_at_cut;
            let memory = match node_memory {
                Some(memory) => memory,
                None if state.market == 0 => {
                    // No public event since the cut: its memory has only decayed.
                    memory_at_cut = input.memory_h.iter().flatten().copied()
                        .map(Interval::point).collect::<Vec<_>>();
                    &memory_at_cut
                }
                None => return Err("joint tail lacks the memory of its public node".into()),
            };
            let events = tail_bounds::expected_public_events_upper(
                &input.law.parameters, self.hazards.shift, memory, seconds,
            )?;
            let jump = value_at(inventory_lots.max(1), support.width2().max(3))?;
            let largest = jump.lower.abs().max(jump.upper.abs());
            let risk_upper = Interval::point(largest).square()?.scale(events)?.upper;
            running_risk = Interval::new(0.0, risk_upper)?;
        }

        let value = super::reward::ValueVector {
            profit: cash,
            running_risk,
            resources: [
                Interval::new(0.0, deferred.iter().flatten().count() as f64)?,
                Interval::new(0.0, capital_seconds.upper.next_up())?,
            ],
        };
        value.validate()?;
        Ok(value)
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

/// The representative market condition a reference row starts from
/// (final design §9 "代表条件"): its economic BBO in ticks, the displayed
/// touch quantities in atoms when the condition fixes them, the Official
/// Mark in exact atoms, and the Hawkes memory (channel-major, per decay
/// basis) and market features as enclosures.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RepresentativeCondition {
    pub economic_bbo_ticks: [i64; 2],
    pub touch_atoms: Option<[i64; 2]>,
    pub official_mark_exact_atoms: i128,
    pub memory: Vec<Interval>,
    pub features: Vec<Interval>,
}

/// One projected private successor of a public cell, with its
/// probability conditional on the cell.
struct ProjectedRow {
    changes: Vec<joint_fill::Change>,
    mass: Interval,
    /// The economic BBO after the cell, own resting orders included.
    successor_bbo_ticks: Option<[i64; 2]>,
}

struct ProjectedSuccessors {
    rows: Vec<ProjectedRow>,
    /// Conditional mass of the private outcomes not expanded. It keeps the
    /// cell's unidentified support and is priced by the tail reader.
    residual: Interval,
}

/// The private consequences of one public cell for one joint state (final
/// design §6–7). None: the successor is not identified by the Core cut and
/// the whole cell goes to the bounded tail reader with its support.
///
/// * A settled state keeps its private coordinates; a successor without an
///   identified economic BBO is projected only when nothing is exposed to
///   X (flat inventory).
/// * A state with working orders and nothing in flight is projected when
///   every order rests at its touch at the conditioning node and the
///   successor identifies X. Over the elapsed time the external lots ahead
///   are thinned by the queue removal law (`private::binomial_outcomes`,
///   the rate enclosed over every displayed level ≥ the lots ahead). An
///   aligned aggregate print at the order's price then serves the queue in
///   FIFO order with its ordinary quantity (`private::service_outcomes`).
///   The economic BBO after the cell includes the orders still resting; an
///   order the successor leaves off its touch, a print beyond a resting
///   price or a crossed book is not identified.
/// * A command in flight or an intent waiting for its predecessor is read
///   by the tail reader with its receipt support.
#[allow(clippy::too_many_arguments)]
fn project_private_successors(
    state: &joint_fill::State,
    queue_removal: Option<&super::model::QueueRemovalLaw>,
    node_bbo_ticks: Option<[i64; 2]>,
    cell: PublicArrivalCell,
    trade: Option<PublicTradeSupport>,
    successor_bbo_ticks: Option<Option<[i64; 2]>>,
    incoming_ns: [u64; 2],
    identified_settled_survival: bool,
    identified_working_survival: bool,
    in_flight_known: bool,
    work: &mut dyn SolverWork,
) -> Result<Option<ProjectedSuccessors>> {
    let one = Interval::point(1.0);
    let zero = Interval::point(0.0);
    let point = |successor_bbo_ticks| Some(ProjectedSuccessors {
        rows: vec![ProjectedRow { changes: Vec::new(), mass: one, successor_bbo_ticks }],
        residual: zero,
    });
    if state.settled() {
        return Ok(match successor_bbo_ticks {
            Some(bbo) if bbo.is_some() || state.inventory == 0 => point(bbo),
            Some(_) => None,
            None if identified_settled_survival => point(None),
            None => None,
        });
    }
    if ((state.pending.iter().any(Option::is_some) || state.deferred.iter().any(Option::is_some))
        && !in_flight_known)
        || state.awaiting_receipt.iter().any(Option::is_some)
    {
        return Ok(None);
    }
    // A print on a side with a command in flight may meet a generation
    // whose venue effect precedes the unanswered command (a live Post or
    // Amend replacement, an old generation already cancelled): the answer
    // clock does not identify the effect time.
    // A held intent on that side is likewise stated against the generation
    // a print would change.
    if let Some(trade) = trade
        && (state.pending[trade.resting_side].is_some() || state.deferred[trade.resting_side].is_some())
    {
        return Ok(None);
    }
    let Some([bid, ask]) = node_bbo_ticks else {
        return Ok(None);
    };
    // Every working order at its touch: a bid at or above the best bid, an
    // ask at or below the best ask (own orders are part of the BBO).
    let at_touch = |side: usize, order: &joint_fill::Order| if side == 0 {
        order.price_ticks >= bid && order.price_ticks < ask
    } else {
        order.price_ticks <= ask && order.price_ticks > bid
    };
    if (0..2).any(|side| state.orders[side].is_some_and(|order| !at_touch(side, &order))) {
        return Ok(None);
    }
    let survival = cell.source == RowSource::Deadline;
    let print = match (cell.source, trade, successor_bbo_ticks) {
        (RowSource::Deadline, _, None) if identified_working_survival => None,
        (RowSource::Channel(_), Some(trade), Some(Some(after))) => match trade.aligned {
            Some(evidence) => Some((trade.resting_side, evidence, after)),
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    let elapsed = public_elapsed_ns(incoming_ns, cell.time_support_ns)?;
    let Some((thinning, residual)) = queue_thinning(state, queue_removal, elapsed, work)? else {
        return Ok(None);
    };
    let mut rows = Vec::new();
    for bid_kept in &thinning[0] {
        for ask_kept in &thinning[1] {
            let kept = [bid_kept.value, ask_kept.value];
            let thinned = bid_kept.mass.mul(ask_kept.mass)?.probability()?;
            let mut base = Vec::new();
            let mut orders = state.orders;
            for side in 0..2 {
                if let Some(order) = &mut orders[side] {
                    let removed = order.ahead - kept[side];
                    if removed > 0 {
                        base.push(joint_fill::Change::RemoveAhead { side, price_ticks: order.price_ticks, lots: removed });
                    }
                    order.ahead = kept[side];
                }
            }
            let Some((resting, evidence, after)) = print else {
                debug_assert!(survival);
                rows.push(ProjectedRow { changes: base, mass: thinned, successor_bbo_ticks: None });
                continue;
            };
            // Same-price ordinary service of the resting side's order.
            let service = match orders[resting] {
                Some(order) => {
                    let beyond = if resting == 0 {
                        evidence.print_ticks < order.price_ticks
                    } else {
                        evidence.print_ticks > order.price_ticks
                    };
                    if beyond {
                        return Ok(None);
                    }
                    if evidence.print_ticks == order.price_ticks {
                        let class = match evidence.ordinary_service_lots {
                            Some(lots) => private::ServiceClass { lower: lots, upper: Some(lots), mass: one, estimate: 1.0 },
                            None => private::ServiceClass {
                                lower: 0, upper: Some(evidence.same_price_service_upper_lots), mass: one, estimate: 1.0,
                            },
                        };
                        Some(private::service_outcomes(order.ahead, order.remaining, &[class])?)
                    } else {
                        None
                    }
                }
                None => None,
            };
            let outcomes = match service {
                Some(law) => law.outcomes,
                None => vec![private::Outcome {
                    value: private::ServiceResult {
                        filled: 0,
                        ahead_after: orders[resting].map_or(0, |order| order.ahead),
                    },
                    mass: one,
                    estimate: 1.0,
                }],
            };
            work.charge(outcomes.len())?;
            for outcome in outcomes {
                let mut changes = base.clone();
                let mut resting_orders = orders;
                if let Some(order) = &mut resting_orders[resting]
                    && evidence.print_ticks == order.price_ticks
                {
                    let result = outcome.value;
                    let lots = if result.filled > 0 {
                        order.ahead + result.filled
                    } else {
                        order.ahead - result.ahead_after
                    };
                    if lots > 0 {
                        changes.push(joint_fill::Change::Serve { side: resting, price_ticks: order.price_ticks, lots });
                    }
                    order.remaining -= result.filled;
                    order.ahead = result.ahead_after;
                }
                // The BBO after the print with every order still resting.
                let mut effective = after;
                for side in 0..2 {
                    let Some(order) = resting_orders[side].filter(|order| order.remaining > 0) else {
                        continue;
                    };
                    let improves_past = if side == 0 { after[0] > order.price_ticks } else { after[1] < order.price_ticks };
                    if improves_past {
                        // Its queue is no longer at the touch.
                        return Ok(None);
                    }
                    effective[side] = order.price_ticks;
                }
                if effective[0] >= effective[1] {
                    return Ok(None);
                }
                rows.push(ProjectedRow {
                    changes,
                    mass: thinned.mul(outcome.mass)?.probability()?,
                    successor_bbo_ticks: Some(effective),
                });
            }
        }
    }
    Ok(Some(ProjectedSuccessors { rows, residual: residual.probability()? }))
}

/// Panel boundaries of a public first-arrival partition from `incoming_ns`
/// to `stop`: the incoming start, the fixed arrival boundaries after the
/// incoming support, and the stop. Returns the array and its last index.
fn panel_stops(incoming_ns: [u64; 2], stop: u64) -> ([u64; ARRIVAL_BOUNDARIES_NS.len() + 2], usize) {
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
    (stops, last)
}

/// The others' BBO at the Core cut, in ticks: the economic ticker less the
/// own resting quantity. Where an own order makes up the whole displayed
/// quantity of its touch, the others' best is the next covered L2 level.
/// None when the cut does not identify it.
fn others_bbo_at_cut(cut: &super::select::ControlInputs<'_>) -> Option<[i64; 2]> {
    let ticker = cut.economic_bbo?;
    if cut.tick_atoms <= 0 || ticker.bid % cut.tick_atoms != 0 || ticker.ask % cut.tick_atoms != 0 {
        return None;
    }
    let own_at = |side: i8, price_atoms: i64| -> Option<i64> {
        cut.orders.iter()
            .filter(|order| order.resting && order.remaining_lots > 0 && order.side == side
                && order.price_ticks.checked_mul(cut.tick_atoms) == Some(price_atoms))
            .try_fold(0_i64, |total, order| total.checked_add(order.remaining_lots.checked_mul(cut.lot_atoms)?))
    };
    let coverage = cut.book.coverage.as_ref().filter(|_| cut.book.invalid.is_none());
    let bid = if own_at(1, ticker.bid)? < ticker.bid_quantity {
        ticker.bid
    } else {
        let floor = coverage?.bid_floor;
        *cut.book.bids.iter().rev()
            .find(|&(&price, &quantity)| price < ticker.bid && price >= floor && quantity > 0)?.0
    };
    let ask = if own_at(-1, ticker.ask)? < ticker.ask_quantity {
        ticker.ask
    } else {
        let ceiling = coverage?.ask_ceiling;
        *cut.book.asks.iter()
            .find(|&(&price, &quantity)| price > ticker.ask && price <= ceiling && quantity > 0)?.0
    };
    (bid % cut.tick_atoms == 0 && ask % cut.tick_atoms == 0 && bid < ask)
        .then(|| [bid / cut.tick_atoms, ask / cut.tick_atoms])
}

type Thinning = ([Vec<private::Outcome<u64>>; 2], Interval);

/// The lots ahead of each working order over an elapsed time support: each
/// lot ahead stays with the removal law's survival, independently
/// (`private::binomial_outcomes`), the rate enclosed over every displayed
/// level at least the lots ahead. None without a removal law for a
/// nonempty queue.
fn queue_thinning(
    state: &joint_fill::State,
    queue_removal: Option<&super::model::QueueRemovalLaw>,
    elapsed: Interval,
    work: &mut dyn SolverWork,
) -> Result<Option<Thinning>> {
    let one = Interval::point(1.0);
    let mut thinning: [Vec<private::Outcome<u64>>; 2] = [Vec::new(), Vec::new()];
    let mut residual = Interval::point(0.0);
    for side in 0..2 {
        let order = state.orders[side].filter(|order| order.ahead > 0);
        let Some(order) = order else {
            let ahead = state.orders[side].map_or(0, |order| order.ahead);
            thinning[side] = vec![private::Outcome { value: ahead, mass: one, estimate: 1.0 }];
            continue;
        };
        let Some(law) = queue_removal else {
            return Ok(None);
        };
        let rate = private::ahead_rate(law, if side == 0 { 1 } else { -1 }, order.ahead, None)?;
        let survival = private::lot_survival(rate, elapsed)?;
        let outcomes = private::binomial_outcomes(order.ahead, survival, f64::EPSILON)?;
        work.charge(outcomes.outcomes.len().saturating_add(1))?;
        residual = residual.add(outcomes.residual)?;
        thinning[side] = outcomes.outcomes;
    }
    Ok(Some((thinning, residual.probability()?)))
}

/// The economic BBO with the own resting orders: an own order at a better
/// price than the others' touch is the touch. None when crossed.
fn effective_bbo(others: [i64; 2], orders: [Option<joint_fill::Order>; 2]) -> Option<[i64; 2]> {
    let mut effective = others;
    if let Some(order) = orders[0] {
        effective[0] = effective[0].max(order.price_ticks);
    }
    if let Some(order) = orders[1] {
        effective[1] = effective[1].min(order.price_ticks);
    }
    (effective[0] < effective[1]).then_some(effective)
}

/// The private successor of an answer of the command in flight on `side`
/// arriving first in its panel (final design §6): the queues ahead thinned
/// over the elapsed time, then the venue effect proven by the answer.
/// A rejection leaves the order book unchanged; an applied Cancel or a
/// terminated Amend removes the generation. An installed Post or Amend
/// joins at the back of its price level at its effect time: a price better
/// than the others' touch has nobody ahead (no touch shift arrived before
/// the answer), while a join at an occupied level has no identified queue
/// (no addition law) and is left to the tail. The economic BBO afterwards
/// includes the own resting orders.
#[allow(clippy::too_many_arguments)]
fn project_answer(
    state: &joint_fill::State,
    side: usize,
    cause: private::AnswerCause,
    others_bbo_ticks: Option<[i64; 2]>,
    queue_removal: Option<&super::model::QueueRemovalLaw>,
    elapsed: Interval,
    window_ns: [u64; 2],
    operating_end_ns: u64,
    work: &mut dyn SolverWork,
) -> Result<Option<ProjectedSuccessors>> {
    let command = state.pending[side].ok_or("joint answer names no command in flight")?;
    let Some(others) = others_bbo_ticks else {
        return Ok(None);
    };
    if state.awaiting_receipt.iter().any(Option::is_some) {
        return Ok(None);
    }
    for other in 0..2 {
        if let Some(order) = state.orders[other] {
            let at_touch = if other == 0 { order.price_ticks >= others[0] } else { order.price_ticks <= others[1] };
            if !at_touch {
                return Ok(None);
            }
        }
    }
    use private::AnswerCause::{Applied, Rejected, Terminated};
    let effect = match (cause, command.kind) {
        (Rejected, _) => joint_fill::Effect::Reject,
        (Applied, joint_fill::CommandKind::Cancel) | (Terminated, _) => joint_fill::Effect::Cancel,
        (Applied, _) => {
            let Some(requested) = command.replacement.filter(|requested| requested.lots > 0) else {
                return Ok(None);
            };
            let opposite = state.orders[1 - side].map(|order| order.price_ticks);
            let improves = if side == 0 {
                requested.price_ticks > others[0]
                    && requested.price_ticks < opposite.map_or(others[1], |ask| ask.min(others[1]))
            } else {
                requested.price_ticks < others[1]
                    && requested.price_ticks > opposite.map_or(others[0], |bid| bid.max(others[0]))
            };
            if !improves {
                return Ok(None);
            }
            joint_fill::Effect::Replace(joint_fill::Order {
                key: command.key,
                price_ticks: requested.price_ticks,
                ahead: 0,
                remaining: requested.lots,
            })
        }
    };
    let Some((thinning, residual)) = queue_thinning(state, queue_removal, elapsed, work)? else {
        return Ok(None);
    };
    let mut rows = Vec::new();
    for bid_kept in &thinning[0] {
        for ask_kept in &thinning[1] {
            let kept = [bid_kept.value, ask_kept.value];
            let mut next = *state;
            let mut changes = Vec::new();
            for other in 0..2 {
                if let Some(order) = state.orders[other] {
                    let removed = order.ahead - kept[other];
                    if removed > 0 {
                        let change = joint_fill::Change::RemoveAhead {
                            side: other, price_ticks: order.price_ticks, lots: removed,
                        };
                        next.apply_change([state.time; 2], change)?;
                        changes.push(change);
                    }
                }
            }
            let resolve = joint_fill::Change::Resolve { side, command: command.id, effect };
            next.apply_change([state.time; 2], resolve)?;
            changes.push(resolve);
            // An intent whose last predecessor this answer acknowledged is
            // sent at the answer (Core activates it on the ACK); a refusal
            // already abandoned its dependants. A Maker intent sent at or
            // after the operating end cannot become a venue order.
            for waiting_side in 0..2 {
                let Some(waiting) = next.deferred[waiting_side] else { continue };
                if waiting.after_ack != [0; joint_fill::MAX_COMMAND_DEPENDENCIES] {
                    continue;
                }
                let maker = waiting.command.kind != joint_fill::CommandKind::Cancel;
                if maker && window_ns[0] >= operating_end_ns {
                    let abandon = joint_fill::Change::Abandon { side: waiting_side, command: waiting.command.id };
                    next.apply_change(window_ns, abandon)?;
                    changes.push(abandon);
                    continue;
                }
                if (maker && window_ns[1] >= operating_end_ns) || next.pending[waiting_side].is_some() {
                    return Ok(None);
                }
                let send = joint_fill::Change::Send { side: waiting_side, command: waiting.command };
                if next.apply_change(window_ns, send).is_err() {
                    return Ok(None);
                }
                changes.push(send);
            }
            let Some(successor) = effective_bbo(others, next.orders) else {
                return Ok(None);
            };
            rows.push(ProjectedRow {
                changes,
                mass: bid_kept.mass.mul(ask_kept.mass)?.probability()?,
                successor_bbo_ticks: Some(successor),
            });
        }
    }
    Ok(Some(ProjectedSuccessors { rows, residual }))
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
    /// The opening node of a representative reference row.
    pub(super) fn push_representative_node(
        &mut self,
        condition: &RepresentativeCondition,
        now_ns: u64,
        work: &mut dyn SolverWork,
    ) -> Result<usize> {
        if self.markets.len() == self.markets.capacity() {
            let additional = self.markets.capacity().max(1);
            reserve_solver_items::<EconomicMarketNode>(work, additional)?;
            self.markets.try_reserve_exact(additional)
                .map_err(|_| "joint public market allocation failed")?;
        }
        let width = condition.memory.len().saturating_add(condition.features.len());
        work.charge(width)?;
        reserve_solver_items::<Interval>(work, width)?;
        self.markets.push(EconomicMarketNode {
            memory: condition.memory.clone(),
            features: condition.features.clone(),
            bbo: Some(condition.economic_bbo_ticks),
            touch_atoms: condition.touch_atoms,
            time_support_ns: [now_ns; 2],
        });
        Ok(self.markets.len())
    }

    /// Memory enclosure of a projected public node (index from 1).
    fn market_memory(&self, market: usize) -> Result<&[Interval]> {
        market.checked_sub(1).and_then(|index| self.markets.get(index))
            .map(|node| node.memory.as_slice())
            .ok_or_else(|| "joint tail names no public market node".into())
    }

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

#[cfg(test)]
mod private_projection_tests {
    use super::*;
    use crate::joint::control::OrderKey;

    fn law(rate: f64, odds: f64) -> super::super::model::QueueRemovalLaw {
        let information = super::super::model::CalibrationInformation {
            prior_information: 0.0, prior_vector: 0.0, information: 0.0, vector: 0.0,
            forgetting_per_second: 0.0, labels: 0,
        };
        super::super::model::QueueRemovalLaw {
            per_lot_second: [rate; 2],
            ahead_odds: odds,
            evidence: super::super::model::QueueRemovalEvidence {
                entry_cohorts: std::sync::Arc::from(Vec::new()),
                removed_lots: [0.0; 2], lot_seconds: [0.0; 2], added_lots: [0.0; 2], level_seconds: [0.0; 2],
                reached_generations: 0, unreached_generations: 0, informative_generations: 0,
                odds_score: 0.0, odds_information: 0.0, information,
            },
        }
    }

    fn working(ahead: u64, remaining: u64) -> joint_fill::State {
        joint_fill::State {
            market: 0,
            economic_bbo_atoms: Some([100, 102]),
            official_mark_exact_atoms: None,
            time: 0,
            orders: [Some(joint_fill::Order {
                key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead, remaining,
            }), None],
            pending: [None; 2],
            deferred: [None; 2],
            awaiting_receipt: [None; 2],
            sent_ns: [None; 2],
            fills: [0; 2],
            inventory: 0,
            booked_funding: None,
            trading_cash_change: joint_fill::TradingCashChange::default(),
        }
    }

    fn cell(source: RowSource, at: u64) -> PublicArrivalCell {
        PublicArrivalCell { source, time_support_ns: [at; 2], mass: Interval::point(0.5), first_moment: Interval::point(0.5) }
    }

    fn mass_sum(rows: &ProjectedSuccessors) -> (f64, f64) {
        let lower = rows.rows.iter().map(|row| row.mass.lower).sum::<f64>();
        let upper = rows.rows.iter().map(|row| row.mass.upper).sum::<f64>() + rows.residual.upper;
        (lower, upper)
    }

    #[test]
    fn survival_thins_the_queue_ahead_without_losing_mass() {
        // κ = 1/s, ω = 1: each lot ahead survives one second with e^{-1}.
        let law = law(1.0, 1.0);
        let state = working(3, 2);
        let mut work = usize::MAX;
        let rows = project_private_successors(
            &state, Some(&law), Some([100, 102]), cell(RowSource::Deadline, 1_000_000_000), None, None,
            [0; 2], false, true, false, &mut work,
        ).unwrap().unwrap();
        assert_eq!(rows.rows.len(), 4);
        let p = (-1.0_f64).exp();
        for row in &rows.rows {
            let removed = row.changes.iter().map(|change| match change {
                joint_fill::Change::RemoveAhead { lots, .. } => *lots,
                _ => panic!("survival has only removals"),
            }).sum::<u64>();
            let kept = 3 - removed;
            let exact = (1..=kept).fold(1.0, |c, i| c * (3 - i + 1) as f64 / i as f64)
                * p.powi(kept as i32) * (1.0 - p).powi((3 - kept) as i32);
            assert!(row.mass.contains(exact), "{kept} {:?} {exact}", row.mass);
            assert_eq!(row.successor_bbo_ticks, None);
        }
        let (lower, upper) = mass_sum(&rows);
        assert!(lower <= 1.0 && upper >= 1.0);
        // A Funding window before the end leaves working survival to the tail.
        assert!(project_private_successors(
            &state, Some(&law), Some([100, 102]), cell(RowSource::Deadline, 1_000_000_000), None, None,
            [0; 2], false, false, false, &mut work,
        ).unwrap().is_none());
    }

    #[test]
    fn aligned_print_serves_fifo_and_keeps_own_quote_in_the_bbo() {
        // No elapsed time: the queue ahead stays 1. A print of 2 ordinary
        // lots at 100 fills 1 of 3 lots; the public BBO after it moved to
        // 99/102, but the remaining own bid keeps 100 as the best bid.
        let law = law(1.0, 1.0);
        let state = working(1, 3);
        let evidence = PublicTradeEvidence {
            print_ticks: 100, bbo_ticks: [99, 102], touch_quantities: None,
            ordinary_service_lots: Some(2), same_price_service_upper_lots: 2,
        };
        let trade = PublicTradeSupport { resting_side: 0, quantity: (2, Some(2)), aligned: Some(evidence) };
        let mut work = usize::MAX;
        let rows = project_private_successors(
            &state, Some(&law), Some([100, 102]), cell(RowSource::Channel(0), 0), Some(trade),
            Some(Some([99, 102])), [0; 2], false, true, false, &mut work,
        ).unwrap().unwrap();
        assert_eq!(rows.rows.len(), 1);
        let row = &rows.rows[0];
        assert_eq!(row.mass, Interval::point(1.0));
        assert_eq!(row.successor_bbo_ticks, Some([100, 102]));
        let mut next = state;
        for &change in &row.changes {
            next.apply_for_test(change);
        }
        assert_eq!((next.inventory, next.orders[0].unwrap().remaining, next.orders[0].unwrap().ahead), (1, 2, 0));
    }

    #[test]
    fn unidentified_successors_go_to_the_tail() {
        let law = law(1.0, 1.0);
        let mut work = usize::MAX;
        // An unaligned print leaves own service unidentified.
        let trade = PublicTradeSupport { resting_side: 0, quantity: (2, Some(2)), aligned: None };
        assert!(project_private_successors(
            &working(1, 3), Some(&law), Some([100, 102]), cell(RowSource::Channel(0), 0), Some(trade),
            Some(Some([99, 102])), [0; 2], false, true, false, &mut work,
        ).unwrap().is_none());
        // A held position after a successor without X goes to the tail; a
        // flat settled state keeps the absent X.
        let mut held = working(0, 1);
        held.orders = [None; 2];
        held.inventory = 2;
        assert!(project_private_successors(
            &held, None, Some([100, 102]), cell(RowSource::Shift(0), 0), None, Some(None),
            [0; 2], false, true, false, &mut work,
        ).unwrap().is_none());
        held.inventory = 0;
        assert!(project_private_successors(
            &held, None, Some([100, 102]), cell(RowSource::Shift(0), 0), None, Some(None),
            [0; 2], false, true, false, &mut work,
        ).unwrap().is_some());
        // An order behind the touch has no identified queue law.
        let mut behind = working(1, 1);
        behind.orders[0].as_mut().unwrap().price_ticks = 99;
        assert!(project_private_successors(
            &behind, Some(&law), Some([100, 102]), cell(RowSource::Deadline, 1), None, None,
            [0; 2], false, true, false, &mut work,
        ).unwrap().is_none());
    }

    fn pending(kind: joint_fill::CommandKind, generation: u64, price_ticks: i64, lots: u64) -> joint_fill::PendingCommand {
        joint_fill::PendingCommand {
            id: 7,
            kind,
            key: OrderKey { id: 1, generation },
            replacement: (kind != joint_fill::CommandKind::Cancel)
                .then_some(joint_fill::RequestedOrder { price_ticks, lots }),
        }
    }

    #[test]
    fn installed_post_inside_the_spread_joins_with_nobody_ahead() {
        let mut work = usize::MAX;
        let mut state = working(0, 1);
        state.orders = [None; 2];
        state.pending[0] = Some(pending(joint_fill::CommandKind::Post, 1, 101, 2));
        let elapsed = Interval::point(0.0);
        let installed = project_answer(
            &state, 0, private::AnswerCause::Applied, Some([100, 102]), None, elapsed, [1; 2], u64::MAX, &mut work,
        ).unwrap().unwrap();
        assert_eq!(installed.rows.len(), 1);
        let row = &installed.rows[0];
        assert_eq!(row.successor_bbo_ticks, Some([101, 102]));
        let mut next = state;
        for &change in &row.changes {
            next.apply_for_test(change);
        }
        let order = next.orders[0].unwrap();
        assert_eq!((order.price_ticks, order.ahead, order.remaining), (101, 0, 2));
        assert!(next.settled() || next.pending == [None; 2]);
        // A refusal leaves the book as it was.
        let refused = project_answer(
            &state, 0, private::AnswerCause::Rejected, Some([100, 102]), None, elapsed, [1; 2], u64::MAX, &mut work,
        ).unwrap().unwrap();
        assert_eq!(refused.rows[0].successor_bbo_ticks, Some([100, 102]));
        // Joining an occupied level has no identified queue.
        state.pending[0] = Some(pending(joint_fill::CommandKind::Post, 1, 100, 2));
        assert!(project_answer(
            &state, 0, private::AnswerCause::Applied, Some([100, 102]), None, elapsed, [1; 2], u64::MAX, &mut work,
        ).unwrap().is_none());
    }

    #[test]
    fn acknowledged_cancel_releases_the_waiting_replacement_post() {
        let mut work = usize::MAX;
        let mut state = working(0, 1);
        state.pending[0] = Some(pending(joint_fill::CommandKind::Cancel, 1, 0, 0));
        let post = joint_fill::PendingCommand {
            id: 8,
            kind: joint_fill::CommandKind::Post,
            key: OrderKey { id: 2, generation: 1 },
            replacement: Some(joint_fill::RequestedOrder { price_ticks: 101, lots: 2 }),
        };
        state.deferred[0] = Some(joint_fill::DeferredCommand { command: post, after_ack: [0, 0, 7] });
        let window = [10, 20];
        let answer = |cause, end| project_answer(
            &state, 0, cause, Some([100, 102]), None, Interval::point(0.0), window, end, &mut usize::MAX.clone(),
        ).unwrap();
        // ACK of the Cancel: the Post is sent at the answer, its clock
        // starting on the answer's support.
        let applied = answer(private::AnswerCause::Applied, u64::MAX).unwrap();
        let mut next = state;
        for &change in &applied.rows[0].changes {
            next.apply_change(window, change).unwrap();
        }
        assert!(next.orders[0].is_none() && next.deferred == [None; 2]);
        assert_eq!(next.pending[0], Some(post));
        assert_eq!(next.sent_ns[0], Some(window));
        assert_eq!(applied.rows[0].successor_bbo_ticks, Some([100, 102]));
        // A refused Cancel abandons the dependant.
        let refused = answer(private::AnswerCause::Rejected, u64::MAX).unwrap();
        let mut next = state;
        for &change in &refused.rows[0].changes {
            next.apply_change(window, change).unwrap();
        }
        assert!(next.deferred == [None; 2] && next.pending == [None; 2] && next.orders[0].is_some());
        // An ACK after the operating end cannot activate a Maker intent; one
        // straddling it has no identified send.
        let late = answer(private::AnswerCause::Applied, 10).unwrap();
        let mut next = state;
        for &change in &late.rows[0].changes {
            next.apply_change(window, change).unwrap();
        }
        assert!(next.deferred == [None; 2] && next.pending == [None; 2]);
        assert!(answer(private::AnswerCause::Applied, 15).is_none());
        let _ = &mut work;
    }

    #[test]
    fn applied_cancel_of_the_own_best_bid_returns_x_to_the_others_touch() {
        let mut work = usize::MAX;
        let mut state = working(0, 1);
        state.orders[0].as_mut().unwrap().price_ticks = 101;
        state.economic_bbo_atoms = Some([101, 102]);
        state.pending[0] = Some(pending(joint_fill::CommandKind::Cancel, 1, 0, 0));
        let cancelled = project_answer(
            &state, 0, private::AnswerCause::Applied, Some([100, 102]), None, Interval::point(0.0), [1; 2], u64::MAX, &mut work,
        ).unwrap().unwrap();
        let row = &cancelled.rows[0];
        assert_eq!(row.successor_bbo_ticks, Some([100, 102]));
        let mut next = state;
        for &change in &row.changes {
            next.apply_for_test(change);
        }
        assert!(next.orders[0].is_none() && next.settled());
    }
}

/// End-to-end reads of the shared kernel from a real Core cut (#407 A1
/// completion conditions): flat, held inventory, an existing order, two
/// sided quotes, a partly filled order and a Post in flight, each through
/// `InventoryReview::live` and `economic_core_review_from`.
#[cfg(test)]
mod end_to_end_tests {
    use super::*;
    use crate::joint::hawkes::{Channel, EventKind, MarkBin, MarkLaw, Parameters};
    use super::super::model::{
        CalibrationInformation, CommandOperation, ConfirmationLatencyLaw, ConfirmationLatencyPoint,
        ExecutionEvidence, ExecutionLaw, FeeResidualLaw, MarketFeature, MarketSupport, QueueRemovalEvidence,
        QueueRemovalLaw, Watermark,
    };

    const NOW: u64 = 1_000_000_000_000;
    const REVIEW: u64 = NOW + 1_000_000_000;
    const OPERATING_END: u64 = NOW + 10_000_000_000;

    fn hex(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }

    fn watermark() -> Watermark {
        Watermark { sequence: 1, chain_sha256: hex('0') }
    }

    fn channel(kind: EventKind) -> Channel {
        Channel {
            kind, cap: 0.5, weights: vec![0.0], mark_scale: 1.0,
            marks: MarkLaw {
                bins: vec![MarkBin { lower: 1, upper: 1, offset: 0, probability: 0.6 }],
                tail_start: 2, tail_probability: 0.4, tail_success: 0.5, tail_offset: 0,
            },
        }
    }

    fn market_law() -> MarketLaw {
        MarketLaw {
            time_origin_ns: 0,
            instrument: "pair".into(),
            parameters: Parameters {
                beta: vec![1.0],
                excitation: vec![vec![vec![0.2], vec![0.1]], vec![vec![0.1], vec![0.2]]],
                channels: vec![channel(EventKind::ConsumeBid), channel(EventKind::ConsumeAsk)],
            },
            parameters_sha256: hex('a'),
            conditional_exposure: crate::control::model::ConditionalExposureEvidence::empty(
                hex('a'), watermark(),
            ),
            features: vec![MarketFeature::Intercept],
            trained_through: watermark(),
            qualification: None,
            memory_initialization: None,
            memory_initialization_bound: None,
        }
    }

    fn latency_point(seconds: f64, point: f64) -> ConfirmationLatencyPoint {
        ConfirmationLatencyPoint { seconds, point, mean_seconds: seconds, variance: 0.0 }
    }

    fn execution_law() -> ExecutionLaw {
        let mut latency = ConfirmationLatencyLaw::default();
        for operation in 0..3 {
            latency.answered[operation] = vec![latency_point(0.05, 0.5), latency_point(0.2, 0.9), latency_point(2.0, 1.0)];
        }
        let information = CalibrationInformation {
            prior_information: 0.0, prior_vector: 0.0, information: 0.0, vector: 0.0,
            forgetting_per_second: 0.0, labels: 0,
        };
        ExecutionLaw {
            queue_removal: Some(QueueRemovalLaw {
                per_lot_second: [0.5; 2],
                ahead_odds: 1.0,
                evidence: QueueRemovalEvidence {
                    entry_cohorts: std::sync::Arc::from(Vec::new()),
                    removed_lots: [0.0; 2], lot_seconds: [0.0; 2], added_lots: [0.0; 2], level_seconds: [0.0; 2],
                    reached_generations: 0, unreached_generations: 0, informative_generations: 0,
                    odds_score: 0.0, odds_information: 0.0, information,
                },
            }),
            fee_residual: FeeResidualLaw::ZERO,
            confirmation_latency: Some(latency),
            evidence: ExecutionEvidence {
                attempts: 0, fills: 0, partial_fills: 0, cancels: 0, rejections: 0,
                exposure_seconds: 0.0, touch_shifts: [10, 10], touch_shift_up: [5, 5],
                touch_shift_marks: Vec::new(), touch_shift_unresolved: 0,
                touch_exposure_seconds: 100.0, tracked_orders: 0, through: watermark(),
            },
        }
    }

    fn support() -> MarketSupport {
        MarketSupport {
            minimum_spread_ticks: 1, maximum_spread_ticks: 10, minimum_mark_ticks: 90, maximum_mark_ticks: 112,
            maximum_market_age_ns: u64::MAX, maximum_order_lots: 10, maximum_inventory_lots: 10,
        }
    }

    fn touch() -> super::super::market::Touch {
        super::super::market::Touch {
            bid_ticks: 100, ask_ticks: 102, depth_lots: [5, 5], next_gap_ticks: [1, 1], next_depth_lots: [5, 5],
            mark_ticks: Interval::point(101.0), mark_floor_ticks: 101, margin_mark_atoms: 101,
        }
    }

    fn order(id: u64, side: i8, price_ticks: i64, remaining: i64, ahead: i64, filled: i64) -> super::super::execution::OrderBelief {
        super::super::execution::OrderBelief {
            order_id: id, generation: 1, side, price_ticks, remaining_lots: remaining,
            queue_ahead_lots: Some(Interval::point(ahead as f64)),
            same_level_ahead_lots: Some(ahead),
            conditioned_effect_ms: None,
            queue_ahead: Some(super::super::execution::QueueBelief::point(ahead)),
            queue_track: None, queue_entry: None, amend_entry: None, queue_entering: false,
            filled_lots: filled, resting: true, command_pending: false, reduce_only: false,
        }
    }

    struct Facts {
        contract: crate::contracts::Contract,
        mark: crate::facts::OfficialMark,
        risk: super::super::mark_risk::OfficialMarkRiskEvidence,
        funding: super::super::snapshot::HorizonFundingEvidence,
        book: crate::facts::Book,
        ticker: crate::facts::Ticker,
        law: MarketLaw,
        execution: ExecutionLaw,
        support: MarketSupport,
        constraints: super::super::reward::OperatingConstraints,
    }

    fn facts(own_at_touch: [i64; 2]) -> Facts {
        let mut contract = joint_fill::tests::test_contract();
        contract.price_band = Some(crate::rules::PriceBand { multiplier_up: 110, multiplier_down: 90, multiplier_decimals: 2 });
        let units = contract.limits.units.clone();
        let mut book = crate::facts::Book::new(units, 100).unwrap();
        book.bids.insert(100, 5 + own_at_touch[0]);
        book.bids.insert(99, 5);
        book.asks.insert(102, 5 + own_at_touch[1]);
        book.asks.insert(103, 5);
        book.coverage = Some(crate::facts::Coverage { bid_floor: 90, ask_ceiling: 112 });
        book.receive_ns = NOW;
        book.invalid = None;
        Facts {
            contract,
            mark: crate::facts::OfficialMark::from_venue(101, 0, 0, NOW).unwrap(),
            risk: super::super::mark_risk::OfficialMarkRiskEvidence {
                through: watermark(),
                conditional_law_sha256: hex('b'),
                future_domain_evidence_sha256: hex('c'),
                market_parameters_sha256: hex('a'),
                tick_atoms: 1,
                valid_from_ns: NOW,
                operating_end_ns: OPERATING_END,
                variation: super::super::mark_risk::MarkVariation::ZERO,
                receipt_pairs: Vec::new(),
                depth_transitions: Vec::new(),
                price_response: None,
                price_response_unavailable: Some("no attributed price change in the test law".into()),
            },
            funding: super::super::snapshot::HorizonFundingEvidence {
                through: watermark(),
                model_sha256: hex('d'), authorization_sha256: hex('e'), schedule_sha256: hex('f'),
                first_excluded_earliest_ns: OPERATING_END + 1,
                valuation_cut_sha256: hex('1'),
                operating_end_ns: OPERATING_END,
                valid_until_ns: OPERATING_END,
                settlements: Vec::new(),
            },
            book,
            ticker: crate::facts::Ticker {
                bid: 100, bid_quantity: 5 + own_at_touch[0], ask: 102, ask_quantity: 5 + own_at_touch[1], receive_ns: NOW,
            },
            law: market_law(),
            execution: execution_law(),
            support: support(),
            constraints: super::super::reward::OperatingConstraints {
                running_risk: 0.01,
                resources: vec![0.0; super::super::reward::RESOURCE_DIMENSIONS.len()],
            },
        }
    }

    fn cut<'a>(
        facts: &'a Facts,
        inventory: i64,
        orders: Vec<super::super::execution::OrderBelief>,
        pending: Vec<super::super::select::PendingCommand>,
    ) -> super::super::select::ControlInputs<'a> {
        super::super::select::ControlInputs {
            now_ns: NOW,
            official_mark: &facts.mark,
            operating_end_ns: OPERATING_END,
            official_mark_risk: Some(&facts.risk),
            funding_horizon: Some(&facts.funding),
            mark_domain_ticks: Interval::new(96.0, 106.0).unwrap(),
            inventory_lots: inventory,
            touch: touch(),
            economic_bbo: Some(&facts.ticker),
            venue_passive_touch_atoms: None,
            venue_quote_bounds_atoms: None,
            book: &facts.book,
            contract: &facts.contract,
            tick_atoms: 1,
            lot_atoms: 1,
            memory_h: vec![vec![0.0], vec![0.0]],
            features: vec![1.0],
            own_price_bounds: orders.iter().map(|order| (order.side, order.price_ticks)).collect(),
            orders,
            pending,
            reachable_inventory_lots: [-10, 10],
            unallocated: Ok([0, 0]),
            terminal_obligations_covered: true,
            bid_lots: Some(10),
            ask_lots: Some(10),
            amend_allowed: true,
            cancel_allowed: true,
            money_per_lot_tick: 0.01,
            request_headroom: 10,
            request_windows: Err("no request windows in the test cut".into()),
            funding_review_limit_ns: OPERATING_END,
            next_funding_settlement_ms: 0,
            funding_time_support_ns: [OPERATING_END + 1, OPERATING_END + 2],
            seconds_to_expiry: 1.0e6,
            next_order_id: 10,
            next_command_id: 10,
        }
    }

    fn review(facts: &Facts, cut: &super::super::select::ControlInputs<'_>) -> Result<joint_fill::TerminalLaw> {
        let input = KernelInput {
            now_ns: NOW,
            law: &facts.law,
            execution: &facts.execution,
            memory_h: &cut.memory_h,
            features: &cut.features,
            touch: cut.touch.clone(),
            horizon_seconds: 1.0,
            price_response: None,
            market_support: &facts.support,
            constraints: &facts.constraints,
        };
        let mut work = 2_000_000_usize;
        let kernel = InventoryReview::live(&input, OPERATING_END, REVIEW, &mut work)?;
        kernel.economic_core_review_from(
            cut, &input, None, joint_fill::ReviewBoundary { scheduled_ns: REVIEW },
            &mut EconomicPublicPartitions::default(), &mut work,
        )
    }

    fn check(law: &joint_fill::TerminalLaw) -> super::super::reward::ValueVector {
        let value = law.economics().expect("economic law").clone();
        for interval in [value.profit, value.running_risk] {
            assert!(interval.lower.is_finite() && interval.upper.is_finite(), "{value:?}");
        }
        // Running risk is a second moment: its enclosure may reach below 0
        // only by outward rounding of an exact 0.
        assert!(value.running_risk.upper >= 0.0 && value.running_risk.lower > -f64::EPSILON, "{value:?}");
        value
    }

    #[test]
    fn flat_cut_is_valued_exactly_flat() {
        let facts = facts([0, 0]);
        let law = review(&facts, &cut(&facts, 0, Vec::new(), Vec::new())).unwrap();
        let value = check(&law);
        // Public paths past the work budget stay in the tail with their
        // mass; with no exposure the tail is worth exactly nothing.
        assert_eq!(value.profit, Interval::point(0.0));
        assert_eq!(value.running_risk.upper, 0.0);
        assert!(law.unresolved_probability.upper <= 1.0);
    }

    #[test]
    fn held_inventory_is_valued_on_the_declared_x_support() {
        let facts = facts([0, 0]);
        let law = review(&facts, &cut(&facts, 2, Vec::new(), Vec::new())).unwrap();
        let value = check(&law);
        // Survival keeps X; prints without an aligned BBO go to the bounded
        // tail on X ∈ [86, 116] (band 91..111 widened by half of 10 ticks).
        assert!(value.profit.contains(0.0));
        assert!(value.profit.lower >= -2.0 * 15.0 - 1e-9 && value.profit.upper <= 2.0 * 15.0 + 1e-9, "{value:?}");
        assert!(law.unresolved_probability.upper > 0.0);
    }

    #[test]
    fn existing_order_two_sided_quotes_and_partial_fill() {
        // A bid with 2 lots ahead at the touch.
        let facts1 = facts([3, 0]);
        let law = review(&facts1, &cut(&facts1, 0, vec![order(1, 1, 100, 3, 2, 0)], Vec::new())).unwrap();
        check(&law);
        // The survival branch thins the queue ahead: positions 0, 1 and 2 remain.
        let aheads: std::collections::BTreeSet<u64> = law.states.keys()
            .filter_map(|state| state.orders[0].map(|order| order.ahead)).collect();
        assert!(aheads.len() > 1, "{aheads:?}");
        // Two-sided quotes, the ask partly filled before the cut.
        let facts2 = facts([3, 2]);
        let law = review(&facts2, &cut(
            &facts2, -1, vec![order(1, 1, 100, 3, 2, 0), order(2, -1, 102, 2, 1, 1)], Vec::new(),
        )).unwrap();
        check(&law);
        assert!(law.states.keys().any(|state| state.orders == [None; 2] || state.orders.iter().all(Option::is_some)));
    }

    #[test]
    fn post_in_flight_competes_with_the_market() {
        let facts = facts([0, 0]);
        let post = super::super::select::PendingCommand {
            command_id: 5, order_id: 3, operation: CommandOperation::Post, side: 1,
            booked_filled_lots: 0, fully_filled_generation: None, order_generation: 1, new_generation: None,
            decision_ns: NOW - 10_000_000, attempted_ns: Some(NOW - 9_000_000), sent_ns: Some(NOW - 8_000_000),
            waiting_after_ack: None, post: Some((1, 101, 2)), amend: None,
        };
        let law = review(&facts, &cut(&facts, 0, Vec::new(), vec![post])).unwrap();
        check(&law);
        // Some paths install the bid inside the spread with nobody ahead,
        // some refuse it, some leave it in flight at the review.
        let installed = law.states.keys().any(|state| state.orders[0].is_some_and(|order| order.price_ticks == 101 && order.ahead == 0));
        let resolved_empty = law.states.keys().any(|state| state.orders[0].is_none() && state.pending[0].is_none());
        let in_flight = law.states.keys().any(|state| state.pending[0].is_some());
        assert!(installed && resolved_empty && in_flight, "{installed} {resolved_empty} {in_flight}");
    }

    #[test]
    fn cancel_in_flight_releases_its_waiting_replacement() {
        let facts = facts([3, 0]);
        let mut working = order(1, 1, 100, 3, 2, 0);
        working.command_pending = true;
        let cancel = super::super::select::PendingCommand {
            command_id: 5, order_id: 1, operation: CommandOperation::Cancel, side: 1,
            booked_filled_lots: 0, fully_filled_generation: None, order_generation: 1, new_generation: None,
            decision_ns: NOW - 10_000_000, attempted_ns: Some(NOW - 9_000_000), sent_ns: Some(NOW - 8_000_000),
            waiting_after_ack: None, post: None, amend: None,
        };
        let replacement = super::super::select::PendingCommand {
            command_id: 6, order_id: 3, operation: CommandOperation::Post, side: 1,
            booked_filled_lots: 0, fully_filled_generation: None, order_generation: 1, new_generation: None,
            decision_ns: NOW - 10_000_000, attempted_ns: None, sent_ns: None,
            waiting_after_ack: Some([0, 0, 5]), post: Some((1, 101, 2)), amend: None,
        };
        let law = review(&facts, &cut(&facts, 0, vec![working], vec![cancel, replacement])).unwrap();
        check(&law);
        // Paths where the ACK released the Post (sent inside the model, now in
        // flight or installed inside the spread), and paths still waiting.
        let released = law.states.keys().any(|state| {
            state.pending[0].is_some_and(|pending| pending.id == 6) && state.sent_ns[0].is_some()
                || state.orders[0].is_some_and(|order| order.key.id == 3 && order.ahead == 0)
        });
        let waiting = law.states.keys().any(|state| state.deferred[0].is_some());
        assert!(released && waiting, "{released} {waiting}");
        // The released send is a request on the path.
        assert!(law.economics().unwrap().resources[super::super::reward::REQUESTS].upper > 0.0);
    }

    /// The foreground (Live) and background (representative) entries read
    /// one state with one kernel: at the cut's own condition they agree.
    #[test]
    fn foreground_and_background_value_the_same_state_identically() {
        let scenarios: Vec<(Facts, i64, Vec<super::super::execution::OrderBelief>)> = vec![
            (facts([0, 0]), 2, Vec::new()),
            (facts([3, 0]), 0, vec![order(1, 1, 100, 3, 2, 0)]),
            (facts([3, 2]), -1, vec![order(1, 1, 100, 3, 2, 0), order(2, -1, 102, 2, 1, 1)]),
        ];
        for (facts, inventory, orders) in &scenarios {
            let cut = cut(facts, *inventory, orders.clone(), Vec::new());
            let foreground = review(facts, &cut).unwrap();
            let input = KernelInput {
                now_ns: NOW,
                law: &facts.law,
                execution: &facts.execution,
                memory_h: &cut.memory_h,
                features: &cut.features,
                touch: cut.touch.clone(),
                horizon_seconds: 1.0,
                price_response: None,
                market_support: &facts.support,
                constraints: &facts.constraints,
            };
            let mut work = 2_000_000_usize;
            let kernel = InventoryReview::live(&input, OPERATING_END, REVIEW, &mut work).unwrap();
            let (initial, _) = InventoryReview::core_initial_joint_states(&cut, None, &mut work).unwrap();
            assert_eq!(initial.len(), 1);
            let ticker = facts.ticker.clone();
            let condition = RepresentativeCondition {
                economic_bbo_ticks: [ticker.bid, ticker.ask],
                touch_atoms: Some([ticker.bid_quantity, ticker.ask_quantity]),
                official_mark_exact_atoms: facts.mark.exact_atoms().unwrap(),
                memory: cut.memory_h.iter().flatten().copied().map(Interval::point).collect(),
                features: cut.features.iter().copied().map(Interval::point).collect(),
            };
            let background = kernel.economic_reference_review_from(
                &cut, &input, initial[0].0, &condition, joint_fill::ReviewBoundary { scheduled_ns: REVIEW },
                &mut EconomicPublicPartitions::default(), &mut work,
            ).unwrap();
            // Equal up to outward rounding of the two summation orders.
            let close = |a: Interval, b: Interval| {
                let near = |x: f64, y: f64| (x - y).abs() <= 1e-12 * x.abs().max(y.abs()).max(1.0);
                assert!(near(a.lower, b.lower) && near(a.upper, b.upper), "inventory {inventory}: {a:?} {b:?}");
            };
            let (front, back) = (foreground.economics().unwrap(), background.economics().unwrap());
            close(front.profit, back.profit);
            close(front.running_risk, back.running_risk);
            for (a, b) in front.resources.into_iter().zip(back.resources) {
                close(a, b);
            }
            close(foreground.unresolved_probability, background.unresolved_probability);
        }
    }
}
