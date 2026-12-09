//! The shared joint economic kernel: the sparse generator and rewards
//! (`generator`), the conditional joint-fill transitions (`joint_fill`),
//! command phase laws (`phases`) and the production event law
//! (`market_events`).
pub(crate) mod joint_fill;
pub(crate) mod generator;
pub(crate) mod phases;
pub(crate) mod market_events;

/// A real Core cut for end-to-end tests of the decision path: the frozen
/// market and execution laws, an account cut and its control inputs.
#[cfg(test)]
pub(crate) mod end_to_end_tests {
    use super::super::interval::Interval;
    
    
    
    

    pub(crate) const NOW: u64 = 1_000_000_000_000;
    const OPERATING_END: u64 = NOW + 10_000_000_000;








    fn touch() -> super::super::market::Touch {
        super::super::market::Touch {
            bid_ticks: 100, ask_ticks: 102, depth_lots: [5, 5], next_gap_ticks: [1, 1], next_depth_lots: [5, 5],
            mark_ticks: Interval::point(101.0), mark_floor_ticks: 101, margin_mark_atoms: 101,
        }
    }


    pub(crate) struct Facts {
        pub(crate) contract: crate::contracts::Contract,
        pub(crate) mark: crate::facts::OfficialMark,
        pub(crate) book: crate::facts::Book,
        pub(crate) ticker: crate::facts::Ticker,
    }

    pub(crate) fn facts(own_at_touch: [i64; 2]) -> Facts {
        let mut contract = super::joint_fill::tests::test_contract();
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
            book,
            ticker: crate::facts::Ticker {
                bid: 100, bid_quantity: 5 + own_at_touch[0], ask: 102, ask_quantity: 5 + own_at_touch[1], receive_ns: NOW,
            },
        }
    }

    pub(crate) fn cut<'a>(
        facts: &'a Facts,
        inventory: i64,
        orders: Vec<super::super::execution::OrderBelief>,
        pending: Vec<super::super::select::PendingCommand>,
    ) -> super::super::select::ControlInputs<'a> {
        super::super::select::ControlInputs {
            now_ns: NOW,
            official_mark: &facts.mark,
            mark_domain_ticks: Interval::new(96.0, 106.0).unwrap(),
            inventory_lots: inventory,
            touch: touch(),
            economic_bbo: Some(&facts.ticker),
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
            bid_lots: Some(10),
            ask_lots: Some(10),
            amend_allowed: true,
            cancel_allowed: true,
            money_per_lot_tick: 0.01,
            request_headroom: 10,
            request_windows: Err("no request windows in the test cut".into()),
            funding_review_limit_ns: OPERATING_END,
            funding_time_support_ns: [OPERATING_END + 1, OPERATING_END + 2],
            seconds_to_expiry: 1.0e6,
            next_order_id: 10,
            next_command_id: 10,
        }
    }
}
