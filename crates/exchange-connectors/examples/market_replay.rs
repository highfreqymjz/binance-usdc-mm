//! Offline replay and public-only live capture through the production
//! public-market path (acceptance T01). Test assembly only: it builds no
//! credentials, no REST order client and no execution driver, so the process
//! has no way to place, amend or cancel an order.
//!
//! Every input record goes through the same calls the daemon makes for a
//! public stream record (`daemon.rs`, record dispatch):
//! `public` -> `Session::public_at` (decode, book sync, dedupe, invalidation,
//! kernel commit), `public_heartbeat` -> `Session::transport_at`,
//! `disconnect` -> `Session::disconnect`. After each record the observation
//! the model would receive is built with the production projection
//! `mm_core::contracts::delivered` from the committed kernel state, and the
//! batch label with `mm_core::contracts::batch_signature`.
//!
//! ```text
//! # offline, from a record_l2.py recording (gzip -dc: no gzip crate is linked)
//! gzip -dc kf-*.ndjson.gz | cargo run --release --example market_replay -- replay \
//!     --venue kraken --symbol PF_XBTUSD --price-decimals 1 --quantity-decimals 4 --tick 10 \
//!     --wal /tmp/x --samples samples.ndjson --every 500 --summary summary.json > events.ndjson
//! # live, Kraken Futures public WebSocket only (no account, no keys)
//! cargo run --release --example market_replay -- live --venue kraken --symbol PF_XBTUSD \
//!     --price-decimals 1 --quantity-decimals 4 --tick 10 --seconds 300 --wal /tmp/y \
//!     --samples s.ndjson --every 500 --summary live.json > live-events.ndjson
//! ```
//!
//! Output, one JSON line per input record (stdout): `i` (input line index),
//! `kind`, `conn`, `source_ms` (venue time field of the message), `recv_ns`
//! (receive clock fed to the session), `recorded_ns` (receive clock in the
//! recording, when the replay had to re-stamp a buffered frame), `result`,
//! `label` (batch signature of the committed frame), `facts` (summary),
//! `book` (state: syncing / valid / invalid and reason, epoch, sequence,
//! depth), `gap` (this record invalidated a valid book), `mark`,
//! `reference`, and `obs`: every field of the `Delivered` observation
//! (ladders as level counts, the top `--levels` levels and a hash of the
//! whole ladder) or `obs_error` with the production refusal.
use exchange_connectors::{
    Venue, execution::Binding, market::MarketAdapter, session::Session, stream,
};
use mm_core::{
    contracts::{SupportDomain, batch_signature, delivered},
    engine::{Config, Engine},
    input::{Fact, Frame},
    joint::control::Delivered,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    hash::{Hash, Hasher},
    io::{BufRead, BufWriter, Write},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;

struct Args {
    mode: String,
    venue: Venue,
    symbol: String,
    price_decimals: u8,
    quantity_decimals: u8,
    tick: i64,
    lot: i64,
    wal: std::path::PathBuf,
    samples: Option<std::path::PathBuf>,
    summary: Option<std::path::PathBuf>,
    every: u64,
    levels: usize,
    sample_levels: usize,
    seconds: u64,
    maximum_market_age_ms: u64,
}

fn parse() -> Result<Args> {
    let mut it = std::env::args().skip(1);
    let mode = it
        .next()
        .ok_or("usage: market_replay replay|live --venue ... (see source)")?;
    let mut m = BTreeMap::new();
    while let Some(k) = it.next() {
        let v = it.next().ok_or(format!("missing value for {k}"))?;
        m.insert(k.trim_start_matches("--").to_owned(), v);
    }
    let get = |k: &str| m.get(k).cloned().ok_or(format!("missing --{k}"));
    let num = |k: &str, d: u64| -> Result<u64> {
        m.get(k)
            .map_or(Ok(d), |v| v.parse().map_err(|_| format!("bad --{k}")))
    };
    Ok(Args {
        mode,
        venue: match get("venue")?.as_str() {
            "kraken" => Venue::Kraken,
            "binance" => Venue::Binance,
            _ => return Err("--venue kraken|binance".into()),
        },
        symbol: get("symbol")?,
        price_decimals: num("price-decimals", 0)? as u8,
        quantity_decimals: num("quantity-decimals", 0)? as u8,
        tick: num("tick", 1)? as i64,
        lot: num("lot", 1)? as i64,
        wal: get("wal")?.into(),
        samples: m.get("samples").map(Into::into),
        summary: m.get("summary").map(Into::into),
        every: num("every", 500)?,
        levels: num("levels", 5)? as usize,
        sample_levels: num("sample-levels", 10)? as usize,
        seconds: num("seconds", 300)?,
        maximum_market_age_ms: num("maximum-market-age-ms", 3000)?,
    })
}

/// The example service fixture with the instrument and its wire units
/// substituted; everything else (mandate, safety policy) is the synthetic
/// observation-only configuration shipped in `examples/`.
fn configuration(a: &Args) -> Result<(Binding, Config)> {
    let text = match a.venue {
        Venue::Kraken => include_str!("../../../archive/kraken/examples/kraken-service.json"),
        Venue::Binance => include_str!("../../../examples/binance-service.json"),
    };
    let mut fixture: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let units = json!({"price_decimals": a.price_decimals, "quantity_decimals": a.quantity_decimals,
        "tick": a.tick, "lot": a.lot});
    for path in ["/binding/contract", "/core/contract"] {
        let c = fixture
            .pointer_mut(path)
            .ok_or("fixture contract missing")?;
        c["identity"]["instrument"] = json!(a.symbol);
        c["limits"]["symbol"] = json!(a.symbol);
        c["limits"]["units"] = units.clone();
        c["limits"]["min_price"] = json!(a.tick);
        c["limits"]["max_quantity"] = json!(i64::MAX / 4);
        // Notional atoms must be exact in money atoms.
        c["money_decimals"] = json!((a.price_decimals + a.quantity_decimals).max(4));
        if c.get("fee_schedule").is_some_and(|f| !f.is_null()) {
            c["fee_schedule"]["instrument"] = json!(a.symbol);
        }
    }
    fixture["core"]["maximum_book_levels"] = json!(200_000);
    fixture["core"]["mandate"]["max_absolute_quantity_atoms"] = json!(i64::MAX / 4);
    let binding: Binding =
        serde_json::from_value(fixture["binding"].clone()).map_err(|e| e.to_string())?;
    let config: Config =
        serde_json::from_value(fixture["core"].clone()).map_err(|e| e.to_string())?;
    Ok((binding, config))
}

fn decimal(atoms: i64, scale: u8) -> String {
    let neg = atoms < 0;
    let a = atoms.unsigned_abs();
    let b = 10u64.pow(u32::from(scale));
    let s = if scale == 0 {
        a.to_string()
    } else {
        format!("{}.{:0w$}", a / b, a % b, w = usize::from(scale))
    };
    if neg { format!("-{s}") } else { s }
}

fn ladder_hash<'a>(levels: impl Iterator<Item = (&'a i64, &'a i64)>) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (p, q) in levels {
        (p, q).hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

/// Field-by-field change counts of the observation across the run.
#[derive(Default)]
struct FieldStats {
    previous: Option<Delivered>,
    observations: u64,
    changes: BTreeMap<&'static str, u64>,
    nonzero: BTreeMap<&'static str, u64>,
}
impl FieldStats {
    fn feed(&mut self, d: &Delivered) {
        self.observations += 1;
        let fields: [(&'static str, bool, bool); 12] = {
            let p = self.previous.as_ref();
            let ch = |f: &dyn Fn(&Delivered) -> bool| p.is_none_or(f);
            [
                ("time", ch(&|p| p.time != d.time), d.time != 0.),
                ("bids", ch(&|p| p.bids != d.bids), !d.bids.is_empty()),
                ("asks", ch(&|p| p.asks != d.asks), !d.asks.is_empty()),
                (
                    "reference",
                    ch(&|p| p.reference != d.reference),
                    d.reference != 0.,
                ),
                (
                    "inventory",
                    ch(&|p| p.inventory != d.inventory),
                    d.inventory != 0,
                ),
                ("cash", ch(&|p| p.cash != d.cash), d.cash != 0.),
                (
                    "remaining",
                    ch(&|p| p.remaining != d.remaining),
                    !d.remaining.is_empty(),
                ),
                (
                    "acknowledged",
                    ch(&|p| p.acknowledged != d.acknowledged),
                    !d.acknowledged.is_empty(),
                ),
                (
                    "cumulative_fills",
                    ch(&|p| p.cumulative_fills != d.cumulative_fills),
                    !d.cumulative_fills.is_empty(),
                ),
                (
                    "order_generations",
                    ch(&|p| p.order_generations != d.order_generations),
                    !d.order_generations.is_empty(),
                ),
                (
                    "terminal_orders",
                    ch(&|p| {
                        p.terminal_orders.len() != d.terminal_orders.len()
                            || !p
                                .terminal_orders
                                .iter()
                                .zip(&d.terminal_orders)
                                .all(|(a, b)| a.id == b.id && a.generation == b.generation)
                    }),
                    !d.terminal_orders.is_empty(),
                ),
                (
                    "market_source_time",
                    ch(&|p| p.market_source_time != d.market_source_time),
                    d.market_source_time != 0.,
                ),
            ]
        };
        for (name, changed, nonzero) in fields {
            if changed && self.previous.is_some() {
                *self.changes.entry(name).or_default() += 1;
            } else {
                self.changes.entry(name).or_default();
            }
            if nonzero {
                *self.nonzero.entry(name).or_default() += 1;
            } else {
                self.nonzero.entry(name).or_default();
            }
        }
        self.previous = Some(d.clone());
    }
}

struct Replayer {
    args: Args,
    engine: Engine,
    session: Session,
    /// Production decoder in lock-step with the session's own, used only to
    /// name the facts of the frame the session commits (`public_at` does not
    /// return them); every commit is checked against the kernel's source
    /// cursor hash.
    mirror: MarketAdapter,
    support: SupportDomain,
    out: BufWriter<std::io::Stdout>,
    samples: Option<BufWriter<std::fs::File>>,
    counts: BTreeMap<String, u64>,
    invalid_reasons: BTreeMap<String, u64>,
    obs_errors: BTreeMap<String, u64>,
    labels: BTreeMap<String, u64>,
    fields: FieldStats,
    latency_ms: Vec<f64>,
    events: u64,
    last_recv: u64,
    was_valid: bool,
    mirror_mismatch: u64,
    samples_written: u64,
}

fn book_state(engine: &Engine) -> (&'static str, Option<String>) {
    let b = &engine.state().book;
    match &b.invalid {
        None if b.coverage.is_some() => ("valid", None),
        None => ("syncing", Some("no snapshot yet".into())),
        Some(r)
            if r == "connection_lost_snapshot_required"
                || r == "public_connection_lost"
                || r == "bootstrap_required"
                || r.contains("snapshot required") =>
        {
            ("syncing", Some(r.clone()))
        }
        Some(r) => ("invalid", Some(r.clone())),
    }
}

fn source_ms(v: &Value) -> Option<u64> {
    let d = v.get("data").unwrap_or(v);
    ["E", "timestamp", "time"]
        .iter()
        .find_map(|k| d.get(*k).and_then(Value::as_u64))
}

fn fact_summary(f: &Fact, u: &trading_types::Units) -> Value {
    let p = |x: i64| decimal(x, u.price_decimals);
    let q = |x: i64| decimal(x, u.quantity_decimals);
    let side = |l: &[mm_core::facts::Level]| -> Vec<Value> {
        l.iter()
            .map(|l| json!([p(l.price), q(l.quantity)]))
            .collect()
    };
    match f {
        Fact::PublicTrade(t) => json!({"trade": {"id": t.trade_id, "side": t.side,
            "price": p(t.price), "qty": q(t.quantity)}}),
        Fact::BookDelta(d) => json!({"delta": {"seq": d.sequence, "parent": d.parent_sequence,
            "b": side(&d.bids), "a": side(&d.asks)}}),
        Fact::BookSnapshot(s) => json!({"snapshot": {"seq": s.sequence, "epoch": s.epoch,
            "bid_levels": s.bids.len(), "ask_levels": s.asks.len()}}),
        Fact::Ticker(t) => json!({"ticker": {"bid": p(t.bid), "bid_qty": q(t.bid_quantity),
            "ask": p(t.ask), "ask_qty": q(t.ask_quantity)}}),
        Fact::OfficialMark(m) => json!({"mark": p(m.price_atoms)}),
        Fact::ReferencePrice(m) => json!({"reference": p(m.price_atoms)}),
        Fact::BookInvalid(r) => json!({"book_invalid": r}),
        other => json!({"other": batch_signature(std::slice::from_ref(other))}),
    }
}

impl Replayer {
    fn new(args: Args) -> Result<Self> {
        let (binding, config) = configuration(&args)?;
        std::fs::create_dir_all(&args.wal).map_err(|e| e.to_string())?;
        let path = args.wal.join("core.wal");
        let _ = std::fs::remove_file(&path);
        let mut engine = Engine::create(&path, config, 64 << 20)?;
        // Production group commit (daemon `wal_group_commit`): observations are
        // fsynced in groups instead of one by one; no effect on state.
        engine.set_group_commit(Some(mm_core::journal::GroupCommit {
            maximum_records: 100_000,
            maximum_bytes: 256 << 20,
            maximum_age: Duration::from_secs(60),
        }))?;
        let session = Session::new(binding.clone(), &engine, SupportDomain::default())?;
        let mut mirror = MarketAdapter::new(
            binding.venue,
            binding.contract.identity.clone(),
            binding.contract.units().clone(),
            engine.state().config.maximum_book_levels,
        )?;
        mirror.seed_sequence(
            engine
                .state()
                .source_sequences
                .get("public_book")
                .map_or(0, |x| x.0),
            engine.state().book.epoch,
        );
        let samples = match &args.samples {
            Some(p) => Some(BufWriter::new(
                std::fs::File::create(p).map_err(|e| e.to_string())?,
            )),
            None => None,
        };
        Ok(Self {
            args,
            engine,
            session,
            mirror,
            support: SupportDomain::default(),
            out: BufWriter::new(std::io::stdout()),
            samples,
            counts: BTreeMap::new(),
            invalid_reasons: BTreeMap::new(),
            obs_errors: BTreeMap::new(),
            labels: BTreeMap::new(),
            fields: FieldStats::default(),
            latency_ms: Vec::new(),
            events: 0,
            last_recv: 0,
            was_valid: false,
            mirror_mismatch: 0,
            samples_written: 0,
        })
    }

    fn bump(&mut self, k: &str) {
        *self.counts.entry(k.to_owned()).or_default() += 1;
    }

    /// One stream record, dispatched as `daemon.rs` dispatches it.
    #[allow(clippy::too_many_arguments)]
    fn apply(
        &mut self,
        index: u64,
        conn: u64,
        kind: &str,
        raw: Option<&[u8]>,
        recv_ns: u64,
        recorded_ns: Option<u64>,
        wall_ns: Option<u64>,
    ) -> Result<()> {
        let recv_ns = recv_ns.max(self.last_recv + 1);
        self.last_recv = recv_ns;
        self.events += 1;
        self.bump(kind);
        let parsed: Option<Value> = raw.and_then(|r| serde_json::from_slice(r).ok());
        let src_ms = parsed.as_ref().and_then(source_ms);
        let mut frame: Option<Frame> = None;
        let result = match (kind, raw) {
            ("public", Some(raw)) => {
                let before = self.mirror.clone();
                let decoded = self
                    .mirror
                    .decode_canonical(raw, recv_ns, &self.engine.state().book);
                match self
                    .session
                    .public_at(&mut self.engine, raw, recv_ns, recv_ns)
                {
                    Ok(Some(_)) => {
                        let f = decoded.ok().flatten();
                        let committed = self
                            .engine
                            .state()
                            .source_sequences
                            .get("public_book")
                            .map(|s| s.1.clone());
                        if f.as_ref().map(|f| &f.evidence_hash) != committed.as_ref() {
                            self.mirror_mismatch += 1;
                        }
                        frame = f;
                        "committed".to_owned()
                    }
                    Ok(None) => {
                        if decoded.as_ref().is_ok_and(|f| f.is_some()) {
                            self.mirror_mismatch += 1;
                        }
                        "no_facts".to_owned()
                    }
                    Err(e) => {
                        self.mirror = before;
                        format!("error: {e}")
                    }
                }
            }
            ("public_heartbeat", _) => {
                match self
                    .session
                    .transport_at(&mut self.engine, false, recv_ns, recv_ns)
                {
                    Ok(_) => "transport".into(),
                    Err(e) => format!("error: {e}"),
                }
            }
            ("disconnect", _) => {
                self.mirror.disconnect();
                match self.session.disconnect(&mut self.engine, false) {
                    Ok(()) => "disconnected".into(),
                    Err(e) => format!("error: {e}"),
                }
            }
            _ => return Err(format!("unknown record kind {kind}")),
        };
        if result.starts_with("error") {
            let r = result.clone();
            self.bump(&format!(
                "result {}",
                r.chars().take(80).collect::<String>()
            ));
        }
        if self.engine.commit_due() {
            self.engine.commit_pending()?;
        }
        // O(1): the kernel state's maps are persistent.
        let state = self.engine.state().clone();
        let state = &state;
        let units = state.config.contract.units().clone();
        let (book_status, reason) = book_state(&self.engine);
        let valid = book_status == "valid";
        let gap = self.was_valid && book_status == "invalid";
        if gap {
            *self
                .invalid_reasons
                .entry(reason.clone().unwrap_or_default())
                .or_default() += 1;
        }
        if self.was_valid && !valid {
            self.bump("valid_to_not_valid");
        }
        self.was_valid = valid;
        let label = frame.as_ref().map(|f| batch_signature(&f.facts));
        if let Some(l) = &label {
            *self.labels.entry(l.clone()).or_default() += 1;
        }
        if let (Some(ms), Some(w)) = (src_ms, wall_ns) {
            self.latency_ms.push((w as f64 - ms as f64 * 1e6) / 1e6);
        }
        let obs = delivered(
            state,
            recv_ns,
            &self.support,
            self.args.maximum_market_age_ms * 1_000_000,
        );
        let book = &state.book;
        let px = |p: &i64| decimal(*p, units.price_decimals);
        let mut record = json!({
            "i": index, "kind": kind, "conn": conn, "source_ms": src_ms, "recv_ns": recv_ns,
            "recorded_ns": recorded_ns, "result": result, "label": label,
            "facts": frame.as_ref().map(|f| f.facts.iter().map(|x| fact_summary(x, &units)).collect::<Vec<_>>()),
            "book": {"state": book_status, "reason": reason, "epoch": book.epoch,
                "sequence": book.sequence, "bid_levels": book.bids.len(), "ask_levels": book.asks.len()},
            "gap": gap,
            "mark": state.official_mark.as_ref().map(|m| px(&m.price_atoms)),
            "mark_recv_ns": state.official_mark.as_ref().map(|m| m.receive_ns),
            "reference": state.reference_price.as_ref().map(|m| px(&m.price_atoms)),
        });
        match &obs {
            Ok(d) => {
                self.fields.feed(d);
                let top = |m: &BTreeMap<i64, i64>, rev: bool| -> Vec<Value> {
                    let n = self.args.levels;
                    let it: Box<dyn Iterator<Item = (&i64, &i64)>> = if rev {
                        Box::new(m.iter().rev())
                    } else {
                        Box::new(m.iter())
                    };
                    it.take(n).map(|(p, q)| json!([p, q])).collect()
                };
                record["obs"] = json!({
                    "time": d.time, "reference": d.reference, "inventory": d.inventory,
                    "cash": d.cash, "market_source_time": d.market_source_time,
                    "bid_levels": d.bids.len(), "ask_levels": d.asks.len(),
                    "bids_top": top(&d.bids, true), "asks_top": top(&d.asks, false),
                    "bids_hash": ladder_hash(d.bids.iter()), "asks_hash": ladder_hash(d.asks.iter()),
                    "remaining": d.remaining, "acknowledged": d.acknowledged,
                    "cumulative_fills": d.cumulative_fills, "order_generations": d.order_generations,
                    "terminal_orders": d.terminal_orders.len(),
                });
            }
            Err(e) => {
                *self.obs_errors.entry(e.clone()).or_default() += 1;
                record["obs_error"] = json!(e);
            }
        }
        serde_json::to_writer(&mut self.out, &record).map_err(|e| e.to_string())?;
        self.out.write_all(b"\n").map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The committed book after input line `index` has been fully processed,
    /// every `--every` lines while it is valid: the points the independent
    /// rebuilds are compared at.
    fn sample(&mut self, index: u64) -> Result<()> {
        if !self.was_valid || !index.is_multiple_of(self.args.every) {
            return Ok(());
        }
        let Some(s) = &mut self.samples else {
            return Ok(());
        };
        let book = &self.engine.state().book;
        let units = book.units.clone();
        let n = self.args.sample_levels;
        let row = |(p, q): (&i64, &i64)| {
            json!([
                decimal(*p, units.price_decimals),
                decimal(*q, units.quantity_decimals)
            ])
        };
        let bids: Vec<Value> = book.bids.iter().rev().take(n).map(row).collect();
        let asks: Vec<Value> = book.asks.iter().take(n).map(row).collect();
        serde_json::to_writer(
            &mut *s,
            &json!({"i": index, "seq": book.sequence, "bids": bids, "asks": asks}),
        )
        .map_err(|e| e.to_string())?;
        s.write_all(b"\n").map_err(|e| e.to_string())?;
        self.samples_written += 1;
        Ok(())
    }

    fn finish(mut self, extra: Value) -> Result<()> {
        self.engine.commit_pending()?;
        self.out.flush().map_err(|e| e.to_string())?;
        if let Some(s) = &mut self.samples {
            s.flush().map_err(|e| e.to_string())?;
        }
        let mut lat = std::mem::take(&mut self.latency_ms);
        lat.sort_by(f64::total_cmp);
        let pct = |q: f64| -> Option<f64> {
            (!lat.is_empty()).then(|| lat[((lat.len() - 1) as f64 * q) as usize])
        };
        let fields: BTreeMap<_, _> = self
            .fields
            .changes
            .iter()
            .map(|(k, c)| {
                (
                    *k,
                    json!({"changes": c, "nonzero_or_nonempty": self.fields.nonzero.get(k)}),
                )
            })
            .collect();
        let summary = json!({
            "venue": self.args.venue.name(), "symbol": self.args.symbol, "mode": self.args.mode,
            "events": self.events, "counts": self.counts,
            "gaps_on_valid_book": self.invalid_reasons, "labels": self.labels,
            "observations": self.fields.observations, "observation_errors": self.obs_errors,
            "observation_fields": fields,
            "mirror_mismatch": self.mirror_mismatch, "samples": self.samples_written,
            "latency_ms_wall_minus_venue": {"n": lat.len(), "p1": pct(0.01), "p10": pct(0.1),
                "p50": pct(0.5), "p90": pct(0.9), "p99": pct(0.99), "max": lat.last()},
            "core_wal_sequence": self.engine.state().sequence,
            "extra": extra,
        });
        let text = serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?;
        match &self.args.summary {
            Some(p) => std::fs::write(p, &text).map_err(|e| e.to_string())?,
            None => eprintln!("{text}"),
        }
        Ok(())
    }
}

/// A recording line split into its envelope and the verbatim message bytes.
struct Line {
    conn: u64,
    w: u64,
    m: u64,
    marker: Option<Value>,
    raw: Option<Vec<u8>>,
}

fn split(line: &str) -> Option<Line> {
    // Data lines are written as {"c":..,"w":..,"m":..,"r":<verbatim>} by
    // record_l2.encode_raw; take the verbatim bytes as they are.
    if let Some(at) = line.find(",\"r\":")
        && line.starts_with("{\"c\":")
        && !line[..at].contains("\"mk\"")
    {
        let head: Value = serde_json::from_str(&format!("{}}}", &line[..at])).ok()?;
        let body = line[at + 5..].strip_suffix('}')?;
        return Some(Line {
            conn: head["c"].as_u64()?,
            w: head["w"].as_u64()?,
            m: head["m"].as_u64()?,
            marker: None,
            raw: Some(body.as_bytes().to_vec()),
        });
    }
    let v: Value = serde_json::from_str(line).ok()?;
    let raw = v
        .get("rs")
        .and_then(Value::as_str)
        .map(|s| s.as_bytes().to_vec());
    Some(Line {
        conn: v["c"].as_u64()?,
        w: v["w"].as_u64()?,
        m: v["m"].as_u64()?,
        marker: v.get("mk").is_some().then(|| v.clone()),
        raw,
    })
}

/// How `stream.rs` classifies one Kraken public message of a connection
/// subscribed to `symbol` only. None: the venue would not have sent it to
/// such a connection (another product of the multi-product recording).
fn kraken_kind(v: &Value, symbol: &str) -> Option<&'static str> {
    if let Some(p) = v.get("product_id").and_then(Value::as_str) {
        return (p == symbol).then_some("public");
    }
    if v.get("event").is_some() {
        if let Some(ids) = v.get("product_ids").and_then(Value::as_array)
            && !ids.iter().any(|x| x == symbol)
        {
            return None;
        }
        return Some(match v["event"].as_str() {
            // stream.rs: withdrawn or rejected subscription ends the connection.
            Some("unsubscribed" | "unsubscribed_failed" | "error" | "subscribed_failed") => {
                "disconnect"
            }
            _ => "public_heartbeat",
        });
    }
    if v["feed"] == "heartbeat" {
        return Some("public_heartbeat");
    }
    Some("public")
}

fn replay(args: Args) -> Result<()> {
    let venue = args.venue;
    let symbol = args.symbol.clone();
    let mut r = Replayer::new(args)?;
    let stdin = std::io::stdin();
    let mut origin: Option<(u64, u64)> = None;
    let mut conn: Option<u64> = None;
    let mut unparsed = 0u64;
    let mut skipped_other = 0u64;
    let mut snapshots_used = 0u64;
    let mut snapshots_unused = 0u64;
    // Binance: frames of this symbol wait here until a REST snapshot is in
    // hand, as they wait in the socket while the production session fetches
    // its snapshot after connecting.
    let mut awaiting = true;
    let mut held: VecDeque<(u64, u64, Vec<u8>, u64, u64)> = VecDeque::new();
    let clock = |origin: &mut Option<(u64, u64)>, w: u64, m: u64| -> u64 {
        let (w0, m0) = *origin.get_or_insert((w, m));
        w0 + m.saturating_sub(m0)
    };
    for (index, line) in stdin.lock().lines().enumerate() {
        let index = index as u64;
        if index > 0 {
            r.sample(index - 1)?;
        }
        let Ok(line) = line else { break };
        let Some(l) = split(&line) else {
            unparsed += 1;
            continue;
        };
        let recv = clock(&mut origin, l.w, l.m);
        if let Some(mk) = &l.marker {
            let kind = mk["mk"].as_str().unwrap_or_default();
            match kind {
                "disconnect" => {
                    r.apply(index, l.conn, "disconnect", None, recv, None, None)?;
                    awaiting = true;
                    held.clear();
                }
                "snapshot" if venue == Venue::Binance && mk["s"] == symbol.as_str() => {
                    if !awaiting && r.was_valid {
                        snapshots_unused += 1;
                        continue;
                    }
                    let body = mk["body"].as_str().ok_or("snapshot body missing")?;
                    let sm = mk["sm"].as_u64().unwrap_or(l.m);
                    let sw = mk["sw"].as_u64().unwrap_or(l.w);
                    let at = clock(&mut origin, sw, sm);
                    snapshots_used += 1;
                    r.apply(
                        index,
                        l.conn,
                        "public",
                        Some(body.as_bytes()),
                        at,
                        None,
                        Some(sw),
                    )?;
                    awaiting = false;
                    while let Some((i, c, raw, recorded, w)) = held.pop_front() {
                        r.apply(
                            i,
                            c,
                            "public",
                            Some(&raw),
                            recorded,
                            Some(recorded),
                            Some(w),
                        )?;
                    }
                }
                _ => {}
            }
            continue;
        }
        let Some(raw) = l.raw else {
            unparsed += 1;
            continue;
        };
        if conn != Some(l.conn) {
            conn = Some(l.conn);
        }
        let Ok(v) = serde_json::from_slice::<Value>(&raw) else {
            // Invalid JSON still reaches the session (it invalidates the book).
            r.apply(index, l.conn, "public", Some(&raw), recv, None, Some(l.w))?;
            continue;
        };
        match venue {
            Venue::Kraken => match kraken_kind(&v, &symbol) {
                None => skipped_other += 1,
                Some(kind) => {
                    let raw = (kind == "public").then_some(raw.as_slice());
                    r.apply(index, l.conn, kind, raw, recv, None, Some(l.w))?;
                }
            },
            Venue::Binance => {
                let data = v.get("data");
                let own = data
                    .and_then(|d| d.get("s"))
                    .and_then(Value::as_str)
                    .map(|s| s == symbol);
                match own {
                    Some(false) => skipped_other += 1,
                    Some(true) => {
                        if awaiting {
                            held.push_back((index, l.conn, raw, recv, l.w));
                        } else {
                            r.apply(index, l.conn, "public", Some(&raw), recv, None, Some(l.w))?;
                            if r.engine.state().book.invalid.is_some() {
                                // A gap: production restarts the connection and
                                // fetches a new snapshot; here the recorder's next
                                // snapshot marker for the symbol plays that role.
                                awaiting = true;
                            }
                        }
                    }
                    // Connection-level replies ({"result":null,"id":1}) reach
                    // the session as public frames too.
                    None => r.apply(index, l.conn, "public", Some(&raw), recv, None, Some(l.w))?,
                }
            }
        }
    }
    let extra = json!({"unparsed_lines": unparsed, "other_products_skipped": skipped_other,
        "binance_snapshots_used": snapshots_used, "binance_snapshots_unused_while_valid": snapshots_unused,
        "binance_frames_held_at_end": held.len()});
    r.finish(extra)
}

/// Public-only live capture: the production stream worker (`stream::run`
/// with `private: false`, which reads no credentials) feeding the same
/// session calls. Only Kraken is allowed from this machine.
fn live(args: Args) -> Result<()> {
    if args.venue != Venue::Kraken {
        return Err("live capture is restricted to Kraken Futures public data".into());
    }
    let seconds = args.seconds;
    let symbol = args.symbol.clone();
    let mut r = Replayer::new(args)?;
    let restart = stream::Restart::new();
    let base_ns = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos(),
    )
    .map_err(|e| e.to_string())?;
    let options = stream::Options {
        broker: None,
        gate: None,
        venue: Venue::Kraken,
        environment: exchange_connectors::Environment::Live,
        symbol,
        timeout_ms: 10_000,
        maximum_bytes: 64 << 20,
        duration: Some(Duration::from_secs(seconds)),
        reconnects: 3,
        private: false,
        reference: false,
        origin: Instant::now(),
        base_ns,
        restart: restart.clone(),
        overload: stream::Restart::new(),
        stop: Arc::new(AtomicBool::new(false)),
        tuning: stream::Tuning::default(),
    };
    let mut index = 0u64;
    let mut records = 0u64;
    let started = Instant::now();
    let outcome = stream::run(options, |record| {
        records += 1;
        let wall = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_nanos(),
        )
        .map_err(|e| e.to_string())?;
        let raw = record.raw.as_deref().map(str::as_bytes);
        r.apply(
            index,
            u64::from(record.connection),
            &record.kind,
            raw,
            record.receive_ns,
            None,
            Some(wall),
        )?;
        r.sample(index)?;
        index += 1;
        // daemon.rs: an invalid book after a public record requests a fresh
        // subscription of that connection.
        let state = r.engine.state();
        if record.kind == "public"
            && state.book.invalid.is_some()
            && state.book.invalid.as_deref() != Some("connection_lost_snapshot_required")
        {
            restart.request(record.connection);
        }
        Ok(())
    });
    let extra = json!({"stream_result": outcome.as_ref().err(), "records": records,
        "elapsed_s": started.elapsed().as_secs_f64()});
    r.finish(extra)
}

fn main() {
    let result = parse().and_then(|a| match a.mode.as_str() {
        "replay" => replay(a),
        "live" => live(a),
        _ => Err("mode must be replay or live".into()),
    });
    if let Err(e) = result {
        eprintln!("market_replay: {e}");
        std::process::exit(1);
    }
}
