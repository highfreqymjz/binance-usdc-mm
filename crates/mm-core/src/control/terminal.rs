//! Protective reduction at a confirmed position (final design §5.2): the
//! authorized disposal's Reduce, shared by Core and the disposal policy of
//! the value release, and the identity of one booked Regular Funding
//! settlement. The terminal value G itself is solved on the one joint
//! generator by the release (`release.rs`); no separate terminal path
//! evaluator exists.
use crate::{contracts::Contract, joint::control::Action};
use serde::Serialize;

/// Covered canonical depth at a protective decision, on the reducing side.
/// Its touch can differ from the economic BookTicker BBO.
#[derive(Debug, Clone, Copy, Serialize)]
pub enum ReduceTouch {
    UnusableBook,
    EmptySide,
    PriceAtoms(i64),
}

/// The protective action at a confirmed available position, shared by Core
/// and the disposal policy.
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

/// A settlement credited once, in its native identity and decision-clock support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct BookedFunding {
    pub settlement_ms: u64,
    pub time_support_ns: [u64; 2],
}
