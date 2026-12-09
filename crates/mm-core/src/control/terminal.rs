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

#[cfg(test)]
mod tests {
    //! #410 counterexamples on the production terminal primitives
    //! (`release.rs`): ordinary Funding across T/T_g counted once, settled
    //! remainder zero and unsettled remainder not zero, and pending or
    //! overlapping obligations kept by the disposal policy.
    use crate::control::{
        interval::Interval,
        kernel::{
            generator::{JointRows, Observable, ReactivePolicy, RowStatus, tests::base},
            joint_fill::{Change, CommandKind, DeferredCommand, Order, PendingCommand, tests::test_contract},
        },
        release::{DisposalPolicy, funding_jump, settle_until_flat},
        reward::{OperatingConstraints, ValueVector},
    };
    use crate::joint::control::OrderKey;

    fn unweighted() -> OperatingConstraints {
        OperatingConstraints { running_risk: 0.0, resources: vec![0.0, 0.0] }
    }

    /// Disposal rows: row 0 settled (flat, no duty), row 1 holding two lots
    /// that settles at rate 2 paying −3/s (fees, risk and requests of the
    /// authorized disposal).
    fn disposal_rows() -> JointRows {
        JointRows {
            row_start: vec![0, 0, 1], column: vec![0], rate: vec![2.0], diagonal: vec![0.0, -2.0],
            reward: vec![Interval::point(0.0), Interval::point(-3.0)],
            components: vec![ValueVector::zero(), ValueVector::zero()],
            tilt: None, status: vec![RowStatus::Built, RowStatus::Built],
        }
    }

    /// An ordinary settlement t_f in (T, T_g]: V(t_f⁻) = −u q M f + V(t_f⁺)
    /// with each row its own successor, so the cash enters exactly once and
    /// no state is cleared. Flat: no cash and G = 0 (nothing left after
    /// booked wealth). Two lots at M = 100, f = 1 bp: −2.00 × 10⁻⁴ = −0.0002,
    /// and the unsettled remainder G₁ = −3/2 is not replaced by zero. A held
    /// point without a Mark has no value (Unknown), never zero cash.
    #[test]
    fn ordinary_funding_between_t_and_t_g_is_counted_once_on_the_terminal_value() {
        let contract = test_contract();
        let flat = base();
        let mut held = base();
        held.core.inventory = 2;
        let mut unmarked = held.clone();
        unmarked.core.official_mark_exact_atoms = None;
        let rate = Interval::point(1e-4);
        let (cash, successors) = funding_jump(
            &[vec![(flat, 1.0)], vec![(held, 1.0)], vec![(unmarked, 1.0)]], &contract, rate, &unweighted(),
        ).unwrap();
        assert_eq!(cash[0], Interval::point(0.0));
        assert!((cash[1].lower + 0.0002).abs() < 1e-12 && (cash[1].upper + 0.0002).abs() < 1e-12, "{:?}", cash[1]);
        assert!(cash[2].lower.is_infinite() && cash[2].upper.is_infinite());
        assert_eq!(successors, vec![vec![(0, 1.0)], vec![(1, 1.0)], vec![(2, 1.0)]]);

        let g = settle_until_flat(&disposal_rows(), &[true, false], 1e-9, None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(g.values[0], 0.0);
        assert!((g.values[1] + 1.5).abs() <= g.span_error);
        let before_settlement = [cash[0].lower + g.values[0], cash[1].lower + g.values[1]];
        assert_eq!(before_settlement[0], 0.0);
        assert!((before_settlement[1] + 1.5002).abs() <= g.span_error + 1e-12);
        // A short position receives the same settlement.
        let mut short = base();
        short.core.inventory = -2;
        let (cash, _) = funding_jump(&[vec![(short, 1.0)]], &contract, rate, &unweighted()).unwrap();
        assert!((cash[0].lower - 0.0002).abs() < 1e-12);
    }

    /// Pending and overlapping obligations survive T: a working order whose
    /// Cancel is in flight gets no second Cancel, no Reduce is sent while an
    /// order or command can still execute on either side, and a held
    /// ordinary intent is abandoned rather than sent.
    #[test]
    fn disposal_keeps_pending_and_overlapping_obligations() {
        let order = Order { key: OrderKey { id: 4, generation: 2 }, price_ticks: 100, ahead: 0, remaining: 1 };
        let cancel = PendingCommand { id: 9, kind: CommandKind::Cancel, key: order.key, replacement: None };
        let observed = |inventory, orders, in_flight, waiting| Observable {
            condition: 0, inventory, economic_bbo_atoms: Some([100, 101]), touch_lots: [None; 2],
            own_level: [None; 2], official_mark_exact_atoms: None, orders, in_flight, waiting,
        };
        // Cancel in flight on the bid, a fill still possible: wait for it.
        let changes = DisposalPolicy.react(&observed(2, [Some(order), None], [Some(cancel), None], [None; 2])).unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        // The other side's working order is cancelled; still no Reduce.
        let ask = Order { key: OrderKey { id: 5, generation: 1 }, price_ticks: 101, ..order };
        let changes = DisposalPolicy.react(&observed(2, [Some(order), Some(ask)], [Some(cancel), None], [None; 2])).unwrap();
        assert!(matches!(changes.as_slice(), [Change::Send { side: 1, command }]
            if command.kind == CommandKind::Cancel && command.key == ask.key));
        // A held ordinary intent cannot become a venue order after T.
        let post = PendingCommand { id: 11, kind: CommandKind::Post, key: OrderKey { id: 6, generation: 1 }, replacement: None };
        let waiting = DeferredCommand { command: post, after_ack: [9, 0, 0] };
        let changes = DisposalPolicy.react(&observed(2, [Some(order), None], [Some(cancel), None], [Some(waiting), None])).unwrap();
        assert!(matches!(changes.as_slice(), [Change::Abandon { side: 0, command: 11 }]));
    }
}
