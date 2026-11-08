//! Read-only public feed collector with buffered snapshot bootstrap and replayable epochs.
use crate::{book::Book, network, recording::Recorder};
use binance_protocol::{DepthDelta, DepthSnapshot, Result, metadata};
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
    let start = Instant::now();
    let log = Recorder::create(path, config.recorder_capacity, config.max_record_bytes)?;
    log.append(json!({"kind":"capture_start","schema":1,"config":config,"wall_ms":wall_ms()?}))?;
    let mut stats = CaptureStats::default();
    let mut last_error = None;
    for attempt in 0..=config.max_reconnects {
        if start.elapsed() >= Duration::from_millis(config.duration_ms) {
            break;
        }
        stats.epochs += 1;
        stats.ready = false;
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
    let mut book = Book::new(c.symbol.clone(), instrument.rules.units)?;
    let mut has_snapshot = false;
    let (tx, rx) = mpsc::sync_channel(1);
    let host = c.environment.rest();
    let path = format!("/fapi/v1/depth?symbol={}&limit={}", c.symbol, c.depth_limit);
    let max = c.max_message_bytes;
    let snapshot_worker = std::thread::spawn(move || {
        let result = network::public_get(host, &path, timeout, max);
        let _ = tx.send((start.elapsed().as_nanos(), result));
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
                            log.append(json!({"kind":"frame","epoch":version,"source":source,"receive_ns":receive,"wall_ms":wall_ms()?,"raw":raw}))?;
                            stats.frames += 1;
                            let parsed: Value =
                                serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                            let data = parsed.get("data").unwrap_or(&parsed);
                            if data.get("e").and_then(Value::as_str) == Some("depthUpdate") {
                                let delta = DepthDelta::parse(raw.as_bytes())?;
                                if has_snapshot {
                                    if book.apply(version, &delta)? {
                                        stats.applied_depth += 1;
                                    }
                                    stats.ready = book.ready;
                                } else {
                                    if buffered.len() >= c.bootstrap_capacity {
                                        return Err(
                                            "bootstrap buffer overflow; epoch invalid".into()
                                        );
                                    }
                                    buffered.push(delta);
                                }
                            }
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
                        let snapshot: DepthSnapshot =
                            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                        log.append(json!({"kind":"snapshot","epoch":version,"receive_ns":received.to_string(),"available_ns":ns(start)?,"raw":String::from_utf8(bytes).map_err(|_|"snapshot utf8")?}))?;
                        book.snapshot(version, snapshot)?;
                        has_snapshot = true;
                        for delta in buffered.drain(..) {
                            if book.apply(version, &delta)? {
                                stats.applied_depth += 1
                            }
                        }
                        stats.ready = book.ready;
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
    result
}
/// Replay sealed captures with the same observation order, including bootstrap buffers.
pub fn replay(path: &Path, max_record: usize) -> Result<CaptureStats> {
    let records = crate::journal::Journal::read(path, max_record)?;
    let mut config: Option<CaptureConfig> = None;
    let mut book: Option<Book> = None;
    let mut buffer = Vec::new();
    let mut snapshot = false;
    let mut stats = CaptureStats::default();
    let mut sealed = false;
    let mut faulted = false;
    for record in records {
        let v = record.payload;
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
                buffer.clear();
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
                book = Some(Book::new(c.symbol.clone(), instrument.rules.units)?);
                snapshot = false;
                buffer.clear();
                stats.ready = false;
            }
            "frame" => {
                let c = config.as_ref().ok_or("missing start")?;
                if v["epoch"].as_u64() != Some(stats.epochs) {
                    return Err("frame epoch mismatch".into());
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
                        if buffer.len() >= c.bootstrap_capacity {
                            return Err("replay bootstrap overflow".into());
                        }
                        buffer.push(d)
                    }
                }
            }
            "snapshot" => {
                if snapshot || v["epoch"].as_u64() != Some(stats.epochs) {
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
                stats.ready = b.ready && !faulted;
            }
            "epoch_failure" => {
                faulted = false;
                stats.ready = false;
                book = None;
                buffer.clear();
                snapshot = false;
            }
            "capture_failed" => return Err("capture explicitly failed".into()),
            "capture_end" => {
                if faulted {
                    return Err("unacknowledged capture fault".into());
                }
                let expected: CaptureStats =
                    serde_json::from_value(v["stats"].clone()).map_err(|e| e.to_string())?;
                if expected.frames != stats.frames
                    || expected.applied_depth != stats.applied_depth
                    || expected.ready != stats.ready
                    || expected.epochs != stats.epochs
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
