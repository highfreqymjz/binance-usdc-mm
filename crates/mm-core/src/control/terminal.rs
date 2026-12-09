//! Self-financing terminal valuation of the authorized exit policy.
use super::{
    interval::Interval,
    inventory::{SolverWork, reserve_solver_items},
    model::{Watermark, is_sha256},
    reward::{
        AccountingMark, CAPITAL_SECONDS, EconomicPrice, MixtureScratch, REQUESTS, ValueVector,
        booked_money, capital_money_seconds, economic_execution, economic_margin_atoms,
        economic_opening_order_reserve_atoms, economic_quote_change, execution_cash,
        inventory_basis, reconcile_wealth_change, validate_mixture_mass_iter, wealth_change,
    },
};
use crate::{
    Result, contracts::Contract, facts::settled_funding_rate, joint::{control::{Action, OrderKey}, controller::fingerprint},
    ledger::Ledger,
    request_budget::{CounterSnapshot, ManagedRequests, Purpose, TimeRange},
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize)]
pub enum TerminalRemainder {
    SettledFlat,
    /// Positive mass whose remaining joint disposal value is unidentified.
    Unidentified,
    /// Events after T_g on the same joint outcome, through the covered
    /// reconciliation of the remaining position and obligations.
    Outstanding {
        covered_until_ns: u64,
        events: Vec<TerminalExitEvent>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TerminalWorkingOrder {
    pub key: OrderKey,
    pub price_atoms: i64,
    pub remaining_lots: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TerminalMakerReplacement {
    pub command_id: u64,
    pub order: TerminalWorkingOrder,
    /// For Amend, executions of the prior generation reduce the requested remainder.
    pub amends: Option<OrderKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TerminalMakerCancel {
    pub command_id: u64,
    pub side: i8,
    pub target: OrderKey,
    pub effective: bool,
}

/// Venue result of a carried Post or Amend that still owes its report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TerminalMakerReport {
    pub command_id: u64,
    pub target: OrderKey,
    pub outcome: TerminalMakerOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TerminalMakerOutcome {
    Installed,
    Rejected,
    AmendCancelled,
}

/// One protective Reduce that can still execute or owe its terminal report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TerminalReduce {
    pub command_id: u64,
    pub side: i8,
    pub requested_lots: u64,
    pub remaining_lots: u64,
    pub limit_atoms: Option<i64>,
}

/// Covered canonical depth at a protective decision, on the reducing side.
/// Its touch can differ from the economic BookTicker BBO.
#[derive(Debug, Clone, Copy, Serialize)]
pub enum ReduceTouch {
    UnusableBook,
    EmptySide,
    PriceAtoms(i64),
}

/// The protective action at a confirmed available position, shared by Core
/// and the conditional disposal evaluator.
pub(crate) fn reduce_for_available(
    contract: &Contract, side: i8, available: i64, touch: impl FnOnce() -> ReduceTouch,
) -> std::result::Result<(Action, i64), &'static str> {
    let caps = &contract.capabilities;
    let units = contract.units();
    let whole = |quantity: i64| quantity / units.lot * units.lot;
    if whole(available) <= 0 {
        return Err("below_one_lot_or_covered_by_own_orders");
    }
    let mut refused = "no_reduce_capability";
    if caps.reduce_only_limit {
        match touch() {
            ReduceTouch::UnusableBook => refused = "no_usable_book_for_limit_exit",
            ReduceTouch::EmptySide => refused = "no_touch_price_for_limit_exit",
            ReduceTouch::PriceAtoms(price) => {
                let quantity = whole(available.min(contract.limits.max_quantity));
                if quantity > 0 && contract.limits.check(price, quantity, true).is_ok() {
                    return Ok((Action::Reduce {
                        side, lots: quantity / units.lot, limit: Some(price / units.tick),
                    }, quantity));
                }
                refused = "outside_limit_order_rules";
            }
        }
    }
    if caps.reduce_only_market {
        let rules = contract.market_limits.as_ref().ok_or("missing_market_order_rules")?;
        let quantity = whole(available.min(rules.max_quantity));
        if quantity >= rules.min_quantity && quantity % rules.units.lot == 0 {
            return Ok((Action::Reduce { side, lots: quantity / units.lot, limit: None }, quantity));
        }
        refused = "outside_market_order_rules";
    }
    Err(refused)
}

impl TerminalReduce {
    fn validate(self, contract: &Contract) -> Result<()> {
        if self.command_id == 0 || !matches!(self.side, -1 | 1)
            || self.requested_lots == 0 || self.remaining_lots > self.requested_lots
        {
            return Err("invalid terminal Reduce obligation".into());
        }
        let quantity = quantity_atoms(contract, i128::from(self.requested_lots))?;
        if let Some(limit) = self.limit_atoms {
            if !contract.capabilities.reduce_only_limit {
                return Err("terminal limit Reduce is unavailable for the contract".into());
            }
            contract.limits.check(limit, quantity, true)
        } else {
            let rules = contract.market_limits.as_ref().filter(|_| contract.capabilities.reduce_only_market)
                .ok_or("terminal market Reduce lacks contract rules")?;
            rules.validate()?;
            if quantity < rules.min_quantity || quantity > rules.max_quantity
                || quantity % rules.units.lot != 0
            {
                return Err("terminal market Reduce violates quantity rules".into());
            }
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TerminalExecutionOrigin {
    Maker(OrderKey),
    Reduce { command_id: u64 },
}

impl TerminalExecutionOrigin {
    fn validate_fee(self, fee: Interval) -> Result<()> {
        fee.validate()?;
        if matches!(self, Self::Reduce { .. }) && fee.lower < 0.0 {
            return Err("terminal protective taker execution cannot receive a fee rebate".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub enum TerminalExecutionFee {
    /// The branch identifies the signed fee and settles it with the execution.
    Booked(Interval),
    /// The fee is recognized when the matching private fee report settles.
    Pending,
}

/// A fee awaiting its private report for an execution already in inventory.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct TerminalPendingFee {
    /// Account-scoped execution identity matching the ledger's trade key.
    pub execution_id: u64,
    /// The execution's liquidity source remains available at fee reconciliation.
    pub origin: TerminalExecutionOrigin,
    /// Signed fee already included in the economic prefix, in settlement money.
    pub accrued: Interval,
}

/// An economically recognized settlement whose private cash booking is due.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct TerminalPendingFunding {
    pub settlement_ms: u64,
    pub kind: TerminalFundingKind,
    /// Signed cash included before T, in settlement money.
    pub accrued: Interval,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TerminalObligations {
    /// Known working opening orders in bid and ask order. Reduce-only
    /// orders have no opening margin.
    pub working_makers: [Option<TerminalWorkingOrder>; 2],
    /// Venue-terminal generations whose private reconciliation remains due.
    pub pending_maker_terminals: Vec<OrderKey>,
    /// Fees whose private report is still due at T, by execution identity.
    pub pending_execution_fees: Vec<TerminalPendingFee>,
    /// Funding awaiting its identified private cash booking, in settlement order.
    pub pending_funding: Vec<TerminalPendingFunding>,
    /// Pending trading cash other than execution fees and Funding.
    pub pending_cash_ids: Vec<String>,
}

impl TerminalObligations {
    fn validate(&self) -> Result<()> {
        if self.pending_cash_ids.iter().any(|id| {
            id.is_empty() || crate::input::is_funding_cash_identity(id)
        })
            || self.pending_cash_ids.windows(2).any(|pair| pair[0] >= pair[1])
            || self.pending_execution_fees.iter().any(|fee| fee.execution_id == 0)
            || self.pending_execution_fees.windows(2).any(|pair| pair[0].execution_id >= pair[1].execution_id)
            || self.pending_maker_terminals.iter().any(|key| key.id == 0)
            || self.pending_maker_terminals.windows(2).any(|pair| pair[0] >= pair[1])
            || self.pending_funding.iter().any(|payment| payment.settlement_ms == 0)
            || self.pending_funding.windows(2).any(|pair| {
                (pair[0].settlement_ms, pair[0].kind) >= (pair[1].settlement_ms, pair[1].kind)
            })
            || self.working_makers.iter().flatten().any(|order| {
                order.key.id == 0 || order.price_atoms <= 0 || order.remaining_lots == 0
                    || self.pending_maker_terminals.binary_search(&order.key).is_ok()
            })
            || self.working_makers[0].zip(self.working_makers[1])
                .is_some_and(|(bid, ask)| bid.key.id == ask.key.id)
        {
            return Err("invalid terminal obligations".into());
        }
        for fee in &self.pending_execution_fees {
            let origin_id = match fee.origin {
                TerminalExecutionOrigin::Maker(key) => key.id,
                TerminalExecutionOrigin::Reduce { command_id } => command_id,
            };
            if origin_id == 0 {
                return Err("terminal pending execution fee lacks its execution origin".into());
            }
            fee.origin.validate_fee(fee.accrued)?;
        }
        for payment in &self.pending_funding {
            payment.accrued.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub enum TerminalExitChange {
    EconomicBbo { bid_atoms: i64, ask_atoms: i64 },
    OfficialMark { exact_atoms: i128 },
    Execution {
        /// Account-scoped execution identity matching the ledger's trade key.
        execution_id: u64,
        signed_lots: i64,
        price_atoms: i64,
        fee: TerminalExecutionFee,
        origin: TerminalExecutionOrigin,
    },
    /// Full signed fee for the execution. Apply only the increment over accrual.
    ExecutionFee { execution_id: u64, fee: Interval },
    Funding {
        settlement_ms: u64,
        kind: TerminalFundingKind,
        mark_exact_atoms: i128,
        rate_atoms: i128,
        cash: TerminalFundingCash,
    },
    /// Private booking attributed to the exact economic settlement. The
    /// report time determines when the obligation clears on this path.
    FundingIncome {
        settlement_ms: u64,
        kind: TerminalFundingKind,
        ledger_cash_id: String,
        /// Exact signed ledger cash in units of 10^-18 settlement money.
        amount_18: i128,
        /// Committed evidence binding this income identity to the settlement.
        attribution_sha256: String,
        through: Watermark,
    },
    /// A non-capital ledger cash booking, identified in the same ledger that
    /// supplies execution and Funding cash. Capital transfers are excluded.
    OtherTradingCash { ledger_cash_id: String, amount_18: i128 },
    /// A withdrawal of a carried Maker order spends the operating request budget.
    MakerCancelAttempt { cancel: TerminalMakerCancel, accounting_time: TimeRange },
    /// The venue removes any still-executable remainder. Its reply can arrive later.
    MakerCancelEffective { command_id: u64 },
    MakerCancelSettled { command_id: u64, accepted: bool },
    ReducePrepared {
        order: TerminalReduce,
        /// The action is chosen from this covered canonical touch, before
        /// latency and the conditional executions that settle the IOC.
        touch: ReduceTouch,
        confirmed_position_atoms: i64,
    },
    /// Only a durable attempt debits the independent protection budget.
    ReduceAttempt {
        command_id: u64,
        confirmed_position_atoms: i64,
        accounting_time: TimeRange,
    },
    ReduceAbandoned { command_id: u64 },
    /// Cumulative terminal execution quantity established by the receipt
    /// and all individual executions of this command.
    ReduceSettled { command_id: u64, filled_lots: u64 },
    /// Resolve a carried Post or Amend at the venue. Its report is separate.
    MakerReplacementEffective { command_id: u64, outcome: TerminalMakerOutcome },
    MakerReplacementSettled(TerminalMakerReport),
    /// An exchange expiry, deadman, or other venue-side terminal removes
    /// the executable remainder without a new operating request. Private
    /// reconciliation may follow later.
    MakerVenueTerminalEffective { side: i8, target: OrderKey },
    MakerVenueTerminalSettled { target: OrderKey },
    /// Covered venue counter evidence for the fixed windows used by disposal.
    RequestCounters { time: TimeRange, counters: Vec<CounterSnapshot> },
    /// A response whose counters may already include its own debit.
    RequestObserved {
        time: TimeRange,
        used: crate::request_budget::Costs,
        request: Option<String>,
    },
    /// A budget clock advance with the same expiration rules as the Core.
    RetireRequests { time: TimeRange },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TerminalFundingKind {
    Regular,
    Special,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub enum TerminalFundingCash {
    /// The path prices the cash from the settlement inventory, Mark and rate.
    Settlement,
    /// The path includes the attributed private booking as the exact cash.
    AwaitingIncome,
}

impl TerminalFundingKind {
    pub(super) fn index(self) -> usize {
        match self {
            Self::Regular => 0,
            Self::Special => 1,
        }
    }

    fn matches_income(self, venue: &str, id: &str) -> bool {
        let income_type = match self {
            Self::Regular => ":income:FUNDING_FEE:",
            Self::Special => ":income:SPECIAL_FUNDING_FEE:",
        };
        id.strip_prefix(venue).and_then(|id| id.strip_prefix(income_type))
            .is_some_and(|transaction_id| !transaction_id.is_empty() && !transaction_id.contains(':'))
    }
}

/// A settlement credited once, in its native identity and decision-clock support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct BookedFunding {
    pub settlement_ms: u64,
    pub time_support_ns: [u64; 2],
}

pub(super) fn book_funding(
    booked: &mut [Option<BookedFunding>; 2], kind: TerminalFundingKind, payment: BookedFunding,
) -> Result<()> {
    let index = kind.index();
    let [earliest_ns, latest_ns] = payment.time_support_ns;
    if payment.settlement_ms == 0 || earliest_ns > latest_ns
        || booked[index].is_some_and(|prior| prior.settlement_ms >= payment.settlement_ms)
        || booked.iter().flatten().any(|prior| {
            prior.settlement_ms > payment.settlement_ms || prior.time_support_ns[1] > earliest_ns
        })
    {
        return Err("invalid or repeated Funding settlement identity or clock support".into());
    }
    booked[index] = Some(payment);
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalExitEvent {
    pub at_ns: u64,
    pub change: TerminalExitChange,
}

/// Each supported branch gives a covered path on (T, T_g]. Equal-clock
/// events preserve the conditional ordering. If the order is ambiguous,
/// each supported ordering must be represented in the conditional law.
#[derive(Debug, Clone, Serialize)]
pub struct TerminalExitOutcome {
    pub probability: Interval,
    pub events: Vec<TerminalExitEvent>,
    pub remainder: TerminalRemainder,
}

/// One economic settlement in the covered disposal calendar. Its clock
/// bounds are in Trader nanoseconds and its rate is signed and dimensionless.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalFundingWindow {
    pub settlement_ms: u64,
    pub kind: TerminalFundingKind,
    pub earliest_ns: u64,
    pub latest_ns: u64,
    pub rate: Interval,
}

/// The common terminal condition at absolute T. Typed fields initialize the
/// disposal path. Digests bind the remaining market, execution and cash facts.
#[derive(Debug, Clone, Serialize)]
pub struct TerminalOpeningState {
    pub at_ns: u64,
    pub inventory_lots: i64,
    pub carried_maker_fill_capacity_lots: [u64; 2],
    pub bid_atoms: i64,
    pub ask_atoms: i64,
    pub mark_exact_atoms: i128,
    pub obligations: TerminalObligations,
    pub cancels: [Option<TerminalMakerCancel>; 2],
    pub prepared_reduce: Option<TerminalReduce>,
    pub reduce: Option<TerminalReduce>,
    pub in_flight_makers: [Option<TerminalMakerReplacement>; 2],
    pub maker_reports: [Option<TerminalMakerReport>; 2],
    pub booked_funding: [Option<BookedFunding>; 2],
    pub maker_ahead_lots: [Option<u64>; 2],
    pub public_conditions_sha256: String,
    pub execution_conditions_sha256: String,
    pub account_and_cash_sha256: String,
    pub requests: ManagedRequests,
}

impl TerminalOpeningState {
    fn identity(&self, scope: &TerminalExitScope) -> Result<String> {
        if self.at_ns != scope.operating_end_ns {
            return Err("Unknown: terminal opening condition is outside the operating end".into());
        }
        if [
            &self.public_conditions_sha256, &self.execution_conditions_sha256,
            &self.account_and_cash_sha256,
        ].into_iter().any(|hash| !is_sha256(hash))
            || self.obligations.working_makers.iter().zip(self.maker_ahead_lots)
                .any(|(order, ahead)| order.is_some() != ahead.is_some())
        {
            return Err("Unknown: terminal opening condition lacks its market, execution, cash or quota state".into());
        }
        fingerprint(&(
            "terminal-opening-state-v8", &scope.through, &scope.valuation_cut_sha256,
            &scope.model_sha256, &scope.authorization_sha256, scope.operating_end_ns,
            scope.disposal_cutoff_ns, self,
        ))
    }

    /// Match the coordinates carried by this reference projection. A matching
    /// representative additionally needs the exact full opening condition.
    pub(super) fn matches_reference(
        &self, state: &super::inventory::ReferenceState, tick_atoms: i64,
    ) -> bool {
        if self.inventory_lots != state.inventory_lots || self.cancels != [None; 2]
            || self.prepared_reduce.is_some() || self.reduce.is_some() || self.in_flight_makers != [None; 2]
            || self.maker_reports != [None; 2] || !self.obligations.pending_cash_ids.is_empty()
            || !self.obligations.pending_execution_fees.is_empty()
            || !self.obligations.pending_maker_terminals.is_empty()
            || !self.obligations.pending_funding.is_empty()
        {
            return false;
        }
        match (state.side, state.price_ticks, state.remaining_lots, state.queue_ahead_lots, state.command_stage) {
            (None, None, None, None, None) => self.obligations.working_makers == [None; 2],
            (Some(side @ 0..=1), Some(ticks), Some(remaining), Some(ahead), Some(0)) => {
                self.obligations.working_makers[1 - side].is_none()
                    && self.obligations.working_makers[side].is_some_and(|order| {
                        Some(order.price_atoms) == ticks.checked_mul(tick_atoms)
                            && order.remaining_lots == remaining
                    })
                    && self.maker_ahead_lots[side] == Some(ahead)
            }
            _ => false,
        }
    }
}

/// One conditional disposal law at the opening state.
#[derive(Debug, Clone, Serialize)]
pub struct TerminalExitRow {
    pub opening: TerminalOpeningState,
    pub outcomes: Vec<TerminalExitOutcome>,
}

fn quantity_atoms(contract: &Contract, lots: i128) -> Result<i64> {
    i64::try_from(lots.checked_mul(i128::from(contract.units().lot))
        .ok_or("terminal quantity overflow")?)
        .map_err(|_| "terminal quantity exceeds native precision".into())
}

fn available_reduce_quantity(
    contract: &Contract, side: i8, position: i64, working: [Option<TerminalWorkingOrder>; 2],
    pending: [Option<TerminalMakerReplacement>; 2],
) -> Result<i64> {
    if i64::from(side) != -position.signum() {
        return Err("terminal Reduce does not oppose confirmed inventory".into());
    }
    let reducing_side = usize::from(side < 0);
    let carried = [0, 1].map(|index| {
        let live = working[index].map_or(0, |order| order.remaining_lots);
        let replacement = pending[index].map_or(0, |order| order.order.remaining_lots);
        // A pending Amend replaces the old generation.
        live.max(replacement)
    });
    if carried[1 - reducing_side] > 0 {
        return Err("terminal Reduce could match an own order".into());
    }
    let reserved = quantity_atoms(contract, i128::from(carried[reducing_side]))?;
    position.checked_abs().map(|held| held.saturating_sub(reserved))
        .ok_or_else(|| "terminal Reduce available position overflow".into())
}

fn settle_disposal_request(requests: &mut ManagedRequests, command_id: u64) -> Result<()> {
    let id = format!("core/{command_id}");
    let serial = requests.budget.reservations.get(&id)
        .ok_or("Unknown: terminal receipt lacks its Core request debit")?.serial;
    requests.budget.resolve(&id, serial)
}

impl TerminalExitRow {
    fn value_outcome(
        &self, outcome: &TerminalExitOutcome, scope: &TerminalExitScope, contract: &Contract,
        ledger: &Ledger, work: &mut dyn SolverWork,
    ) -> Result<ValueVector> {
        let opening_position = quantity_atoms(contract, i128::from(self.opening.inventory_lots))?;
        let opening_x = EconomicPrice::from_bbo_atoms(self.opening.bid_atoms, self.opening.ask_atoms)?;
        let opening_mark = AccountingMark::from_exact_atoms(self.opening.mark_exact_atoms)?;
        let opening_x_inventory = opening_x.inventory_value(contract, opening_position)?;
        let opening_mark_inventory = opening_mark.inventory_value(contract, opening_position)?;
        let opening_basis = inventory_basis(contract, opening_position, Some(opening_x), Some(opening_mark))?;
        let mut position = opening_position;
        let mut x = opening_x;
        let mut mark = opening_mark;
        reserve_solver_items::<String>(work, self.opening.obligations.pending_cash_ids.len())?;
        let pending_cash_bytes = self.opening.obligations.pending_cash_ids.iter()
            .try_fold(0usize, |total, id| total.checked_add(id.len()))
            .ok_or("terminal pending cash identity allocation overflow")?;
        reserve_solver_items::<u8>(work, pending_cash_bytes)?;
        let mut working_makers = self.opening.obligations.working_makers;
        let mut pending_cash = self.opening.obligations.pending_cash_ids.clone();
        let mut remaining_capacity = self.opening.carried_maker_fill_capacity_lots;
        let mut in_flight_makers = self.opening.in_flight_makers;
        let mut maker_reports = self.opening.maker_reports;
        let mut cancels = self.opening.cancels;
        let mut prepared_reduce = self.opening.prepared_reduce;
        let mut reduce = self.opening.reduce;
        let mut requests = self.opening.requests.clone();
        work.charge(requests.budget.reservations.len())?;
        requests.budget.validate_restored()?;
        let mut clock_ns = scope.operating_end_ns;
        let mut exposure_start_ns = (position != 0).then_some(clock_ns);
        let mut exposure_intervals = Vec::<[u64; 2]>::new();
        let mut booked_funding = self.opening.booked_funding;
        work.charge(scope.funding.len())?;
        reserve_solver_items::<bool>(work, scope.funding.len())?;
        let mut seen_funding = vec![false; scope.funding.len()];
        let mut execution_fees = HashMap::new();
        let mut funding_income = HashMap::new();
        let mut maker_terminals = HashMap::new();
        let mut cash_ids = HashSet::new();
        let mut command_ids = HashSet::new();
        let mut cash = Interval::point(0.0);
        let mut value = ValueVector::zero();

        let suffix = match &outcome.remainder {
            TerminalRemainder::SettledFlat => None,
            TerminalRemainder::Unidentified => {
                return Err("unidentified terminal outcome cannot be valued".into());
            }
            TerminalRemainder::Outstanding { covered_until_ns, events } => {
                if *covered_until_ns <= scope.disposal_cutoff_ns || events.is_empty() {
                    return Err("Unknown: terminal residual lacks a covered reconciliation interval".into());
                }
                Some((events.as_slice(), scope.disposal_cutoff_ns, *covered_until_ns))
            }
        };
        let disposal = (outcome.events.as_slice(), scope.operating_end_ns, scope.disposal_cutoff_ns);
        let intervals = [Some(disposal), suffix];
        let events = || intervals.iter().flatten().flat_map(|(events, _, _)| events.iter());
        let event_count = outcome.events.len().checked_add(suffix.map_or(0, |(events, _, _)| events.len()))
            .ok_or("terminal event count overflow")?;
        work.charge(event_count)?;
        let opening_terminals = &self.opening.obligations.pending_maker_terminals;
        let terminal_capacity = opening_terminals.len().checked_add(events().filter(|event| {
            matches!(&event.change, TerminalExitChange::MakerVenueTerminalEffective { .. })
        }).count()).ok_or("terminal Maker closure count overflow")?;
        reserve_solver_items::<(OrderKey, bool)>(work, terminal_capacity.saturating_mul(2))?;
        maker_terminals.try_reserve(terminal_capacity).map_err(|_| "terminal Maker closures exceed resources")?;
        for key in opening_terminals {
            maker_terminals.insert(*key, false);
        }
        let opening_fees = &self.opening.obligations.pending_execution_fees;
        let execution_count = events().filter(|event| {
            matches!(&event.change, TerminalExitChange::Execution { .. })
        }).count();
        let execution_capacity = opening_fees.len().checked_add(execution_count)
            .ok_or("terminal execution identity count overflow")?;
        if !scope.funding.is_empty() {
            reserve_solver_items::<[u64; 2]>(work, execution_count)?;
            exposure_intervals.try_reserve_exact(execution_count)
                .map_err(|_| "terminal Funding exposure intervals exceed resources")?;
        }
        reserve_solver_items::<(u64, Option<TerminalPendingFee>)>(work, execution_capacity.saturating_mul(2))?;
        execution_fees.try_reserve(execution_capacity).map_err(|_| "terminal execution identities exceed resources")?;
        for fee in opening_fees {
            execution_fees.insert(fee.execution_id, Some(*fee));
        }
        let opening_funding = &self.opening.obligations.pending_funding;
        let income_capacity = opening_funding.len().checked_add(events().filter(|event| {
            matches!(&event.change, TerminalExitChange::Funding { cash: TerminalFundingCash::AwaitingIncome, .. })
        }).count()).ok_or("terminal Funding identity count overflow")?;
        reserve_solver_items::<((u64, TerminalFundingKind), Interval)>(work, income_capacity.saturating_mul(2))?;
        funding_income.try_reserve(income_capacity).map_err(|_| "terminal Funding identities exceed resources")?;
        for payment in opening_funding {
            funding_income.insert((payment.settlement_ms, payment.kind), payment.accrued);
        }
        let cash_count = events().filter(|event| {
            matches!(&event.change, TerminalExitChange::OtherTradingCash { .. } | TerminalExitChange::FundingIncome { .. })
        }).count();
        reserve_solver_items::<Option<&str>>(work, cash_count.saturating_mul(2))?;
        cash_ids.try_reserve(cash_count).map_err(|_| "terminal cash identities exceed resources")?;
        let opening_commands = reduce.iter().map(|order| order.command_id)
            .chain(cancels.iter().flatten().map(|cancel| cancel.command_id))
            .chain(in_flight_makers.iter().flatten().map(|maker| maker.command_id))
            .chain(maker_reports.iter().flatten().map(|report| report.command_id));
        let command_count = events().filter(|event| {
            matches!(&event.change, TerminalExitChange::MakerCancelAttempt { .. } | TerminalExitChange::ReducePrepared { .. })
        }).count().saturating_add(opening_commands.clone().count()).saturating_add(usize::from(prepared_reduce.is_some()));
        reserve_solver_items::<Option<u64>>(work, command_count.saturating_mul(2))?;
        command_ids.try_reserve(command_count).map_err(|_| "terminal command identities exceed resources")?;
        for id in opening_commands {
            if id == 0 || !command_ids.insert(id) {
                return Err("invalid or repeated terminal opening command identity".into());
            }
            let reservation = requests.budget.reservations.get(&format!("core/{id}"))
                .ok_or("Unknown: terminal opening command lacks its Core request debit")?;
            if !matches!(reservation.state, crate::request_budget::AttemptState::Attempted
                | crate::request_budget::AttemptState::Unknown)
            {
                return Err("terminal opening command is outside its debited request lifecycle".into());
            }
        }
        if let Some(order) = prepared_reduce
            && (!command_ids.insert(order.command_id)
                || requests.budget.reservations.contains_key(&format!("core/{}", order.command_id)))
        {
            return Err("terminal prepared Reduce already owns an attempted command identity".into());
        }
        for (events, after_ns, until_ns) in intervals.into_iter().flatten() {
            for event in events {
                if event.at_ns <= after_ns || event.at_ns < clock_ns || event.at_ns > until_ns {
                    return Err("terminal event lies outside its ordered disposal or reconciliation interval".into());
                }
                self.accrue_margin(
                    &mut value, contract, &working_makers, &in_flight_makers, position, mark, clock_ns,
                    event.at_ns - clock_ns,
                )?;
                clock_ns = event.at_ns;
                match &event.change {
                    TerminalExitChange::EconomicBbo { bid_atoms, ask_atoms } => {
                        let next_x = EconomicPrice::from_bbo_atoms(*bid_atoms, *ask_atoms)?;
                        let (profit, risk) = economic_quote_change(contract, position, Some(x), Some(next_x))?;
                        value.profit = value.profit.add(profit)?;
                        value.running_risk = value.running_risk.add(risk)?.max(Interval::point(0.0));
                        x = next_x;
                    }
                    TerminalExitChange::OfficialMark { exact_atoms } => {
                        mark = AccountingMark::from_exact_atoms(*exact_atoms)?;
                    }
                    TerminalExitChange::Execution { execution_id, signed_lots, price_atoms, fee, origin } => {
                        let (charged_fee, pending_fee) = match fee {
                            TerminalExecutionFee::Booked(amount) => {
                                origin.validate_fee(*amount)?;
                                (*amount, None)
                            }
                            TerminalExecutionFee::Pending => {
                                let zero = Interval::point(0.0);
                                (zero, Some(TerminalPendingFee {
                                    execution_id: *execution_id, origin: *origin, accrued: zero,
                                }))
                            }
                        };
                        if *execution_id == 0 || *signed_lots == 0
                            || ledger.lookup_trade(*execution_id)?.is_some()
                            || execution_fees.insert(*execution_id, pending_fee).is_some()
                        {
                            return Err("invalid or repeated terminal execution".into());
                        }
                        let signed_quantity = quantity_atoms(contract, i128::from(*signed_lots))?;
                        let next_position = position.checked_add(signed_quantity).ok_or("terminal position overflow")?;
                        let side = usize::from(*signed_lots < 0);
                        let filled = signed_lots.unsigned_abs();
                        if let TerminalExecutionOrigin::Maker(key) = origin {
                            let order = working_makers[side].as_mut()
                                .filter(|order| order.key == *key)
                                .ok_or("terminal execution lacks its working Maker generation")?;
                            if (side == 0 && *price_atoms > order.price_atoms)
                                || (side == 1 && *price_atoms < order.price_atoms)
                            {
                                return Err("terminal Maker execution violates its limit price".into());
                            }
                            order.remaining_lots = order.remaining_lots.checked_sub(filled)
                                .ok_or("terminal execution exceeds the working remainder")?;
                            if let Some(replacement) = &mut in_flight_makers[side]
                                && replacement.amends == Some(*key)
                            {
                                replacement.order.remaining_lots = replacement.order.remaining_lots.saturating_sub(filled);
                            }
                            remaining_capacity[side] = remaining_capacity[side].checked_sub(filled)
                                .ok_or("terminal execution exceeds carried Maker capacity")?;
                            if order.remaining_lots == 0 {
                                working_makers[side] = None;
                            }
                        } else if let TerminalExecutionOrigin::Reduce { command_id } = origin {
                            let order = reduce.as_mut().filter(|order| order.command_id == *command_id)
                                .ok_or("terminal protective execution lacks its Reduce obligation")?;
                            if i64::from(order.side) != signed_quantity.signum()
                                || signed_quantity.signum() != -position.signum()
                                || (next_position != 0 && next_position.signum() != position.signum())
                                || order.limit_atoms.is_some_and(|limit| {
                                    (side == 0 && *price_atoms > limit) || (side == 1 && *price_atoms < limit)
                                })
                            {
                                return Err("terminal protective execution is outside reduce-only support".into());
                            }
                            order.remaining_lots = order.remaining_lots.checked_sub(filled)
                                .ok_or("terminal protective execution exceeds its admitted quantity")?;
                        }
                        value.profit = value.profit.add(economic_execution(
                            contract, signed_quantity, Some(x), *price_atoms, charged_fee,
                        )?)?;
                        cash = cash.add(execution_cash(contract, signed_quantity, *price_atoms, charged_fee)?)?;
                        if !scope.funding.is_empty() {
                            if position == 0 {
                                exposure_start_ns = Some(clock_ns);
                            } else if next_position == 0 {
                                let start = exposure_start_ns.take()
                                    .ok_or("terminal Funding exposure lacks an opening clock")?;
                                // At the execution clock, settlement order
                                // may still place the cash on either inventory.
                                exposure_intervals.push([start, clock_ns]);
                            }
                        }
                        position = next_position;
                    }
                    TerminalExitChange::ExecutionFee { execution_id, fee } => {
                        let pending = execution_fees.get_mut(execution_id).and_then(Option::take)
                            .ok_or("terminal execution fee lacks a pending charge for that trade")?;
                        pending.origin.validate_fee(*fee)?;
                        let mut settled_fee = *fee;
                        if let Some(trade) = ledger.lookup_trade(*execution_id)? {
                            let source_conflicts = match pending.origin {
                                TerminalExecutionOrigin::Maker(key) => {
                                    trade.maker == Some(false)
                                        || trade.managed_order_id.is_some_and(|id| id != key.id)
                                        || trade.managed_order_generation.is_some_and(|generation| generation != key.generation)
                                }
                                TerminalExecutionOrigin::Reduce { .. } => trade.maker == Some(true),
                            };
                            if source_conflicts {
                                return Err("terminal fee execution source differs from the ledger".into());
                            }
                            if let Some(amount_18) = trade.booked_fee_18(contract.money_decimals)? {
                                let booked = booked_money(amount_18)?;
                                pending.origin.validate_fee(booked)?;
                                settled_fee = settled_fee.clamp(booked.lower, booked.upper)
                                    .map_err(|_| "terminal execution fee differs from the booked amount")?;
                            }
                        }
                        let incremental_fee = settled_fee.sub(pending.accrued)?;
                        value.profit = value.profit.sub(incremental_fee)?;
                        cash = cash.sub(incremental_fee)?;
                    }
                    TerminalExitChange::Funding { settlement_ms, kind, mark_exact_atoms, rate_atoms, cash: cash_source } => {
                        let index = scope.funding.binary_search_by_key(&(*settlement_ms, *kind), |window| {
                            (window.settlement_ms, window.kind)
                        }).map_err(|_| "terminal Funding settlement is outside the disposal calendar")?;
                        let window = &scope.funding[index];
                        let exact_rate = settled_funding_rate(*rate_atoms)?;
                        if std::mem::replace(&mut seen_funding[index], true)
                            || !(window.earliest_ns..=window.latest_ns).contains(&event.at_ns)
                            || exact_rate.lower < window.rate.lower || exact_rate.upper > window.rate.upper
                        {
                            return Err("terminal Funding settlement is outside its official clock or rate support".into());
                        }
                        book_funding(&mut booked_funding, *kind, BookedFunding {
                            settlement_ms: *settlement_ms,
                            time_support_ns: [event.at_ns; 2],
                        })?;
                        let funding = AccountingMark::from_exact_atoms(*mark_exact_atoms)?
                            .settled_funding_cash(contract, position, *rate_atoms)?;
                        match cash_source {
                            TerminalFundingCash::Settlement => {
                                value.profit = value.profit.add(funding)?;
                                cash = cash.add(funding)?;
                            }
                            TerminalFundingCash::AwaitingIncome => {
                                // The complete branch counts the final booking
                                // once. Its in-period accrual and reversal cancel.
                                funding_income.insert((*settlement_ms, *kind), Interval::point(0.0));
                            }
                        }
                    }
                    TerminalExitChange::FundingIncome {
                        settlement_ms, kind, ledger_cash_id, amount_18, attribution_sha256, through,
                    } => {
                        through.validate()?;
                        if !kind.matches_income(&contract.identity.venue, ledger_cash_id)
                            || !is_sha256(attribution_sha256) || !scope.through.covers(through)
                            || !cash_ids.insert(ledger_cash_id.as_str())
                            || ledger.booked_trading_cash_18(ledger_cash_id, contract.money_decimals)? != Some(*amount_18)
                        {
                            return Err("invalid or repeated terminal Funding income evidence".into());
                        }
                        let included_before_t = funding_income.remove(&(*settlement_ms, *kind))
                            .ok_or("terminal Funding income lacks its pending economic settlement")?;
                        let adjustment = booked_money(*amount_18)?.sub(included_before_t)?;
                        value.profit = value.profit.add(adjustment)?;
                        cash = cash.add(adjustment)?;
                    }
                    TerminalExitChange::OtherTradingCash { ledger_cash_id, amount_18 } => {
                        if ledger_cash_id.is_empty() {
                            return Err("terminal trading cash has an empty ledger identity".into());
                        }
                        let pending_index = pending_cash.binary_search_by(|pending| pending.as_str().cmp(ledger_cash_id))
                            .map_err(|_| "terminal trading cash does not resolve an opening obligation")?;
                        if !cash_ids.insert(ledger_cash_id.as_str())
                            || ledger.booked_trading_cash_18(ledger_cash_id, contract.money_decimals)? != Some(*amount_18)
                        {
                            return Err("terminal trading cash differs from its non-capital ledger booking".into());
                        }
                        pending_cash.remove(pending_index);
                        let amount = booked_money(*amount_18)?;
                        value.profit = value.profit.add(amount)?;
                        cash = cash.add(amount)?;
                    }
                    TerminalExitChange::MakerCancelAttempt { cancel, accounting_time } => {
                        let side = usize::from(cancel.side < 0);
                        if cancel.command_id == 0 || !matches!(cancel.side, -1 | 1)
                            || cancel.effective || cancels[side].is_some() || in_flight_makers[side].is_some()
                            || maker_reports[side].is_some()
                            || working_makers[side].is_none_or(|order| order.key != cancel.target)
                            || !command_ids.insert(cancel.command_id) || !contract.capabilities.cancel
                        {
                            return Err("invalid or repeated terminal Maker cancel attempt".into());
                        }
                        requests.begin_command_attempt(cancel.command_id, "cancel", *accounting_time, Purpose::Safety)?;
                        cancels[side] = Some(*cancel);
                        value.resources[REQUESTS] = value.resources[REQUESTS].add(Interval::point(1.0))?;
                    }
                    TerminalExitChange::MakerCancelEffective { command_id } => {
                        let cancel = cancels.iter_mut().flatten()
                            .find(|cancel| cancel.command_id == *command_id && !cancel.effective)
                            .ok_or("terminal Maker cancel effect has no matching attempt")?;
                        let working = &mut working_makers[usize::from(cancel.side < 0)];
                        if working.is_some_and(|order| order.key != cancel.target) {
                            return Err("terminal Maker cancel effect names a different generation".into());
                        }
                        *working = None;
                        cancel.effective = true;
                    }
                    TerminalExitChange::MakerCancelSettled { command_id, accepted } => {
                        let side = cancels.iter().position(|cancel| cancel.is_some_and(|cancel| {
                            cancel.command_id == *command_id && cancel.effective == *accepted
                        })).ok_or("terminal Maker cancel report disagrees with the venue effect")?;
                        settle_disposal_request(&mut requests, *command_id)?;
                        cancels[side] = None;
                    }
                    TerminalExitChange::ReducePrepared { order, touch, confirmed_position_atoms } => {
                        order.validate(contract)?;
                        let quantity = quantity_atoms(contract, i128::from(order.requested_lots))?;
                        if reduce.is_some() || prepared_reduce.is_some() || !command_ids.insert(order.command_id)
                            || maker_terminals.values().any(|reconciled| !reconciled)
                            || order.remaining_lots != order.requested_lots
                            || *confirmed_position_atoms != position
                        {
                            return Err("terminal Reduce preparation lacks its confirmed branch inventory or obligations".into());
                        }
                        let available = available_reduce_quantity(
                            contract, order.side, position, working_makers, in_flight_makers,
                        )?;
                        let (action, expected_quantity) = reduce_for_available(
                            contract, order.side, available, || *touch,
                        )?;
                        let Action::Reduce { limit, .. } = action else {
                            return Err("protective disposal selected a non-Reduce action".into());
                        };
                        let expected_limit = limit.map(|ticks| {
                            ticks.checked_mul(contract.units().tick).ok_or("terminal Reduce price overflow")
                        }).transpose()?;
                        if quantity != expected_quantity || order.limit_atoms != expected_limit {
                            return Err("terminal Reduce differs from the Core protective policy".into());
                        }
                        prepared_reduce = Some(*order);
                    }
                    TerminalExitChange::ReduceAttempt { command_id, confirmed_position_atoms, accounting_time } => {
                        let order = prepared_reduce.filter(|order| order.command_id == *command_id)
                            .ok_or("terminal Reduce attempt lacks its prepared command")?;
                        let quantity = quantity_atoms(contract, i128::from(order.requested_lots))?;
                        let available = available_reduce_quantity(
                            contract, order.side, position, working_makers, in_flight_makers,
                        )?;
                        if reduce.is_some() || *confirmed_position_atoms != position
                            || quantity > available
                        {
                            return Err("terminal Reduce attempt exceeds the confirmed available inventory".into());
                        }
                        requests.begin_command_attempt(order.command_id, "reduce", *accounting_time, Purpose::Safety)?;
                        prepared_reduce = None;
                        reduce = Some(order);
                    }
                    TerminalExitChange::ReduceAbandoned { command_id } => {
                        if prepared_reduce.is_none_or(|order| order.command_id != *command_id) {
                            return Err("terminal Reduce abandonment lacks an unsent command".into());
                        }
                        prepared_reduce = None;
                    }
                    TerminalExitChange::ReduceSettled { command_id, filled_lots } => {
                        if !reduce.is_some_and(|order| {
                            order.command_id == *command_id
                                && order.requested_lots - order.remaining_lots == *filled_lots
                        }) {
                            return Err("terminal Reduce report disagrees with individual executions".into());
                        }
                        settle_disposal_request(&mut requests, *command_id)?;
                        reduce = None;
                    }
                    TerminalExitChange::MakerReplacementEffective { command_id, outcome } => {
                        let side = in_flight_makers.iter().position(|maker| {
                            maker.is_some_and(|maker| maker.command_id == *command_id)
                        }).ok_or("terminal Maker result has no matching in-flight command")?;
                        let replacement = in_flight_makers[side].take()
                            .ok_or("terminal Maker result lacks its replacement")?;
                        let target = match outcome {
                            TerminalMakerOutcome::Installed => {
                                if replacement.order.remaining_lots == 0
                                    || maker_terminals.contains_key(&replacement.order.key)
                                    || working_makers[side].map(|order| order.key) != replacement.amends
                                {
                                    return Err("terminal Maker effect cannot install the requested generation".into());
                                }
                                working_makers[side] = Some(replacement.order);
                                replacement.order.key
                            }
                            TerminalMakerOutcome::Rejected => replacement.order.key,
                            TerminalMakerOutcome::AmendCancelled => {
                                let target = replacement.amends.ok_or("terminal Post cannot cancel a Maker generation")?;
                                if working_makers[side].is_some_and(|order| order.key != target) {
                                    return Err("terminal Amend cancellation names a different generation".into());
                                }
                                working_makers[side] = None;
                                target
                            }
                        };
                        maker_reports[side] = Some(TerminalMakerReport {
                            command_id: *command_id,
                            target,
                            outcome: *outcome,
                        });
                    }
                    TerminalExitChange::MakerReplacementSettled(report) => {
                        let side = maker_reports.iter().position(|pending| pending.as_ref() == Some(report))
                            .ok_or("terminal Maker report does not match its venue result")?;
                        settle_disposal_request(&mut requests, report.command_id)?;
                        maker_reports[side] = None;
                    }
                    TerminalExitChange::MakerVenueTerminalEffective { side, target } => {
                        if !matches!(side, -1 | 1) {
                            return Err("invalid terminal Maker side".into());
                        }
                        let working = &mut working_makers[usize::from(*side < 0)];
                        if working.is_none_or(|order| order.key != *target)
                            || maker_terminals.insert(*target, false).is_some()
                        {
                            return Err("venue terminal lacks its working Maker order and generation".into());
                        }
                        *working = None;
                    }
                    TerminalExitChange::MakerVenueTerminalSettled { target } => {
                        let reconciled = maker_terminals.get_mut(target).filter(|reconciled| !**reconciled)
                            .ok_or("terminal Maker reconciliation lacks an outstanding venue terminal")?;
                        *reconciled = true;
                    }
                    TerminalExitChange::RequestCounters { time, counters } => {
                        requests.budget.reconcile(*time, counters)?;
                    }
                    TerminalExitChange::RequestObserved { time, used, request } => {
                        requests.budget.observe(*time, used, request.as_deref())?;
                    }
                    TerminalExitChange::RetireRequests { time } => {
                        requests.budget.retire_expired_requests(*time)?;
                    }
                }
            }
            self.accrue_margin(
                &mut value, contract, &working_makers, &in_flight_makers, position, mark, clock_ns,
                until_ns - clock_ns,
            )?;
            clock_ns = until_ns;
            let settled_flat = position == 0 && working_makers == [None; 2] && pending_cash.is_empty()
                && execution_fees.values().all(Option::is_none)
                && funding_income.is_empty()
                && maker_terminals.values().all(|reconciled| *reconciled)
                && in_flight_makers == [None; 2] && maker_reports == [None; 2]
                && cancels == [None; 2] && prepared_reduce.is_none() && reduce.is_none();
            if until_ns == scope.disposal_cutoff_ns && suffix.is_some() {
                if settled_flat {
                    return Err("settled flat terminal branch has no remaining obligations to reconcile".into());
                }
            } else if !settled_flat {
                return Err("Unknown: terminal branch retains inventory or obligations beyond its covered interval".into());
            }
            let endpoint_x = wealth_change(opening_x_inventory, x.inventory_value(contract, position)?, cash)?;
            let direct_x = value.profit.clamp(endpoint_x.lower, endpoint_x.upper)
                .map_err(|_| "terminal path and endpoint economic wealth changes disagree")?;
            let marked_change = wealth_change(
                opening_mark_inventory, mark.inventory_value(contract, position)?, cash,
            )?;
            value.profit = reconcile_wealth_change(
                direct_x, marked_change, opening_basis,
                inventory_basis(contract, position, Some(x), Some(mark))?,
            )?;
        }
        if scope.funding.iter().zip(seen_funding).any(|(window, seen)| {
            if seen {
                return false;
            }
            let first = exposure_intervals.partition_point(|span| span[1] < window.earliest_ns);
            exposure_intervals.get(first).is_some_and(|span| span[0] <= window.latest_ns)
        }) {
            return Err("Unknown: terminal path omitted Funding whose clock support intersects inventory exposure".into());
        }

        Ok(value)
    }

    fn accrue_margin(
        &self, value: &mut ValueVector, contract: &Contract,
        working_makers: &[Option<TerminalWorkingOrder>; 2],
        in_flight_makers: &[Option<TerminalMakerReplacement>; 2],
        position: i64, mark: AccountingMark, at_ns: u64, elapsed_ns: u64,
    ) -> Result<()> {
        if elapsed_ns > 0 {
            let seconds = Interval::from_integer(i128::from(elapsed_ns))
                .div_positive(Interval::point(1_000_000_000.0))?;
            let mut margin = economic_margin_atoms(
                contract, position, mark.margin_atoms()?,
                std::iter::empty::<Result<(i8, i64, i64)>>(),
            )?;
            for side_index in 0..2 {
                let side = if side_index == 0 { 1 } else { -1 };
                let reserve = |order: Option<TerminalWorkingOrder>| -> Result<i128> {
                    let Some(order) = order else { return Ok(0) };
                    let quantity = quantity_atoms(contract, i128::from(order.remaining_lots))?;
                    if quantity == 0 {
                        return Ok(0);
                    }
                    economic_opening_order_reserve_atoms(
                        contract,
                        position,
                        side,
                        quantity,
                        order.price_atoms,
                        at_ns,
                    )
                };
                let working = working_makers[side_index];
                let replacement = in_flight_makers[side_index].map(|maker| maker.order);
                let occupied = match replacement {
                    Some(replacement) if working.is_some_and(|order| Some(order.key) == in_flight_makers[side_index].and_then(|maker| maker.amends)) => {
                        reserve(working)?.max(reserve(Some(replacement))?)
                    }
                    Some(replacement) => reserve(working)?.checked_add(reserve(Some(replacement))?)
                        .ok_or("terminal in-flight Maker margin overflow")?,
                    None => reserve(working)?,
                };
                margin = margin.checked_add(occupied).ok_or("terminal economic margin overflow")?;
            }
            value.resources[CAPITAL_SECONDS] = value.resources[CAPITAL_SECONDS]
                .add(capital_money_seconds(contract, margin, seconds)?)?
                .max(Interval::point(0.0));
        }
        Ok(())
    }

    fn conditional_value(
        &self, scope: &TerminalExitScope, contract: &Contract, opening_mark_domain: Interval,
        ledger: &Ledger, scratch: &mut MixtureScratch, work: &mut dyn SolverWork,
    ) -> Result<Option<ValueVector>> {
        self.opening.obligations.validate()?;
        if let Some(order) = self.opening.reduce {
            order.validate(contract)?;
        }
        if let Some(order) = self.opening.prepared_reduce {
            order.validate(contract)?;
            if self.opening.reduce.is_some() || order.remaining_lots != order.requested_lots {
                return Err("invalid prepared Reduce in the terminal opening state".into());
            }
        }
        let mut opening_funding = [None; 2];
        let mut ordered = [TerminalFundingKind::Regular, TerminalFundingKind::Special];
        ordered.sort_by_key(|kind| self.opening.booked_funding[kind.index()]
            .map(|payment| (payment.settlement_ms, payment.time_support_ns)));
        for kind in ordered {
            if let Some(payment) = self.opening.booked_funding[kind.index()] {
                if payment.time_support_ns[1] > scope.operating_end_ns {
                    return Err("terminal opening carries a Funding settlement after T".into());
                }
                book_funding(&mut opening_funding, kind, payment)?;
            }
        }
        if self.opening.obligations.pending_funding.iter().any(|payment| {
            opening_funding[payment.kind.index()]
                .is_none_or(|latest| payment.settlement_ms > latest.settlement_ms)
        }) {
            return Err("terminal opening Funding liability exceeds the recognized settlement frontier".into());
        }
        for (side, working) in self.opening.obligations.working_makers.iter().enumerate() {
            let capacity = self.opening.carried_maker_fill_capacity_lots[side];
            let signed_side = if side == 0 { 1 } else { -1 };
            if self.opening.cancels[side].is_some_and(|cancel| {
                    cancel.command_id == 0 || cancel.target.id == 0 || cancel.side != signed_side
                        || self.opening.in_flight_makers[side].is_some()
                        || self.opening.maker_reports[side].is_some()
                        || working.is_some_and(|order| cancel.effective || order.key != cancel.target)
                })
                || working.is_some_and(|order| order.remaining_lots > capacity)
                || self.opening.in_flight_makers[side].is_some_and(|replacement| {
                    self.opening.maker_reports[side].is_some()
                        || replacement.order.key.id == 0
                        || replacement.order.price_atoms <= 0
                        || replacement.order.remaining_lots > capacity
                        || replacement.amends.is_some_and(|prior| {
                            replacement.order.key.id != prior.id
                                || replacement.order.key.generation <= prior.generation
                        })
                        || working.is_some_and(|order| {
                            replacement.amends != Some(order.key)
                        })
                })
                || self.opening.maker_reports[side].is_some_and(|report| report.target.id == 0)
            {
                return Err("invalid opening terminal Maker carry support".into());
            }
        }
        let mark_per_lot = AccountingMark::from_exact_atoms(self.opening.mark_exact_atoms)?
            .inventory_value(contract, contract.units().lot)?;
        if mark_per_lot.lower < opening_mark_domain.lower || mark_per_lot.upper > opening_mark_domain.upper {
            return Err("Unknown: terminal Official Mark lies outside its evidenced domain".into());
        }
        let count = self.outcomes.len();
        let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
        work.charge(count.saturating_mul(16 * (levels as usize + 1)))?;
        if self.outcomes.iter().any(|outcome| {
            outcome.probability.upper > 0.0 && matches!(&outcome.remainder, TerminalRemainder::Unidentified)
        }) {
            validate_mixture_mass_iter(self.outcomes.iter().map(|outcome| (outcome.probability, ())))?;
            return Ok(None);
        }
        reserve_solver_items::<(Interval, ValueVector)>(work, count)?;
        let outcomes = self.outcomes.iter().map(|outcome| {
            let probability = outcome.probability;
            if probability.probability()? != probability {
                return Err("invalid terminal exit probability".into());
            }
            let value = if probability.upper > 0.0 {
                self.value_outcome(outcome, scope, contract, ledger, work)?
            } else {
                ValueVector::zero()
            };
            Ok((probability, value))
        }).collect::<Result<Vec<_>>>()?;
        ValueVector::conditional_mixture_with(outcomes.iter().map(|(p, value)| (*p, value)), scratch)
            .map(Some)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalExitScope {
    pub through: Watermark,
    pub valuation_cut_sha256: String,
    pub model_sha256: String,
    pub authorization_sha256: String,
    pub conditional_exit_law_sha256: String,
    pub operating_end_ns: u64,
    pub disposal_cutoff_ns: u64,
    /// Settlements after T, including the extension through residual
    /// reconciliation. Calendar validation at the Core cut proves coverage.
    pub funding: Vec<TerminalFundingWindow>,
}

impl TerminalExitScope {
    pub fn conditional_exit_law_sha256(rows: &[TerminalExitRow]) -> Result<String> {
        fingerprint(&("terminal-exit-path-law-v13", rows))
    }

    fn validate(&self) -> Result<()> {
        self.through.validate()?;
        if !is_sha256(&self.valuation_cut_sha256) || !is_sha256(&self.model_sha256) || !is_sha256(&self.authorization_sha256)
            || !is_sha256(&self.conditional_exit_law_sha256) || self.operating_end_ns == 0
            || self.disposal_cutoff_ns < self.operating_end_ns
        {
            return Err("Unknown: terminal exit law lacks applicable model, authorization or cutoff".into());
        }
        let mut previous: Option<&TerminalFundingWindow> = None;
        for window in &self.funding {
            window.rate.validate()?;
            if window.settlement_ms == 0 || window.earliest_ns <= self.operating_end_ns
                || window.latest_ns < window.earliest_ns
                || previous.is_some_and(|prior| {
                    (prior.settlement_ms, prior.kind) >= (window.settlement_ms, window.kind)
                        || (prior.settlement_ms < window.settlement_ms && prior.latest_ns >= window.earliest_ns)
                })
            {
                return Err("Unknown: terminal Funding windows are unordered or overlap the operating boundary".into());
            }
            previous = Some(window);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalExitEvidence {
    pub scope: TerminalExitScope,
    pub opening_mark_money_per_lot: Interval,
    pub covered_until_ns: u64,
    /// Conditional value by full T state. None preserves unidentified rows.
    state_values: std::collections::BTreeMap<String, Option<ValueVector>>,
    terminal_values_sha256: String,
}

impl TerminalExitEvidence {
    /// Value the qualified exit rows for the inventory continuation. Joint
    /// branches retain their mass and require self-financing cash and a priced
    /// residual in the same X coordinate.
    pub fn evaluate(
        scope: TerminalExitScope,
        rows: &[TerminalExitRow],
        lattice: std::ops::RangeInclusive<i64>,
        opening_mark_domain: Interval,
        contract: &Contract,
        ledger: &Ledger,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        scope.validate()?;
        opening_mark_domain.validate()?;
        if opening_mark_domain.lower <= 0.0 {
            return Err("Unknown: terminal exit lacks positive opening Official Mark support".into());
        }
        work.charge(rows.len())?;
        if lattice.is_empty() || rows.is_empty()
            || rows.iter().any(|row| !lattice.contains(&row.opening.inventory_lots))
        {
            return Err("Unknown: terminal exit law lacks rows inside the funded inventory lattice".into());
        }
        work.reserve(1 << 16)?;
        if scope.conditional_exit_law_sha256 != TerminalExitScope::conditional_exit_law_sha256(rows)? {
            return Err("Unknown: terminal exit law identity differs from its conditional paths".into());
        }
        reserve_solver_items::<(String, Option<ValueVector>)>(work, rows.len())?;
        reserve_solver_items::<u8>(work, rows.len().saturating_mul(64))?;
        let mut state_values = std::collections::BTreeMap::new();
        let mut scratch = MixtureScratch::default();
        let mut covered_until_ns = scope.disposal_cutoff_ns;
        for row in rows {
            let identity = row.opening.identity(&scope)?;
            let value = row.conditional_value(&scope, contract, opening_mark_domain, ledger, &mut scratch, work)?;
            let identified = value.is_some();
            if state_values.insert(identity, value).is_some() {
                return Err("terminal opening state occurs in multiple rows".into());
            }
            if !identified {
                continue;
            }
            for outcome in &row.outcomes {
                if outcome.probability.upper > 0.0
                    && let TerminalRemainder::Outstanding { covered_until_ns: until, .. } = &outcome.remainder
                {
                    covered_until_ns = covered_until_ns.max(*until);
                }
            }
        }
        if !state_values.values().any(Option::is_some) {
            return Err("Unknown: terminal exit law has no identified conditional values".into());
        }
        if scope.funding.iter().any(|window| window.earliest_ns > covered_until_ns) {
            return Err("terminal Funding calendar includes a settlement beyond every covered branch".into());
        }
        Ok(Self {
            terminal_values_sha256: fingerprint(&(
                "terminal-exit-economic-values-v21", &scope, opening_mark_domain, covered_until_ns, &state_values, &lattice,
            ))?,
            opening_mark_money_per_lot: opening_mark_domain,
            state_values,
            scope,
            covered_until_ns,
        })
    }

    pub(super) fn value_at_opening(&self, opening: &TerminalOpeningState) -> Result<Option<&ValueVector>> {
        Ok(self.state_values.get(&opening.identity(&self.scope)?).and_then(Option::as_ref))
    }

    pub(crate) fn validate(&self, lattice: &std::ops::RangeInclusive<i64>, operating_end_ns: u64) -> Result<()> {
        self.scope.validate()?;
        self.opening_mark_money_per_lot.validate()?;
        for (opening_identity, value) in &self.state_values {
            if !is_sha256(opening_identity) {
                return Err("Unknown: terminal value has an invalid opening-state identity".into());
            }
            if let Some(value) = value {
                value.validate()?;
            }
        }
        if self.scope.operating_end_ns != operating_end_ns
            || self.opening_mark_money_per_lot.lower <= 0.0
            || self.covered_until_ns < self.scope.disposal_cutoff_ns
            || !self.state_values.values().any(Option::is_some)
            || self.scope.funding.iter().any(|window| window.earliest_ns > self.covered_until_ns)
            || self.terminal_values_sha256 != fingerprint(&(
                "terminal-exit-economic-values-v21", &self.scope, self.opening_mark_money_per_lot,
                self.covered_until_ns, &self.state_values, lattice,
            ))?
        {
            return Err("Unknown: terminal exit evidence differs from the continuation terminal values or deadline".into());
        }
        Ok(())
    }
}
