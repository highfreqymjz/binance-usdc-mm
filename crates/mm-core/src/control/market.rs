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
    pub(crate) evaluation: super::evaluation::Evaluation,
    pub(crate) calibration: super::fair::Calibration,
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
    pub(crate) fn observe_depth_marks(&mut self, law: &MarketLaw, at: u64,
        marks: &[(crate::joint::hawkes::EventKind, i64)]) -> Result<()> {
        self.advance(law, at)?;
        for &(kind, quantity) in marks {
            if let Some(channel) = law.parameters.channel_index(kind) {
                self.memory.excite(&law.parameters, channel, &Mark { quantity, offset: 0 })?;
            }
        }
        Ok(())
    }

    /// A state formed at `now_ns` from rest: the memory is empty until real
    /// trades excite it, and the covariates are unobserved (degraded) until
    /// `observe_book` runs.
    pub fn new(model: &Model, model_sha256: String, now_ns: u64) -> Result<Self> {
        let time = model.model_time(now_ns)?;
        Ok(Self {
            evaluation: Default::default(),
            calibration: Default::default(),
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
        let mean = law.parameters.stationary_mean_memory(
            self.features.as_deref().ok_or("missing initial market coordinates")?,
        )?;
        self.memory = self.memory.with_decayed_prior(&law.parameters, cut, &mean)?;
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
    pub fn observe_trade(&mut self, law: &MarketLaw, trade: &PublicTrade, lot: i64, distance: Option<u64>) -> Result<()> {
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
        if distance.is_none() {
            self.calibration.interrupt();
            self.evaluation.interrupt();
            self.features=None;
            self.degraded=Some("unidentified trade distance".into());
        }
        if let Some(distance) = distance {
            let kind = crate::joint::hawkes::EventKind::trade(trade.side < 0, distance);
            if let Some(channel) = law.parameters.channel_index(kind) {
                self.calibration.trade(kind.impact_index().ok_or("invalid trade impact row")?,trade.receive_ns)?;
                self.evaluation.trade(trade.side);
                self.memory.excite(&law.parameters, channel, &Mark { quantity: trade.quantity / lot, offset: 0 })?;
            }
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
        let depth = DepthView::new(book, own_displayed, certain);
        if observed > 0 && depth.as_ref().is_some_and(|view| view.ambiguous(observed)) {
            self.features = None;
            self.degraded = self.omitted_prehistory_from_ns
                .map(|_| "initial depth attribution unavailable".into());
            return Ok(());
        }
        let mut features = Vec::with_capacity(law.features.len());
        for feature in &law.features {
            match feature {
                MarketFeature::Intercept => features.push(1.0),
                MarketFeature::DepthImbalance { levels } => {
                    if *levels == 0 { return Err("depth imbalance needs at least one level".into()); }
                    let Some(value) = depth.as_ref().and_then(|d| d.imbalance(*levels)).flatten() else {
                        self.degrade("depth imbalance unavailable");
                        return Ok(());
                    };
                    features.push(value);
                }
            }
        }
        self.features = Some(features);
        self.initialize_prehistory(law)?;
        self.degraded = None;
        Ok(())
    }
    pub fn degrade(&mut self, reason: impl Into<String>) {
        self.features = None;
        self.calibration = Default::default();
        self.evaluation = Default::default();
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
    let Some(depth) = DepthView::new(book, own_displayed, own_displayed) else {
        return Ok(None);
    };
    Ok(depth.imbalance(levels).flatten())
}

/// External cumulative imbalance at dyadic scales plus the installed
/// scale. Missing coverage has no entry. Ambiguous coverage has None.
pub fn depth_imbalances(
    book: &Book,
    own_displayed: &BTreeMap<(i64, i64), i128>,
    certain: &BTreeMap<(i64, i64), i128>,
    installed: usize,
) -> BTreeMap<usize, Option<f64>> {
    let mut out = BTreeMap::new();
    let Some(depth) = DepthView::new(book, own_displayed, certain) else { return out };
    let mut k = 1usize;
    while let Some(value) = depth.imbalance(k) {
        out.insert(k, value);
        let Some(next) = k.checked_mul(2) else { break };
        k = next;
    }
    if installed > 0 && !installed.is_power_of_two()
        && let Some(value) = depth.imbalance(installed)
    {
        out.insert(installed, value);
    }
    out
}

type Display = BTreeMap<(i64, i64), i128>;

struct Adjustment {
    external_rank: usize,
    skipped: usize,
    deducted: i128,
}

struct SideDepth<'a> {
    tree: &'a crate::facts::Levels,
    descending: bool,
    boundary: i64,
    changes: Vec<Adjustment>,
    ambiguous_from: Option<usize>,
}

impl<'a> SideDepth<'a> {
    fn new(
        tree: &'a crate::facts::Levels, side: i64, boundary: i64,
        upper: &Display, certain: &Display,
    ) -> Self {
        let descending = side > 0;
        let mut view = Self {
            tree, descending, boundary, changes: Vec::new(), ambiguous_from: None,
        };
        if upper.is_empty() && certain.is_empty() { return view; }
        // Only our own displayed prices can change raw ranks. Walk these
        // few keys in touch order. A wholly owned price advances the raw
        // prefix without advancing the external rank. Several consecutive
        // owned prices therefore share the rank of the next external one.
        let mut skipped = 0;
        let mut deducted = 0;
        let mut add = |key: &(i64, i64)| {
            let price = key.1;
            if !view.covered(price) { return; }
            let low = certain.get(key).copied().unwrap_or_default();
            let high = upper.get(key).copied().unwrap_or_default();
            let Some((raw, quantity)) = tree.rank(price, descending) else {
                if low != 0 || high < 0 {
                    view.ambiguous_from.get_or_insert(tree.insertion_rank(price,descending) - skipped);
                }
                return;
            };
            let external_rank = raw - skipped;
            // The observable external interval is [max(0,D-U), D-L].
            // D < L is contradictory, even when L == U. Never turn an
            // impossible observation into a known fully owned level.
            if low < 0 || low > i128::from(quantity) || low != high {
                view.ambiguous_from.get_or_insert(external_rank);
                return;
            }
            let owned = low;
            deducted += owned;
            skipped += usize::from(owned == i128::from(quantity));
            view.changes.push(Adjustment { external_rank, skipped, deducted });
        };
        let range = (side, i64::MIN)..=(side, i64::MAX);
        // Valid lower bounds are a subset of upper. A missing upper
        // still censors the observed rank instead of inventing liquidity.
        let mut high = upper.range(range.clone());
        let mut low = certain.range(range);
        fn next<'a>(
            entries: &mut std::collections::btree_map::Range<'a, (i64, i64), i128>, descending: bool,
        ) -> Option<&'a (i64, i64)> {
            let (key, _) = if descending { entries.next_back()? } else { entries.next()? };
            Some(key)
        }
        let mut a = next(&mut high, descending);
        let mut b = next(&mut low, descending);
        while let Some(key) = match (a, b) {
            (Some(x), Some(y)) => Some(if descending { x.max(y) } else { x.min(y) }),
            _ => a.or(b),
        } {
            add(key);
            if a == Some(key) { a = next(&mut high, descending); }
            if b == Some(key) { b = next(&mut low, descending); }
        }
        view
    }
    fn covered(&self, price: i64) -> bool {
        if self.descending { price >= self.boundary } else { price <= self.boundary }
    }
    fn ambiguous(&self, k: usize) -> bool {
        self.ambiguous_from.is_some_and(|n| n <= k)
    }
    fn prefix(&self, k: usize) -> Option<(i64, i128)> {
        let n = self.changes.partition_point(|item| item.external_rank <= k);
        let (skip, removed) = n.checked_sub(1)
            .map(|i| (self.changes[i].skipped, self.changes[i].deducted))
            .unwrap_or_default();
        let (price, size) = self.tree.prefix(k.checked_add(skip)?, self.descending)?;
        self.covered(price).then_some((price, size - removed))
    }
}

struct DepthView<'a>(SideDepth<'a>, SideDepth<'a>);
impl<'a> DepthView<'a> {
    fn new(book: &'a Book, upper: &Display, certain: &Display) -> Option<Self> {
        let coverage = book.coverage.as_ref().filter(|_| book.invalid.is_none())?;
        Some(Self(
            SideDepth::new(&book.bids, 1, coverage.bid_floor, upper, certain),
            SideDepth::new(&book.asks, -1, coverage.ask_ceiling, upper, certain),
        ))
    }
    fn ambiguous(&self, levels: usize) -> bool {
        self.0.ambiguous(levels) || self.1.ambiguous(levels)
    }
    fn imbalance(&self, levels: usize) -> Option<Option<f64>> {
        let (_, bid) = self.0.prefix(levels)?;
        let (_, ask) = self.1.prefix(levels)?;
        if self.ambiguous(levels) || bid <= 0 || ask <= 0 { return Some(None); }
        Some(Some((bid - ask) as f64 / (bid + ask) as f64))
    }
}

pub fn ambiguous_depth(
    book: &Book, upper: &Display, certain: &Display, levels: usize,
) -> bool {
    (!upper.is_empty() || !certain.is_empty()) && DepthView::new(book, upper, certain)
        .is_some_and(|depth| depth.ambiguous(levels))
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
    /// The touch of a canonical book with own displayed quantity removed.
    pub fn of_book(
        book: &Book,
        own_displayed: &BTreeMap<(i64, i64), i128>,
        mark: &crate::facts::OfficialMark,
        tick: i64,
        lot: i64,
    ) -> Result<Self> {
        if book.invalid.is_some() {
            return Err("canonical book invalid".into());
        }
        let coverage = book
            .coverage
            .as_ref()
            .ok_or("canonical book lacks coverage")?;
        if lot <= 0 { return Err("invalid lot".into()); }
        let external = |side: i64, price: i64, quantity: i64| -> i64 {
            ((i128::from(quantity) - own_displayed.get(&(side, price)).copied().unwrap_or(0)).max(0) / i128::from(lot)) as i64
        };
        // The touch excluding own quantity: the best level with external depth.
        let mut bids = book
            .bids
            .iter()
            .rev()
            .take_while(|(p, _)| **p >= coverage.bid_floor)
            .map(|(p, q)| (*p, external(1, *p, *q)))
            .filter(|(_, q)| *q > 0);
        let mut asks = book
            .asks
            .iter()
            .take_while(|(p, _)| **p <= coverage.ask_ceiling)
            .map(|(p, q)| (*p, external(-1, *p, *q)))
            .filter(|(_, q)| *q > 0);
        let (bid, bid_depth) = bids.next().ok_or("no external bid within coverage")?;
        let (ask, ask_depth) = asks.next().ok_or("no external ask within coverage")?;
        Self::from_top(bid, ask, [bid_depth, ask_depth], mark, tick)
    }

    pub(crate) fn from_top(
        bid: i64, ask: i64, depth_lots: [i64;2], mark: &crate::facts::OfficialMark, tick: i64,
    ) -> Result<Self> {
        use super::interval::Interval;
        if tick <= 0 || !mark.valid() { return Err("invalid tick or mark".into()); }
        let (mark_numerator, mark_denominator) = mark.exact_ticks(tick)?;
        let mark_ticks = Interval::from_integer(mark_numerator)
            .div_positive(Interval::from_integer(mark_denominator))?;
        if bid % tick != 0 || ask % tick != 0 || bid >= ask {
            return Err("crossed or off-tick external touch".into());
        }
        Ok(Self {
            bid_ticks: bid / tick,
            ask_ticks: ask / tick,
            depth_lots,
            mark_ticks,
            mark_floor_ticks: mark.floor_ticks(tick)?,
            margin_mark_atoms: mark.margin_atoms()?,
        })
    }
}

// Bound a prefix without expanding an order into one case per lot. A price
// that can disappear may expose a deeper level. At most one additional
// raw rank per such price can enter the prefix.
fn prefix_bounds(book: &Book, side: i64, levels: usize, upper: &Display, lower: &Display)
    -> Result<[i128; 2]>
{
    let descending = side > 0;
    let tree = if descending { &book.bids } else { &book.asks };
    let coverage = book.coverage.as_ref().ok_or("uncovered external book")?;
    let covered = |p| if descending { p >= coverage.bid_floor } else { p <= coverage.ask_ceiling };
    // Advance each prefix only when a price already inside it can
    // disappear. Deep own orders cannot pull unrelated raw levels into
    // this feature. Visit prices, never individual displayed lots.
    let mut ranks = [levels; 2];
    let mut removed = [0i128; 2];
    let mut prices = upper.range((side, i64::MIN)..=(side, i64::MAX));
    while let Some((&key, &hi)) = if descending { prices.next_back() } else { prices.next() } {
        if !covered(key.1) { break; }
        let (rank, quantity) = tree.rank(key.1, descending)
            .unwrap_or_else(|| (tree.insertion_rank(key.1, descending), 0));
        if rank > ranks[1] { break; }
        let lo = lower.get(&key).copied().unwrap_or(0);
        let d = i128::from(quantity);
        if lo < 0 || hi < lo || d < lo {
            return Err("contradictory displayed depth".into());
        }
        if d == 0 { continue; }
        // Mandatory skips define the shortest prefix; possible skips
        // define the longest. All additional external sizes are nonnegative.
        if rank <= ranks[0] {
            removed[0] += hi.min(d);
            if lo == d { ranks[0] = ranks[0].checked_add(1).ok_or("rank overflow")?; }
        }
        removed[1] += lo;
        if hi >= d { ranks[1] = ranks[1].checked_add(1).ok_or("rank overflow")?; }
    }
    let prefix = |rank| tree.prefix(rank, descending)
        .filter(|(p,_)| covered(*p)).ok_or("uncertain depth outside coverage");
    let (last, extended) = prefix(ranks[1])?;
    let covered_prices = if descending { (side, last)..=(side, i64::MAX) }
        else { (side, i64::MIN)..=(side, last) };
    if lower.range(covered_prices).any(|(key, &lo)| lo != 0 && !upper.contains_key(key)) {
        return Err("missing displayed upper bound".into());
    }
    let raw = if ranks[0] == ranks[1] { extended } else { prefix(ranks[0])?.1 };
    Ok([raw - removed[0], extended - removed[1]])
}

fn imbalance_bounds([b0,b1]: [i128;2], [a0,a1]: [i128;2]) -> Result<[f64;2]> {
    if b0 < 0 || a0 < 0 || b1 < b0 || a1 < a0 || b1 == 0 || a1 == 0 {
        return Err("empty or inconsistent depth interval".into());
    }
    let imbalance = |b:i128,a:i128| (b-a) as f64 / (b as f64+a as f64);
    Ok([imbalance(b0,a1), imbalance(b1,a0)])
}

pub(crate) fn identified_features(book: &Book, upper: &Display, lower: &Display, law: &MarketLaw)
    -> Result<Vec<f64>>
{
    let view = DepthView::new(book, upper, lower).ok_or("uncovered external book")?;
    law.features.iter().map(|feature| match feature {
        MarketFeature::Intercept => Ok(1.),
        MarketFeature::DepthImbalance { levels } => {
            if let Some(Some(value)) = view.imbalance(*levels) { return Ok(value); }
            let [lo,hi] = imbalance_bounds(prefix_bounds(book,1,*levels,upper,lower)?,
                prefix_bounds(book,-1,*levels,upper,lower)?)?;
            // Mask only the unidentifiable predictor term in the linear
            // logits. Neither endpoint is a bound on the nonlinear forecast.
            Ok(if lo == hi { lo } else { 0. })
        }
    }).collect()
}

#[test]
fn depth_interval_encloses_each_identified_imbalance() {
    let [lo,hi] = imbalance_bounds([0,12],[2,14]).unwrap();
    for b in 0..=12 {
        for a in 2..=14 {
            assert!((lo..=hi).contains(&((b-a) as f64 / (b+a) as f64)));
        }
    }
    assert!(imbalance_bounds([0,0],[0,0]).is_err());
}
