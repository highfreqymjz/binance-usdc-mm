//! One simulated path: a discrete-event loop over exogenous market events,
//! command arrivals at the venue, message deliveries, feed batches, funding
//! settlements and strategy reviews, all on the integer nanosecond clock.
//!
//! Reviews are on a time grid (`warmup + k * review_interval`), independent of
//! when market events happen. At a review the strategy sees only what has
//! been delivered by then. Commands take effect when they arrive at the
//! venue; fills of resting own orders happen in the matching engine whenever
//! the market reaches them, whatever the strategy believes at the time.

use crate::{
    SimTime,
    accounting::{Account, ContractSpec, DepthExtrapolation, FeeRates, Liquidity},
    book::{Owner, Reject, Side, Submission},
    delivery::{Message, Network, NetworkConfig, NetworkStats, Path, RejectReason},
    process::{
        MarketProcess,
        adversarial::{Adversarial, AdversarialSpec},
        qr_hawkes::{QrHawkes, QrHawkesSpec},
    },
    strategy::{Intent, Observed, OrderState, OwnOrder, Strategy},
    venue::{Applied, Diagnostics, Exogenous, Venue, VenueConfig},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Longest closing phase after the session, in 100 ms market steps.
pub const RESOLUTION_STEPS: u32 = 600;
use mm_core::Result;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ProcessSpec {
    /// Production QR-Hawkes law for model-consistency checks.
    ModelConsistent(QrHawkesSpec),
    /// Separate offline adversarial stress world; not a production model.
    Adversarial(AdversarialSpec),
}

impl ProcessSpec {
    pub fn build(&self, seed: u64) -> Result<Box<dyn MarketProcess>> {
        Ok(match self {
            ProcessSpec::ModelConsistent(s) => Box::new(QrHawkes::new(s, seed)?),
            ProcessSpec::Adversarial(s) => Box::new(Adversarial::new(s, seed)?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FundingEvent {
    pub at: SimTime,
    /// Positive: longs pay shorts. 1e-7 units (1 bp = 1000).
    pub rate_millibp: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PathSpec {
    pub process: ProcessSpec,
    pub venue: VenueConfig,
    pub network: NetworkConfig,
    /// Market-only time before the session starts (the seeded book is not a
    /// draw from the stationary law).
    pub warmup_ns: u64,
    pub duration_ns: u64,
    pub review_interval_ns: u64,
    pub book_interval_ns: u64,
    pub book_levels: usize,
    pub funding: Vec<FundingEvent>,
    /// How valuation points whose position exceeds the visible external
    /// depth are bounded (see `accounting::DepthExtrapolation`); None leaves
    /// the drawdown of such a path unknown. Experiments set it from the
    /// scenario's calibration (`scenarios::calibrate_exit_depth`).
    #[serde(default)]
    pub exit_depth: Option<DepthExtrapolation>,
}

impl PathSpec {
    pub fn validate(&self) -> Result<()> {
        self.venue.validate()?;
        self.network.validate()?;
        if self.duration_ns == 0
            || self.review_interval_ns == 0
            || self.book_interval_ns == 0
            || self.book_levels == 0
        {
            return Err("invalid path timing".into());
        }
        let end = self.session_end()?;
        if self
            .funding
            .iter()
            .any(|f| f.at.0 < self.warmup_ns || f.at >= end)
        {
            return Err("funding settlement outside the session [warmup, end)".into());
        }
        if let Some(x) = &self.exit_depth {
            x.validate()?;
            if x.window != self.venue.window {
                return Err("exit depth extrapolation must use the venue's window".into());
            }
        }
        Ok(())
    }
    pub fn session_end(&self) -> Result<SimTime> {
        self.warmup_ns
            .checked_add(self.duration_ns)
            .map(SimTime)
            .ok_or_else(|| "simulated session end overflow".into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSpec {
    pub contract: ContractSpec,
    pub fees: FeeRates,
    pub start_cash_atoms: i128,
    pub operating_cost_atoms_per_second: i128,
}

impl AccountSpec {
    /// Operating cost over `ns`, rounded up to a whole atom.
    pub fn operating_cost(&self, ns: u64) -> Result<i128> {
        let total = self
            .operating_cost_atoms_per_second
            .checked_mul(i128::from(ns))
            .ok_or("operating cost overflow")?;
        if total < 0 {
            return Err("negative operating cost".into());
        }
        total
            .checked_add(999_999_999)
            .map(|value| value / 1_000_000_000)
            .ok_or_else(|| "operating cost rounding overflow".into())
    }
}

/// Independent stream seed for (base seed, scenario, path, stream): SplitMix64
/// of a SHA-256 digest, so different scenarios, paths and streams never share
/// a sequence.
pub fn stream_seed(base: u64, scenario: &str, path: u64, stream: &str) -> u64 {
    let mut material = Vec::with_capacity(16 + scenario.len() + stream.len());
    material.extend_from_slice(&base.to_le_bytes());
    material.extend_from_slice(scenario.as_bytes());
    material.push(0);
    material.extend_from_slice(&path.to_le_bytes());
    material.extend_from_slice(stream.as_bytes());
    let digest = exchange_connectors::hash(&material);
    let prefix: [u8; 8] = std::array::from_fn(|i| {
        u8::from_str_radix(&digest[i * 2..i * 2 + 2], 16).expect("SHA-256 hex byte")
    });
    let mut z = u64::from_le_bytes(prefix);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

/// Wealth on one path, money atoms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wealth {
    pub start: i128,
    pub end_cash: i128,
    /// Cash from own quotes filled between the session end and the arrival
    /// of the exit request (their maker fees included).
    pub exit_delay_cash: i128,
    /// Signed cash of the closing market orders (fee excluded).
    pub exit_proceeds: i128,
    /// Economic cash charged by the closing fees, including the change in
    /// the cumulative residual's rounding at the close.
    pub exit_taker_fee: i128,
    pub operating_cost: i128,
    /// end_cash + exit_delay_cash + exit_proceeds - exit_taker_fee.
    pub resolved: i128,
    /// resolved - start - operating_cost.
    pub net: i128,
    /// Booked fees on session fills (the exit fee is `exit_taker_fee`);
    /// their cumulative residual is included in economic cash and in the
    /// decomposition's `cash_rounding_adjustment_atoms`.
    pub fees: i128,
    pub funding: i128,
    /// Peak-to-trough drawdown of executable wealth,
    /// `max_t (max_{s<=t} W_s - W_t)`, with `W` valued at the start, at
    /// every review, right after every own fill (session and exit latency)
    /// and at the resolved end. None when some point could not be valued
    /// because the position exceeded the book's external depth: that is
    /// when the loss is largest, so the drawdown is then unknown.
    pub max_drawdown: Option<i128>,
    /// The same maximum over the points that could be valued: a lower bound
    /// on the true drawdown, equal to it when `max_drawdown` is known.
    pub max_drawdown_closable: i128,
    /// A conservative upper bound on the drawdown over every point:
    /// `max_t (max_{s<=t} H_s - L_t)`, where at a closable point `H = L =
    /// W` and at another point `L` values the lots beyond the visible depth
    /// on the path spec's adverse extrapolation and `H` one tick beyond the
    /// deepest external level (`accounting::ExitRange`). Equal to
    /// `max_drawdown` when that is known; None only when an unclosable
    /// point occurred and the path spec sets no extrapolation.
    pub max_drawdown_bound: Option<i128>,
    /// Highest executable wealth over the valued points (at least `start`).
    pub peak: i128,
    /// Points at which executable wealth was valued (start and end included).
    pub valued_points: u64,
}

/// A path's net wealth change split into what quoting earned and what the
/// inventory earned, in half money atoms (exact integers), against the
/// external mid `m` (best external bid plus best external ask, over two;
/// own quotes do not move it):
///
/// - quoting: `sum_i s_i q_i (m_i - p_i)` over own fills `i` until the exit
///   request arrives, `s_i` +1 for a buy and -1 for a sell, `q_i` lots,
///   `p_i` the fill price and `m_i` the external mid just before the market
///   event that filled it: the spread captured against the mid;
/// - directional: `sum_k Q_k (m_k - m_{k-1})` over market events `k` until
///   then, `Q_k` the position after event `k`: inventory marked to the mid,
///   so a position held through a trend and the adverse move right after a
///   fill both land here;
/// - exit: resolved wealth minus `cash + Q m` when the exit request
///   arrived: the closing trades' distance from the mid, their taker fee
///   and the market's move while closing.
///
/// `2 net = quoting + directional - 2 maker_fees + 2 funding + 2 rounding + exit - 2
/// operating_cost` holds exactly, since `cash + Q m` at the exit start is
/// the start cash less booked fees plus booked funding and the aggregate
/// rounding adjustment plus `(quoting + directional) / 2`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PnlDecomposition {
    pub quoting_half_atoms: i128,
    pub directional_half_atoms: i128,
    /// Fees of own fills until the exit request arrived (all maker).
    pub maker_fees_atoms: i128,
    pub funding_atoms: i128,
    /// Economic cash minus booked cash at the exit request: all fee and
    /// funding rounding residuals, conservatively rounded once to atoms.
    #[serde(default)]
    pub cash_rounding_adjustment_atoms: i128,
    pub exit_half_atoms: i128,
    pub operating_cost_atoms: i128,
    /// `int Q dt` until the exit request arrived, lot-nanoseconds: the
    /// exposure a drift of the mid acts on (see `economics::drift_parts`).
    pub inventory_lot_ns: i128,
}

impl PnlDecomposition {
    pub fn quoting_atoms(&self) -> f64 {
        self.quoting_half_atoms as f64 / 2.0
    }
    pub fn directional_atoms(&self) -> f64 {
        self.directional_half_atoms as f64 / 2.0
    }
    /// Everything else: fees, funding, exit, operating cost.
    pub fn other_atoms(&self) -> f64 {
        self.exit_half_atoms as f64 / 2.0
            + self.funding_atoms as f64
            + self.cash_rounding_adjustment_atoms as f64
            - self.maker_fees_atoms as f64
            - self.operating_cost_atoms as f64
    }
    /// Twice the sum of the parts, half atoms.
    pub fn twice_net(&self) -> Result<i128> {
        let other = self
            .funding_atoms
            .checked_add(self.cash_rounding_adjustment_atoms)
            .and_then(|value| value.checked_sub(self.maker_fees_atoms))
            .and_then(|value| value.checked_sub(self.operating_cost_atoms))
            .and_then(|value| value.checked_mul(2))
            .ok_or("P&L decomposition overflow")?;
        self.quoting_half_atoms
            .checked_add(self.directional_half_atoms)
            .and_then(|value| value.checked_add(self.exit_half_atoms))
            .and_then(|value| value.checked_add(other))
            .ok_or_else(|| "P&L decomposition overflow".into())
    }
}

/// Running peak-to-trough drawdown of a wealth series: exact over the
/// points valued exactly, and a conservative bound over every point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drawdown {
    pub peak: i128,
    pub max: i128,
    pub points: u64,
    /// Running maximum of the high values (exact ones included).
    pub bound_peak: i128,
    /// `max_t (bound_peak_t - low_t)`; meaningful while `bounded`.
    pub bound_max: i128,
    /// Points valued only as a range.
    pub range_points: u64,
    /// False once a point could be valued neither exactly nor as a range.
    pub bounded: bool,
}

impl Drawdown {
    pub fn new(start: i128) -> Self {
        Self {
            peak: start,
            max: 0,
            points: 1,
            bound_peak: start,
            bound_max: 0,
            range_points: 0,
            bounded: true,
        }
    }
    pub fn observe(&mut self, wealth: i128) -> Result<()> {
        self.peak = self.peak.max(wealth);
        let drawdown = self
            .peak
            .checked_sub(wealth)
            .ok_or("drawdown difference overflow")?;
        self.max = self.max.max(drawdown);
        self.points = self
            .points
            .checked_add(1)
            .ok_or("drawdown point count overflow")?;
        self.bound_peak = self.bound_peak.max(wealth);
        let bound = self
            .bound_peak
            .checked_sub(wealth)
            .ok_or("drawdown bound difference overflow")?;
        self.bound_max = self.bound_max.max(bound);
        Ok(())
    }
    /// A point known only to lie in `[low, high]`: the peak may have been as
    /// high as `high` and the trough as low as `low`.
    pub fn observe_range(&mut self, low: i128, high: i128) -> Result<()> {
        if low > high {
            return Err("drawdown range has low above high".into());
        }
        self.bound_peak = self.bound_peak.max(high);
        let bound = self
            .bound_peak
            .checked_sub(low)
            .ok_or("drawdown range difference overflow")?;
        self.bound_max = self.bound_max.max(bound);
        self.range_points = self
            .range_points
            .checked_add(1)
            .ok_or("drawdown range point count overflow")?;
        Ok(())
    }
    /// The conservative bound, None when some point had no range.
    pub fn bound(&self) -> Option<i128> {
        self.bounded.then_some(self.bound_max)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PathOutcome {
    pub strategy: String,
    pub market_seed: u64,
    pub network_seed: u64,
    pub wealth: Wealth,
    /// Position at the session end, before the closing trades.
    pub end_position: i64,
    /// When the session-end cancel-all and close request reached the venue
    /// (session end plus the request latency).
    pub exit_started: SimTime,
    /// Own lots filled while that request was in flight.
    pub exit_delay_fill_lots: i64,
    /// Position and twice the mid when the close started.
    pub exit_position: i64,
    pub exit_mid_twice: i64,
    /// Market steps the closing trades needed (0 when flat at the end).
    pub exit_steps: u32,
    /// Own lots filled during the session (closing trades excluded).
    pub filled_lots: i64,
    pub reviews: u64,
    pub posts: u64,
    pub cancels: u64,
    pub rejects: u64,
    /// Reviews at which the position could not be closed against the
    /// book's external depth (the path's drawdown is then unknown).
    pub unclosable_reviews: u64,
    /// The same at own-fill valuation points.
    pub unclosable_fill_points: u64,
    /// Of those, points valued as a range by the path spec's extrapolation,
    /// and the largest number of lots any of them extrapolated.
    pub extrapolated_points: u64,
    pub max_extrapolated_lots: i64,
    /// Mean age of the delivered book at reviews (review time minus the venue
    /// time of the snapshot), nanoseconds; None if no book was ever seen.
    pub mean_book_age_ns: Option<f64>,
    /// The strategy's delivered view by the session end, and after every
    /// in-flight private message was delivered.
    pub delivered_position: i64,
    pub reconciled_position: i64,
    pub reconciled_fill_lots: i64,
    pub diagnostics: Diagnostics,
    pub network: NetworkStats,
    /// Net wealth split into quoting and directional parts.
    pub decomposition: PnlDecomposition,
    /// Statistics of the market path for scenario checks.
    pub market: MarketStats,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MarketStats {
    pub start_mid_twice: i64,
    pub end_mid_twice: i64,
    /// Sum of squared mid changes between reviews, ticks^2.
    pub realized_variance: f64,
    pub mean_depth: f64,
    pub mean_spread: f64,
    pub mean_abs_mark_gap: f64,
    pub traded_lots: i64,
    pub buy_aggressor_lots: i64,
    /// Largest |mid - start mid| over the samples, half ticks.
    pub max_abs_excursion_twice: i64,
}

/// One review step of a path as the reference model's calibration needs
/// it (true state, not what the strategy saw): the position and own quotes
/// at the touch when the review began, the own lots filled until the next
/// review, and the mid at both ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRecord {
    pub position: i64,
    /// External lots resting on each side when the review began.
    pub bid_external_lots: i64,
    pub ask_external_lots: i64,
    pub bid_at_touch: bool,
    pub ask_at_touch: bool,
    pub bought: i64,
    pub sold: i64,
    pub mid_twice: i64,
    pub next_mid_twice: i64,
}

#[derive(Debug, Clone)]
enum Item {
    Review,
    Publish,
    Funding(usize),
    Arrive { client_id: u64, intent: Intent },
    Deliver(Message),
    End,
}

struct Run<'a> {
    spec: &'a PathSpec,
    end: SimTime,
    venue: Venue,
    network: Network,
    account: Account,
    observed: Observed,
    queue: BTreeMap<(SimTime, u64), Item>,
    seq: u64,
    client_to_venue: BTreeMap<u64, u64>,
    venue_to_client: BTreeMap<u64, u64>,
    next_client_id: u64,
    out: Counters,
}

#[derive(Default)]
struct Counters {
    reviews: u64,
    posts: u64,
    cancels: u64,
    rejects: u64,
    book_age_sum: f64,
    book_age_n: u64,
    drawdown: Option<Drawdown>,
    unclosable_reviews: u64,
    unclosable_fill_points: u64,
    extrapolated_points: u64,
    max_extrapolated_lots: i64,
    last_mid_twice: Option<i64>,
    /// Twice the external mid as of the last market event, and the
    /// decomposition sums in half-tick lots (see `PnlDecomposition`).
    external_mid_twice: i64,
    quoting_half_ticks: i128,
    directional_half_ticks: i128,
    /// `int Q dt` so far and the time it was last advanced to.
    inventory_lot_ns: i128,
    inventory_time: u64,
    market: MarketStats,
    samples: u64,
    /// Present when the caller asked for the step trace.
    trace: Option<Vec<StepRecord>>,
}

impl Run<'_> {
    fn schedule(&mut self, t: SimTime, item: Item) -> Result<()> {
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or("simulation event sequence overflow")?;
        self.queue.insert((t, self.seq), item);
        Ok(())
    }

    fn send(&mut self, path: Path, sent: SimTime, message: Message) -> Result<()> {
        if let Some(at) = self.network.deliver_at(path, sent)? {
            self.schedule(at, Item::Deliver(message))?;
        }
        Ok(())
    }

    fn in_session(&self, t: SimTime) -> bool {
        t.0 >= self.spec.warmup_ns && t < self.end
    }

    /// Value executable wealth now; false when the position is not
    /// closable against the visible external depth. Such a point is never
    /// valued at a guess: it is bounded by the path spec's extrapolation
    /// when there is one, and otherwise leaves the bound unknown.
    fn value_wealth(&mut self) -> Result<bool> {
        if let Ok(w) = self.account.executable_wealth(&self.venue.book) {
            if let Some(d) = self.out.drawdown.as_mut() {
                d.observe(w)?;
            }
            return Ok(true);
        }
        let d = self
            .out
            .drawdown
            .as_mut()
            .ok_or("drawdown tracker missing")?;
        match &self.spec.exit_depth {
            Some(x) => {
                let (low, high, lots) = self.account.wealth_range(&self.venue.book, x)?;
                d.observe_range(low, high)?;
                self.out.extrapolated_points = self
                    .out
                    .extrapolated_points
                    .checked_add(1)
                    .ok_or("extrapolated point count overflow")?;
                self.out.max_extrapolated_lots = self.out.max_extrapolated_lots.max(lots);
            }
            None => d.bounded = false,
        }
        Ok(false)
    }

    fn external_mid_twice(&self) -> Result<i64> {
        let b = &self.venue.book;
        match (b.best_external(Side::Bid), b.best_external(Side::Ask)) {
            (Some(bid), Some(ask)) => bid
                .checked_add(ask)
                .ok_or_else(|| "external mid overflow".into()),
            _ => Err("a side without external lots has no external mid".into()),
        }
    }

    /// Advance `int Q dt` to `t` at the current position: the position
    /// changes only at market events (own fills), so it was constant since
    /// the last advance.
    fn hold_until(&mut self, t: SimTime) -> Result<()> {
        let dt =
            t.0.checked_sub(self.out.inventory_time)
                .ok_or("inventory integral ran backwards")?;
        let inventory_delta = i128::from(self.account.position_lots())
            .checked_mul(i128::from(dt))
            .ok_or("inventory integral multiplication overflow")?;
        self.out.inventory_lot_ns = self
            .out
            .inventory_lot_ns
            .checked_add(inventory_delta)
            .ok_or("inventory integral overflow")?;
        self.out.inventory_time = t.0;
        Ok(())
    }

    fn on_applied(&mut self, a: Applied) -> Result<()> {
        let t = a.time;
        self.hold_until(t)?;
        let own_fill = a.fills.iter().any(|f| f.maker_owner == Owner::Own);
        let mut by_price: BTreeMap<i64, (Side, i64)> = BTreeMap::new();
        for f in &a.fills {
            let e = by_price.entry(f.price).or_insert((f.aggressor_side(), 0));
            e.1 =
                e.1.checked_add(f.quantity)
                    .ok_or("same-price trade quantity overflow")?;
            if self.in_session(t) {
                self.out.market.traded_lots = self
                    .out
                    .market
                    .traded_lots
                    .checked_add(f.quantity)
                    .ok_or("market traded-lot counter overflow")?;
                if f.aggressor_side() == Side::Bid {
                    self.out.market.buy_aggressor_lots = self
                        .out
                        .market
                        .buy_aggressor_lots
                        .checked_add(f.quantity)
                        .ok_or("buy-aggressor lot counter overflow")?;
                }
            }
            if f.maker_owner == Owner::Own {
                let sign = i128::from(f.maker_side.sign());
                let execution_mid = f
                    .price
                    .checked_mul(2)
                    .ok_or("maker fill doubled price overflow")?;
                let edge = self
                    .out
                    .external_mid_twice
                    .checked_sub(execution_mid)
                    .ok_or("maker fill edge overflow")?;
                let quoting_delta = sign
                    .checked_mul(i128::from(f.quantity))
                    .and_then(|quantity| quantity.checked_mul(i128::from(edge)))
                    .ok_or("quoting PnL overflow")?;
                self.out.quoting_half_ticks = self
                    .out
                    .quoting_half_ticks
                    .checked_add(quoting_delta)
                    .ok_or("quoting PnL total overflow")?;
                if self.in_session(t)
                    && let Some(step) = self.out.trace.as_mut().and_then(|v| v.last_mut())
                {
                    match f.maker_side {
                        Side::Bid => {
                            step.bought = step
                                .bought
                                .checked_add(f.quantity)
                                .ok_or("step bought quantity overflow")?;
                        }
                        Side::Ask => {
                            step.sold = step
                                .sold
                                .checked_add(f.quantity)
                                .ok_or("step sold quantity overflow")?;
                        }
                    }
                }
                let (trade_id, fee, residual) =
                    self.account
                        .fill(f.maker_side, f.price, f.quantity, Liquidity::Maker)?;
                let client_id = *self
                    .venue_to_client
                    .get(&f.maker_id)
                    .ok_or("own fill of an unknown order")?;
                self.send(
                    Path::Private,
                    t,
                    Message::Fill {
                        venue_time: t,
                        client_id,
                        trade_id,
                        side: f.maker_side,
                        price: f.price,
                        quantity: f.quantity,
                        fee_atoms: fee,
                        fee_residual: residual,
                    },
                )?;
            }
        }
        for (price, (aggressor, quantity)) in by_price {
            self.send(
                Path::Public,
                t,
                Message::Trade {
                    venue_time: t,
                    aggressor,
                    price,
                    quantity,
                },
            )?;
        }
        if matches!(
            a.event,
            Exogenous::Mark { .. } | Exogenous::Reference { .. }
        ) {
            let m = Message::Mark {
                venue_time: t,
                mark: self.venue.mark,
                reference: self.venue.reference,
            };
            self.send(Path::Public, t, m)?;
        }
        // The position after this event carries the event's mid move.
        let mid = self.external_mid_twice()?;
        let mid_delta = mid
            .checked_sub(self.out.external_mid_twice)
            .ok_or("external mid change overflow")?;
        let directional_delta = i128::from(self.account.position_lots())
            .checked_mul(i128::from(mid_delta))
            .ok_or("directional PnL overflow")?;
        self.out.directional_half_ticks = self
            .out
            .directional_half_ticks
            .checked_add(directional_delta)
            .ok_or("directional PnL total overflow")?;
        self.out.external_mid_twice = mid;
        if own_fill && !self.value_wealth()? {
            self.out.unclosable_fill_points = self
                .out
                .unclosable_fill_points
                .checked_add(1)
                .ok_or("unclosable fill count overflow")?;
        }
        Ok(())
    }

    fn arrive(&mut self, t: SimTime, client_id: u64, intent: Intent) -> Result<()> {
        let message = match intent {
            Intent::Post { side, price, lots } => {
                let id = self.venue.own_id()?;
                match self
                    .venue
                    .book
                    .submit_limit(id, Owner::Own, side, price, lots, true, t)?
                {
                    Submission::Accepted { fills, .. } => {
                        if !fills.is_empty() {
                            return Err("post-only order traded on arrival".into());
                        }
                        self.client_to_venue.insert(client_id, id);
                        self.venue_to_client.insert(id, client_id);
                        Message::Accepted {
                            venue_time: t,
                            client_id,
                        }
                    }
                    Submission::Rejected(Reject::PostOnlyWouldCross) => {
                        self.out.rejects = self
                            .out
                            .rejects
                            .checked_add(1)
                            .ok_or("rejected order count overflow")?;
                        Message::Rejected {
                            venue_time: t,
                            client_id,
                            reason: RejectReason::PostOnlyWouldCross,
                        }
                    }
                }
            }
            Intent::Cancel { client_id: target } => {
                let live = self
                    .client_to_venue
                    .get(&target)
                    .and_then(|id| self.venue.book.cancel(*id));
                match live {
                    Some(remaining) => Message::Canceled {
                        venue_time: t,
                        client_id: target,
                        remaining,
                    },
                    None => Message::CancelRejected {
                        venue_time: t,
                        client_id: target,
                    },
                }
            }
        };
        self.send(Path::Private, t, message)
    }

    fn review(&mut self, t: SimTime, strategy: &mut dyn Strategy) -> Result<()> {
        self.out.reviews = self
            .out
            .reviews
            .checked_add(1)
            .ok_or("review count overflow")?;
        self.observed.now = t;
        if let Some(b) = &self.observed.book {
            self.out.book_age_sum += t.0.saturating_sub(b.venue_time.0) as f64;
            if !self.out.book_age_sum.is_finite() {
                return Err("book age total is not finite".into());
            }
            self.out.book_age_n = self
                .out
                .book_age_n
                .checked_add(1)
                .ok_or("book age sample count overflow")?;
        }
        self.sample_market()?;
        if !self.value_wealth()? {
            self.out.unclosable_reviews = self
                .out
                .unclosable_reviews
                .checked_add(1)
                .ok_or("unclosable review count overflow")?;
        }
        if self.out.trace.is_some() {
            let mid_twice = self.venue.mid_twice()?;
            let (bid, ask) = self.venue.book.touch()?;
            let own = self.venue.book.own_orders();
            let at = |side, price| own.iter().any(|o| o.side == side && o.price == price);
            let external = |side| -> Result<i64> {
                Ok(self
                    .venue
                    .book
                    .levels(side)
                    .iter()
                    .try_fold(0i64, |sum, level| {
                        sum.checked_add(level.2)
                            .ok_or("trace external depth overflow")
                    })?)
            };
            let step = StepRecord {
                position: self.account.position_lots(),
                bid_external_lots: external(Side::Bid)?,
                ask_external_lots: external(Side::Ask)?,
                bid_at_touch: at(Side::Bid, bid),
                ask_at_touch: at(Side::Ask, ask),
                bought: 0,
                sold: 0,
                mid_twice,
                next_mid_twice: mid_twice,
            };
            let trace = self.out.trace.as_mut().ok_or("trace missing")?;
            if let Some(last) = trace.last_mut() {
                last.next_mid_twice = mid_twice;
            }
            trace.push(step);
        }
        for intent in strategy.review(&self.observed)? {
            let client_id = match &intent {
                Intent::Post { side, price, lots } => {
                    self.out.posts = self.out.posts.checked_add(1).ok_or("post count overflow")?;
                    let id = self.next_client_id;
                    self.next_client_id = self
                        .next_client_id
                        .checked_add(1)
                        .ok_or("client order id overflow")?;
                    self.observed.orders.insert(
                        id,
                        OwnOrder {
                            side: *side,
                            price: *price,
                            lots: *lots,
                            filled: 0,
                            state: OrderState::Pending,
                        },
                    );
                    id
                }
                Intent::Cancel { client_id } => {
                    let Some(o) = self.observed.orders.get_mut(client_id) else {
                        return Err("cancel of an order the strategy never sent".into());
                    };
                    if o.state == OrderState::Done || o.state == OrderState::CancelPending {
                        continue;
                    }
                    o.state = OrderState::CancelPending;
                    self.out.cancels = self
                        .out
                        .cancels
                        .checked_add(1)
                        .ok_or("cancel count overflow")?;
                    *client_id
                }
            };
            if let Some(at) = self.network.deliver_at(Path::Request, t)? {
                self.schedule(at, Item::Arrive { client_id, intent })?;
            }
        }
        let next = SimTime(
            t.0.checked_add(self.spec.review_interval_ns)
                .ok_or("review schedule time overflow")?,
        );
        if next < self.end {
            self.schedule(next, Item::Review)?;
        }
        Ok(())
    }

    fn sample_market(&mut self) -> Result<()> {
        let (b, a) = self.venue.book.touch()?;
        let mid_twice = b.checked_add(a).ok_or("market mid overflow")?;
        let spread = a.checked_sub(b).ok_or("market spread overflow")?;
        let m = &mut self.out.market;
        if let Some(last) = self.out.last_mid_twice {
            let d = mid_twice
                .checked_sub(last)
                .ok_or("market mid change overflow")? as f64
                / 2.0;
            m.realized_variance += d * d;
            if !m.realized_variance.is_finite() {
                return Err("realized variance is not finite".into());
            }
        }
        if self.out.last_mid_twice.is_none() {
            m.start_mid_twice = mid_twice;
        }
        m.end_mid_twice = mid_twice;
        let excursion = mid_twice
            .checked_sub(m.start_mid_twice)
            .and_then(i64::checked_abs)
            .ok_or("market mid excursion overflow")?;
        m.max_abs_excursion_twice = m.max_abs_excursion_twice.max(excursion);
        self.out.last_mid_twice = Some(mid_twice);
        let n = self.out.samples as f64;
        let depth = self
            .venue
            .side_depth(Side::Bid)?
            .checked_add(self.venue.side_depth(Side::Ask)?)
            .ok_or("venue total depth overflow")? as f64;
        m.mean_depth = (m.mean_depth * n + depth) / (n + 1.0);
        m.mean_spread = (m.mean_spread * n + spread as f64) / (n + 1.0);
        let mark_twice = self
            .venue
            .mark
            .checked_mul(2)
            .ok_or("mark price doubled overflow")?;
        let mark_gap = mark_twice
            .checked_sub(mid_twice)
            .and_then(i64::checked_abs)
            .ok_or("mark gap overflow")?;
        let gap = mark_gap as f64 / 2.0;
        m.mean_abs_mark_gap = (m.mean_abs_mark_gap * n + gap) / (n + 1.0);
        if !m.mean_depth.is_finite()
            || !m.mean_spread.is_finite()
            || !m.mean_abs_mark_gap.is_finite()
        {
            return Err("market summary is not finite".into());
        }
        self.out.samples = self
            .out
            .samples
            .checked_add(1)
            .ok_or("market sample count overflow")?;
        Ok(())
    }

    /// Between the session end and the arrival of the exit request at
    /// `until`: the market runs, own resting orders can still be filled,
    /// and requests already in flight arrive in their order. Nothing else
    /// queued (reviews, deliveries) matters any more.
    fn exit_latency(&mut self, process: &mut dyn MarketProcess, until: SimTime) -> Result<()> {
        loop {
            let next = self
                .queue
                .iter()
                .find(|(_, item)| matches!(item, Item::Arrive { .. }))
                .map(|(k, _)| *k)
                .filter(|k| k.0 <= until);
            let target = next.map_or(until, |k| k.0);
            while let Some(a) = process.step(&mut self.venue, target)? {
                self.on_applied(a)?;
            }
            self.venue.advance(target)?;
            let Some(key) = next else {
                return Ok(());
            };
            if let Some(Item::Arrive { client_id, intent }) = self.queue.remove(&key) {
                self.arrive(key.0, client_id, intent)?;
            }
        }
    }

    /// Disposition once the exit request has arrived: cancel own resting
    /// orders, then close the
    /// position with own market orders against the true book, paying the
    /// taker fee and the book's actual prices. When the external depth is
    /// not enough, the market keeps running in 100 ms steps (no new own
    /// quotes) for up to `RESOLUTION_STEPS`; still open after that is an
    /// error, never a valuation at a guessed price.
    fn close_position(&mut self, process: &mut dyn MarketProcess) -> Result<u32> {
        for o in self.venue.book.own_orders() {
            self.venue.book.cancel(o.id);
        }
        let mut steps = 0u32;
        loop {
            let position = self.account.position_lots();
            if position == 0 {
                return Ok(steps);
            }
            let side = if position > 0 { Side::Ask } else { Side::Bid };
            let magnitude = position
                .checked_abs()
                .ok_or("simulated close position magnitude overflow")?;
            let q = magnitude.min(self.venue.max_take(side.opposite())?);
            if q > 0 {
                let t = self.venue.time;
                let e = self.venue.book.market(Owner::Own, side, q, t)?;
                for f in &e.fills {
                    self.account
                        .fill(side, f.price, f.quantity, Liquidity::Taker)?;
                }
                continue;
            }
            if steps >= RESOLUTION_STEPS {
                return Err("position not closable within the resolution window".into());
            }
            steps = steps
                .checked_add(1)
                .ok_or("close resolution step count overflow")?;
            let until = SimTime(
                self.venue
                    .time
                    .0
                    .checked_add(100_000_000)
                    .ok_or("close resolution deadline overflow")?,
            );
            while process.step(&mut self.venue, until)?.is_some() {}
        }
    }

    fn publish(&mut self, t: SimTime) -> Result<()> {
        let levels = self.spec.book_levels;
        let top = |side| -> Vec<(i64, i64)> {
            self.venue
                .book
                .levels(side)
                .into_iter()
                .take(levels)
                .map(|(p, q, _)| (p, q))
                .collect()
        };
        let message = Message::Book {
            venue_time: t,
            bids: top(Side::Bid),
            asks: top(Side::Ask),
        };
        self.send(Path::Public, t, message)?;
        let next = SimTime(
            t.0.checked_add(self.spec.book_interval_ns)
                .ok_or("book publish time overflow")?,
        );
        if next < self.end {
            self.schedule(next, Item::Publish)?;
        }
        Ok(())
    }
}

/// Run one path of `spec` for `strategy`. The same seeds give the same
/// exogenous randomness to every strategy (common random numbers); the paths
/// still differ where the strategies' orders change the book.
pub fn run_path(
    spec: &PathSpec,
    account: &AccountSpec,
    strategy: &mut dyn Strategy,
    market_seed: u64,
    network_seed: u64,
) -> Result<PathOutcome> {
    run_path_inner(spec, account, strategy, market_seed, network_seed, false).map(|(o, _)| o)
}

/// As [`run_path`], also returning the per-review step trace.
pub fn run_path_traced(
    spec: &PathSpec,
    account: &AccountSpec,
    strategy: &mut dyn Strategy,
    market_seed: u64,
    network_seed: u64,
) -> Result<(PathOutcome, Vec<StepRecord>)> {
    run_path_inner(spec, account, strategy, market_seed, network_seed, true)
}

fn run_path_inner(
    spec: &PathSpec,
    account: &AccountSpec,
    strategy: &mut dyn Strategy,
    market_seed: u64,
    network_seed: u64,
    traced: bool,
) -> Result<(PathOutcome, Vec<StepRecord>)> {
    spec.validate()?;
    let end = spec.session_end()?;
    let mut process = spec.process.build(market_seed)?;
    let mut run = Run {
        spec,
        end,
        venue: Venue::new(&spec.venue)?,
        network: Network::new(spec.network.clone(), network_seed)?,
        account: Account::new(
            account.contract.clone(),
            account.fees,
            account.start_cash_atoms,
        )?,
        observed: Observed {
            cash_atoms: account.start_cash_atoms,
            ..Observed::default()
        },
        queue: BTreeMap::new(),
        seq: 0,
        client_to_venue: BTreeMap::new(),
        venue_to_client: BTreeMap::new(),
        next_client_id: 1,
        out: Counters {
            drawdown: Some(Drawdown::new(account.start_cash_atoms)),
            trace: traced.then(Vec::new),
            ..Counters::default()
        },
    };
    run.out.external_mid_twice = run.external_mid_twice()?;
    run.schedule(SimTime(0), Item::Publish)?;
    run.schedule(SimTime(spec.warmup_ns), Item::Review)?;
    // `validate` rejects settlements outside [warmup, end).
    for (i, f) in spec.funding.iter().enumerate() {
        run.schedule(f.at, Item::Funding(i))?;
    }
    run.schedule(end, Item::End)?;
    loop {
        let (&(t, seq), _) = run.queue.first_key_value().ok_or("empty schedule")?;
        // One market event at a time: it may schedule deliveries earlier
        // than the item at the head of the queue.
        if let Some(applied) = process.step(&mut run.venue, t)? {
            run.on_applied(applied)?;
            continue;
        }
        let item = run.queue.remove(&(t, seq)).ok_or("schedule changed")?;
        run.venue.advance(t)?;
        match item {
            Item::Review => run.review(t, strategy)?,
            Item::Publish => run.publish(t)?,
            Item::Funding(i) => {
                let rate = spec.funding[i].rate_millibp;
                let id = format!("funding/{}", t.0);
                let (delta, residual) = run.account.funding(&id, run.venue.mark, rate)?;
                run.send(
                    Path::Private,
                    t,
                    Message::Funding {
                        venue_time: t,
                        id,
                        delta_atoms: delta,
                        residual,
                    },
                )?;
            }
            Item::Arrive { client_id, intent } => run.arrive(t, client_id, intent)?,
            Item::Deliver(m) => run
                .observed
                .apply_with_contract(&m, &run.account.contract)?,
            Item::End => break,
        }
    }
    run.sample_market()?;
    let end_mid_twice = run.venue.mid_twice()?;
    let mut trace = run.out.trace.take().unwrap_or_default();
    if let Some(last) = trace.last_mut() {
        last.next_mid_twice = end_mid_twice;
    }
    let delivered_position = run.observed.position;
    // Reconciliation after the session: every in-flight private message.
    for item in run.queue.values() {
        if let Item::Deliver(m) = item
            && !m.is_public()
        {
            run.observed.apply_with_contract(m, &run.account.contract)?;
        }
    }
    let position = run.account.position_lots();
    let end_cash = run.account.economic_cash()?;
    let fees_before_exit = run.account.fees_atoms;
    let session_fill_lots = run.account.filled_lots;
    // The cancel-all and close request is sent at the session end and
    // arrives after the request latency (after any request in flight).
    let exit_started = run
        .network
        .deliver_at(Path::Request, end)?
        .ok_or("exit request lost")?;
    run.exit_latency(process.as_mut(), exit_started)?;
    run.hold_until(exit_started)?;
    let exit_position = run.account.position_lots();
    let exit_mid_twice = run.venue.mid_twice()?;
    let exit_delay_fill_lots = run
        .account
        .filled_lots
        .checked_sub(session_fill_lots)
        .ok_or("exit-delay fill count underflow")?;
    let exit_start_cash = run.account.economic_cash()?;
    let exit_start_booked_cash = run.account.cash();
    let cash_rounding_adjustment_atoms = exit_start_cash
        .checked_sub(exit_start_booked_cash)
        .ok_or("exit cash rounding adjustment overflow")?;
    let fees_before_close = run.account.fees_atoms;
    let exit_external_mid_twice = run.out.external_mid_twice;
    let exit_steps = run.close_position(process.as_mut())?;
    let resolved = run.account.economic_cash()?;
    let booked_exit_fee = run
        .account
        .fees_atoms
        .checked_sub(fees_before_close)
        .ok_or("exit fee delta underflow")?;
    let exit_proceeds = run
        .account
        .cash()
        .checked_sub(exit_start_booked_cash)
        .and_then(|value| value.checked_add(booked_exit_fee))
        .ok_or("exit proceeds overflow")?;
    let resolved_exit_delta = resolved
        .checked_sub(exit_start_cash)
        .ok_or("resolved exit cash delta overflow")?;
    let exit_taker_fee = exit_proceeds
        .checked_sub(resolved_exit_delta)
        .ok_or("exit taker fee overflow")?;
    let operating_cost = account.operating_cost(spec.duration_ns)?;
    let start = account.start_cash_atoms;
    let mut drawdown = run.out.drawdown.ok_or("drawdown tracker missing")?;
    drawdown.observe(resolved)?;
    let unvalued = run
        .out
        .unclosable_reviews
        .checked_add(run.out.unclosable_fill_points)
        .ok_or("unvalued point count overflow")?;
    let market = run.out.market.clone();
    let tick_lot = account.contract.notional(1, 1)?;
    let quoting_half_atoms = run
        .out
        .quoting_half_ticks
        .checked_mul(tick_lot)
        .ok_or("quoting PnL conversion overflow")?;
    let directional_half_atoms = run
        .out
        .directional_half_ticks
        .checked_mul(tick_lot)
        .ok_or("directional PnL conversion overflow")?;
    let exit_inventory_value = i128::from(exit_position)
        .checked_mul(i128::from(exit_external_mid_twice))
        .and_then(|value| value.checked_mul(tick_lot))
        .ok_or("exit inventory value overflow")?;
    let exit_half_atoms = resolved_exit_delta
        .checked_mul(2)
        .and_then(|value| value.checked_sub(exit_inventory_value))
        .ok_or("exit PnL decomposition overflow")?;
    let decomposition = PnlDecomposition {
        quoting_half_atoms,
        directional_half_atoms,
        maker_fees_atoms: fees_before_close,
        funding_atoms: run.account.funding_atoms,
        cash_rounding_adjustment_atoms,
        exit_half_atoms,
        operating_cost_atoms: operating_cost,
        inventory_lot_ns: run.out.inventory_lot_ns,
    };
    let wealth_twice_net = resolved
        .checked_sub(start)
        .and_then(|value| value.checked_sub(operating_cost))
        .and_then(|value| value.checked_mul(2))
        .ok_or("net wealth consistency overflow")?;
    if decomposition.twice_net()? != wealth_twice_net {
        return Err("P&L decomposition does not add up to the net".into());
    }
    let exit_delay_cash = exit_start_cash
        .checked_sub(end_cash)
        .ok_or("exit-delay cash delta overflow")?;
    let net = resolved
        .checked_sub(start)
        .and_then(|value| value.checked_sub(operating_cost))
        .ok_or("resolved net wealth overflow")?;
    let outcome = PathOutcome {
        strategy: strategy.name().into(),
        market_seed,
        network_seed,
        wealth: Wealth {
            start,
            end_cash,
            exit_delay_cash,
            exit_proceeds,
            exit_taker_fee,
            operating_cost,
            resolved,
            net,
            fees: fees_before_exit,
            funding: run.account.funding_atoms,
            max_drawdown: (unvalued == 0).then_some(drawdown.max),
            max_drawdown_closable: drawdown.max,
            max_drawdown_bound: drawdown.bound(),
            peak: drawdown.peak,
            valued_points: drawdown.points,
        },
        end_position: position,
        exit_started,
        exit_delay_fill_lots,
        exit_position,
        exit_mid_twice,
        exit_steps,
        filled_lots: session_fill_lots,
        reviews: run.out.reviews,
        posts: run.out.posts,
        cancels: run.out.cancels,
        rejects: run.out.rejects,
        unclosable_reviews: run.out.unclosable_reviews,
        unclosable_fill_points: run.out.unclosable_fill_points,
        extrapolated_points: run.out.extrapolated_points,
        max_extrapolated_lots: run.out.max_extrapolated_lots,
        mean_book_age_ns: (run.out.book_age_n > 0)
            .then(|| run.out.book_age_sum / run.out.book_age_n as f64),
        delivered_position,
        reconciled_position: run.observed.position,
        reconciled_fill_lots: run.observed.delivered_fill_lots,
        diagnostics: run.venue.diagnostics.clone(),
        network: run.network.stats.clone(),
        decomposition,
        market,
    };
    Ok((outcome, trace))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        delivery::{Fault, FaultWindow, Latency},
        strategy::{Maker, NoTrade},
    };

    pub(crate) fn venue() -> VenueConfig {
        VenueConfig {
            reference: 100_000,
            best_bid: 99_999,
            best_ask: 100_001,
            levels: 6,
            lots_per_level: 20,
            window: 12,
            cancel_law: crate::book::CancelLaw::Uniform,
        }
    }

    pub(crate) fn network(ms: u64) -> NetworkConfig {
        let l = Latency {
            fixed_ns: ms * 1_000_000,
            jitter_mean_ns: ms * 200_000,
        };
        NetworkConfig {
            public: l,
            private: l,
            request: l,
            faults: vec![],
        }
    }

    pub(crate) fn spec(seconds: u64) -> PathSpec {
        PathSpec {
            process: ProcessSpec::ModelConsistent(QrHawkesSpec::default()),
            venue: venue(),
            network: network(5),
            warmup_ns: 5 * crate::NANOS_PER_SECOND,
            duration_ns: seconds * crate::NANOS_PER_SECOND,
            review_interval_ns: 100_000_000,
            book_interval_ns: 100_000_000,
            book_levels: 10,
            funding: vec![],
            exit_depth: None,
        }
    }

    pub(crate) fn account() -> AccountSpec {
        AccountSpec {
            contract: ContractSpec::usdc_linear(),
            fees: FeeRates::binance_usdc_perpetual(4_000),
            start_cash_atoms: 0,
            operating_cost_atoms_per_second: 0,
        }
    }

    #[test]
    fn reviews_follow_the_time_grid() {
        let s = PathSpec {
            review_interval_ns: 300_000_000,
            ..spec(10)
        };
        let o = run_path(&s, &account(), &mut NoTrade, 1, 2).unwrap();
        // k * 0.3 s < 10 s for k = 0..=33.
        assert_eq!(o.reviews, 34);
    }

    #[test]
    fn no_trade_loses_exactly_the_operating_cost() {
        let a = AccountSpec {
            operating_cost_atoms_per_second: 1_000,
            ..account()
        };
        let o = run_path(&spec(10), &a, &mut NoTrade, 1, 2).unwrap();
        assert_eq!(o.filled_lots, 0);
        assert_eq!(o.wealth.net, -10_000);
        assert_eq!(o.wealth.operating_cost, 10_000);
    }

    #[test]
    fn a_maker_trades_and_its_books_reconcile() {
        let mut m = Maker::fixed_spread(1, 5);
        let o = run_path(&spec(30), &account(), &mut m, 3, 4).unwrap();
        assert!(o.filled_lots > 5, "{o:?}");
        assert_eq!(o.reconciled_position, o.end_position);
        assert_eq!(o.reconciled_fill_lots, o.filled_lots);
        assert!(o.end_position.abs() <= 5);
        // Maker fee is zero; the only fee is the exit taker fee.
        assert_eq!(o.wealth.fees, 0);
        assert_eq!(
            o.wealth.resolved,
            o.wealth.end_cash + o.wealth.exit_proceeds - o.wealth.exit_taker_fee
        );
        assert_eq!(o.wealth.net, o.wealth.resolved - o.wealth.start);
        if o.end_position != 0 {
            assert!(o.wealth.exit_taker_fee > 0);
        }
    }

    #[test]
    fn paths_with_different_seeds_differ_and_equal_seeds_repeat() {
        let s = spec(20);
        let a = account();
        let run = |m, n| run_path(&s, &a, &mut Maker::fixed_spread(1, 5), m, n).unwrap();
        let x = run(10, 20);
        assert_eq!(x, run(10, 20));
        let nets: Vec<i128> = (0..4).map(|k| run(100 + k, 200 + k).wealth.net).collect();
        assert!(nets.windows(2).any(|w| w[0] != w[1]), "{nets:?}");
    }

    /// The strategy only sees delivered messages: with every public message
    /// lost it never learns a touch and never quotes, though the market runs.
    #[test]
    fn decisions_use_only_delivered_information() {
        let mut s = spec(10);
        s.network.faults.push(FaultWindow {
            start: SimTime(0),
            end: SimTime(u64::MAX / 2),
            fault: Fault::PublicLoss { probability: 1.0 },
        });
        let o = run_path(&s, &account(), &mut Maker::fixed_spread(1, 5), 1, 2).unwrap();
        assert_eq!(o.posts, 0);
        assert!(o.diagnostics.exogenous_events > 100);
    }

    /// Latency changes what the strategy sees and therefore what it does.
    #[test]
    fn latency_changes_information_and_outcomes() {
        let fast = spec(30);
        let slow = PathSpec {
            network: network(150),
            ..spec(30)
        };
        let a = account();
        let f = run_path(&fast, &a, &mut Maker::fixed_spread(1, 5), 7, 8).unwrap();
        let s = run_path(&slow, &a, &mut Maker::fixed_spread(1, 5), 7, 8).unwrap();
        assert!(s.mean_book_age_ns.unwrap() > f.mean_book_age_ns.unwrap() + 50e6);
        assert_ne!((f.posts, f.wealth.net), (s.posts, s.wealth.net));
        assert!(s.rejects + s.cancels > 0);
    }

    #[test]
    fn an_outage_holds_private_messages_until_it_ends() {
        let mut s = spec(20);
        s.network.faults.push(FaultWindow {
            start: SimTime(8 * crate::NANOS_PER_SECOND),
            end: SimTime(14 * crate::NANOS_PER_SECOND),
            fault: Fault::Outage,
        });
        let o = run_path(&s, &account(), &mut Maker::fixed_spread(1, 5), 5, 6).unwrap();
        assert!(o.network.held_by_outage > 0);
        assert!(o.network.lost > 0);
        assert_eq!(o.reconciled_position, o.end_position);
    }

    /// Funding is a cash flow on the position at the settlement time: with
    /// the same seeds, the run with a funding rate differs from the run with
    /// a zero rate by exactly the booked funding, and positive rates charge
    /// longs.
    #[test]
    fn funding_moves_cash_of_a_positioned_account() {
        // A zero-rate settlement keeps the network draws aligned.
        let mut base = spec(20);
        base.funding.push(FundingEvent {
            at: SimTime(15 * crate::NANOS_PER_SECOND),
            rate_millibp: 0,
        });
        let mut funded = base.clone();
        funded.funding[0].rate_millibp = 10_000;
        let mut charged = 0;
        for seed in 0..6 {
            let mut m1 = Maker::inventory_sensitive(1, 5, 0.0);
            let mut m2 = Maker::inventory_sensitive(1, 5, 0.0);
            let with = run_path(&funded, &account(), &mut m1, seed, seed + 50).unwrap();
            let without = run_path(&base, &account(), &mut m2, seed, seed + 50).unwrap();
            assert_eq!(with.wealth.net - without.wealth.net, with.wealth.funding);
            if with.wealth.funding != 0 {
                charged += 1;
            }
        }
        assert!(charged > 0);
        let flat = run_path(&funded, &account(), &mut NoTrade, 1, 2).unwrap();
        assert_eq!(flat.wealth.funding, 0);
    }

    /// The session-end cancel-all and close is a request like any other: it
    /// reaches the venue after the request latency, and until then the
    /// resting own quotes can still be filled (not a zero-latency exit).
    #[test]
    fn the_exit_takes_the_request_latency() {
        let s = PathSpec {
            network: network(150),
            ..spec(20)
        };
        let end = s.session_end().unwrap();
        let mut late_fills = 0;
        for seed in 0..30 {
            let o = run_path(
                &s,
                &account(),
                &mut Maker::fixed_spread(1, 5),
                seed,
                seed + 9,
            )
            .unwrap();
            assert!(
                o.exit_started.0 >= end.0 + 150_000_000,
                "{:?}",
                o.exit_started
            );
            let w = &o.wealth;
            assert_eq!(
                w.resolved,
                w.end_cash + w.exit_delay_cash + w.exit_proceeds - w.exit_taker_fee
            );
            if o.exit_delay_fill_lots == 0 {
                assert_eq!(o.exit_position, o.end_position);
                assert_eq!(w.exit_delay_cash, 0);
            } else {
                assert_ne!(w.exit_delay_cash, 0);
            }
            late_fills += o.exit_delay_fill_lots;
        }
        assert!(
            late_fills > 0,
            "no quote was ever hit during the exit latency"
        );
    }

    /// A review at which the position cannot be closed against the visible
    /// external depth is the worst moment for the drawdown, so a path with
    /// such a review has no known drawdown; what is known is the lower bound
    /// over the closable reviews and the end.
    #[test]
    fn drawdown_is_unknown_when_a_review_was_unclosable() {
        let s = crate::scenarios::matrix(60)
            .into_iter()
            .find(|s| s.id == "adversarial_trend")
            .unwrap();
        let (mut unknown, mut known) = (0, 0);
        for seed in 0..3 {
            let o = run_path(
                &s.path,
                &account(),
                &mut Maker::fixed_spread(1, 5),
                stream_seed(1, &s.id, seed, "market"),
                stream_seed(1, &s.id, seed, "network"),
            )
            .unwrap();
            let w = &o.wealth;
            assert!(w.max_drawdown_closable >= 0);
            assert!(w.max_drawdown_closable >= w.start - w.resolved);
            if o.unclosable_reviews + o.unclosable_fill_points > 0 {
                assert_eq!(w.max_drawdown, None, "{o:?}");
                unknown += 1;
            } else {
                assert_eq!(w.max_drawdown, Some(w.max_drawdown_closable));
                known += 1;
            }
        }
        assert!(unknown > 0, "{known} paths, none with an unclosable review");
        let flat = run_path(&spec(10), &account(), &mut NoTrade, 1, 2).unwrap();
        assert_eq!(flat.unclosable_reviews, 0);
        assert_eq!(flat.wealth.max_drawdown, Some(0));
    }

    /// With a depth extrapolation every path has a drawdown bound: at least
    /// the lower bound over the closable points, the exact drawdown when
    /// every point was closable, and every unclosable point valued as a
    /// range. The valuation does not change the path itself, and a thinner
    /// assumed depth never gives a smaller bound.
    #[test]
    fn every_path_has_a_conservative_drawdown_bound() {
        let s = crate::scenarios::matrix(60)
            .into_iter()
            .find(|s| s.id == "adversarial_trend")
            .unwrap();
        let w = s.path.venue.window;
        let with = |lots| PathSpec {
            exit_depth: Some(DepthExtrapolation {
                window: w,
                lots,
                per_ticks: w + 1,
            }),
            ..s.path.clone()
        };
        let (dense, thin) = (with(w + 1), with(1));
        let mut strict = 0;
        for seed in 0..3 {
            let run = |spec: &PathSpec| {
                run_path(
                    spec,
                    &account(),
                    &mut Maker::fixed_spread(1, 5),
                    stream_seed(1, &s.id, seed, "market"),
                    stream_seed(1, &s.id, seed, "network"),
                )
                .unwrap()
            };
            let (plain, d, t) = (run(&s.path), run(&dense), run(&thin));
            assert_eq!(plain.wealth.net, d.wealth.net);
            assert_eq!(
                plain.wealth.max_drawdown_closable,
                d.wealth.max_drawdown_closable
            );
            let unclosable = d.unclosable_reviews + d.unclosable_fill_points;
            assert_eq!(d.extrapolated_points, unclosable);
            assert_eq!(plain.extrapolated_points, 0);
            let b = d.wealth.max_drawdown_bound.unwrap();
            assert!(b >= d.wealth.max_drawdown_closable, "{:?}", d.wealth);
            assert!(t.wealth.max_drawdown_bound.unwrap() >= b);
            if unclosable == 0 {
                assert_eq!(Some(b), d.wealth.max_drawdown);
                assert_eq!(plain.wealth.max_drawdown_bound, Some(b));
            } else {
                assert!(d.max_extrapolated_lots > 0);
                assert_eq!(d.wealth.max_drawdown, None);
                assert_eq!(plain.wealth.max_drawdown_bound, None);
                strict += usize::from(b > d.wealth.max_drawdown_closable);
            }
        }
        assert!(
            strict > 0,
            "no path where the bound exceeds the lower bound"
        );
        // The running bound takes the peak from the high values and the
        // trough from the low ones.
        let mut r = Drawdown::new(0);
        r.observe(100).unwrap();
        r.observe_range(40, 300).unwrap();
        r.observe(250).unwrap();
        // The range itself counts: 300 - 40, not only peak to later trough.
        assert_eq!((r.max, r.bound_max, r.bound()), (0, 260, Some(260)));
        r.observe_range(-10, 20).unwrap();
        assert_eq!(r.bound(), Some(310));
        r.bounded = false;
        assert_eq!(r.bound(), None);
    }

    /// Review: for any wealth series consistent with the observed points
    /// (exact where closable, anywhere in [low, high] where not), the true
    /// peak-to-trough drawdown lies between the closable lower bound and the
    /// reported bound; the bound is attained by some consistent series.
    #[test]
    fn review_the_drawdown_bound_covers_every_consistent_series() {
        use mm_core::joint::numeric::Random;
        let mut rng = Random::new(77);
        let mut pick = |n: i128| ((rng.uniform() * n as f64) as i128).min(n - 1);
        let truth = |w: &[i128]| {
            let (mut peak, mut dd) = (w[0], 0);
            for v in w {
                peak = peak.max(*v);
                dd = dd.max(peak - v);
            }
            dd
        };
        let (mut loose, mut tight) = (0, 0);
        for _ in 0..2_000 {
            let mut d = Drawdown::new(0);
            // (low, high) per point; low == high where exact.
            let mut points = vec![(0, 0)];
            for _ in 0..(1 + pick(12)) {
                let low = pick(2_001) - 1_000;
                if pick(3) == 0 {
                    let high = low + pick(500);
                    d.observe_range(low, high).unwrap();
                    points.push((low, high));
                } else {
                    d.observe(low).unwrap();
                    points.push((low, low));
                }
            }
            let bound = d.bound().unwrap();
            let mut worst = 0;
            for _ in 0..40 {
                let w: Vec<i128> = points
                    .iter()
                    .map(|(l, h)| match pick(3) {
                        0 => *l,
                        1 => *h,
                        _ => l + pick(h - l + 1),
                    })
                    .collect();
                let dd = truth(&w);
                assert!(d.max <= dd && dd <= bound, "{points:?} {w:?}");
                worst = worst.max(dd);
            }
            // The bound is the supremum over series that may take a point's
            // high as a peak and its low as a later trough: reached when a
            // range point's own high and low are not both needed.
            let exact: Vec<i128> = points.iter().map(|p| p.0).collect();
            assert!(truth(&exact) <= bound);
            loose += usize::from(worst < bound);
            tight += usize::from(worst == bound);
        }
        assert!(loose > 0 && tight > 0, "{loose} {tight}");
    }

    /// The P&L split adds up to the net exactly on every path (the runner
    /// checks it), and its parts mean what they say: no trade has only the
    /// operating cost; quoting at the touch buys below and sells above the
    /// external mid, so its quoting part is positive while the adverse
    /// moves after fills make its directional part negative; and holding a
    /// long through a rally earns in the directional part.
    #[test]
    fn the_pnl_split_adds_up_and_means_what_it_says() {
        let a = AccountSpec {
            operating_cost_atoms_per_second: 7,
            ..account()
        };
        let flat = run_path(&spec(10), &a, &mut NoTrade, 1, 2).unwrap();
        let p = &flat.decomposition;
        assert_eq!(
            (
                p.quoting_half_atoms,
                p.directional_half_atoms,
                p.exit_half_atoms
            ),
            (0, 0, 0)
        );
        assert_eq!(p.operating_cost_atoms, 70);
        assert_eq!(p.twice_net().unwrap(), 2 * flat.wealth.net);
        let (mut quoting, mut directional) = (0i128, 0i128);
        for seed in 0..4 {
            let o = run_path(
                &spec(30),
                &a,
                &mut Maker::fixed_spread(1, 5),
                seed,
                seed + 9,
            )
            .unwrap();
            let p = &o.decomposition;
            assert_eq!(p.twice_net().unwrap(), 2 * o.wealth.net);
            assert_eq!(p.maker_fees_atoms, o.wealth.fees);
            assert_eq!(p.funding_atoms, o.wealth.funding);
            quoting += p.quoting_half_atoms;
            directional += p.directional_half_atoms;
        }
        assert!(quoting > 0 && directional < 0, "{quoting} {directional}");
        let rally = crate::scenarios::matrix(30)
            .into_iter()
            .find(|s| s.id == "rally")
            .unwrap();
        let mut held = 0i128;
        for seed in 0..4 {
            let o = run_path(&rally.path, &a, &mut HoldLong, seed, seed + 9).unwrap();
            assert_eq!(o.decomposition.twice_net().unwrap(), 2 * o.wealth.net);
            held += o.decomposition.directional_half_atoms;
        }
        assert!(held > 0, "{held}");
    }

    /// The split records the inventory's time integral `int Q dt` until the
    /// exit request arrives, which prices a calibrated drift: zero without
    /// a position, and between reviews the position moves only by fills,
    /// so the integral of the review-time positions (each held to the next
    /// review, the last to the exit start) is within one review interval
    /// per filled lot of it.
    #[test]
    fn the_split_records_the_inventory_time_integral() {
        let a = account();
        let flat = run_path(&spec(10), &a, &mut NoTrade, 1, 2).unwrap();
        assert_eq!(flat.decomposition.inventory_lot_ns, 0);
        // Bids fill readily in a decline.
        let decline = crate::scenarios::matrix(30)
            .into_iter()
            .find(|s| s.id == "decline")
            .unwrap();
        for seed in 0..3 {
            let (o, trace) =
                run_path_traced(&decline.path, &a, &mut HoldLong, seed, seed + 9).unwrap();
            let step = decline.path.review_interval_ns as i128;
            let last = decline.path.warmup_ns as i128 + step * (trace.len() as i128 - 1);
            let mut sampled: i128 = trace[..trace.len() - 1]
                .iter()
                .map(|s| i128::from(s.position) * step)
                .sum();
            sampled +=
                i128::from(trace.last().unwrap().position) * (o.exit_started.0 as i128 - last);
            let fills = i128::from(o.filled_lots + o.exit_delay_fill_lots);
            let got = o.decomposition.inventory_lot_ns;
            assert!(got > 0, "{got}");
            assert!(
                (got - sampled).abs() <= fills * step,
                "{got} vs {sampled}, {fills} lots"
            );
            let span = o.exit_started.0 as i128 - decline.path.warmup_ns as i128;
            assert!(got <= 5 * span);
        }
    }

    /// Joins the best bid until long `BASELINE_MAX_LOTS` and holds.
    struct HoldLong;
    impl Strategy for HoldLong {
        fn name(&self) -> &'static str {
            "hold long"
        }
        fn review(&mut self, o: &Observed) -> Result<Vec<Intent>> {
            let Some((bid, _)) = o.book.as_ref().and_then(|b| b.touch()) else {
                return Ok(Vec::new());
            };
            let open = o.open_lots(Side::Bid);
            if o.position + open < crate::scenarios::BASELINE_MAX_LOTS {
                Ok(vec![Intent::Post {
                    side: Side::Bid,
                    price: bid,
                    lots: 1,
                }])
            } else {
                Ok(Vec::new())
            }
        }
    }

    /// The drawdown is peak to trough, max_t (max_{s<=t} W_s - W_t), not the
    /// fall below the start: 0 -> +3000 -> +500 is a 2500 drawdown.
    #[test]
    fn drawdown_is_measured_from_the_running_peak() {
        let mut d = Drawdown::new(0);
        for w in [0, 3_000, 500] {
            d.observe(w).unwrap();
        }
        assert_eq!(d.peak, 3_000);
        assert_eq!(d.max, 2_500);
        let mut below = Drawdown::new(100);
        for w in [40, 70, 10, 90] {
            below.observe(w).unwrap();
        }
        assert_eq!((below.peak, below.max), (100, 90));
        // On simulated paths: at least the fall from the peak to the end,
        // and valued at own fills as well as on the review grid.
        let mut fallen = 0;
        for seed in 0..6 {
            let o = run_path(
                &spec(20),
                &account(),
                &mut Maker::fixed_spread(1, 5),
                seed,
                seed + 1,
            )
            .unwrap();
            let w = &o.wealth;
            assert!(w.peak >= w.start);
            assert!(w.max_drawdown_closable >= w.peak - w.resolved, "{w:?}");
            assert!(
                w.valued_points > o.reviews,
                "{} {}",
                w.valued_points,
                o.reviews
            );
            if w.max_drawdown_closable > (w.start - w.resolved).max(0) {
                fallen += 1;
            }
        }
        assert!(fallen > 0);
    }

    /// A settlement the session never reaches is a configuration error, not
    /// something to drop silently.
    #[test]
    fn funding_outside_the_session_is_rejected() {
        let s = spec(10);
        for at in [
            SimTime(0),
            SimTime(s.warmup_ns - 1),
            s.session_end().unwrap(),
            SimTime(s.session_end().unwrap().0 + 1),
        ] {
            let mut bad = s.clone();
            bad.funding.push(FundingEvent {
                at,
                rate_millibp: 1_000,
            });
            assert!(
                run_path(&bad, &account(), &mut NoTrade, 1, 2).is_err(),
                "{at:?}"
            );
        }
        let mut ok = s.clone();
        ok.funding.push(FundingEvent {
            at: SimTime(s.warmup_ns),
            rate_millibp: 1_000,
        });
        run_path(&ok, &account(), &mut NoTrade, 1, 2).unwrap();
    }

    #[test]
    fn stream_seeds_are_distinct() {
        let a = stream_seed(1, "s", 0, "market");
        assert_eq!(a, 6_608_034_155_595_037_846);
        assert_ne!(a, stream_seed(1, "s", 1, "market"));
        assert_ne!(a, stream_seed(1, "s", 0, "network"));
        assert_ne!(a, stream_seed(1, "t", 0, "market"));
        assert_ne!(a, stream_seed(2, "s", 0, "market"));
        assert_eq!(a, stream_seed(1, "s", 0, "market"));
    }
}
