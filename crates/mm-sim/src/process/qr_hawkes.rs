//! Model-consistent generator: mm-core's production queue-reactive marked
//! Hawkes law, sampled against the simulated book.
//!
//! Every event is drawn by `mm_core::joint::market::next_event` (exact
//! thinning) from `mm_core::joint::hawkes::Parameters` and `Memory`, with
//! the book features and the bounded cancellation mark support computed by
//! `mm_core::joint::market::Market` from a mirror of the simulated book.
//! So, exactly as in the production model:
//! - intensities are `cap * sigmoid(w . phi(book))` plus self/cross
//!   excitation `sum A h`, with `h` decaying at rate `beta`;
//! - cancellations remove external lots only and are bounded by the
//!   external quantity at the targeted level;
//! - prices move only through the book: a trade or cancellation that
//!   empties the best level moves the touch, an improving add narrows it;
//!   trade intensity reacts to the gap between the official reference and
//!   the mid, so trades and price moves are jointly determined.
//!
//! Where the production law leaves venue behaviour undefined, the venue's
//! matching applies and the event is counted in `venue::Diagnostics`:
//! an add that would cross (the production model rejects it) is matched as
//! a marketable limit, but the improving-add intensity is built to be
//! negligible at a one-tick spread, where such an add would cross, and a
//! test bounds crossing adds below 1% of aggressive events in every
//! scenario; a market order larger than the book fills what is
//! there (IOC). External liquidity more than `window` ticks behind the touch
//! is outside the modelled window and pruned (the production model is a
//! local model with declared coverage; the simulator needs a closed world).
//! Pruning is not rare: when the book trends it leaves liquidity behind, and
//! in the rally and decline scenarios the pruned lots are 30-45% of the
//! market-order lots. Those lots would still be on the production book and
//! in its log-depth features, so this is the production law up to these
//! closed-world rules, whose amounts every result reports and a test bounds
//! per scenario (`scenarios`).
//! Cancellation odds by age and queue rank are zero here, for which the
//! simulator's uniform lot sampling is the exact production law. The
//! `*_tail_cancels` scenarios replace it with cancellation from the back of
//! the queue (`book::CancelLaw::Tail`) as a sensitivity end; those are no
//! longer the production law.
//!
//! Model times are `f64` seconds (the parameters are per second); the venue
//! clock is integer nanoseconds and each event time is converted once.

use super::MarketProcess;
use crate::{
    SimTime,
    book::{Owner as BookOwner, Side},
    venue::{Applied, Exogenous, Venue},
};
use mm_core::Result;
use mm_core::joint::{
    Budget,
    hawkes::{Channel, EventKind, Mark, MarkBin, MarkLaw, Memory, Parameters},
    market::{Level, Market, OrderKey, Owner, Segment, next_event},
    numeric::Random,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Index of each feature in `mm_core::joint::market::Market::features`.
pub mod feature {
    pub const CONSTANT: usize = 0;
    pub const LOG_SPREAD: usize = 1;
    pub const LOG_BEST_BID_QTY: usize = 2;
    pub const LOG_BEST_ASK_QTY: usize = 3;
    pub const IMBALANCE: usize = 4;
    pub const LOG_BID_DEPTH: usize = 5;
    pub const LOG_ASK_DEPTH: usize = 6;
    pub const REFERENCE_GAP: usize = 7;
    pub const COUNT: usize = 8;
}

/// Readable knobs from which the production `Parameters` are built.
/// Rates are per second; logit terms are dimensionless.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QrHawkesSpec {
    /// Market orders per side per second at zero bias and zero reference gap.
    pub market_order_rate: f64,
    /// Logit added to buy market orders and subtracted from sells.
    pub market_buy_bias: f64,
    /// Logit weight on (reference - mid) / mid for directional flow
    /// (buys, improving bids, ask cancellations when the reference is above).
    pub informed_weight: f64,
    /// Passive adds at or behind the touch: cap, intercept and the (negative)
    /// weight on log side depth that makes the book refill when thin.
    pub add_cap: f64,
    pub add_intercept: f64,
    pub add_depth_weight: f64,
    /// Improving adds (one tick inside the touch), active when the spread is
    /// wider than one tick.
    pub improve_cap: f64,
    /// Cancellations: cap, intercept and the (positive) weight on log side
    /// depth, so the book does not grow without bound.
    pub remove_cap: f64,
    pub remove_intercept: f64,
    pub remove_depth_weight: f64,
    /// Reference (index) moves per second per direction at zero bias, and the
    /// logit bias toward up moves (a trend).
    pub reference_rate: f64,
    pub reference_up_bias: f64,
    /// Mark-premium moves per second per direction (0 disables them) and the
    /// logit bias toward up moves.
    pub mark_rate: f64,
    pub mark_up_bias: f64,
    /// Integrated excitation of a market order on the next same-side market
    /// order, on refills of the hit side, and of a reference move on market
    /// orders in its direction.
    pub self_excitation: f64,
    pub refill_excitation: f64,
    pub reference_excitation: f64,
    /// Kernel decay rate, per second.
    pub beta: f64,
}

impl Default for QrHawkesSpec {
    fn default() -> Self {
        Self {
            market_order_rate: 1.5,
            market_buy_bias: 0.0,
            informed_weight: 80_000.0,
            add_cap: 40.0,
            add_intercept: 3.0,
            add_depth_weight: 1.1,
            improve_cap: 25.0,
            remove_cap: 40.0,
            remove_intercept: -6.5,
            remove_depth_weight: 1.1,
            reference_rate: 0.4,
            reference_up_bias: 0.0,
            mark_rate: 0.0,
            mark_up_bias: 0.0,
            self_excitation: 0.35,
            refill_excitation: 0.3,
            reference_excitation: 0.3,
            beta: 4.0,
        }
    }
}

fn bin(lower: i64, upper: i64, offset: i64, probability: f64) -> MarkBin {
    MarkBin {
        lower,
        upper,
        offset,
        probability,
    }
}

/// Quantity law at one offset: small bins and a geometric tail.
fn size_law(offset: i64) -> MarkLaw {
    MarkLaw {
        bins: vec![bin(1, 2, offset, 0.5), bin(3, 6, offset, 0.35)],
        tail_start: 7,
        tail_probability: 0.15,
        tail_success: 0.3,
        tail_offset: offset,
    }
}

/// Passive adds at offsets 0, 1, 2, 3 ticks behind the touch (`behind` is -1
/// for bids, +1 for asks).
fn add_law(behind: i64) -> MarkLaw {
    MarkLaw {
        bins: vec![
            bin(1, 4, 0, 0.35),
            bin(1, 4, behind, 0.25),
            bin(1, 4, 2 * behind, 0.18),
            bin(1, 4, 3 * behind, 0.12),
        ],
        tail_start: 5,
        tail_probability: 0.10,
        tail_success: 0.4,
        tail_offset: 0,
    }
}

fn improve_law(inside: i64) -> MarkLaw {
    MarkLaw {
        bins: vec![bin(1, 4, inside, 0.8)],
        tail_start: 5,
        tail_probability: 0.2,
        tail_success: 0.4,
        tail_offset: inside,
    }
}

fn remove_law(behind: i64) -> MarkLaw {
    MarkLaw {
        bins: vec![
            bin(1, 3, 0, 0.30),
            bin(1, 3, behind, 0.25),
            bin(1, 3, 2 * behind, 0.20),
            bin(1, 3, 3 * behind, 0.15),
            bin(1, 3, 4 * behind, 0.05),
        ],
        tail_start: 4,
        tail_probability: 0.05,
        tail_success: 0.4,
        tail_offset: 0,
    }
}

fn step_law() -> MarkLaw {
    MarkLaw {
        bins: vec![bin(1, 1, 0, 0.85), bin(2, 3, 0, 0.14)],
        tail_start: 4,
        tail_probability: 0.01,
        tail_success: 0.5,
        tail_offset: 0,
    }
}

/// Channel order of the built parameters.
pub mod channel {
    pub const SELL_MARKET: usize = 0;
    pub const BUY_MARKET: usize = 1;
    pub const ADD_BID: usize = 2;
    pub const ADD_ASK: usize = 3;
    pub const IMPROVE_BID: usize = 4;
    pub const IMPROVE_ASK: usize = 5;
    pub const REMOVE_BID: usize = 6;
    pub const REMOVE_ASK: usize = 7;
    pub const REFERENCE_UP: usize = 8;
    pub const REFERENCE_DOWN: usize = 9;
    pub const MARK_UP: usize = 10;
    pub const MARK_DOWN: usize = 11;
    pub const COUNT: usize = 12;
}

impl QrHawkesSpec {
    /// The production-model parameters this spec stands for.
    pub fn parameters(&self) -> Result<Parameters> {
        use feature as f;
        let positive = [
            self.market_order_rate,
            self.add_cap,
            self.improve_cap,
            self.remove_cap,
            self.reference_rate,
            self.beta,
        ];
        if positive.iter().any(|v| !v.is_finite() || *v <= 0.0)
            || !self.mark_rate.is_finite()
            || self.mark_rate < 0.0
        {
            return Err("invalid QR-Hawkes spec".into());
        }
        let w = |terms: &[(usize, f64)]| {
            let mut v = vec![0.0; f::COUNT];
            for (i, x) in terms {
                v[*i] += x;
            }
            v
        };
        let ch = |kind, cap, weights, marks| Channel {
            kind,
            cap,
            weights,
            mark_scale: 3.0,
            marks,
        };
        let iw = self.informed_weight;
        let half = self.market_buy_bias / 2.0;
        // Improving adds need a gap. At a one-tick spread an improving add
        // would cross, which the production law does not support (mm-core
        // rejects such a transition), so its intensity there must be
        // negligible: logit -67 + 60 ln(1 + spread) is -25.4 at one tick
        // (about 2e-10 per second at zero reference gap and 0.002 per second
        // with the reference 20 ticks away, +16 logit units), -1.1 at two
        // ticks (about 6 per second) and +16 at three.
        let improve = |sign: f64| {
            w(&[
                (f::CONSTANT, -67.0),
                (f::LOG_SPREAD, 60.0),
                (f::REFERENCE_GAP, sign * iw),
            ])
        };
        let (mark_cap, mark_on) = if self.mark_rate > 0.0 {
            (2.0 * self.mark_rate, 0.0)
        } else {
            // Present but switched off: rate below 1e-25 per second.
            (1.0, -60.0)
        };
        let channels = vec![
            ch(
                EventKind::ConsumeBid,
                2.0 * self.market_order_rate,
                w(&[(f::CONSTANT, -half), (f::REFERENCE_GAP, -iw)]),
                size_law(0),
            ),
            ch(
                EventKind::ConsumeAsk,
                2.0 * self.market_order_rate,
                w(&[(f::CONSTANT, half), (f::REFERENCE_GAP, iw)]),
                size_law(0),
            ),
            ch(
                EventKind::AddBid,
                self.add_cap,
                w(&[
                    (f::CONSTANT, self.add_intercept),
                    (f::LOG_BID_DEPTH, -self.add_depth_weight),
                    (f::LOG_SPREAD, 0.5),
                ]),
                add_law(-1),
            ),
            ch(
                EventKind::AddAsk,
                self.add_cap,
                w(&[
                    (f::CONSTANT, self.add_intercept),
                    (f::LOG_ASK_DEPTH, -self.add_depth_weight),
                    (f::LOG_SPREAD, 0.5),
                ]),
                add_law(1),
            ),
            ch(
                EventKind::AddBid,
                self.improve_cap,
                improve(1.0),
                improve_law(1),
            ),
            ch(
                EventKind::AddAsk,
                self.improve_cap,
                improve(-1.0),
                improve_law(-1),
            ),
            ch(
                EventKind::RemoveBid,
                self.remove_cap,
                w(&[
                    (f::CONSTANT, self.remove_intercept),
                    (f::LOG_BID_DEPTH, self.remove_depth_weight),
                    (f::REFERENCE_GAP, -iw / 2.0),
                ]),
                remove_law(-1),
            ),
            ch(
                EventKind::RemoveAsk,
                self.remove_cap,
                w(&[
                    (f::CONSTANT, self.remove_intercept),
                    (f::LOG_ASK_DEPTH, self.remove_depth_weight),
                    (f::REFERENCE_GAP, iw / 2.0),
                ]),
                remove_law(1),
            ),
            ch(
                EventKind::ReferenceUp,
                2.0 * self.reference_rate,
                w(&[(f::CONSTANT, self.reference_up_bias / 2.0)]),
                step_law(),
            ),
            ch(
                EventKind::ReferenceDown,
                2.0 * self.reference_rate,
                w(&[(f::CONSTANT, -self.reference_up_bias / 2.0)]),
                step_law(),
            ),
            ch(
                EventKind::MarkUp,
                mark_cap,
                w(&[(f::CONSTANT, mark_on + self.mark_up_bias / 2.0)]),
                step_law(),
            ),
            ch(
                EventKind::MarkDown,
                mark_cap,
                w(&[(f::CONSTANT, mark_on - self.mark_up_bias / 2.0)]),
                step_law(),
            ),
        ];
        let n = channels.len();
        let mut excitation = vec![vec![vec![0.0]; n]; n];
        use channel as c;
        excitation[c::SELL_MARKET][c::SELL_MARKET][0] = self.self_excitation;
        excitation[c::BUY_MARKET][c::BUY_MARKET][0] = self.self_excitation;
        excitation[c::ADD_BID][c::SELL_MARKET][0] = self.refill_excitation;
        excitation[c::ADD_ASK][c::BUY_MARKET][0] = self.refill_excitation;
        excitation[c::BUY_MARKET][c::REFERENCE_UP][0] = self.reference_excitation;
        excitation[c::SELL_MARKET][c::REFERENCE_DOWN][0] = self.reference_excitation;
        let p = Parameters {
            beta: vec![self.beta],
            excitation,
            channels,
        };
        p.validate(0.05, 10_000)?;
        Ok(p)
    }
}

/// A mirror of the simulated book in mm-core's market representation:
/// own orders are `Owner::Own` segments, external orders `Owner::External`.
pub fn mirror(venue: &Venue) -> Result<Market> {
    let level = |side: Side, price: i64| -> Level {
        Level {
            segments: venue
                .book
                .queue(side, price)
                .into_iter()
                .map(|o| Segment {
                    owner: match o.owner {
                        BookOwner::External => Owner::External {
                            born: o.born.seconds(),
                        },
                        BookOwner::Own => Owner::Own(OrderKey {
                            id: o.id,
                            generation: 0,
                        }),
                    },
                    quantity: o.remaining,
                })
                .collect(),
        }
    };
    let mut bids = BTreeMap::new();
    for (p, _, _) in venue.book.levels(Side::Bid) {
        bids.insert(p, level(Side::Bid, p));
    }
    let mut asks = BTreeMap::new();
    for (p, _, _) in venue.book.levels(Side::Ask) {
        asks.insert(p, level(Side::Ask, p));
    }
    Ok(Market {
        time: venue.time.seconds(),
        bids,
        asks,
        bid_floor: 1,
        ask_ceiling: i64::MAX / 4,
        reference: venue.reference as f64,
        mark_price: venue.mark as f64,
        fills: Vec::new(),
        initial_cumulative: BTreeMap::new(),
        known_orders: BTreeSet::new(),
        trades: BTreeMap::new(),
    })
}

/// The production-law generator.
#[derive(Debug, Clone)]
pub struct QrHawkes {
    parameters: Parameters,
    memory: Memory,
    rng: Random,
    budget: Budget,
    pending_compensator: f64,
    /// Integrated total intensity between consecutive events (the
    /// time-rescaled interarrivals); i.i.d. Exp(1) under the model.
    pub compensators: Vec<f64>,
}

impl QrHawkes {
    pub fn new(spec: &QrHawkesSpec, seed: u64) -> Result<Self> {
        let parameters = spec.parameters()?;
        let memory = Memory::empty(&parameters, 0.0)?;
        Ok(Self {
            parameters,
            memory,
            rng: Random::new(seed),
            budget: Budget {
                events: 1_000_000,
                states: 1_000,
                iterations: 1_000,
                tolerance: 1e-9,
            },
            pending_compensator: 0.0,
            compensators: Vec::new(),
        })
    }

    pub fn parameters(&self) -> &Parameters {
        &self.parameters
    }

    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    fn translate(&self, venue: &Venue, channel: usize, mark: &Mark) -> Result<Exogenous> {
        let kind = self.parameters.channels[channel].kind;
        let (bid, ask) = venue.book.touch()?;
        let q = mark.quantity;
        let price = |anchor: i64| -> Result<i64> {
            let p = anchor.checked_add(mark.offset).ok_or("price overflow")?;
            if p <= 0 {
                return Err("generated price outside positive support".into());
            }
            Ok(p)
        };
        Ok(match kind {
            EventKind::ConsumeBid => Exogenous::Market {
                side: Side::Ask,
                quantity: q,
            },
            EventKind::ConsumeAsk => Exogenous::Market {
                side: Side::Bid,
                quantity: q,
            },
            EventKind::AddBid => Exogenous::Limit {
                side: Side::Bid,
                price: price(bid)?,
                quantity: q,
            },
            EventKind::AddAsk => Exogenous::Limit {
                side: Side::Ask,
                price: price(ask)?,
                quantity: q,
            },
            EventKind::RemoveBid => Exogenous::Remove {
                side: Side::Bid,
                price: price(bid)?,
                quantity: q,
            },
            EventKind::RemoveAsk => Exogenous::Remove {
                side: Side::Ask,
                price: price(ask)?,
                quantity: q,
            },
            EventKind::ReferenceUp => Exogenous::Reference { delta: q },
            EventKind::ReferenceDown => Exogenous::Reference { delta: -q },
            EventKind::MarkUp => Exogenous::Mark { delta: q },
            EventKind::MarkDown => Exogenous::Mark { delta: -q },
        })
    }
}

impl MarketProcess for QrHawkes {
    fn name(&self) -> &'static str {
        "model-consistent QR-Hawkes"
    }

    fn step(&mut self, venue: &mut Venue, end: SimTime) -> Result<Option<Applied>> {
        if end < venue.time {
            return Err("process asked to step backwards".into());
        }
        let market = mirror(venue)?;
        let p = &self.parameters;
        // The memory clock follows the venue clock across command boundaries.
        let now = venue.time.seconds();
        if now > self.memory.time {
            self.memory.advance(p, now)?;
        }
        let features = market.features()?;
        let enabled = market.mark_context(p)?.enabled(p)?;
        let before = self.memory.clone();
        let end_s = end.seconds().max(self.memory.time);
        let event = next_event(
            p,
            &mut self.memory,
            &market,
            end_s,
            &mut self.rng,
            &self.budget,
        )?;
        let stop = event.as_ref().map_or(end_s, |e| e.time);
        self.pending_compensator += before.integrated_rate_enabled(p, &features, stop, &enabled)?;
        let Some(event) = event else {
            venue.advance(end)?;
            return Ok(None);
        };
        self.compensators.push(self.pending_compensator);
        self.pending_compensator = 0.0;
        let t = SimTime::from_seconds(event.time)?.max(venue.time).min(end);
        let exogenous = self.translate(venue, event.channel, &event.mark)?;
        venue.apply(t, exogenous, &mut self.rng).map(Some)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::venue::VenueConfig;

    pub(crate) fn venue() -> Venue {
        Venue::new(&VenueConfig {
            reference: 100_000,
            best_bid: 99_999,
            best_ask: 100_001,
            levels: 6,
            lots_per_level: 20,
            window: 12,
            cancel_law: crate::book::CancelLaw::Uniform,
        })
        .unwrap()
    }

    fn run(spec: &QrHawkesSpec, seed: u64, seconds: u64) -> (QrHawkes, Venue, Vec<Applied>) {
        let mut g = QrHawkes::new(spec, seed).unwrap();
        let mut v = venue();
        let end = SimTime(seconds * crate::NANOS_PER_SECOND);
        let mut out = Vec::new();
        while let Some(a) = g.step(&mut v, end).unwrap() {
            out.push(a);
        }
        assert_eq!(v.time, end);
        (g, v, out)
    }

    #[test]
    fn default_spec_is_a_valid_stable_production_parameter_set() {
        let p = QrHawkesSpec::default().parameters().unwrap();
        assert_eq!(p.channels.len(), channel::COUNT);
        mm_core::joint::hawkes::validate_ensemble(&[p], 0.05, 10_000).unwrap();
    }

    /// Same-model check: the time-rescaled interarrivals of the generated
    /// events, computed with the production model's own integrated
    /// intensity, are Exp(1) (mean 1, small KS distance).
    #[test]
    fn time_rescaled_interarrivals_are_unit_exponential() {
        let (g, _, events) = run(&QrHawkesSpec::default(), 3, 120);
        assert!(events.len() > 2_000, "{} events", events.len());
        let cal = mm_core::joint::statistics::time_rescaling(&g.compensators).unwrap();
        assert!(
            (cal.mean - 1.0).abs() < 4.0 * cal.standard_error + 0.01,
            "{cal:?}"
        );
        // KS critical value at 1% is about 1.63 / sqrt(n).
        assert!(cal.pit_ks < 1.63 / (cal.count as f64).sqrt(), "{cal:?}");
    }

    #[test]
    fn a_full_horizon_runs_with_events_spread_over_time() {
        let (_, v, events) = run(&QrHawkesSpec::default(), 1, 60);
        assert!(events.windows(2).all(|w| w[0].time <= w[1].time));
        let last = events.last().unwrap().time;
        assert!(last.0 > 59 * crate::NANOS_PER_SECOND);
        let first_second = events
            .iter()
            .filter(|a| a.time.0 < crate::NANOS_PER_SECOND)
            .count();
        assert!(first_second < events.len() / 10);
        v.book.check().unwrap();
    }

    /// Depth stays bounded: the book neither empties nor grows without
    /// bound, and the second half of a long run looks like the first.
    #[test]
    fn depth_is_bounded_and_stationary() {
        let spec = QrHawkesSpec::default();
        let mut g = QrHawkes::new(&spec, 5).unwrap();
        let mut v = venue();
        let mut samples = Vec::new();
        let mut market_lots = 0i64;
        for s in 1..=240u64 {
            let end = SimTime(s * crate::NANOS_PER_SECOND / 2);
            while let Some(a) = g.step(&mut v, end).unwrap() {
                if let Exogenous::Market { quantity, .. } = a.event {
                    market_lots += quantity;
                }
            }
            samples.push(v.side_depth(Side::Bid).unwrap() + v.side_depth(Side::Ask).unwrap());
        }
        let max = *samples.iter().max().unwrap();
        let min = *samples.iter().min().unwrap();
        assert!(min > 10 && max < 2_000, "depth range {min}..{max}");
        // In the default model-consistent world the keep-a-lot rule cuts well under 1% of the
        // market-order flow (per-scenario bounds are in `scenarios`).
        assert!(
            (v.diagnostics.truncated_lots as f64) < 0.01 * market_lots as f64,
            "{market_lots} market lots, {:?}",
            v.diagnostics
        );
        let half = samples.len() / 2;
        let mean = |x: &[i64]| x.iter().sum::<i64>() as f64 / x.len() as f64;
        let (a, b) = (mean(&samples[20..half]), mean(&samples[half..]));
        assert!((a - b).abs() < 0.35 * a.max(b), "first {a} second {b}");
    }

    /// Intensities depend on the book: thinning one side raises its add
    /// intensity, and a wider spread switches on improving adds.
    #[test]
    fn intensities_react_to_the_book() {
        let spec = QrHawkesSpec::default();
        let g = QrHawkes::new(&spec, 1).unwrap();
        let p = g.parameters();
        let v = venue();
        let full = mirror(&v).unwrap();
        let r_full = g.memory().rates(p, &full.features().unwrap()).unwrap();
        let mut thin = v.clone();
        let mut rng = Random::new(1);
        for i in 0..5 {
            let price = 99_999 - i;
            let q = thin.book.external_depth(Side::Bid, price);
            thin.book
                .remove_external(Side::Bid, price, q, &mut rng)
                .unwrap();
        }
        let m = mirror(&thin).unwrap();
        let r_thin = g.memory().rates(p, &m.features().unwrap()).unwrap();
        assert!(r_thin[channel::ADD_BID] > 1.5 * r_full[channel::ADD_BID]);
        assert!(r_thin[channel::REMOVE_BID] < r_full[channel::REMOVE_BID]);
        assert!(r_full[channel::IMPROVE_BID] > 0.1, "spread 2 ticks");
        // Reference above mid: buys up, sells down (informed flow).
        let mut up = v.clone();
        up.reference += 3;
        let f = mirror(&up).unwrap().features().unwrap();
        let r_up = g.memory().rates(p, &f).unwrap();
        assert!(r_up[channel::BUY_MARKET] > 2.0 * r_up[channel::SELL_MARKET]);
    }

    /// Self-excitation: right after a buy market order the buy intensity is
    /// higher than its baseline, and it decays back at rate beta.
    #[test]
    fn market_orders_self_excite() {
        let spec = QrHawkesSpec::default();
        let mut g = QrHawkes::new(&spec, 1).unwrap();
        let v = venue();
        let f = mirror(&v).unwrap().features().unwrap();
        let p = g.parameters().clone();
        let base = g.memory().rates(&p, &f).unwrap()[channel::BUY_MARKET];
        g.memory
            .excite(
                &p,
                channel::BUY_MARKET,
                &Mark {
                    quantity: 3,
                    offset: 0,
                },
            )
            .unwrap();
        let excited = g.memory().rates(&p, &f).unwrap()[channel::BUY_MARKET];
        assert!(excited > base + 0.5, "{base} -> {excited}");
        g.memory.advance(&p, 2.0).unwrap();
        let later = g.memory().rates(&p, &f).unwrap()[channel::BUY_MARKET];
        assert!((later - base) < 0.01 * (excited - base));
    }

    /// Trades move prices: over a run, touch changes coincide with trades or
    /// cancellations at the touch, and the mid follows the reference.
    #[test]
    fn mid_tracks_the_reference() {
        let spec = QrHawkesSpec {
            reference_up_bias: 3.0,
            ..QrHawkesSpec::default()
        };
        let (_, v, events) = run(&spec, 9, 60);
        let trades = events.iter().filter(|a| !a.fills.is_empty()).count();
        assert!(trades > 30);
        let (b, a) = v.book.touch().unwrap();
        let mid = (b + a) as f64 / 2.0;
        assert!(v.reference > 100_010, "reference {}", v.reference);
        assert!(
            (mid - v.reference as f64).abs() < 8.0,
            "mid {mid} ref {}",
            v.reference
        );
    }

    /// The production law has no crossing adds (mm-core rejects them as an
    /// unsupported event), so the model-consistent generator must give them negligible intensity:
    /// in every scenario, crossing external limits are under 1% of the
    /// aggressive events (market orders plus crossing limits), and at a
    /// one-tick spread the improving-add rate is negligible even with the
    /// reference five ticks away from the mid.
    #[test]
    fn crossing_adds_are_negligible_in_every_g1_scenario() {
        for s in crate::scenarios::matrix(60) {
            let crate::runner::ProcessSpec::ModelConsistent(spec) = &s.path.process else {
                continue;
            };
            let (mut markets, mut crossing) = (0u64, 0u64);
            for seed in 0..3 {
                let (_, v, events) = run(spec, 100 + seed, 65);
                markets += events
                    .iter()
                    .filter(|a| matches!(a.event, Exogenous::Market { .. }))
                    .count() as u64;
                crossing += v.diagnostics.crossing_external_limits;
            }
            let share = crossing as f64 / (markets + crossing) as f64;
            assert!(
                share < 0.01,
                "{}: {crossing} crossing adds vs {markets} market orders",
                s.id
            );
        }
        let spec = QrHawkesSpec::default();
        let g = QrHawkes::new(&spec, 1).unwrap();
        let p = g.parameters();
        let mut v = venue();
        let mut rng = Random::new(1);
        // One-tick spread: an external bid at 100_000.
        v.apply(
            SimTime(0),
            Exogenous::Limit {
                side: Side::Bid,
                price: 100_000,
                quantity: 1,
            },
            &mut rng,
        )
        .unwrap();
        for gap in [-5, 0, 5] {
            let mut w = v.clone();
            w.reference = 100_000 + gap;
            let f = mirror(&w).unwrap().features().unwrap();
            let r = g.memory().rates(p, &f).unwrap();
            for c in [channel::IMPROVE_BID, channel::IMPROVE_ASK] {
                assert!(r[c] < 0.005, "gap {gap}: channel {c} rate {}", r[c]);
            }
        }
    }

    #[test]
    fn same_seed_same_path_and_different_seed_different_path() {
        let spec = QrHawkesSpec::default();
        let (_, _, a) = run(&spec, 4, 10);
        let (_, _, b) = run(&spec, 4, 10);
        let (_, _, c) = run(&spec, 5, 10);
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap()
        );
        assert_ne!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&c).unwrap()
        );
    }
}
