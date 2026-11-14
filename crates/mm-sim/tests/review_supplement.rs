//! Supplementary review checks. Each test here fails under a mutation that
//! the rest of the suite let through:
//! - the closed-world counters (`pruned_external_lots`, `truncated_lots`)
//!   were only bounded from above, so counters that never count passed;
//! - the aggressor side of delivered public trades was never asserted, so
//!   publishing the maker side instead passed.

use mm_core::joint::numeric::Random;
use mm_sim::{
    SimTime,
    accounting::{ContractSpec, FeeRates},
    book::Side,
    runner::{AccountSpec, run_path, stream_seed},
    scenarios::matrix,
    strategy::{Intent, NoTrade, Observed, Strategy},
    venue::{Exogenous, Venue, VenueConfig},
};
use std::collections::BTreeSet;

fn account() -> AccountSpec {
    AccountSpec {
        contract: ContractSpec::usdc_linear(),
        fees: FeeRates::binance_usdc_perpetual(4_000),
        start_cash_atoms: 0,
        operating_cost_atoms_per_second: 0,
    }
}

/// Exact counts on a book small enough to do by hand: 6 levels x 20 lots a
/// side, window 6.
///
/// A market buy of 500 lots may take 119 (the side keeps one external lot):
/// 381 lots are truncated, none is unfilled, and the 500 requested lots are
/// the base. The ask side is then one lot at 100_006. An external bid at
/// 100_005 becomes the best bid, so bids below 100_005 - 6 = 99_999 are
/// outside the window: the five levels 99_998..99_994, 100 lots, are pruned.
#[test]
fn closed_world_counters_count_exactly() {
    let mut v = Venue::new(&VenueConfig {
        reference: 100_000,
        best_bid: 99_999,
        best_ask: 100_001,
        levels: 6,
        lots_per_level: 20,
        window: 6,
        cancel_law: mm_sim::book::CancelLaw::Uniform,
    })
    .unwrap();
    let mut rng = Random::new(1);
    let a = v
        .apply(
            SimTime(1),
            Exogenous::Market {
                side: Side::Bid,
                quantity: 500,
            },
            &mut rng,
        )
        .unwrap();
    assert_eq!(a.fills.iter().map(|f| f.quantity).sum::<i64>(), 119);
    assert_eq!(v.diagnostics.market_order_lots, 500);
    assert_eq!(v.diagnostics.truncated_lots, 381);
    assert_eq!(v.diagnostics.unfilled_market_lots, 0);
    assert_eq!(v.diagnostics.pruned_external_lots, 0);
    assert_eq!(v.book.touch().unwrap(), (99_999, 100_006));
    v.apply(
        SimTime(2),
        Exogenous::Limit {
            side: Side::Bid,
            price: 100_005,
            quantity: 1,
        },
        &mut rng,
    )
    .unwrap();
    assert_eq!(v.diagnostics.pruned_external_lots, 100);
    assert_eq!(v.diagnostics.crossing_external_limits, 0);
    assert_eq!(v.side_depth(Side::Bid).unwrap(), 21);
}

/// The counters are alive on real paths: where the documentation says the
/// rules are not rare, they must show up (rally: pruned 28-36% of the
/// market-order lots; adversarial_trend: truncated 12-18%).
#[test]
fn closed_world_counters_are_nonzero_where_the_rules_bite() {
    let m = matrix(60);
    let total = |id: &str| {
        let s = m.iter().find(|s| s.id == id).unwrap();
        let mut d = mm_sim::venue::Diagnostics::default();
        for p in 0..2 {
            let o = run_path(
                &s.path,
                &account(),
                &mut NoTrade,
                stream_seed(1, &s.id, p, "market"),
                stream_seed(1, &s.id, p, "network"),
            )
            .unwrap();
            d.add(&o.diagnostics).unwrap();
        }
        d
    };
    let rally = total("rally");
    assert!(
        rally.pruned_external_lots as f64 > 0.1 * rally.market_order_lots as f64,
        "{rally:?}"
    );
    let trend = total("adversarial_trend");
    assert!(
        trend.truncated_lots as f64 > 0.04 * trend.market_order_lots as f64,
        "{trend:?}"
    );
}

/// Records every delivered public trade once.
#[derive(Default)]
struct TradeTape {
    seen: BTreeSet<(SimTime, Side, i64, i64)>,
}

impl Strategy for TradeTape {
    fn name(&self) -> &'static str {
        "trade tape"
    }
    fn review(&mut self, o: &Observed) -> mm_core::Result<Vec<Intent>> {
        self.seen.extend(o.trades.iter().copied());
        Ok(Vec::new())
    }
}

/// Delivered public trades carry the aggressor's side (buy aggressor = Bid),
/// the production convention. In the order-flow-imbalance scenario buys
/// outnumber sells, so the delivered tape must be mostly buys and agree with
/// the true aggressor share; a tape that carried the maker side would show
/// the mirror image.
#[test]
fn delivered_trades_carry_the_aggressor_side() {
    let s = matrix(60)
        .into_iter()
        .find(|s| s.id == "order_flow_imbalance")
        .unwrap();
    let (mut buys, mut all, mut true_buys, mut true_all) = (0i64, 0i64, 0i64, 0i64);
    for p in 0..3 {
        let mut tape = TradeTape::default();
        let o = run_path(
            &s.path,
            &account(),
            &mut tape,
            stream_seed(1, &s.id, p, "market"),
            stream_seed(1, &s.id, p, "network"),
        )
        .unwrap();
        for (_, side, _, quantity) in &tape.seen {
            all += quantity;
            if *side == Side::Bid {
                buys += quantity;
            }
        }
        true_buys += o.market.buy_aggressor_lots;
        true_all += o.market.traded_lots;
    }
    assert!(all > 300, "{all} delivered lots");
    let delivered = buys as f64 / all as f64;
    let truth = true_buys as f64 / true_all as f64;
    assert!(truth > 0.55, "true buy share {truth}");
    assert!(
        (delivered - truth).abs() < 0.08,
        "delivered buy share {delivered}, true {truth}"
    );
}
