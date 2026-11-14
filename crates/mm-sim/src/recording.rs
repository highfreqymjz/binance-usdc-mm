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
    /// L3 venue state after warmup, preserved for the generated execution
    /// adapter. The current production replay still uses `recorded::Venue`.
    pub initial_venue: Venue,
    /// Exogenous events in deterministic venue-time order, preserved so a
    /// generated L3 execution adapter can replay them alongside Core commands.
    pub market_events: Vec<(SimTime, Exogenous)>,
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

fn wrapped(stream: &str, data: Value, now_ns: u64) -> Value {
    json!({
        "c": 1,
        "w": 1_800_000_000_000_000_000u64.saturating_add(now_ns),
        "m": now_ns,
        "r": {"stream": stream, "data": data}
    })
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
    encode_line(
        out,
        &json!({
            "c": 1,
            "w": 1_800_000_000_000_000_000u64.saturating_add(venue.time.0),
            "m": venue.time.0,
            "mk": "snapshot",
            "s": symbol,
            "sw": 1_800_000_000_000_000_000u64.saturating_add(venue.time.0),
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
            ),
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
        ),
    )
}

/// Produce a bounded deterministic Binance-format public recording. The
/// caller passes these bytes to `mm_sim::production_replay::run`, so
/// generated and captured markets share the exact production decode/session
/// and decision/admission/execution path.
pub fn generate(spec: &Spec, symbol: &str) -> Result<Recording> {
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
    let end_ns = spec
        .warmup_ns
        .checked_add(spec.duration_ns)
        .ok_or("generated session time overflow")?;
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
    let initial_venue = venue.clone();
    let mut market_events = Vec::new();
    let mut event_tape_bytes = serde_json::to_vec(&initial_venue)
        .map_err(|e| e.to_string())?
        .len() as u64;

    let mut public = Vec::new();
    let mut market = Vec::new();
    let mut seq = 100u64;
    write_snapshot(&mut public, symbol, &venue, spec.units, seq)?;
    mark_frame(&mut market, symbol, &venue, spec.units, venue.time.0)?;
    if public.len() as u64 + market.len() as u64 + event_tape_bytes > spec.maximum_bytes {
        return Err("generated recording exceeded maximum_bytes".into());
    }
    let mut previous_bid = level_map(&venue, crate::book::Side::Bid);
    let mut previous_ask = level_map(&venue, crate::book::Side::Ask);
    let mut trade_id = 0u64;
    let mut events = 0u64;
    let mut public_frames = 1u64;
    let mut market_frames = 1u64;

    while let Some(applied) = process.step(&mut venue, SimTime(end_ns))? {
        events = events
            .checked_add(1)
            .ok_or("generated event count overflow")?;
        work_events = work_events
            .checked_add(1)
            .ok_or("generated event count overflow")?;
        if work_events > spec.maximum_events {
            return Err("generated market exceeded maximum_events".into());
        }
        let tape_event = (applied.time, applied.event.clone());
        event_tape_bytes = event_tape_bytes
            .checked_add(
                serde_json::to_vec(&tape_event)
                    .map_err(|e| e.to_string())?
                    .len() as u64,
            )
            .ok_or("generated event tape size overflow")?;
        if public.len() as u64 + market.len() as u64 + event_tape_bytes > spec.maximum_bytes {
            return Err("generated recording and L3 event tape exceeded maximum_bytes".into());
        }
        market_events.push(tape_event);
        let now = applied.time.0;
        let bid = level_map(&venue, crate::book::Side::Bid);
        let ask = level_map(&venue, crate::book::Side::Ask);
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
                            .checked_mul(i128::from(spec.units.tick))
                            .ok_or("generated price overflow")?;
                        let q = i128::from(quantity)
                            .checked_mul(i128::from(spec.units.lot))
                            .ok_or("generated quantity overflow")?;
                        Ok([
                            decimal(p, spec.units.price_decimals)?,
                            decimal(q, spec.units.quantity_decimals)?,
                        ])
                    })
                    .collect()
            };
        let bids = changes(&previous_bid, &bid)?;
        let asks = changes(&previous_ask, &ask)?;
        seq = seq
            .checked_add(1)
            .ok_or("generated depth sequence overflow")?;
        let depth = json!({
            "e": "depthUpdate", "E": now / 1_000_000, "T": now / 1_000_000,
            "s": symbol, "ps": symbol, "U": seq, "u": seq, "pu": seq - 1,
            "b": bids, "a": asks, "st": 1,
        });
        encode_line(
            &mut public,
            &wrapped(
                &format!("{}@depth@100ms", symbol.to_ascii_lowercase()),
                depth,
                now,
            ),
        )?;
        public_frames += 1;
        previous_bid = bid;
        previous_ask = ask;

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
            market_frames +=
                trade_frames(&mut market, symbol, &fills, spec.units, now, &mut trade_id)?;
        }
        if matches!(
            applied.event,
            Exogenous::Mark { .. } | Exogenous::Reference { .. }
        ) {
            mark_frame(&mut market, symbol, &venue, spec.units, now)?;
            market_frames += 1;
        }
        if public.len() as u64 + market.len() as u64 + event_tape_bytes > spec.maximum_bytes {
            return Err("generated recording exceeded maximum_bytes".into());
        }
    }
    Ok(Recording {
        public,
        market,
        initial_venue,
        market_events,
        report: Report {
            process: spec.process_name().into(),
            seed: spec.seed,
            warmup_ns: spec.warmup_ns,
            duration_ns: spec.duration_ns,
            events,
            public_frames,
            market_frames,
            final_sequence: seq,
            final_bid_levels: previous_bid.len(),
            final_ask_levels: previous_ask.len(),
        },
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
