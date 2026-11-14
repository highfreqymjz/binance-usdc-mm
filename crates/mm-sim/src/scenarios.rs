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
    accounting::{DepthExtrapolation, rate_amount},
    book::CancelLaw,
    delivery::{Fault, FaultWindow, Latency, NetworkConfig},
    process::{adversarial::AdversarialSpec, qr_hawkes::QrHawkesSpec},
    runner::{
        AccountSpec, FundingEvent, PathSpec, ProcessSpec, run_path, run_path_traced, stream_seed,
    },
    stats::{Summary, summarize},
    strategy::NoTrade,
    venue::VenueConfig,
};
use serde::{Deserialize, Serialize};
use trading_types::Result;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    pub id: String,
    pub description: String,
    pub path: PathSpec,
    /// How the largest acceptable loss on any path is set (None: no check).
    pub loss_limit: Option<LossLimit>,
}

/// A path loss limit calibrated to the scenario's own market: the loss of
/// holding `lots` fully against a `quantile` move of the session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LossLimit {
    /// Inventory allowed to be fully adverse, lots.
    pub lots: i64,
    /// Quantile of the session's largest absolute mid excursion.
    pub quantile: f64,
    /// No-trade calibration paths, on seeds of their own.
    pub calibration_paths: u64,
}

/// The resolved limit and what it is made of, money atoms unless named.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LossLimitCalibration {
    pub lots: i64,
    pub quantile: f64,
    pub paths: u64,
    /// The quantile of the largest |mid - start mid| over the session,
    /// whole ticks rounded up.
    pub excursion_ticks: i64,
    /// Half the mean spread, rounded up: crossing to exit.
    pub exit_ticks: i64,
    /// Taker fee on closing `lots` at the start price moved by the
    /// excursion, rounded up.
    pub taker_fee_atoms: i128,
    pub operating_cost_atoms: i128,
    /// lots x (excursion + exit) ticks + taker fee + operating cost.
    pub limit_atoms: i128,
}

/// Resolve a scenario's loss limit: run no trade on `calibration_paths`
/// seeds derived from (seed, scenario, path, "loss-limit ..."), which no
/// experiment path uses, and price the loss of a full adverse inventory
/// over the `quantile` excursion with `account`'s contract and fees.
pub fn calibrate_loss_limit(
    scenario: &Scenario,
    account: &AccountSpec,
    seed: u64,
) -> Result<Option<LossLimitCalibration>> {
    let Some(l) = &scenario.loss_limit else {
        return Ok(None);
    };
    if l.lots <= 0 || l.calibration_paths == 0 || !(0.0..=1.0).contains(&l.quantile) {
        return Err("invalid loss limit".into());
    }
    let mut excursions = Vec::new();
    let mut spread = 0.0;
    for p in 0..l.calibration_paths {
        let o = run_path(
            &scenario.path,
            account,
            &mut NoTrade,
            stream_seed(seed, &scenario.id, p, "loss-limit market"),
            stream_seed(seed, &scenario.id, p, "loss-limit network"),
        )?;
        excursions.push(o.market.max_abs_excursion_twice);
        spread += o.market.mean_spread;
    }
    excursions.sort_unstable();
    let n = excursions.len();
    // The smallest order statistic with at least `quantile` of the sample
    // at or below it.
    let k = ((l.quantile * n as f64).ceil() as usize).clamp(1, n) - 1;
    let excursion_ticks = (excursions[k] + 1) / 2;
    let exit_ticks = (spread / n as f64 / 2.0).ceil() as i64;
    let contract = &account.contract;
    let reference = scenario.path.venue.reference;
    let exit_notional = contract.notional(reference + excursion_ticks, l.lots)?;
    let (fee, residual) = rate_amount(
        exit_notional,
        account.fees.taker_millibp,
        contract.money_decimals,
    )?;
    let taker_fee_atoms = fee + i128::from(residual != 0);
    let operating_cost_atoms = account.operating_cost(scenario.path.duration_ns)?;
    let limit_atoms = contract.notional(excursion_ticks + exit_ticks, l.lots)?
        + taker_fee_atoms
        + operating_cost_atoms;
    Ok(Some(LossLimitCalibration {
        lots: l.lots,
        quantile: l.quantile,
        paths: l.calibration_paths,
        excursion_ticks,
        exit_ticks,
        taker_fee_atoms,
        operating_cost_atoms,
        limit_atoms,
    }))
}

/// Low quantile, across calibration paths, of each path's thinnest
/// external side: the density of the exit extrapolation.
pub const EXIT_DEPTH_QUANTILE: f64 = 0.05;

/// The depth density that values positions beyond the visible external
/// depth, and what it was estimated from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExitDepthCalibration {
    pub paths: u64,
    /// Reviews seen, each giving both sides.
    pub reviews: u64,
    pub quantile: f64,
    /// That quantile of the per-path minima of one side's external lots,
    /// spread over the window's `window + 1` ticks: the density.
    pub extrapolation: DepthExtrapolation,
}

/// Estimate the exit extrapolation of a scenario: run no trade on `paths`
/// seeds derived from (seed, scenario, path, "exit-depth ..."), which no
/// experiment path uses; on each path take the thinnest external side over
/// all reviews (a position becomes unclosable exactly when the book is
/// thin, so a typical book would understate the slippage), and across the
/// paths the smallest order statistic with at least `quantile` of them at
/// or below it. Its density, those lots over the window's `window + 1`
/// ticks, is the depth assumed beyond the window.
pub fn calibrate_exit_depth(
    scenario: &Scenario,
    account: &AccountSpec,
    seed: u64,
    paths: u64,
    quantile: f64,
) -> Result<ExitDepthCalibration> {
    if paths == 0 || !(quantile > 0.0 && quantile <= 1.0) {
        return Err("exit depth calibration needs paths and a quantile in (0, 1]".into());
    }
    let (mut lots, mut reviews) = (Vec::new(), 0u64);
    for p in 0..paths {
        let (_, trace) = run_path_traced(
            &scenario.path,
            account,
            &mut NoTrade,
            stream_seed(seed, &scenario.id, p, "exit-depth market"),
            stream_seed(seed, &scenario.id, p, "exit-depth network"),
        )?;
        reviews += trace.len() as u64;
        let thinnest = trace
            .iter()
            .map(|t| t.bid_external_lots.min(t.ask_external_lots))
            .min()
            .ok_or("exit depth calibration saw no review")?;
        lots.push(thinnest);
    }
    lots.sort_unstable();
    let k = ((quantile * lots.len() as f64).ceil() as usize).clamp(1, lots.len()) - 1;
    let window = scenario.path.venue.window;
    let extrapolation = DepthExtrapolation {
        window,
        // A side always keeps an external lot; never assume less than one.
        lots: lots[k].max(1),
        per_ticks: window + 1,
    };
    extrapolation.validate()?;
    Ok(ExitDepthCalibration {
        paths,
        reviews,
        quantile,
        extrapolation,
    })
}

/// The mid's drift on a scenario's own no-trade paths: one rate per
/// path, so experiment path `p` can be paired with calibration path `p`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriftCalibration {
    /// Per no-trade path: the mid's change from the first review to the
    /// arrival of the exit request, over that time, ticks per second.
    pub rates_ticks_per_second: Vec<f64>,
    /// Their mean, standard error and skewness.
    pub summary: Summary,
}

/// Estimate the drift of a scenario's mid: run no trade on `paths` seeds
/// derived from (seed, scenario, path, "drift ..."), which no experiment
/// path uses, and record each path's mid change from the first review
/// (the warmup end, before any strategy can hold a position) to the
/// arrival of the exit request (where the P&L split stops), per second.
/// With no own orders the touch is the external book, so this is the
/// external mid the split marks against.
pub fn calibrate_drift(
    scenario: &Scenario,
    account: &AccountSpec,
    seed: u64,
    paths: usize,
) -> Result<DriftCalibration> {
    if paths == 0 {
        return Err("drift calibration needs paths".into());
    }
    let mut rates = Vec::with_capacity(paths);
    for p in 0..paths as u64 {
        let o = run_path(
            &scenario.path,
            account,
            &mut NoTrade,
            stream_seed(seed, &scenario.id, p, "drift market"),
            stream_seed(seed, &scenario.id, p, "drift network"),
        )?;
        let span = o
            .exit_started
            .0
            .checked_sub(scenario.path.warmup_ns)
            .filter(|d| *d > 0)
            .ok_or("drift calibration path has no session")?;
        let change = (o.exit_mid_twice - o.market.start_mid_twice) as f64 / 2.0;
        rates.push(change * crate::NANOS_PER_SECOND as f64 / span as f64);
    }
    Ok(DriftCalibration {
        summary: summarize(&rates)?,
        rates_ticks_per_second: rates,
    })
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
        exit_depth: None,
    }
}

fn g1(spec: QrHawkesSpec, seconds: u64) -> PathSpec {
    timing(ProcessSpec::ModelConsistent(spec), seconds)
}

/// Inventory limit of the simulated baseline makers, lots.
pub const BASELINE_MAX_LOTS: i64 = 5;

/// Every scenario's loss limit: the baselines' inventory limit held fully
/// against the 95% quantile of the session's mid excursion, calibrated on
/// 40 no-trade paths. Losses beyond it are not explained by inventory risk
/// the strategy was allowed to take.
pub fn default_loss_limit() -> LossLimit {
    LossLimit {
        lots: BASELINE_MAX_LOTS,
        quantile: 0.95,
        calibration_paths: 40,
    }
}

fn scenario(id: &str, description: &str, path: PathSpec) -> Scenario {
    Scenario {
        id: id.into(),
        description: description.into(),
        path,
        loss_limit: Some(default_loss_limit()),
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
            loss_limit: b.loss_limit.clone(),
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
        runner::PathOutcome,
        strategy::{Maker, Strategy},
    };

    fn account() -> AccountSpec {
        AccountSpec {
            contract: crate::accounting::ContractSpec::usdc_linear(),
            fees: crate::accounting::FeeRates::binance_usdc_perpetual(4_000),
            start_cash_atoms: 0,
            operating_cost_atoms_per_second: 0,
        }
    }

    /// The exit extrapolation's density is a low quantile, across no-trade
    /// calibration paths, of each path's thinnest external side, per tick
    /// of the window: recomputed here from the traced books, and far
    /// thinner than the typical book.
    #[test]
    fn exit_depth_is_a_low_quantile_of_observed_depth() {
        let a = account();
        let s = matrix(10).remove(0);
        let c = calibrate_exit_depth(&s, &a, 3, 4, EXIT_DEPTH_QUANTILE).unwrap();
        let (mut minima, mut all) = (Vec::new(), Vec::new());
        for p in 0..4 {
            let (_, trace) = run_path_traced(
                &s.path,
                &a,
                &mut NoTrade,
                stream_seed(3, &s.id, p, "exit-depth market"),
                stream_seed(3, &s.id, p, "exit-depth network"),
            )
            .unwrap();
            let mut thinnest = i64::MAX;
            for t in &trace {
                // A side always keeps an external lot.
                assert!(t.bid_external_lots >= 1 && t.ask_external_lots >= 1);
                thinnest = thinnest.min(t.bid_external_lots.min(t.ask_external_lots));
                all.extend([t.bid_external_lots, t.ask_external_lots]);
            }
            minima.push(thinnest);
        }
        // 4 paths at the 5% quantile: the thinnest moment of all.
        assert_eq!(c.extrapolation.lots, *minima.iter().min().unwrap());
        assert_eq!(c.reviews, all.len() as u64 / 2);
        all.sort_unstable();
        assert!(c.extrapolation.lots * 2 <= all[all.len() / 20]);
        assert_eq!(c.extrapolation.per_ticks, s.path.venue.window + 1);
        assert_eq!(c.extrapolation.window, s.path.venue.window);
        assert!(calibrate_exit_depth(&s, &a, 3, 0, 0.05).is_err());
        assert!(calibrate_exit_depth(&s, &a, 3, 1, 0.0).is_err());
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

    /// Buys up to the baselines' inventory limit at the observed best bid
    /// and holds it: the loss a full adverse inventory actually reaches.
    struct HoldLong;
    impl Strategy for HoldLong {
        fn name(&self) -> &'static str {
            "hold long"
        }
        fn review(&mut self, o: &crate::strategy::Observed) -> Vec<crate::strategy::Intent> {
            let Some((bid, _)) = o.book.as_ref().and_then(|b| b.touch()) else {
                return Vec::new();
            };
            let open = o.open_lots(crate::book::Side::Bid);
            let mut out = Vec::new();
            for (id, order) in &o.orders {
                if order.state == crate::strategy::OrderState::Live && order.price != bid {
                    out.push(crate::strategy::Intent::Cancel { client_id: *id });
                }
            }
            if o.position + open < BASELINE_MAX_LOTS {
                out.push(crate::strategy::Intent::Post {
                    side: crate::book::Side::Bid,
                    price: bid,
                    lots: 1,
                });
            }
            out
        }
    }

    /// Every scenario sets a path loss limit calibrated to the losses its
    /// own market can produce: the baselines' inventory limit times a high
    /// quantile of the session's mid excursion plus the exit (half the
    /// spread and the taker fee), plus the operating cost. It grows with
    /// the session length, and holding a full long inventory through the
    /// decline reaches a sizeable part of it, so the check can fail.
    #[test]
    fn loss_limits_are_calibrated_to_reachable_losses() {
        let short = matrix(15);
        let long = matrix(60);
        for s in short.iter().chain(&long) {
            assert!(s.loss_limit.is_some(), "{}", s.id);
        }
        let get = |m: &[Scenario], id: &str| m.iter().find(|s| s.id == id).unwrap().clone();
        let a = account();
        let limit = |s: &Scenario| calibrate_loss_limit(s, &a, 1).unwrap().unwrap();
        let (n15, n60) = (limit(&get(&short, "normal")), limit(&get(&long, "normal")));
        assert!(n60.limit_atoms > n15.limit_atoms, "{n15:?} {n60:?}");
        assert!(n60.excursion_ticks > n15.excursion_ticks);
        // Operating cost is part of the net loss and of the limit.
        let costly = AccountSpec {
            operating_cost_atoms_per_second: 100,
            ..account()
        };
        let c = calibrate_loss_limit(&get(&long, "normal"), &costly, 1)
            .unwrap()
            .unwrap();
        assert_eq!(c.limit_atoms - n60.limit_atoms, 6_000);
        let decline = get(&long, "decline");
        let d = limit(&decline);
        let worst_hold_loss = (0..8)
            .map(|p| {
                -run_path(
                    &decline.path,
                    &a,
                    &mut HoldLong,
                    stream_seed(2, "decline", p, "market"),
                    stream_seed(2, "decline", p, "network"),
                )
                .unwrap()
                .wealth
                .net
            })
            .max()
            .unwrap();
        assert!(
            worst_hold_loss * 3 > d.limit_atoms,
            "a full adverse inventory loses {worst_hold_loss}, limit {d:?}"
        );
        assert!(worst_hold_loss > 0);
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
            assert_eq!(t.loss_limit, b.loss_limit);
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
        // Every public message of the outage window is lost; private and
        // request messages are held, and a path has some only if its maker
        // sent a command or was filled inside the window (0 to 2 per path
        // here: the maker re-quotes on public messages, which the outage
        // drops), so the hold is asserted over the paths.
        let outage = runs(get("outage"), 3, true);
        assert!(outage.iter().all(|o| o.network.lost > 0));
        assert!(outage.iter().any(|o| o.network.held_by_outage > 0));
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
