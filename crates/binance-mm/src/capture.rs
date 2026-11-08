//! Read-only public feed collector with buffered snapshot bootstrap and replayable epochs.
use crate::{book::Book, network, public_facts::PublicFacts, recording::Recorder};
use binance_protocol::{
    DepthDelta, DepthSnapshot, Result,
    market::{self, PublicEvent},
    metadata,
};
use mio::{Events, Poll, Token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tungstenite::Message;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Environment {
    Mainnet,
    Demo,
}
impl Environment {
    fn rest(&self) -> &'static str {
        match self {
            Self::Mainnet => "fapi.binance.com",
            Self::Demo => "demo-fapi.binance.com",
        }
    }
    fn ws(&self) -> &'static str {
        match self {
            Self::Mainnet => "fstream.binance.com",
            Self::Demo => "demo-fstream.binance.com",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureConfig {
    pub environment: Environment,
    pub symbol: String,
    pub duration_ms: u64,
    pub io_timeout_ms: u64,
    pub max_message_bytes: usize,
    pub max_record_bytes: usize,
    pub recorder_capacity: usize,
    pub bootstrap_capacity: usize,
    pub read_budget: usize,
    pub poll_ms: u64,
    pub depth_limit: u32,
    pub max_reconnects: u32,
    pub reconnect_delay_ms: u64,
    pub rotate_after_ms: u64,
    #[serde(default)]
    pub recorder_byte_budget: Option<usize>,
    #[serde(default)]
    pub bootstrap_byte_budget: Option<usize>,
    #[serde(default)]
    pub public_dedup_capacity: Option<usize>,
    #[serde(default)]
    pub maximum_book_levels: Option<usize>,
}
impl CaptureConfig {
    pub fn validate(&self) -> Result<()> {
        if self.symbol.is_empty()
            || !self
                .symbol
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            || self.duration_ms == 0
            || self.io_timeout_ms == 0
            || self.max_message_bytes == 0
            || self.max_record_bytes < self.max_message_bytes
            || self.recorder_capacity == 0
            || self.bootstrap_capacity == 0
            || self.read_budget == 0
            || self.poll_ms == 0
            || self.reconnect_delay_ms == 0
            || self.rotate_after_ms == 0
            || self.rotate_after_ms >= 86_400_000
            || ![5, 10, 20, 50, 100, 500, 1000].contains(&self.depth_limit)
            || [
                self.recorder_byte_budget,
                self.bootstrap_byte_budget,
                self.public_dedup_capacity,
                self.maximum_book_levels,
            ]
            .contains(&Some(0))
        {
            return Err("invalid capture engineering configuration".into());
        }
        Ok(())
    }
}
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CaptureStats {
    pub epochs: u64,
    pub frames: u64,
    pub applied_depth: u64,
    pub ready: bool,
    #[serde(default)]
    pub canonical_hash: String,
}
fn ns(start: Instant) -> Result<u64> {
    u64::try_from(start.elapsed().as_nanos()).map_err(|_| "monotonic duration overflow".into())
}
fn wall_ms() -> Result<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_millis(),
    )
    .map_err(|_| "wall clock overflow".into())
}
pub fn run(config: CaptureConfig, path: &Path) -> Result<CaptureStats> {
    config.validate()?;
    config
        .maximum_book_levels
        .ok_or("capture requires explicit book level capacity")?;
    let start = Instant::now();
    let byte_budget = config
        .recorder_byte_budget
        .ok_or("capture requires explicit recorder byte budget")?;
    config
        .bootstrap_byte_budget
        .ok_or("capture requires explicit bootstrap byte budget")?;
    config
        .public_dedup_capacity
        .ok_or("capture requires explicit public dedup capacity")?;
    let log = Recorder::create_with_byte_budget(
        path,
        config.recorder_capacity,
        config.max_record_bytes,
        byte_budget,
    )?;
    log.append(json!({"kind":"capture_start","schema":2,"public_schema":1,"run_id":format!("{}-{}",std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e|e.to_string())?.as_nanos()),"config":config,"wall_ms":wall_ms()?}))?;
    let mut stats = CaptureStats::default();
    let mut last_error = None;
    for attempt in 0..=config.max_reconnects {
        if start.elapsed() >= Duration::from_millis(config.duration_ms) {
            break;
        }
        stats.epochs += 1;
        stats.ready = false;
        stats.canonical_hash.clear();
        log.append(json!({"kind":"epoch_start","epoch":stats.epochs,"available_ns":ns(start)?}))?;
        match epoch(&config, &log, start, &mut stats) {
            Ok(()) => {
                last_error = None;
                break;
            }
            Err(e) => {
                stats.ready = false;
                log.append(json!({"kind":"epoch_failure","epoch":stats.epochs,"available_ns":ns(start)?,"reason":e}))?;
                let stop_http = ["HTTP 403", "HTTP 418", "HTTP 429", "HTTP 451"]
                    .iter()
                    .any(|code| e.contains(code));
                last_error = Some(e);
                if stop_http {
                    break;
                }
                if attempt < config.max_reconnects {
                    std::thread::sleep(Duration::from_millis(
                        config.reconnect_delay_ms.min(60_000),
                    ));
                }
            }
        }
    }
    if let Some(e) = last_error {
        log.append(json!({"kind":"capture_failed","reason":e,"stats":stats}))?;
        log.finish()?;
        return Err(e);
    }
    log.append(json!({"kind":"capture_end","stats":stats,"available_ns":ns(start)?}))?;
    log.finish()?;
    Ok(stats)
}
fn epoch(
    c: &CaptureConfig,
    log: &Recorder,
    start: Instant,
    stats: &mut CaptureStats,
) -> Result<()> {
    let timeout = Duration::from_millis(c.io_timeout_ms);
    let version = stats.epochs;
    let info = network::public_get(
        c.environment.rest(),
        "/fapi/v1/exchangeInfo",
        timeout,
        c.max_message_bytes,
    )?;
    let instrument = metadata::compile(&info, &c.symbol, version)?;
    if instrument.status != "TRADING" {
        return Err("instrument is not trading".into());
    }
    log.append(json!({"kind":"metadata","epoch":version,"available_ns":ns(start)?,"raw":String::from_utf8(info).map_err(|_|"metadata utf8")?,"instrument":instrument}))?;
    let symbol = c.symbol.to_ascii_lowercase();
    let mut public = network::connect(
        c.environment.ws(),
        &format!("/public/stream?streams={symbol}@depth@100ms/{symbol}@bookTicker"),
        timeout,
        c.max_message_bytes,
    )?;
    let mut market = network::connect(
        c.environment.ws(),
        &format!("/market/stream?streams={symbol}@aggTrade/{symbol}@markPrice@1s"),
        timeout,
        c.max_message_bytes,
    )?;
    let mut poll = Poll::new().map_err(|e| e.to_string())?;
    network::register(&poll, &mut public, Token(0))?;
    network::register(&poll, &mut market, Token(1))?;
    let connected = Instant::now();
    let mut events = Events::with_capacity(8);
    let mut buffered = Vec::new();
    let mut buffered_bytes = 0_usize;
    let mut book = Book::new(c.symbol.clone(), instrument.rules.units)?;
    book.set_level_capacity(c.maximum_book_levels.ok_or("missing book level capacity")?)?;
    let mut facts = PublicFacts::new(
        c.public_dedup_capacity
            .ok_or("missing public dedup capacity")?,
    )?;
    let mut has_snapshot = false;
    let (tx, rx) = mpsc::sync_channel(1);
    let host = c.environment.rest();
    let path = format!("/fapi/v1/depth?symbol={}&limit={}", c.symbol, c.depth_limit);
    let max = c.max_message_bytes;
    let snapshot_worker = std::thread::spawn(move || {
        let result = network::public_get(host, &path, timeout, max);
        let _ = tx.send((ns(start), result));
    });
    let result = (|| -> Result<()> {
        while start.elapsed() < Duration::from_millis(c.duration_ms) {
            if connected.elapsed() >= Duration::from_millis(c.rotate_after_ms) {
                return Err("scheduled connection rotation".into());
            }
            poll.poll(&mut events, Some(Duration::from_millis(c.poll_ms)))
                .map_err(|e| e.to_string())?;
            // Drain both sockets: TLS/WebSocket may hold plaintext even without a fresh mio edge.
            for (source, feed) in [("public", &mut public), ("market", &mut market)] {
                for _ in 0..c.read_budget {
                    match feed.read() {
                        Ok(Message::Text(text)) => {
                            let receive = ns(start)?;
                            let raw = text.to_string();
                            log.append(json!({"kind":"frame","epoch":version,"source":source,"sequence":stats.frames+1,"receive_ns":receive,"wall_ms":wall_ms()?,"raw":raw}))?;
                            stats.frames += 1;
                            let event = market::decode(raw.as_bytes(), &c.symbol, source)?;
                            let disposition = facts.observe(&event)?;
                            if let PublicEvent::Depth(delta) = &event {
                                if has_snapshot {
                                    if book.apply(version, delta)? {
                                        stats.applied_depth += 1;
                                    }
                                    stats.ready = book.ready;
                                } else {
                                    buffered_bytes = buffered_bytes
                                        .checked_add(raw.len())
                                        .ok_or("bootstrap byte overflow")?;
                                    if buffered.len() >= c.bootstrap_capacity
                                        || buffered_bytes
                                            > c.bootstrap_byte_budget
                                                .ok_or("missing bootstrap byte budget")?
                                    {
                                        return Err(
                                            "bootstrap buffer overflow; epoch invalid".into()
                                        );
                                    }
                                    buffered.push(delta.clone());
                                }
                            }
                            log.append(json!({"kind":"canonical","epoch":version,"sequence":stats.frames,
                                "receive_ns":receive,"apply_ns":ns(start)?,"event":event,"disposition":disposition}))?;
                        }
                        Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
                        Ok(Message::Close(_)) => return Err(format!("{source} websocket closed")),
                        Ok(_) => return Err("unsupported websocket frame".into()),
                        Err(e) if network::pending(&e) => break,
                        Err(_) => return Err(format!("{source} websocket read failure")),
                    }
                }
                match feed.flush() {
                    Ok(()) => {}
                    Err(e) if network::pending(&e) => {}
                    Err(_) => return Err("websocket pong/flush failure".into()),
                }
            }
            if !has_snapshot {
                match rx.try_recv() {
                    Ok((received, bytes)) => {
                        let bytes = bytes?;
                        let received = received?;
                        let snapshot: DepthSnapshot =
                            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                        log.append(json!({"kind":"snapshot","epoch":version,"receive_ns":received,"available_ns":ns(start)?,"raw":String::from_utf8(bytes).map_err(|_|"snapshot utf8")?}))?;
                        book.snapshot(version, snapshot)?;
                        has_snapshot = true;
                        for delta in buffered.drain(..) {
                            if book.apply(version, &delta)? {
                                stats.applied_depth += 1
                            }
                        }
                        stats.ready = book.ready;
                        log.append(json!({"kind":"snapshot_commit","epoch":version,"apply_ns":ns(start)?,"generation":book.generation,"last":book.last,"ready":book.ready}))?;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Err("snapshot worker disappeared".into());
                    }
                }
            }
        }
        Ok(())
    })();
    // Public REST timeout bounds this join. No worker is left mutating the capture after return.
    snapshot_worker
        .join()
        .map_err(|_| "snapshot worker panic")?;
    if result.is_ok() {
        stats.canonical_hash = facts.digest(&book)?;
        log.append(json!({"kind":"facts_seal","epoch":version,"hash":stats.canonical_hash}))?;
    }
    result
}
/// Replay sealed captures with the same observation order, including bootstrap buffers.
pub fn replay(path: &Path, max_record: usize) -> Result<CaptureStats> {
    let records = crate::journal::Journal::reader(path, max_record)?;
    let mut config: Option<CaptureConfig> = None;
    let mut book: Option<Book> = None;
    let mut buffer = Vec::new();
    let mut buffer_bytes = 0_usize;
    let mut snapshot = false;
    let mut stats = CaptureStats::default();
    let mut sealed = false;
    let mut faulted = false;
    let mut schema = 0;
    let mut facts: Option<PublicFacts> = None;
    let mut expected_canonical: Option<(Value, Value, u64)> = None;
    let mut snapshot_receive: Option<u64> = None;
    let mut facts_sealed = false;
    for record in records {
        let v = record?.payload;
        if sealed {
            return Err("records after capture seal".into());
        }
        match v
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("missing capture kind")?
        {
            "capture_start" => {
                if config.is_some() {
                    return Err("duplicate capture start".into());
                }
                let c: CaptureConfig =
                    serde_json::from_value(v["config"].clone()).map_err(|e| e.to_string())?;
                c.validate()?;
                schema = v["schema"].as_u64().ok_or("missing capture schema")?;
                if schema == 2
                    && (v["public_schema"].as_u64() != Some(1)
                        || v["run_id"].as_str().is_none_or(str::is_empty))
                {
                    return Err("missing/unsupported public decoder or run identity".into());
                }
                if ![1, 2].contains(&schema) {
                    return Err("unsupported capture version".into());
                }
                config = Some(c)
            }
            "epoch_start" => {
                let next = v["epoch"].as_u64().ok_or("missing epoch")?;
                if next != stats.epochs + 1 {
                    return Err("invalid epoch sequence".into());
                }
                stats.epochs = next;
                stats.ready = false;
                book = None;
                facts = None;
                stats.canonical_hash.clear();
                expected_canonical = None;
                snapshot_receive = None;
                facts_sealed = false;
                buffer.clear();
                buffer_bytes = 0;
                snapshot = false;
                faulted = false;
            }
            "metadata" => {
                let c = config.as_ref().ok_or("missing capture start")?;
                let epoch = v["epoch"].as_u64().ok_or("missing epoch")?;
                if epoch != stats.epochs {
                    return Err("nonmonotonic metadata epoch".into());
                }

                let instrument = metadata::compile(
                    v["raw"].as_str().ok_or("missing metadata raw")?.as_bytes(),
                    &c.symbol,
                    epoch,
                )?;
                if book.is_some() {
                    return Err("duplicate metadata within book epoch".into());
                }
                let mut next_book = Book::new(c.symbol.clone(), instrument.rules.units)?;
                if schema == 2 {
                    next_book.set_level_capacity(
                        c.maximum_book_levels.ok_or("missing book level capacity")?,
                    )?;
                }
                book = Some(next_book);
                if schema == 2 {
                    facts = Some(PublicFacts::new(
                        c.public_dedup_capacity
                            .ok_or("missing public dedup capacity")?,
                    )?);
                }
                snapshot = false;
                buffer.clear();
                buffer_bytes = 0;
                stats.ready = false;
            }
            "frame" => {
                let c = config.as_ref().ok_or("missing start")?;
                if v["epoch"].as_u64() != Some(stats.epochs) {
                    return Err("frame epoch mismatch".into());
                }
                if schema == 2
                    && (expected_canonical.is_some() || snapshot_receive.is_some() || facts_sealed)
                {
                    return Err("missing canonical commit".into());
                }
                let raw = v["raw"].as_str().ok_or("missing raw frame")?;
                let parsed: Value = match serde_json::from_str(raw) {
                    Ok(p) => p,
                    Err(_) => {
                        stats.frames += 1;
                        faulted = true;
                        stats.ready = false;
                        continue;
                    }
                };
                let data = parsed.get("data").unwrap_or(&parsed);
                stats.frames += 1;
                if schema == 2 {
                    if v["sequence"].as_u64() != Some(stats.frames) {
                        return Err("raw frame sequence mismatch".into());
                    }
                    let source = v["source"].as_str().ok_or("missing frame source")?;
                    match market::decode(raw.as_bytes(), &c.symbol, source) {
                        Ok(event) => {
                            let f = facts.as_mut().ok_or("public frame before metadata")?;
                            match f.observe(&event) {
                                Ok(disposition) => {
                                    expected_canonical = Some((
                                        serde_json::to_value(event).map_err(|e| e.to_string())?,
                                        serde_json::to_value(disposition)
                                            .map_err(|e| e.to_string())?,
                                        v["receive_ns"].as_u64().ok_or("missing receive time")?,
                                    ))
                                }
                                Err(_) => {
                                    faulted = true;
                                    stats.ready = false;
                                    continue;
                                }
                            }
                        }
                        Err(_) => {
                            faulted = true;
                            stats.ready = false;
                            continue;
                        }
                    }
                }
                if data.get("e").and_then(Value::as_str) == Some("depthUpdate") {
                    let d = DepthDelta::parse(raw.as_bytes())?;
                    if snapshot {
                        let b = book.as_mut().ok_or("missing book")?;
                        match b.apply(stats.epochs, &d) {
                            Ok(true) => stats.applied_depth += 1,
                            Ok(false) => {}
                            Err(_) => {
                                faulted = true;
                                stats.ready = false;
                                continue;
                            }
                        }
                        stats.ready = b.ready;
                    } else {
                        buffer_bytes = buffer_bytes
                            .checked_add(raw.len())
                            .ok_or("bootstrap byte overflow")?;
                        if buffer.len() >= c.bootstrap_capacity
                            || buffer_bytes > c.bootstrap_byte_budget.unwrap_or(usize::MAX)
                        {
                            return Err("replay bootstrap overflow".into());
                        }
                        buffer.push(d)
                    }
                }
            }
            "canonical" => {
                if schema != 2
                    || v["epoch"].as_u64() != Some(stats.epochs)
                    || v["sequence"].as_u64() != Some(stats.frames)
                {
                    return Err("canonical version/sequence mismatch".into());
                }
                let (event, disposition, receive) = expected_canonical
                    .take()
                    .ok_or("canonical without raw evidence")?;
                if v["event"] != event
                    || v["disposition"] != disposition
                    || v["receive_ns"].as_u64() != Some(receive)
                    || v["apply_ns"].as_u64().is_none_or(|apply| apply < receive)
                {
                    return Err("canonical replay or causal clock mismatch".into());
                }
            }
            "snapshot" => {
                if snapshot
                    || v["epoch"].as_u64() != Some(stats.epochs)
                    || expected_canonical.is_some()
                    || facts_sealed
                {
                    return Err("snapshot epoch/state mismatch".into());
                }
                let s: DepthSnapshot =
                    serde_json::from_str(v["raw"].as_str().ok_or("snapshot raw")?)
                        .map_err(|e| e.to_string())?;
                let b = book.as_mut().ok_or("snapshot before metadata")?;
                b.snapshot(stats.epochs, s)?;
                snapshot = true;
                for d in buffer.drain(..) {
                    match b.apply(stats.epochs, &d) {
                        Ok(true) => stats.applied_depth += 1,
                        Ok(false) => {}
                        Err(_) => {
                            faulted = true;
                            break;
                        }
                    }
                }
                buffer_bytes = 0;
                stats.ready = b.ready && !faulted;
                if schema == 2 {
                    snapshot_receive = Some(
                        v["receive_ns"]
                            .as_u64()
                            .ok_or("snapshot receive time missing")?,
                    );
                }
            }
            "snapshot_commit" => {
                let receive = snapshot_receive
                    .take()
                    .ok_or("unsolicited snapshot commit")?;
                let b = book.as_ref().ok_or("snapshot commit without book")?;
                if schema != 2
                    || v["epoch"].as_u64() != Some(stats.epochs)
                    || v["apply_ns"].as_u64().is_none_or(|t| t < receive)
                    || v["generation"].as_u64() != Some(b.generation)
                    || v["last"].as_u64() != Some(b.last)
                    || v["ready"].as_bool() != Some(b.ready)
                {
                    return Err("snapshot commit mismatch".into());
                }
            }
            "facts_seal" => {
                if schema != 2
                    || facts_sealed
                    || faulted
                    || expected_canonical.is_some()
                    || snapshot_receive.is_some()
                    || v["epoch"].as_u64() != Some(stats.epochs)
                {
                    return Err("invalid facts seal boundary".into());
                }
                let hash = facts
                    .as_ref()
                    .ok_or("facts missing")?
                    .digest(book.as_ref().ok_or("book missing")?)?;
                if v["hash"].as_str() != Some(&hash) {
                    return Err("canonical fact hash mismatch".into());
                }
                stats.canonical_hash = hash;
                facts_sealed = true;
            }
            "epoch_failure" => {
                if v["epoch"].as_u64() != Some(stats.epochs) {
                    return Err("failure epoch mismatch".into());
                }
                expected_canonical = None;
                snapshot_receive = None;
                facts_sealed = false;
                faulted = false;
                stats.ready = false;
                book = None;
                buffer.clear();
                buffer_bytes = 0;
                snapshot = false;
            }
            "capture_failed" => return Err("capture explicitly failed".into()),
            "capture_end" => {
                if faulted
                    || expected_canonical.is_some()
                    || snapshot_receive.is_some()
                    || (schema == 2 && !facts_sealed)
                {
                    return Err("unacknowledged capture fault or missing canonical commit".into());
                }
                let expected: CaptureStats =
                    serde_json::from_value(v["stats"].clone()).map_err(|e| e.to_string())?;
                if expected.frames != stats.frames
                    || expected.applied_depth != stats.applied_depth
                    || expected.ready != stats.ready
                    || expected.epochs != stats.epochs
                    || expected.canonical_hash != stats.canonical_hash
                {
                    return Err("capture seal mismatch".into());
                }
                sealed = true;
            }
            _ => return Err("unsupported capture record schema".into()),
        }
    }
    if !sealed || config.is_none() {
        return Err("unsealed capture".into());
    }
    Ok(stats)
}
