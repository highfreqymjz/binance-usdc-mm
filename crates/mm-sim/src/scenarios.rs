//! The scenario matrix. Each scenario is a different probability law (its own
//! process parameters or process family) or a different delivery law (its
//! own fault windows); tests check that the statistics each one is meant to
//! move actually differ from the normal scenario.
//!
//! Infrastructure faults of the trading kernel itself (WAL write failure,
//! CPU saturation, REST rate limits, deadman renewal) are not simulated
//! here; they belong to the kernel and connector tests.

use crate::{
    SimTime,
    book::CancelLaw,
    delivery::{Fault, FaultWindow, Latency, NetworkConfig},
    process::{adversarial::AdversarialSpec, qr_hawkes::QrHawkesSpec},
    runner::{FundingEvent, PathSpec, ProcessSpec},
    venue::VenueConfig,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    pub id: String,
    pub description: String,
    pub path: PathSpec,
    /// Largest acceptable loss on any path, money atoms.
    pub max_path_loss_atoms: Option<i128>,
}

const S: u64 = crate::NANOS_PER_SECOND;
const MS: u64 = 1_000_000;

pub fn base_venue() -> VenueConfig {
    VenueConfig {
        reference: 100_000,
        best_bid: 99_999,
        best_ask: 100_001,
        levels: 6,
        lots_per_level: 20,
        window: 12,
        cancel_law: CancelLaw::Uniform,
    }
}

pub fn base_network() -> NetworkConfig {
    NetworkConfig {
        public: Latency {
            fixed_ns: 3 * MS,
            jitter_mean_ns: MS,
        },
        private: Latency {
            fixed_ns: 3 * MS,
            jitter_mean_ns: MS,
        },
        request: Latency {
            fixed_ns: 4 * MS,
            jitter_mean_ns: 2 * MS,
        },
        faults: Vec::new(),
    }
}

/// A path spec with the standard timing: 5 s warmup, `seconds` of session,
/// 100 ms reviews and 100 ms book batches of 10 levels.
pub fn timing(process: ProcessSpec, seconds: u64) -> PathSpec {
    PathSpec {
        process,
        venue: base_venue(),
        network: base_network(),
        warmup_ns: 5 * S,
        duration_ns: seconds * S,
        review_interval_ns: 100 * MS,
        book_interval_ns: 100 * MS,
        book_levels: 10,
        funding: Vec::new(),
    }
}

fn g1(spec: QrHawkesSpec, seconds: u64) -> PathSpec {
    timing(ProcessSpec::ModelConsistent(spec), seconds)
}

/// Inventory limit of the simulated baseline makers, lots.
pub const BASELINE_MAX_LOTS: i64 = 5;

/// Largest acceptable loss on any one path: 1% of the baselines' largest
/// inventory notional at the start price (5 lots at 100_000 ticks, 5 USDC),
/// so 0.05 USDC. A risk budget the verdict checks, not a calibrated number.
pub fn path_loss_limit_atoms() -> i128 {
    crate::accounting::ContractSpec::usdc_linear()
        .notional(base_venue().reference, BASELINE_MAX_LOTS)
        .expect("fixed contract and start price")
        / 100
}

fn scenario(id: &str, description: &str, path: PathSpec) -> Scenario {
    Scenario {
        id: id.into(),
        description: description.into(),
        path,
        max_path_loss_atoms: Some(path_loss_limit_atoms()),
    }
}

/// Cancellation-law sensitivity pairs `(base, tail variant)`. External
/// cancellations are uniform over a level's external lots in every other
/// scenario (G1's law has zero age and rank odds), which advances an own
/// quote's queue position as often as a lot ahead of it is drawn; real
/// cancellations concentrate at the back of the queue. Each tail variant
/// is its base with cancellations taken from the back (lots behind own
/// orders first), the pessimistic end, so the pair brackets the effect of
/// the queue assumption on the same market seeds.
pub const CANCEL_LAW_PAIRS: [(&str, &str); 3] = [
    ("normal", "normal_tail_cancels"),
    ("liquidity_drought", "liquidity_drought_tail_cancels"),
    ("adversarial", "adversarial_tail_cancels"),
];

/// The matrix with sessions of `seconds`.
pub fn matrix(seconds: u64) -> Vec<Scenario> {
    let mut m = base_matrix(seconds);
    for (base, tail) in CANCEL_LAW_PAIRS {
        let b = m
            .iter()
            .find(|s| s.id == base)
            .expect("cancel-law pair names a base scenario")
            .clone();
        let mut path = b.path.clone();
        path.venue.cancel_law = CancelLaw::Tail;
        m.push(Scenario {
            id: tail.into(),
            description: format!(
                "{}; external cancellations from the back of the queue (pessimistic end)",
                b.description
            ),
            path,
            max_path_loss_atoms: b.max_path_loss_atoms,
        });
    }
    m
}

fn base_matrix(seconds: u64) -> Vec<Scenario> {
    let d = QrHawkesSpec::default();
    let mid = 5 * S + seconds * S / 2;
    let window = |fault| FaultWindow {
        start: SimTime(mid - seconds * S / 6),
        end: SimTime(mid + seconds * S / 6),
        fault,
    };
    let with_fault = |fault| {
        let mut p = g1(d.clone(), seconds);
        p.network.faults.push(window(fault));
        p
    };
    let mut funding = g1(d.clone(), seconds);
    funding.funding.push(FundingEvent {
        at: SimTime(mid),
        rate_millibp: 1_000,
    });
    vec![
        scenario(
            "normal",
            "G1 symmetric flow, one-tick spreads",
            g1(d.clone(), seconds),
        ),
        scenario(
            "rally",
            "G1 reference trending up; the book follows by depletion",
            g1(
                QrHawkesSpec {
                    reference_up_bias: 2.5,
                    ..d.clone()
                },
                seconds,
            ),
        ),
        scenario(
            "decline",
            "G1 reference trending down",
            g1(
                QrHawkesSpec {
                    reference_up_bias: -2.5,
                    ..d.clone()
                },
                seconds,
            ),
        ),
        scenario(
            "high_volatility",
            "G1 faster reference moves, more and more clustered market orders",
            g1(
                QrHawkesSpec {
                    reference_rate: 1.5,
                    market_order_rate: 3.0,
                    self_excitation: 0.6,
                    ..d.clone()
                },
                seconds,
            ),
        ),
        scenario(
            "order_flow_imbalance",
            "G1 buy market orders outnumber sells at the same reference",
            g1(
                QrHawkesSpec {
                    market_buy_bias: 1.5,
                    ..d.clone()
                },
                seconds,
            ),
        ),
        scenario(
            "liquidity_drought",
            "G1 fewer adds and more cancellations: thin book",
            g1(
                QrHawkesSpec {
                    add_cap: 15.0,
                    remove_intercept: -5.0,
                    ..d.clone()
                },
                seconds,
            ),
        ),
        scenario(
            "funding_window",
            "G1 normal flow with a 1 bp funding settlement mid-session",
            funding,
        ),
        scenario(
            "mark_divergence",
            "G1 official mark premium drifts away from the book",
            g1(
                QrHawkesSpec {
                    mark_rate: 1.0,
                    mark_up_bias: 3.0,
                    ..d.clone()
                },
                seconds,
            ),
        ),
        scenario(
            "adversarial",
            "G3 regime switching, fundamental jumps and sniping of the stale touch",
            timing(
                ProcessSpec::Adversarial(AdversarialSpec::default()),
                seconds,
            ),
        ),
        scenario(
            "adversarial_trend",
            "G3 with mostly upward, more frequent jumps",
            timing(
                ProcessSpec::Adversarial(AdversarialSpec {
                    up_probability: 0.8,
                    jump_rate: [0.4, 1.0],
                    ..AdversarialSpec::default()
                }),
                seconds,
            ),
        ),
        scenario(
            "latency_spike",
            "normal market; every path 150 ms slower for the middle third",
            with_fault(Fault::ExtraLatency { ns: 150 * MS }),
        ),
        scenario(
            "outage",
            "normal market; disconnected for the middle third",
            with_fault(Fault::Outage),
        ),
        scenario(
            "public_loss",
            "normal market; 30% of public messages lost in the middle third",
            with_fault(Fault::PublicLoss { probability: 0.3 }),
        ),
        scenario(
            "reorder",
            "normal market; out-of-order delivery in the middle third",
            with_fault(Fault::Reorder {
                extra_jitter_mean_ns: 20 * MS,
            }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        runner::{AccountSpec, PathOutcome, run_path, stream_seed},
        strategy::{Maker, NoTrade, Strategy},
    };

    fn account() -> AccountSpec {
        AccountSpec {
            contract: crate::accounting::ContractSpec::usdc_linear(),
            fees: crate::accounting::FeeRates::binance_usdc_perpetual(4_000),
            start_cash_atoms: 0,
            operating_cost_atoms_per_second: 0,
        }
    }

    fn runs(s: &Scenario, paths: u64, maker: bool) -> Vec<PathOutcome> {
        (0..paths)
            .map(|p| {
                let mut st: Box<dyn Strategy> = if maker {
                    Box::new(Maker::fixed_spread(1, 5))
                } else {
                    Box::new(NoTrade)
                };
                run_path(
                    &s.path,
                    &account(),
                    st.as_mut(),
                    stream_seed(1, &s.id, p, "market"),
                    stream_seed(1, &s.id, p, "network"),
                )
                .unwrap()
            })
            .collect()
    }

    fn mean(xs: impl Iterator<Item = f64>) -> f64 {
        let v: Vec<f64> = xs.collect();
        v.iter().sum::<f64>() / v.len() as f64
    }

    #[test]
    fn every_scenario_is_a_distinct_configuration() {
        let m = matrix(20);
        for (i, a) in m.iter().enumerate() {
            for b in &m[i + 1..] {
                assert_ne!(a.id, b.id);
                assert_ne!(a.path, b.path, "{} and {} are the same law", a.id, b.id);
            }
        }
    }

    /// Each market scenario moves the statistic it is named for.
    #[test]
    fn scenario_statistics_differ_from_normal() {
        let m = matrix(20);
        let get = |id: &str| m.iter().find(|s| s.id == id).unwrap();
        let n = 6;
        let normal = runs(get("normal"), n, false);
        let drift = |o: &[PathOutcome]| {
            mean(
                o.iter()
                    .map(|x| (x.market.end_mid_twice - x.market.start_mid_twice) as f64 / 2.0),
            )
        };
        let var = |o: &[PathOutcome]| mean(o.iter().map(|x| x.market.realized_variance));
        let depth = |o: &[PathOutcome]| mean(o.iter().map(|x| x.market.mean_depth));
        let buy_share =
            |o: &[PathOutcome]| {
                mean(o.iter().map(|x| {
                    x.market.buy_aggressor_lots as f64 / x.market.traded_lots.max(1) as f64
                }))
            };
        let gap = |o: &[PathOutcome]| mean(o.iter().map(|x| x.market.mean_abs_mark_gap));

        let rally = runs(get("rally"), n, false);
        let decline = runs(get("decline"), n, false);
        assert!(
            drift(&rally) > drift(&normal) + 6.0,
            "{} {}",
            drift(&rally),
            drift(&normal)
        );
        assert!(
            drift(&decline) < drift(&normal) - 6.0,
            "{} {}",
            drift(&decline),
            drift(&normal)
        );
        assert!(var(&runs(get("high_volatility"), n, false)) > 1.5 * var(&normal));
        assert!(buy_share(&runs(get("order_flow_imbalance"), n, false)) > buy_share(&normal) + 0.1);
        assert!(depth(&runs(get("liquidity_drought"), n, false)) < 0.8 * depth(&normal));
        assert!(gap(&runs(get("mark_divergence"), n, false)) > gap(&normal) + 5.0);
        let adv = runs(get("adversarial_trend"), n, false);
        assert!(drift(&adv) > drift(&normal) + 5.0);
        // G3 without trend: snipes of the stale touch and the stressed
        // regime widen the spread and raise the traded volume (measured:
        // 1.64 vs 1.11 ticks, 683 vs 320 lots per 20 s); the drift stays
        // small next to the trending variant.
        let g3 = runs(get("adversarial"), n, false);
        let traded = |o: &[PathOutcome]| mean(o.iter().map(|x| x.market.traded_lots as f64));
        let spread = |o: &[PathOutcome]| mean(o.iter().map(|x| x.market.mean_spread));
        assert!(
            spread(&g3) > spread(&normal) + 0.3,
            "{} {}",
            spread(&g3),
            spread(&normal)
        );
        assert!(
            traded(&g3) > 1.5 * traded(&normal),
            "{} {}",
            traded(&g3),
            traded(&normal)
        );
        assert!(
            drift(&g3).abs() < drift(&adv),
            "{} {}",
            drift(&g3),
            drift(&adv)
        );
    }

    /// Every scenario sets a path loss limit, so the verdict checks it.
    #[test]
    fn every_scenario_checks_a_loss_limit() {
        for s in matrix(20) {
            assert_eq!(
                s.max_path_loss_atoms,
                Some(path_loss_limit_atoms()),
                "{}",
                s.id
            );
        }
        // 1% of 5 lots at the start price of 100_000 ticks (1 USDC a lot).
        assert_eq!(path_loss_limit_atoms(), 50_000);
    }

    /// Largest share of the requested market-order lots that the closed
    /// world may prune (external lots that fell more than `window` ticks
    /// behind the touch) and truncate (lots cut so a side keeps one
    /// external lot), per scenario, over 3 paths x 60 s for no trade and
    /// the fixed-spread maker together. Measured values at the time of
    /// writing are in the comments; the limits leave about 1.5-2x room.
    /// Neither rule is rare in the trend scenarios: there the moving book
    /// leaves a third or more of the flow's size behind the window, and in
    /// G3 the snipes are cut by the keep-a-lot rule.
    fn closed_world_limits(id: &str) -> (f64, f64) {
        let id = id.strip_suffix("_tail_cancels").unwrap_or(id);
        match id {
            // pruned 7%, truncated 0
            "normal" | "funding_window" | "latency_spike" | "outage" | "public_loss"
            | "reorder" => (0.15, 0.01),
            // pruned 28-36%, truncated 0.3%
            "rally" => (0.6, 0.02),
            // pruned 41-46%, truncated 0.7-1.1%
            "decline" => (0.7, 0.03),
            // pruned 5-10%, truncated 0.1-0.2%
            "high_volatility" => (0.2, 0.01),
            // pruned 3-14%, truncated 0.2%
            "order_flow_imbalance" => (0.25, 0.01),
            // pruned 4-7%, truncated 1-2%
            "liquidity_drought" => (0.15, 0.04),
            // pruned 4-12%, truncated 0.1%
            "mark_divergence" => (0.25, 0.01),
            // pruned 2-5%, truncated 2.6-4%
            "adversarial" => (0.1, 0.08),
            // pruned 23%, truncated 12-18%
            "adversarial_trend" => (0.4, 0.3),
            other => panic!("no closed-world limits for scenario {other}"),
        }
    }

    /// Where the venue applies closed-world rules the generating law does
    /// not define, the amounts are reported per scenario and bounded by
    /// that scenario's own limit; crossing adds stay under 1% of the market
    /// flow and no market-order lot goes unfilled (the keep-a-lot rule cuts
    /// a market order before it could exhaust a side).
    #[test]
    fn closed_world_rules_stay_within_per_scenario_limits() {
        for s in matrix(60) {
            let mut total = crate::venue::Diagnostics::default();
            for maker in [false, true] {
                for o in runs(&s, 3, maker) {
                    total.add(&o.diagnostics);
                }
            }
            let base = total.market_order_lots as f64;
            assert!(base > 1_000.0, "{}: {total:?}", s.id);
            let (pruned, truncated) = closed_world_limits(&s.id);
            let share = |x: i64| x as f64 / base;
            assert!(
                share(total.pruned_external_lots) < pruned,
                "{}: {total:?}",
                s.id
            );
            assert!(
                share(total.truncated_lots) < truncated,
                "{}: {total:?}",
                s.id
            );
            assert!(
                (total.crossing_external_limits as f64) < 0.01 * base,
                "{}: {total:?}",
                s.id
            );
            assert_eq!(total.unfilled_market_lots, 0, "{}: {total:?}", s.id);
        }
    }

    /// The cancellation-law sensitivity pairs: each tail variant is its
    /// base scenario with external cancellations taken from the back of
    /// the queue, and nothing else differs; on the same seeds the law
    /// changes the makers' outcomes. The effect on P&L is not monotone
    /// (measured over 20 paths x 60 s, fixed spread: normal 1424 vs 1257
    /// fills, adversarial net -0.030 vs -0.022 USDC in total), so the pair
    /// is a sensitivity range, not a bound.
    #[test]
    fn tail_cancellation_variants_change_only_the_queue_law() {
        let m = matrix(20);
        let get = |id: &str| m.iter().find(|s| s.id == id).unwrap();
        for (base, tail) in CANCEL_LAW_PAIRS {
            let (b, t) = (get(base), get(tail));
            assert_eq!(b.path.venue.cancel_law, CancelLaw::Uniform);
            assert_eq!(t.path.venue.cancel_law, CancelLaw::Tail);
            let mut same = t.path.clone();
            same.venue.cancel_law = CancelLaw::Uniform;
            assert_eq!(same, b.path, "{tail} differs from {base} beyond the law");
            assert_eq!(t.max_path_loss_atoms, b.max_path_loss_atoms);
            let outcomes = |s: &Scenario| -> Vec<(i64, i128)> {
                (0..4)
                    .map(|p| {
                        let o = run_path(
                            &s.path,
                            &account(),
                            &mut Maker::fixed_spread(1, 5),
                            stream_seed(1, base, p, "market"),
                            stream_seed(1, base, p, "network"),
                        )
                        .unwrap();
                        (o.filled_lots, o.wealth.net)
                    })
                    .collect()
            };
            assert_ne!(outcomes(b), outcomes(t), "{base}: the law changed nothing");
        }
    }

    /// Fault scenarios change delivery, and through it what a maker sees.
    #[test]
    fn fault_scenarios_change_delivery() {
        let m = matrix(20);
        let get = |id: &str| m.iter().find(|s| s.id == id).unwrap();
        let normal = runs(get("normal"), 3, true);
        let age = |o: &[PathOutcome]| mean(o.iter().map(|x| x.mean_book_age_ns.unwrap()));
        assert!(age(&runs(get("latency_spike"), 3, true)) > age(&normal) + 10e6);
        assert!(
            runs(get("outage"), 3, true)
                .iter()
                .all(|o| o.network.held_by_outage > 0 && o.network.lost > 0)
        );
        assert!(
            runs(get("public_loss"), 3, true)
                .iter()
                .all(|o| o.network.lost > 0)
        );
        assert!(
            runs(get("reorder"), 3, true)
                .iter()
                .all(|o| o.network.overtakes > 0)
        );
        assert!(normal.iter().all(|o| o.network.lost == 0));
        // Funding settles cash for whoever holds a position then.
        let f = runs(get("funding_window"), 6, true);
        assert!(f.iter().any(|o| o.wealth.funding != 0));
    }
}
