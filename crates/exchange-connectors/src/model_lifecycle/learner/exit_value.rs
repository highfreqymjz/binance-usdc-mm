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
) -> Result<(TerminalExitScope, Vec<TerminalExitRow>)> {
    let (lattice, _) = state.funded_continuation_domain(state.clock_ns, model.support.maximum_inventory_lots)?;
    let opening_mark = state.official_mark_support_money_per_lot(model)?;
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
                mandate.request_rate_limit,
            )
        })();
        let Ok(valuation) = valued else { continue };
        rows.push(TerminalExitRow {
            inventory_lots: lots,
            opening_mark_money_per_lot: opening_mark,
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
/// in that support, paying the taker fee and at most the authorized request
/// rate over the disposal window. The remainder is valued only when Funding is
/// free through the authorized disposal cutoff. Inventory held through
/// disposal carries Mark variation: the Official Mark QR rate times the
/// squared exposure over the disposal time bounds the running risk.
fn structural_exit(
    state: &State, depth: &mm_core::engine::TerminalDisposalDepth, lots: i64, opening_mark: Interval,
    mark_rate: Option<f64>, disposal_seconds: Option<f64>, request_rate_limit: f64,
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
        remainder.resources[mm_core::control::reward::REQUESTS] =
            Interval::new(0.0, (request_rate_limit * seconds).max(0.0))?;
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
