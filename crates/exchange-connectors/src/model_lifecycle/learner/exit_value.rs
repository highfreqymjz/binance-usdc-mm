//! Structural exit value for inventory carried at the local cut.
use super::*;
use mm_core::control::{
    reward::ValueVector,
    snapshot::HorizonFundingEvidence,
    terminal::{
        TerminalExitOutcome, TerminalExitRow, TerminalExitScope, TerminalExitValuation,
        TerminalRemainder,
    },
};

/// The exit value of every inventory in the funded lattice by the
/// structural displayed-book sweep.
pub(super) fn rows(
    state: &State,
    model: &Model,
    through: &Watermark,
    funding: &HorizonFundingEvidence,
    mandate: &OperatingAuthorization,
    mark_variation: Option<f64>,
    price_response: Option<&mm_core::joint::response::PriceResponse>,
) -> Result<(TerminalExitScope, Vec<TerminalExitRow>)> {
    let (lattice, _) = state.funded_continuation_domain(state.clock_ns, model.support.maximum_inventory_lots)?;
    let opening_mark = state.official_mark_support_money_per_lot(model)?;
    // α(s_T) per lot, money (design K4): the step rewards carry inventory in
    // the prediction coordinate M̃ = mid + Ψ(L; h) (`kernel::PointPrice`),
    // so the inventory that arrives at the operating end has been credited
    // α(s_T) = mid_T − M_T + Ψ(L; h_T) above its Official Mark value. The
    // exit below sweeps this cut's displayed book and marks at this cut's
    // Official Mark, so the basis mid − M is this cut's too; the memory part
    // is its expectation at the operating end under the response's own
    // closed affine law, cᵀΦ(L)e^{D(T−t)}h_t. Without a published response
    // there is no prediction coordinate: no row has a point value in it
    // (Unknown at the rows), nothing was credited and nothing is removed.
    let basis_per_lot = match price_response
        .filter(|response| response.market_parameters_sha256 == model.market.parameters_sha256)
    {
        Some(response) => {
            let contract = &state.config.contract;
            let units = contract.units();
            let touch = state.external_touch()?;
            let scale = Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals)));
            let per_tick = Interval::from_integer(contract.notional(units.tick, units.lot)?).div_positive(scale)?;
            let doubled_mid = touch.bid_ticks.checked_add(touch.ask_ticks).ok_or("touch overflow")?;
            let parameters = &model.market.parameters;
            let operator = response.operator(parameters)?;
            let market = state.market.as_ref().filter(|market| market.degraded.is_none())
                .ok_or("Unknown: exit potential needs the market memory")?;
            let mut memory = market.memory.clone();
            memory.advance(parameters,
                mm_core::control::model::model_time(model.market.time_origin_ns, state.clock_ns)?)?;
            let seconds = funding.operating_end_ns.saturating_sub(state.clock_ns) as f64 / 1e9;
            let mut row = vec![0.0; operator.dimension()];
            operator.propagated_row(operator.horizon_row(), seconds, &mut row)?;
            let memory_ticks = operator.decayed(&row, &memory.h, &parameters.beta, 0.0)?;
            Interval::from_integer(i128::from(doubled_mid)).scale(0.5)?.sub(touch.mark_ticks)?
                .add(Interval::point(memory_ticks))?.mul(per_tick)?
        }
        None => Interval::point(0.0),
    };
    let margin_mark_atoms = state.official_mark.as_ref()
        .ok_or("Unknown: exit valuation needs a current Official Mark")?.margin_atoms()?;
    let cutoff = state
        .config
        .mandate
        .disposal_cutoff_ns
        .ok_or("missing authorized exit cutoff")?;
    let end = funding.operating_end_ns;
    let covers_nonflat_disposal = funding.covers_funding_free_disposal(cutoff);
    // The structural exit sweeps at the operating end, so only a
    // settlement at that end can reach it, not every one before the
    // mandate's disposal cutoff.
    let covers_immediate_disposal = funding.covers_funding_free_disposal(end);
    let count = usize::try_from(lattice.end().abs_diff(*lattice.start()))
        .map_err(|_| "exit lattice exceeds address space")?.saturating_add(2);
    let bytes = count
        .saturating_mul(
            std::mem::size_of::<TerminalExitRow>() + std::mem::size_of::<TerminalExitOutcome>(),
        );
    super::super::resource_pressure::check_solver_memory(bytes)?;
    let mut rows = Vec::new();
    rows.try_reserve_exact(count)
        .map_err(|_| "exit lattice allocation refused")?;
    // Publish the contiguous component around flat. Every inventory in
    // the funded lattice is valued structurally by the displayed exit sweep.
    let mut sizes = if covers_nonflat_disposal || covers_immediate_disposal {
        lattice.clone().collect::<std::collections::BTreeSet<_>>()
    } else {
        std::collections::BTreeSet::new()
    };
    sizes.insert(0);
    for lots in sizes {
        let zero = Interval::point(0.0);
        let valued = (|| -> Result<TerminalExitValuation> {
            if lots == 0 {
                return Ok(TerminalExitValuation::ConditionalBranches(vec![TerminalExitOutcome {
                    probability: Interval::point(1.0),
                    net_fill_lots: (0, 0),
                    closing_mark_money_per_lot: opening_mark,
                    mark_change_money_per_lot: zero,
                    gross_trade_cash: zero,
                    fees: zero,
                    funding: zero,
                    other_trading_cash: zero,
                    operating_costs: zero,
                    maker_notional: zero,
                    running_risk: zero,
                    requests: zero,
                    capital_seconds: zero,
                    remainder: TerminalRemainder::SettledFlat,
                }]));
            }
            let depth =
                state.reference_exit_depth(lots, model.support.maximum_market_age_ns)?;
            structural_exit(
                state, &depth, lots, opening_mark, mark_variation,
                covers_nonflat_disposal.then(|| cutoff.saturating_sub(end) as f64 / 1e9),
                mandate.request_rate_limit, margin_mark_atoms,
            )
        })();
        let Ok(valuation) = valued else { continue };
        rows.push(TerminalExitRow {
            inventory_lots: lots,
            opening_mark_money_per_lot: opening_mark,
            arriving_potential_money: if lots == 0 {
                Interval::point(0.0)
            } else {
                basis_per_lot.mul(Interval::from_integer(i128::from(lots)))?
            },
            valuation,
        });
    }
    let flat = rows.binary_search_by_key(&0, |row| row.inventory_lots)
        .map_err(|_| "exit evidence lacks the flat boundary")?;
    let mut low = flat;
    while low > 0 && rows[low - 1].inventory_lots.checked_add(1) == Some(rows[low].inventory_lots) {
        low -= 1;
    }
    let mut high = flat;
    while high + 1 < rows.len() && rows[high].inventory_lots.checked_add(1) == Some(rows[high + 1].inventory_lots) {
        high += 1;
    }
    rows.truncate(high + 1);
    rows.drain(..low);
    Ok((
        TerminalExitScope {
            through: through.clone(),
            model_sha256: model.sha256()?,
            authorization_sha256: fingerprint(&state.config.mandate)?,
            operating_end_ns: end,
            disposal_cutoff_ns: cutoff,
            immediate_disposal_end_ns: (!covers_nonflat_disposal).then_some(end),
            conditional_exit_law_sha256: fingerprint(&(
                "local-retained-inventory-exit-v2",
                through,
                end,
                &rows,
            ))?,
        },
        rows,
    ))
}

/// The exit of `lots` by the authorized reduction against the displayed
/// book, without an exit history at this inventory.
///
/// The displayed sweep is the zero-latency reference: its cash, fees and
/// filled quantity. Depth can be insufficient, or withdrawn before the
/// request arrives, so a second branch keeps any part of that sweep unfilled
/// and values the remainder as an outstanding obligation: it is disposed
/// later at a price between the next displayed levels that cover the whole
/// inventory and the Official Mark support, against a closing Mark anywhere
/// in that support, paying the taker fee. The remainder is valued only when
/// Funding is free through the authorized disposal cutoff. Inventory held
/// through disposal carries Mark variation: the Official Mark QR rate times
/// the squared exposure over the disposal time bounds the running risk.
///
/// Resources of the remainder, in the units the operating constraints
/// price (`reward::RESOURCE_DIMENSIONS`). Requests: the reductions the
/// remainder still needs. When this cut's displayed side covers the whole
/// inventory, one further reduction completes it. Otherwise at least one,
/// and no more than the authorization lets the policy send over the
/// disposal window (a bound on what can be sent, not a count). Capital: the
/// margin of the lots still held, for at most the disposal window. The
/// immediate sweep holds nothing after the operating end.
fn structural_exit(
    state: &State, depth: &mm_core::engine::TerminalDisposalDepth, lots: i64, opening_mark: Interval,
    mark_rate: Option<f64>, disposal_seconds: Option<f64>, request_rate_limit: f64, margin_mark_atoms: i64,
) -> Result<TerminalExitValuation> {
    let contract = &state.config.contract;
    let units = contract.units();
    let lot = units.lot;
    if lot <= 0 || depth.displayed_fill_atoms % lot != 0 || depth.displayed_fill_atoms / lot > lots.abs() {
        return Err("displayed depth does not describe the structural exit".into());
    }
    let filled = depth.displayed_fill_atoms / lot;
    let complete = filled == lots.abs() && depth.remaining_position_atoms == 0 && depth.unfilled_request_atoms == 0;
    if !complete && disposal_seconds.is_none() {
        return Err("displayed depth does not complete the immediate structural exit".into());
    }
    let zero = Interval::point(0.0);
    let scale = Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals)));
    let per_tick = Interval::from_integer(contract.notional(units.tick, lot)?).div_positive(scale)?;
    let exposure = Interval::from_integer(i128::from(lots.abs())).mul(per_tick)?;
    let seconds = disposal_seconds.unwrap_or(0.0);
    let running_risk = match mark_rate.filter(|rate| rate.is_finite() && *rate >= 0.0) {
        Some(rate) => Interval::new(0.0, exposure.mul(exposure)?.scale(rate)?.scale(seconds)?.upper)?,
        None => return Err("structural exit lacks an Official Mark variation rate".into()),
    };
    let mark_change = opening_mark.sub(opening_mark)?;
    let net = -lots;
    let mut outcomes = Vec::new();
    if complete {
        outcomes.push(TerminalExitOutcome {
            probability: if disposal_seconds.is_some() { Interval::new(0.0, 1.0)? } else { Interval::point(1.0) },
            net_fill_lots: (net, net),
            closing_mark_money_per_lot: opening_mark,
            mark_change_money_per_lot: mark_change,
            gross_trade_cash: depth.cash_change.add(depth.fees)?,
            fees: depth.fees,
            funding: zero,
            other_trading_cash: zero,
            operating_costs: zero,
            maker_notional: zero,
            running_risk,
            requests: Interval::point(1.0),
            capital_seconds: zero,
            remainder: TerminalRemainder::SettledFlat,
        });
    }
    if let Some(seconds) = disposal_seconds {
        // Price of the later disposal: the deepest displayed level reached
        // when the whole inventory sweeps the side it reduces into, hulled
        // with the Official Mark support. An uncovered sweep reaches the
        // covered book boundary.
        let side = -lots.signum();
        let coverage = state.book.coverage.as_ref().filter(|_| state.book.invalid.is_none())
            .ok_or("structural exit remainder lacks a covered order book")?;
        let needed = lots.unsigned_abs().saturating_mul(lot.unsigned_abs());
        let mut swept = 0u64;
        let mut deepest = None;
        let levels: Box<dyn Iterator<Item = (&i64, &i64)>> = if side < 0 {
            Box::new(state.book.bids.iter().rev())
        } else {
            Box::new(state.book.asks.iter())
        };
        for (&price, &quantity) in levels {
            deepest = Some(price);
            swept = swept.saturating_add(quantity.unsigned_abs());
            if swept >= needed {
                break;
            }
        }
        let boundary = if side < 0 { coverage.bid_floor } else { coverage.ask_ceiling };
        let deepest = if swept >= needed { deepest.unwrap_or(boundary) } else { boundary };
        let deepest = Interval::from_integer(contract.notional(deepest.max(1), lot)?).div_positive(scale)?;
        let price = opening_mark.hull(deepest);
        let fees = contract.fee_schedule.as_ref().ok_or("structural exit lacks a fee schedule")?;
        let taker = Interval::from_integer(i128::from(fees.taker_fee_millibp))
            .div_positive(Interval::from_integer(mm_core::contracts::FEE_RATE_DENOMINATOR))?;
        let remaining = Interval::from_integer(i128::from(lots.abs() - filled))
            .hull(Interval::from_integer(i128::from(lots.abs())));
        // Relative to marking the remainder at the closing Mark.
        let edge = price.sub(opening_mark)?.scale(f64::from(i8::try_from(lots.signum()).unwrap_or(0)))?;
        let slippage_and_fees = remaining.mul(edge.sub(price.mul(taker)?)?)?;
        let mut remainder = ValueVector::zero();
        remainder.profit = slippage_and_fees;
        remainder.resources[mm_core::control::reward::REQUESTS] = if swept >= needed {
            Interval::point(1.0)
        } else {
            Interval::new(1.0, (request_rate_limit * seconds).max(1.0))?
        };
        let held = |lots: i64| -> Result<f64> {
            let quantity = lots.checked_mul(lot).ok_or("exit remainder quantity overflow")?;
            let margin = contract.required_margin(contract.notional(margin_mark_atoms, quantity)?)?;
            Ok(Interval::from_integer(margin).div_positive(scale)?.upper)
        };
        remainder.resources[mm_core::control::reward::CAPITAL_SECONDS] =
            Interval::new(0.0, held(lots.abs())? * seconds)?;
        let partial = if lots > 0 { (-filled, 0) } else { (0, filled) };
        outcomes.push(TerminalExitOutcome {
            probability: if complete { Interval::new(0.0, 1.0)? } else { Interval::point(1.0) },
            net_fill_lots: partial,
            closing_mark_money_per_lot: opening_mark,
            mark_change_money_per_lot: mark_change,
            gross_trade_cash: zero.hull(depth.cash_change.add(depth.fees)?),
            fees: Interval::new(0.0, depth.fees.upper.max(0.0))?,
            funding: zero,
            other_trading_cash: zero,
            operating_costs: zero,
            maker_notional: zero,
            running_risk,
            requests: Interval::point(1.0),
            capital_seconds: zero,
            remainder: TerminalRemainder::Outstanding(Some(remainder)),
        });
    }
    Ok(TerminalExitValuation::ConditionalBranches(outcomes))
}
