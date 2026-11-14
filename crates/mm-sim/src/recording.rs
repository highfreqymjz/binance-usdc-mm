//! Generate a Binance-shaped, receive-ordered public recording from the
//! calibrated QR-Hawkes or adversarial market process. The resulting bytes are
//! decoded by the same production adapter as an external recording.
use crate::{
    SimTime,
    runner::ProcessSpec,
    venue::{Exogenous, Venue, VenueConfig},
};
use mm_core::{Result, Units};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub process: ProcessSpec,
    pub venue: VenueConfig,
    pub units: Units,
    pub warmup_ns: u64,
    pub duration_ns: u64,
    pub maximum_events: u64,
    pub maximum_bytes: u64,
    pub seed: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub process: String,
    pub seed: u64,
    pub warmup_ns: u64,
    pub duration_ns: u64,
    pub events: u64,
    pub public_frames: u64,
    pub market_frames: u64,
    pub final_sequence: u64,
    pub final_bid_levels: usize,
    pub final_ask_levels: usize,
}

#[derive(Debug, Clone)]
pub struct Recording {
    pub public: Vec<u8>,
    pub market: Vec<u8>,
    pub report: Report,
}

/// Binance-wire events emitted by one incremental advance of a generated
/// market. `applied` is the matching truth for this same event.
#[derive(Debug, Clone)]
pub struct GeneratedEvent {
    pub applied: crate::venue::Applied,
    pub public: Vec<u8>,
    pub market: Vec<u8>,
}

/// Incremental generated market. Call `step_until` with the next external
/// deadline (command arrival, private report, or session end) so the caller
/// can interleave Core effects with market events in the same L3 world.
pub struct GeneratedMarket {
    pub venue: Venue,
    process: Box<dyn crate::process::MarketProcess>,
    symbol: String,
    units: Units,
    maximum_events: u64,
    maximum_bytes: u64,
    work_events: u64,
    total_bytes: u64,
    seq: u64,
    previous_bid: BTreeMap<i64, i64>,
    previous_ask: BTreeMap<i64, i64>,
    trade_id: u64,
    report: Report,
    initial: Option<(Vec<u8>, Vec<u8>)>,
}

fn decimal(atoms: i128, scale: u8) -> Result<String> {
    if scale > 18 || atoms < 0 {
        return Err("generated Binance decimal outside the supported domain".into());
    }
    let factor = 10i128.pow(u32::from(scale));
    let whole = atoms / factor;
    if scale == 0 {
        return Ok(whole.to_string());
    }
    let fraction = format!("{:0width$}", atoms % factor, width = usize::from(scale));
    Ok(format!("{whole}.{fraction}"))
}

fn encode_line(target: &mut Vec<u8>, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *target, value).map_err(|e| e.to_string())?;
    target.push(b'\n');
    Ok(())
}

fn level_map(venue: &Venue, side: crate::book::Side) -> BTreeMap<i64, i64> {
    venue
        .book
        .levels(side)
        .into_iter()
        .map(|(price, quantity, _)| (price, quantity))
        .collect()
}

fn wire_levels(
    levels: &BTreeMap<i64, i64>,
    units: Units,
    best_first_reverse: bool,
) -> Result<Vec<[String; 2]>> {
    let iter: Box<dyn Iterator<Item = (&i64, &i64)> + '_> = if best_first_reverse {
        Box::new(levels.iter().rev())
    } else {
        Box::new(levels.iter())
    };
    iter.map(|(price, quantity)| {
        let price = i128::from(*price)
            .checked_mul(i128::from(units.tick))
            .ok_or("generated price overflow")?;
        let quantity = i128::from(*quantity)
            .checked_mul(i128::from(units.lot))
            .ok_or("generated quantity overflow")?;
        Ok([
            decimal(price, units.price_decimals)?,
            decimal(quantity, units.quantity_decimals)?,
        ])
    })
    .collect()
}

fn wrapped(stream: &str, data: Value, now_ns: u64) -> Result<Value> {
    let wall_ns = 1_800_000_000_000_000_000u64
        .checked_add(now_ns)
        .ok_or("generated Binance wall timestamp overflow")?;
    Ok(json!({
        "c": 1,
        "w": wall_ns,
        "m": now_ns,
        "r": {"stream": stream, "data": data}
    }))
}

fn write_snapshot(
    out: &mut Vec<u8>,
    symbol: &str,
    venue: &Venue,
    units: Units,
    seq: u64,
) -> Result<()> {
    let bids = wire_levels(&level_map(venue, crate::book::Side::Bid), units, true)?;
    let asks = wire_levels(&level_map(venue, crate::book::Side::Ask), units, false)?;
    let body = serde_json::to_string(&json!({
        "lastUpdateId": seq,
        "E": venue.time.0 / 1_000_000,
        "T": venue.time.0 / 1_000_000,
        "bids": bids,
        "asks": asks,
    }))
    .map_err(|e| e.to_string())?;
    let wall_ns = 1_800_000_000_000_000_000u64
        .checked_add(venue.time.0)
        .ok_or("generated Binance snapshot timestamp overflow")?;
    encode_line(
        out,
        &json!({
            "c": 1,
            "w": wall_ns,
            "m": venue.time.0,
            "mk": "snapshot",
            "s": symbol,
            "sw": wall_ns,
            "sm": venue.time.0,
            "body": body,
        }),
    )
}

fn trade_frames(
    out: &mut Vec<u8>,
    symbol: &str,
    fills: &[(crate::book::Side, i64, i64)],
    units: Units,
    now: u64,
    id: &mut u64,
) -> Result<u64> {
    let mut count = 0;
    for (side, price, quantity) in fills {
        *id = id.checked_add(1).ok_or("generated trade id overflow")?;
        let price = i128::from(*price)
            .checked_mul(i128::from(units.tick))
            .ok_or("generated trade price overflow")?;
        let quantity = i128::from(*quantity)
            .checked_mul(i128::from(units.lot))
            .ok_or("generated trade quantity overflow")?;
        let price = decimal(price, units.price_decimals)?;
        let quantity = decimal(quantity, units.quantity_decimals)?;
        let data = json!({
            "e": "aggTrade",
            "E": now / 1_000_000,
            "T": now / 1_000_000,
            "s": symbol,
            "a": *id,
            "p": price,
            "q": quantity,
            "nq": quantity,
            "f": *id,
            "l": *id,
            "m": side.sign() < 0,
            "st": 1,
        });
        encode_line(
            out,
            &wrapped(
                &format!("{}@aggTrade", symbol.to_ascii_lowercase()),
                data,
                now,
            )?,
        )?;
        count += 1;
    }
    Ok(count)
}

fn mark_frame(
    out: &mut Vec<u8>,
    symbol: &str,
    venue: &Venue,
    units: Units,
    now: u64,
) -> Result<()> {
    let price = |ticks: i64| -> Result<String> {
        decimal(
            i128::from(ticks)
                .checked_mul(i128::from(units.tick))
                .ok_or("generated mark overflow")?,
            units.price_decimals,
        )
    };
    let data = json!({
        "e": "markPriceUpdate",
        "E": now / 1_000_000,
        "T": now / 1_000_000,
        "s": symbol,
        "p": price(venue.mark)?,
        "ap": price(venue.mark)?,
        "i": price(venue.reference)?,
        "P": price(venue.reference)?,
        "r": "0",
        "st": 1,
    });
    encode_line(
        out,
        &wrapped(
            &format!("{}@markPrice@1s", symbol.to_ascii_lowercase()),
            data,
            now,
        )?,
    )
}

impl GeneratedMarket {
    pub fn new(spec: &Spec, symbol: &str) -> Result<Self> {
        spec.venue.validate()?;
        spec.units.validate()?;
        if symbol.is_empty()
            || symbol.len() > 64
            || !symbol
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || spec.duration_ns == 0
            || spec.maximum_events == 0
            || spec.maximum_bytes == 0
        {
            return Err("invalid generated recording specification".into());
        }
        // Reserve enough output budget for the configured seed depth before
        // allocating the L3 book. Warmup may prune levels, so this is a
        // conservative resource preflight, not a lower bound on the final frame.
        // Each minimal JSON pair `["1","1"]` is 9 bytes on each side.
        let levels =
            u64::try_from(spec.venue.levels).map_err(|_| "generated level count overflow")?;
        let minimum_snapshot_bytes = levels
            .checked_mul(18)
            .ok_or("generated snapshot size overflow")?;
        if minimum_snapshot_bytes > spec.maximum_bytes {
            return Err("configured venue seed exceeds maximum_bytes preflight".into());
        }
        let mut venue = Venue::new(&spec.venue)?;
        let mut process = spec.process.build(spec.seed)?;
        let mut work_events = 0u64;
        while process.step(&mut venue, SimTime(spec.warmup_ns))?.is_some() {
            work_events = work_events
                .checked_add(1)
                .ok_or("generated warmup event count overflow")?;
            if work_events > spec.maximum_events {
                return Err("generated warmup exceeded maximum_events".into());
            }
        }
        venue.advance(SimTime(spec.warmup_ns))?;

        let mut public = Vec::new();
        let mut market = Vec::new();
        let seq = 100u64;
        write_snapshot(&mut public, symbol, &venue, spec.units, seq)?;
        mark_frame(&mut market, symbol, &venue, spec.units, venue.time.0)?;
        let total_bytes = public.len() as u64 + market.len() as u64;
        if total_bytes > spec.maximum_bytes {
            return Err("generated recording exceeded maximum_bytes".into());
        }
        let previous_bid = level_map(&venue, crate::book::Side::Bid);
        let previous_ask = level_map(&venue, crate::book::Side::Ask);
        let final_bid_levels = previous_bid.len();
        let final_ask_levels = previous_ask.len();
        Ok(Self {
            venue,
            process,
            symbol: symbol.to_owned(),
            units: spec.units,
            maximum_events: spec.maximum_events,
            maximum_bytes: spec.maximum_bytes,
            work_events,
            total_bytes,
            seq,
            previous_bid,
            previous_ask,
            trade_id: 0,
            report: Report {
                process: spec.process_name().into(),
                seed: spec.seed,
                warmup_ns: spec.warmup_ns,
                duration_ns: spec.duration_ns,
                events: 0,
                public_frames: 1,
                market_frames: 1,
                final_sequence: seq,
                final_bid_levels,
                final_ask_levels,
            },
            initial: Some((public, market)),
        })
    }

    /// Return and clear the initial snapshot and mark frames.
    pub fn take_initial(&mut self) -> Option<(Vec<u8>, Vec<u8>)> {
        self.initial.take()
    }

    pub fn end_ns(&self) -> Result<u64> {
        self.report
            .warmup_ns
            .checked_add(self.report.duration_ns)
            .ok_or_else(|| "generated session time overflow".into())
    }

    pub fn report(&self) -> &Report {
        &self.report
    }

    /// Emit a public depth delta when an own command changes the visible L3
    /// book. This uses the same sequence and canonical Binance depth schema
    /// as exogenous market events.
    pub fn capture_own_book_change(&mut self, now: u64) -> Result<Option<Vec<u8>>> {
        if now < self.venue.time.0 {
            return Err("generated venue cannot advance backwards".into());
        }
        self.venue.advance(SimTime(now))?;
        let bid = level_map(&self.venue, crate::book::Side::Bid);
        let ask = level_map(&self.venue, crate::book::Side::Ask);
        if bid == self.previous_bid && ask == self.previous_ask {
            return Ok(None);
        }
        let frame = self.encode_depth_frame(now)?;
        self.total_bytes = self
            .total_bytes
            .checked_add(frame.len() as u64)
            .ok_or("generated recording byte count overflow")?;
        if self.total_bytes > self.maximum_bytes {
            return Err("generated recording exceeded maximum_bytes".into());
        }
        self.report.public_frames = self
            .report
            .public_frames
            .checked_add(1)
            .ok_or("generated public frame count overflow")?;
        Ok(Some(frame))
    }

    /// Encode public trades caused by a simulated own taker command. Fill
    /// reports remain private and are returned separately by L3Execution.
    pub fn capture_own_fills(&mut self, now: u64, fills: &[crate::book::Fill]) -> Result<Vec<u8>> {
        if fills.is_empty() {
            return Ok(Vec::new());
        }
        let trades: Vec<_> = fills
            .iter()
            .map(|fill| (fill.aggressor_side(), fill.price, fill.quantity))
            .collect();
        let mut market = Vec::new();
        let added = trade_frames(
            &mut market,
            &self.symbol,
            &trades,
            self.units,
            now,
            &mut self.trade_id,
        )?;
        self.report.market_frames = self
            .report
            .market_frames
            .checked_add(added)
            .ok_or("generated market frame count overflow")?;
        self.total_bytes = self
            .total_bytes
            .checked_add(market.len() as u64)
            .ok_or("generated recording byte count overflow")?;
        if self.total_bytes > self.maximum_bytes {
            return Err("generated recording exceeded maximum_bytes".into());
        }
        Ok(market)
    }

    fn encode_depth_frame(&mut self, now: u64) -> Result<Vec<u8>> {
        let bid = level_map(&self.venue, crate::book::Side::Bid);
        let ask = level_map(&self.venue, crate::book::Side::Ask);
        let changes =
            |old: &BTreeMap<i64, i64>, new: &BTreeMap<i64, i64>| -> Result<Vec<[String; 2]>> {
                let keys: std::collections::BTreeSet<_> =
                    old.keys().chain(new.keys()).copied().collect();
                keys.into_iter()
                    .filter_map(|price| {
                        let before = old.get(&price).copied().unwrap_or(0);
                        let after = new.get(&price).copied().unwrap_or(0);
                        (before != after).then_some((price, after))
                    })
                    .map(|(price, quantity)| {
                        let p = i128::from(price)
                            .checked_mul(i128::from(self.units.tick))
                            .ok_or("generated price overflow")?;
                        let q = i128::from(quantity)
                            .checked_mul(i128::from(self.units.lot))
                            .ok_or("generated quantity overflow")?;
                        Ok([
                            decimal(p, self.units.price_decimals)?,
                            decimal(q, self.units.quantity_decimals)?,
                        ])
                    })
                    .collect()
            };
        let bids = changes(&self.previous_bid, &bid)?;
        let asks = changes(&self.previous_ask, &ask)?;
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or("generated depth sequence overflow")?;
        let depth = json!({
            "e": "depthUpdate", "E": now / 1_000_000, "T": now / 1_000_000,
            "s": self.symbol, "ps": self.symbol, "U": self.seq, "u": self.seq, "pu": self.seq - 1,
            "b": bids, "a": asks, "st": 1,
        });
        let mut public = Vec::new();
        encode_line(
            &mut public,
            &wrapped(
                &format!("{}@depth@100ms", self.symbol.to_ascii_lowercase()),
                depth,
                now,
            )?,
        )?;
        self.previous_bid = bid;
        self.previous_ask = ask;
        self.report.final_sequence = self.seq;
        self.report.final_bid_levels = self.previous_bid.len();
        self.report.final_ask_levels = self.previous_ask.len();
        Ok(public)
    }

    /// Advance the exogenous process strictly before `end`. Market events
    /// before the deadline are applied to the same venue book that carries
    /// simulated own orders; a `None` result advances the process clock to
    /// the deadline and leaves it there for command/report handling.
    pub fn step_until(&mut self, end: u64) -> Result<Option<GeneratedEvent>> {
        let end = end.min(self.end_ns()?);
        if end < self.venue.time.0 {
            return Err("generated market cannot step backwards".into());
        }
        let Some(applied) = self.process.step(&mut self.venue, SimTime(end))? else {
            return Ok(None);
        };
        self.work_events = self
            .work_events
            .checked_add(1)
            .ok_or("generated event count overflow")?;
        if self.work_events > self.maximum_events {
            return Err("generated market exceeded maximum_events".into());
        }
        let now = applied.time.0;
        let public = self.encode_depth_frame(now)?;
        self.report.public_frames = self
            .report
            .public_frames
            .checked_add(1)
            .ok_or("generated public frame count overflow")?;

        let mut market = Vec::new();
        if !applied.fills.is_empty() {
            let fills: Vec<_> = applied
                .fills
                .iter()
                .map(|fill| (fill.aggressor_side(), fill.price, fill.quantity))
                .collect();
            if let Exogenous::Market { side, .. } = &applied.event
                && fills.iter().any(|(aggressor, _, _)| *aggressor != *side)
            {
                return Err("generated trade aggressor differs from its market event".into());
            }
            self.report.market_frames = self
                .report
                .market_frames
                .checked_add(trade_frames(
                    &mut market,
                    &self.symbol,
                    &fills,
                    self.units,
                    now,
                    &mut self.trade_id,
                )?)
                .ok_or("generated market frame count overflow")?;
        }
        if matches!(
            applied.event,
            Exogenous::Mark { .. } | Exogenous::Reference { .. }
        ) {
            mark_frame(&mut market, &self.symbol, &self.venue, self.units, now)?;
            self.report.market_frames = self
                .report
                .market_frames
                .checked_add(1)
                .ok_or("generated market frame count overflow")?;
        }
        let event_bytes = public.len() as u64 + market.len() as u64;
        self.total_bytes = self
            .total_bytes
            .checked_add(event_bytes)
            .ok_or("generated recording byte count overflow")?;
        if self.total_bytes > self.maximum_bytes {
            return Err("generated recording exceeded maximum_bytes".into());
        }
        self.report.events = self
            .report
            .events
            .checked_add(1)
            .ok_or("generated event count overflow")?;
        self.report.final_sequence = self.seq;
        self.report.final_bid_levels = self.previous_bid.len();
        self.report.final_ask_levels = self.previous_ask.len();
        Ok(Some(GeneratedEvent {
            applied,
            public,
            market,
        }))
    }
}

/// Produce a bounded deterministic Binance-format public recording by
/// draining the same incremental market interface used by closed-loop runs.
pub fn generate(spec: &Spec, symbol: &str) -> Result<Recording> {
    let mut generated = GeneratedMarket::new(spec, symbol)?;
    let (mut public, mut market) = generated
        .take_initial()
        .ok_or("generated market initial frames missing")?;
    let end_ns = generated.end_ns()?;
    while let Some(event) = generated.step_until(end_ns)? {
        public.extend_from_slice(&event.public);
        market.extend_from_slice(&event.market);
    }
    Ok(Recording {
        public,
        market,
        report: generated.report.clone(),
    })
}

impl Spec {
    fn process_name(&self) -> &'static str {
        match &self.process {
            ProcessSpec::ModelConsistent(_) => "qr_hawkes",
            ProcessSpec::Adversarial(_) => "adversarial",
        }
    }
}
