//! Structural order and command evidence: the covered price domain inside
//! which the Trader kernel values every resting order and command outcome,
//! and the worst-case whole-path bound for an unresolved command result.
use super::*;
use mm_core::control::{
    reward::ValueVector,
    snapshot::{ContinuationLotBounds, HorizonFundingEvidence, OrderContinuationEvidence},
    terminal::TerminalExitRow,
};

/// Whole-path bounds from the action cut through disposal: worst-case
/// inventory, execution, fee, rounding, Funding, margin and Mark-variation
/// envelopes over the given prices and capacity.
struct WholePath {
    end: u64,
    reference: ValueVector,
    bounds: ContinuationLotBounds,
}

#[allow(clippy::too_many_arguments)]
fn whole_path_bounds(
    state: &State, model: &Model, funding: &HorizonFundingEvidence, rows: &[TerminalExitRow],
    now: u64, gross: u32, capacity: i64, maximum_duration: u64, maximum_requests: f64, variation: f64,
    mut prices: impl Iterator<Item = i64>, concurrent_lots: Option<u32>,
) -> Result<WholePath> {
    let contract = &state.config.contract;
    let units = contract.units();
    let end = funding.operating_end_ns;
    if end.checked_add(maximum_duration).is_none_or(|last| {
        state
            .config
            .mandate
            .disposal_cutoff_ns
            .is_none_or(|cut| last > cut)
            || last >= funding.first_excluded_earliest_ns
    }) {
        return Err("joint clearance exceeds exit or Funding coverage".into());
    }
    let time = Interval::new(0.0, (end - now) as f64 / 1e9)?;
    let mark = state.official_mark_support_money_per_lot(model)?;
    let scale = Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals)));
    let per_tick = Interval::from_integer(contract.notional(units.tick, units.lot)?)
        .div_positive(scale)?;
    let exposure = Interval::from_integer(i128::from(gross));
    let upper = |value: f64| Interval::new(0.0, value);
    let mut terminal = ValueVector::zero();
    for row in rows {
        terminal = terminal.hull(&row.clearance_value_envelope(mark)?)?;
    }
    let first = prices.next().ok_or("missing joint price support")?;
    let (low, high) = prices.fold((first, first), |(lo, hi), p| (lo.min(p), hi.max(p)));
    let max_price = high.checked_mul(units.tick).ok_or("joint price overflow")?;
    let execution_price = per_tick.mul(
        Interval::from_integer(i128::from(low)).hull(Interval::from_integer(i128::from(high))),
    )?;
    let notional = Interval::from_integer(contract.notional(max_price, units.lot)?)
        .div_positive(scale)?
        .mul(Interval::from_integer(i128::from(capacity)))?;
    let fees = contract
        .fee_schedule
        .as_ref()
        .ok_or("joint path lacks fee evidence")?;
    let fee_rate = Interval::from_integer(i128::from(fees.maker_fee_millibp).abs())
        .div_positive(Interval::from_integer(
            mm_core::contracts::FEE_RATE_DENOMINATOR,
        ))?;
    let rounding = Interval::from_integer(i128::from(capacity) * i128::from(units.lot))
        .div_positive(Interval::from_integer(
            10_i128.pow(u32::from(fees.rounding_scale)),
        ))?;
    // Mark initial inventory by its change. Each passive fill contributes
    // only its execution-to-closing-Mark difference to self-financing wealth.
    let fill_move = mark.sub(execution_price)?;
    let fill_cost = fill_move.lower.abs().max(fill_move.upper.abs());
    let span = mark.sub(mark)?.upper;
    let mut wealth = exposure
        .scale(span)?
        .add(Interval::from_integer(i128::from(capacity)).scale(fill_cost)?)?
        .add(notional.mul(fee_rate)?)?
        .add(rounding)?;
    for settlement in &funding.settlements {
        let r = settlement.rate.lower.abs().max(settlement.rate.upper.abs());
        let amount = mark.mul(exposure)?.scale(r)?;
        wealth = wealth.add(amount)?;
    }
    let margin = Interval::from_integer(
        contract.required_margin(
            contract.notional(
                max_price.max(
                    model
                        .support
                        .maximum_mark_ticks
                        .checked_add(1)
                        .and_then(|p| p.checked_mul(units.tick))
                        .ok_or("joint margin price overflow")?,
                ),
                i64::from(gross)
                    .checked_mul(units.lot)
                    .ok_or("joint inventory overflow")?,
            )?,
        )?,
    )
    .div_positive(scale)?;
    let duration = time.add(Interval::new(0.0, maximum_duration as f64 / 1e9)?)?;
    let tick_exposure = exposure.mul(per_tick)?;
    let mut path = ValueVector {
        maker_notional: upper(notional.upper)?,
        profit: Interval::new(-wealth.upper, wealth.upper)?,
        running_risk: upper(tick_exposure.mul(tick_exposure)?.scale(variation)?.upper)?,
        resources: [
            upper(maximum_requests)?,
            upper(margin.mul(duration)?.upper)?,
        ],
    };
    path = path.add(&terminal)?;
    // Notional, running risk and resources are nonnegative by definition;
    // outward rounding near zero must not take their enclosures below it.
    let floor = Interval::point(0.0);
    path.maker_notional = path.maker_notional.max(floor);
    path.running_risk = path.running_risk.max(floor);
    for resource in &mut path.resources {
        *resource = resource.max(floor);
    }
    let reference = path.hull(&ValueVector::zero())?;
    let bounds = ContinuationLotBounds {
        maximum_concurrent_lots: concurrent_lots,
        remaining_seconds: time,
        per_second: ValueVector::zero(),
        before_end_jumps: ValueVector::zero(),
        disposal: path,
    };
    Ok(WholePath { end, reference, bounds })
}

/// Structural order and command valuation without execution history.
///
/// The domain is every price of the covered displayed book, from the bid
/// floor to the ask ceiling, together with the working orders' prices:
/// the prices at which a Post, a resting order or either generation of an
/// Amend has a known queue. Any order portfolio inside the funded gross
/// domain is covered, independent of the inventory at this cut, so the
/// order capacity is the whole gross domain. The Trader kernel values
/// resting orders and settled command outcomes by event-by-event
/// propagation through the review. The worst-case whole-path bound over
/// those prices and that capacity is kept for the inventory reference
/// domain and for an unresolved command result only. Clearance time is
/// the authorized disposal window before the next excluded Funding,
/// requests the authorized request rate over it, and Mark variation the
/// Official Mark QR rate integrated over the path.
pub(super) fn structural_evidence(
    state: &State, model: &Model, through: &Watermark, funding: &HorizonFundingEvidence,
    rows: &[TerminalExitRow], mandate: &OperatingAuthorization, mark_variation: Option<f64>,
) -> Result<OrderContinuationEvidence> {
    let now = state.clock_ns;
    let rate = mark_variation.filter(|rate| rate.is_finite() && *rate >= 0.0)
        .ok_or("structural clearance lacks an Official Mark variation rate")?;
    let (_, gross) = state.funded_continuation_domain(now, model.support.maximum_inventory_lots)?;
    let contract = &state.config.contract;
    let units = contract.units();
    if units.lot <= 0 || units.tick <= 0 {
        return Err("structural clearance lacks positive contract units".into());
    }
    let end = funding.operating_end_ns;
    let last = state.config.mandate.disposal_cutoff_ns
        .ok_or("structural clearance lacks a disposal cutoff")?
        .min(funding.first_excluded_earliest_ns.saturating_sub(1));
    let maximum_duration = last.checked_sub(end).filter(|duration| *duration > 0)
        .ok_or("structural clearance has no disposal window before the next excluded Funding")?;
    let path_seconds = (last.saturating_sub(now)) as f64 / 1e9;
    let maximum_requests = mandate.request_rate_limit * path_seconds;
    // whole_path_bounds takes the path's accumulated Mark variation
    // (ticks²), not a rate: integrate the
    // local rate over the whole path to disposal. The local rate is an
    // estimate, not a pathwise bound.
    let variation = rate * path_seconds;
    let capacity = i64::from(gross);
    if capacity <= 0 {
        return Err("structural clearance has no funded order capacity".into());
    }
    let coverage = state.book.coverage.as_ref().filter(|_| state.book.invalid.is_none())
        .ok_or("structural clearance lacks a covered order book")?;
    let floor = coverage.bid_floor.div_euclid(units.tick)
        + i64::from(coverage.bid_floor.rem_euclid(units.tick) != 0);
    let ceiling = coverage.ask_ceiling.div_euclid(units.tick);
    let (minimum_price_ticks, maximum_price_ticks) = state.execution.orders.values()
        .filter(|order| order.remaining_lots > 0)
        .fold((floor.max(1), ceiling), |(low, high), order| {
            (low.min(order.price_ticks), high.max(order.price_ticks))
        });
    if minimum_price_ticks > maximum_price_ticks {
        return Err("structural clearance has an empty covered price domain".into());
    }
    let WholePath { end, reference, bounds } = whole_path_bounds(
        state, model, funding, rows, now, gross, capacity, maximum_duration, maximum_requests,
        variation, [minimum_price_ticks, maximum_price_ticks].into_iter(),
        Some(gross),
    )?;
    let structural_orders = mm_core::control::snapshot::StructuralOrderDomain {
        minimum_price_ticks, maximum_price_ticks,
    };
    {
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if now.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) > 60_000_000_000 {
            LAST.store(now, std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "structural envelope: prices {}..={} ticks gross {} capacity {} duration {:.0}s requests {:.1} variation {:.3e} reference {:?}",
                minimum_price_ticks, maximum_price_ticks, gross, capacity, maximum_duration as f64 / 1e9,
                maximum_requests, variation, reference,
            );
        }
    }
    Ok(OrderContinuationEvidence {
        through: through.clone(),
        model_sha256: model.sha256()?,
        authorization_sha256: fingerprint(&state.config.mandate)?,
        valuation_cut_sha256: state.working_transition_cut()?,
        joint_path_law_sha256: fingerprint(&(
            "structural-order-domain-v1", through, &structural_orders, funding, rows, &bounds,
        ))?,
        operating_end_ns: end,
        valid_until_ns: end,
        maximum_gross_lots: gross,
        maximum_order_portfolio_lots: gross,
        structural_orders,
        inventory_reference: reference,
        uncovered_command: bounds,
    })
}

