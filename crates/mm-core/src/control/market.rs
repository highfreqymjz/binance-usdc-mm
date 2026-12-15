//! `MarketState::apply` (final design §14.2): the traded instrument’s public market
//! coordinates the Trader keeps from its authoritative facts — the analytic
//! Hawkes memory of the aggressor stream, the baseline covariates, the touch
//! and the coverage of all of them. Shared by every candidate of a decision;
//! never per branch.
use super::model::{MarketFeature, MarketLaw, Model};
use crate::Result;
use crate::facts::{Book, PublicTrade};
use crate::joint::hawkes::{Mark, Memory};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The analytic public memory and covariates under one installed model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketState {
    pub(crate) flow: Option<super::flow::Flow>,
    pub model_sha256: String,
    /// Hawkes memory on the model clock (seconds since its origin).
    pub memory: Memory,
    /// Baseline covariates in `MarketLaw::features` order.
    /// Absent while the displayed own-quantity bounds disagree in a
    /// consumed level. Excitation is still observed during that interval.
    #[serde(deserialize_with = "Option::deserialize")]
    pub features: Option<Vec<f64>>,
    /// Why the market coordinates cannot support new risk, if so: a missing
    /// or stale input, an identified gap, an uncovered interval.
    pub degraded: Option<String>,
    /// Receipt clock of the last aggregate trade excited into the memory.
    pub last_trade_receive_ns: Option<u64>,
    /// Aggregate trades excited since the state was formed.
    pub trades: u64,
    /// The cut before which public history was omitted, while its memory
    /// is not yet initialized: the omitted prehistory's expectation is the
    /// law's stationary conditional mean at the covariates, which exist
    /// only once the book is observed. The first observation adds that
    /// mean, decayed from this cut, to the memory and clears it
    /// (`model::PrehistoryInitialization`). None: nothing omitted, or
    /// already initialized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_prehistory_from_ns: Option<u64>,
}
impl MarketState {
    pub fn flow_metrics(&self, out: &mut Vec<(&'static str, i128)>) {
        if let Some(flow) = &self.flow {
            flow.metrics(out);
        }
    }

    /// A state formed at `now_ns` from rest: the memory is empty until real
    /// trades excite it, and the covariates are unobserved (degraded) until
    /// `observe_book` runs.
    pub fn new(model: &Model, model_sha256: String, now_ns: u64) -> Result<Self> {
        let time = model.model_time(now_ns)?;
        Ok(Self {
            flow: None,
            model_sha256,
            memory: Memory::empty(&model.market.parameters, time)?,
            features: None,
            degraded: Some("market covariates not yet observed".into()),
            last_trade_receive_ns: None,
            trades: 0,
            omitted_prehistory_from_ns: None,
        })
    }

    /// Add the omitted prehistory's expectation once the covariates exist:
    /// E[h_jk] at the cut (`Parameters::stationary_mean_memory`), decayed by
    /// e^{−β_k(t − t_cut)} to the memory's time t. Excitation is linear in
    /// h, so the expectation of the memory given the observed trades and
    /// an omitted stationary prehistory is the observed memory plus this
    /// decayed mean.
    fn initialize_prehistory(&mut self, law: &MarketLaw) -> Result<()> {
        let Some(cut_ns) = self.omitted_prehistory_from_ns else {
            return Ok(());
        };
        let cut = law.model_time(cut_ns)?;
        if cut > self.memory.time {
            return Err("omitted prehistory cut follows the market memory".into());
        }
        let mean = law.parameters.stationary_mean_memory(
            self.features.as_deref().ok_or("missing initial market coordinates")?,
        )?;
        let elapsed = self.memory.time - cut;
        let mut h = self.memory.h.clone();
        for (channel, means) in h.iter_mut().zip(&mean) {
            for ((value, mean), beta) in channel.iter_mut().zip(means).zip(&law.parameters.beta) {
                *value += mean * (-beta * elapsed).exp();
            }
        }
        self.memory = Memory::from_state(&law.parameters, self.memory.time, h)?;
        self.omitted_prehistory_from_ns = None;
        Ok(())
    }
    /// Advance the memory's decay to `now_ns` without an event.
    pub fn advance(&mut self, law: &MarketLaw, now_ns: u64) -> Result<()> {
        let time = law.model_time(now_ns)?;
        if time > self.memory.time {
            self.memory.advance(&law.parameters, time)?;
        }
        Ok(())
    }
    /// One received aggregate trade excites its aggressor channel with its
    /// full aggregate quantity in lots (the law was fitted on `q`; `nq`
    /// serves the own queue, not the public intensity).
    pub fn observe_trade(&mut self, law: &MarketLaw, trade: &PublicTrade, lot: i64) -> Result<()> {
        if lot <= 0 || trade.quantity <= 0 || trade.quantity % lot != 0 {
            return Err("aggregate trade quantity is not a lot multiple".into());
        }
        if self
            .last_trade_receive_ns
            .is_some_and(|last| trade.receive_ns < last)
        {
            return Err("aggregate trade receipt precedes the memory clock".into());
        }
        self.advance(law, trade.receive_ns)?;
        let channel = law.channel_for_aggressor(trade.side)?;
        self.memory.excite(
            &law.parameters,
            channel,
            &Mark {
                quantity: trade.quantity / lot,
                offset: 0,
            },
        )?;
        if let Some(flow) = &mut self.flow {
            flow.print(trade);
        }
        self.last_trade_receive_ns = Some(trade.receive_ns);
        self.trades = self.trades.saturating_add(1);
        Ok(())
    }
    /// Refresh the covariates from the canonical book without own displayed
    /// quantities. A book that cannot supply them degrades the state.
    pub fn observe_book(
        &mut self,
        law: &MarketLaw,
        book: &Book,
        own_displayed: &BTreeMap<(i64, i64), i128>,
        certain: &BTreeMap<(i64, i64), i128>,
    ) -> Result<()> {
        let observed = law.features.iter().filter_map(|feature| match feature {
            MarketFeature::DepthImbalance { levels } => Some(*levels),
            MarketFeature::Intercept => None,
        }).max().unwrap_or(0);
        let ambiguous = ambiguous_depth(book, own_displayed, certain, observed.max(1));
        if ambiguous {
            if let Some(flow) = &mut self.flow { flow.suspend(); }
            if observed > 0 {
                self.features = None;
                self.degraded = self.omitted_prehistory_from_ns
                    .map(|_| "initial depth attribution unavailable".into());
                return Ok(());
            }
        }
        let mut features = Vec::with_capacity(law.features.len());
        for feature in &law.features {
            match feature {
                MarketFeature::Intercept => features.push(1.0),
                MarketFeature::DepthImbalance { levels } => {
                    let Some(value) = depth_imbalance(book, *levels, own_displayed)? else {
                        self.degrade("depth imbalance unavailable");
                        return Ok(());
                    };
                    features.push(value);
                }
            }
        }
        if !ambiguous {
            super::flow::Flow::observe(
                &mut self.flow, book, own_displayed, features.get(1).copied().unwrap_or_default(),
            );
        }
        self.features = Some(features);
        self.initialize_prehistory(law)?;
        self.degraded = None;
        Ok(())
    }
    pub fn degrade(&mut self, reason: impl Into<String>) {
        self.flow = None;
        self.features = None;
        self.degraded = Some(reason.into());
    }
}

/// Signed depth imbalance over `levels` price levels per side of the
/// canonical book, excluding own displayed quantity: (bid − ask)/(bid + ask).
/// None when a side is empty within coverage or the book is invalid.
pub fn depth_imbalance(
    book: &Book,
    levels: usize,
    own_displayed: &BTreeMap<(i64, i64), i128>,
) -> Result<Option<f64>> {
    if levels == 0 {
        return Err("depth imbalance needs at least one level".into());
    }
    let mut value = None;
    walk_depth(book, own_displayed, own_displayed, levels, |n, total| {
        if n == levels {
            value = total.and_then(imbalance);
        }
    });
    Ok(value)
}

/// External cumulative imbalance at dyadic scales plus the installed
/// scale. The book itself remains full depth. Never infer a missing level.
pub fn depth_imbalances(
    book: &Book,
    own_displayed: &BTreeMap<(i64, i64), i128>,
    certain: &BTreeMap<(i64, i64), i128>,
    installed: usize,
) -> BTreeMap<usize, Option<f64>> {
    let mut out = BTreeMap::new();
    walk_depth(book, own_displayed, certain, usize::MAX, |levels, total| {
        if levels.is_power_of_two() || levels == installed {
            out.insert(levels, total.and_then(imbalance));
        }
    });
    out
}

fn imbalance([b, a]: [i128; 2]) -> Option<f64> {
    (b + a > 0).then(|| (b - a) as f64 / (b + a) as f64)
}

// A displayed price occupied solely by us is not an external level.
// An uncertain price consumes an unknown rank. All deeper cumulative
// observations on that side then lack an identified external quantity.
fn external_levels<'a>(
    side: i64,
    prices: impl Iterator<Item = (&'a i64, &'a i64)> + 'a,
    upper: &'a BTreeMap<(i64, i64), i128>,
    certain: &'a BTreeMap<(i64, i64), i128>,
) -> impl Iterator<Item = Option<(i64, i128)>> + 'a {
    let has_own = !upper.is_empty() || !certain.is_empty();
    prices.filter_map(move |(&price, &quantity)| {
        let mut external = i128::from(quantity);
        if has_own {
            let key = (side, price);
            let own = upper.get(&key);
            if own != certain.get(&key) {
                return Some(None);
            }
            external -= own.copied().unwrap_or_default();
        }
        (external > 0).then_some(Some((price, external)))
    })
}

fn covered_levels<'a>(
    book: &'a Book,
    upper: &'a BTreeMap<(i64, i64), i128>,
    certain: &'a BTreeMap<(i64, i64), i128>,
) -> Option<(
    impl Iterator<Item = Option<(i64, i128)>> + 'a,
    impl Iterator<Item = Option<(i64, i128)>> + 'a,
)> {
    let coverage = book.coverage.as_ref().filter(|_| book.invalid.is_none())?;
    let bids = book.bids.iter().rev().take_while(move |(price, _)| **price >= coverage.bid_floor);
    let asks = book.asks.iter().take_while(move |(price, _)| **price <= coverage.ask_ceiling);
    Some((external_levels(1, bids, upper, certain), external_levels(-1, asks, upper, certain)))
}

pub fn ambiguous_depth(
    book: &Book,
    upper: &BTreeMap<(i64, i64), i128>,
    certain: &BTreeMap<(i64, i64), i128>,
    levels: usize,
) -> bool {
    if upper == certain { return false; }
    let Some((bids, asks)) = covered_levels(book, upper, certain) else { return false };
    bids.take(levels).chain(asks.take(levels)).any(|level| level.is_none())
}

pub(super) fn external_best(
    book: &Book,
    own: &BTreeMap<(i64, i64), i128>,
) -> Option<[(i64, i128); 2]> {
    let (mut bids, mut asks) = covered_levels(book, own, own)?;
    Some([bids.next()??, asks.next()??])
}

fn walk_depth(
    book: &Book,
    own_displayed: &BTreeMap<(i64, i64), i128>,
    certain: &BTreeMap<(i64, i64), i128>,
    limit: usize,
    mut observe: impl FnMut(usize, Option<[i128; 2]>),
) {
    let Some((bids, asks)) = covered_levels(book, own_displayed, certain) else { return };
    let mut total = Some([0i128; 2]);
    for (index, (bid, ask)) in bids.zip(asks).take(limit).enumerate() {
        total = match (total, bid, ask) {
            (Some([b, a]), Some((_, x)), Some((_, y))) => Some([b + x, a + y]),
            _ => None,
        };
        observe(index + 1, total);
    }
}

/// What the one-step kernel reads of the public market at a decision: the
/// touch in ticks, the displayed depth at and behind it without own orders,
/// in lots, and the mark in ticks. All from committed facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Touch {
    pub bid_ticks: i64,
    pub ask_ticks: i64,
    /// Displayed lots at the best bid (0) and best ask (1) excluding own.
    pub depth_lots: [i64; 2],
    /// Ticks from the touch to the next displayed level on each side; the
    /// coverage edge when no further level is displayed.
    pub next_gap_ticks: [i64; 2],
    /// Displayed lots at that next level, excluding own.
    pub next_depth_lots: [i64; 2],
    /// The Official Mark in ticks at the venue's own precision: an
    /// enclosure of the exact decimal, the M of every M − p valuation edge.
    pub mark_ticks: super::interval::Interval,
    /// The Official Mark rounded down to a tick: the model's market-support
    /// coordinate (`OfficialMark::floor_ticks`).
    pub mark_floor_ticks: i64,
    /// The Official Mark rounded up to a price atom: the integer price
    /// margin is bounded at (`OfficialMark::margin_atoms`).
    pub margin_mark_atoms: i64,
}
impl Touch {
    pub fn spread_ticks(&self) -> i64 {
        self.ask_ticks - self.bid_ticks
    }
    /// The external touch mid in ticks: the price the conditional response
    /// (`joint::response`) is learned on and the prediction price
    /// M̃ = mid + Ψ(L; h) starts from.
    pub fn mid_ticks(&self) -> f64 {
        (self.bid_ticks as f64 + self.ask_ticks as f64) / 2.0
    }
    /// The touch of a canonical book with own displayed quantity removed.
    pub fn of_book(
        book: &Book,
        own_displayed: &BTreeMap<(i64, i64), i128>,
        mark: &crate::facts::OfficialMark,
        tick: i64,
        lot: i64,
    ) -> Result<Self> {
        Self::of_book_with(
            book,
            |side, price| own_displayed.get(&(side, price)).copied().unwrap_or(0),
            mark,
            tick,
            lot,
        )
    }

    /// `of_book` with the own displayed quantity at (side, price atoms)
    /// read through `own` (the Core's index with a prepared plan's orders
    /// over it, `State::external_touch_with`).
    pub(crate) fn of_book_with(
        book: &Book,
        own: impl Fn(i64, i64) -> i128,
        mark: &crate::facts::OfficialMark,
        tick: i64,
        lot: i64,
    ) -> Result<Self> {
        use super::interval::Interval;
        if book.invalid.is_some() {
            return Err("canonical book invalid".into());
        }
        let coverage = book
            .coverage
            .as_ref()
            .ok_or("canonical book lacks coverage")?;
        if tick <= 0 || lot <= 0 || !mark.valid() {
            return Err("invalid units or mark".into());
        }
        let (mark_numerator, mark_denominator) = mark.exact_ticks(tick)?;
        let mark_ticks = Interval::from_integer(mark_numerator)
            .div_positive(Interval::from_integer(mark_denominator))?;
        let external = |side: i64, price: i64, quantity: i64| -> i64 {
            ((i128::from(quantity) - own(side, price)).max(0) / i128::from(lot)) as i64
        };
        // The touch excluding own quantity: the best level with external depth.
        let mut bids = book
            .bids
            .iter()
            .rev()
            .filter(|(p, _)| **p >= coverage.bid_floor)
            .map(|(p, q)| (*p, external(1, *p, *q)))
            .filter(|(_, q)| *q > 0);
        let mut asks = book
            .asks
            .iter()
            .filter(|(p, _)| **p <= coverage.ask_ceiling)
            .map(|(p, q)| (*p, external(-1, *p, *q)))
            .filter(|(_, q)| *q > 0);
        let (bid, bid_depth) = bids.next().ok_or("no external bid within coverage")?;
        let (ask, ask_depth) = asks.next().ok_or("no external ask within coverage")?;
        let (bid_next, bid_next_depth) = bids.next().unwrap_or((coverage.bid_floor - tick, 0));
        let (ask_next, ask_next_depth) = asks.next().unwrap_or((coverage.ask_ceiling + tick, 0));
        if bid % tick != 0 || ask % tick != 0 || bid >= ask {
            return Err("crossed or off-tick external touch".into());
        }
        Ok(Self {
            bid_ticks: bid / tick,
            ask_ticks: ask / tick,
            depth_lots: [bid_depth, ask_depth],
            next_gap_ticks: [
                ((bid - bid_next) / tick).max(1),
                ((ask_next - ask) / tick).max(1),
            ],
            next_depth_lots: [bid_next_depth, ask_next_depth],
            mark_ticks,
            mark_floor_ticks: mark.floor_ticks(tick)?,
            margin_mark_atoms: mark.margin_atoms()?,
        })
    }
}
